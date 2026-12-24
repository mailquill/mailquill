use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tokio::{sync::mpsc, time};
use tracing::{error, info, warn, Instrument};

use crate::session::FolderSnapshot;

use crate::{
    manager::{NewMessageNotification, SyncAppState, SyncCommand},
    mime::{compute_snippet, parse_mime},
    provider::{self, MailProvider, ProviderConfig, ProviderError, ProviderKind},
    threading::assign_thread_id,
};

/// Main sync task loop per account (tasks 4.12-4.13).
pub async fn run_sync_task(
    account_id: String,
    user_id: String,
    rx: mpsc::Receiver<SyncCommand>,
    self_tx: mpsc::Sender<SyncCommand>,
    app_state: Arc<dyn SyncAppState>,
) {
    let db = match app_state.user_db(&user_id).await {
        Ok(db) => db,
        Err(e) => {
            error!("sync task: account={account_id} user={user_id} cannot open user db: {e}");
            return;
        }
    };

    let context = match load_sync_task_context(&db, &account_id).await {
        Ok(Some(context)) => context,
        Ok(None) => {
            error!("sync task: account={account_id} user={user_id} no longer exists");
            return;
        }
        Err(error) => {
            error!("sync task: account={account_id} user={user_id} cannot load account context: {error}");
            return;
        }
    };
    let span = tracing::info_span!(
        "mail_sync_account",
        account_id = %account_id,
        account_name = %context.account_name,
        account_email = %context.account_email,
    );
    run_sync_task_with_context(account_id, user_id, rx, self_tx, app_state, context)
        .instrument(span)
        .await;
}

#[derive(Debug, PartialEq, Eq)]
struct SyncTaskContext {
    account_name: String,
    account_email: String,
    interval_secs: i64,
    provider_kind: String,
    sync_mode: String,
}

async fn load_sync_task_context(
    db: &sqlx::SqlitePool,
    account_id: &str,
) -> Result<Option<SyncTaskContext>, sqlx::Error> {
    let row: Option<(String, String, i64, String, String)> = sqlx::query_as(
        "SELECT display_name, primary_email, sync_interval_secs, provider_kind, sync_mode
         FROM email_accounts WHERE id = ?",
    )
    .bind(account_id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(
        |(account_name, account_email, interval_secs, provider_kind, sync_mode)| SyncTaskContext {
            account_name,
            account_email,
            interval_secs,
            provider_kind,
            sync_mode,
        },
    ))
}

#[allow(clippy::too_many_arguments)]
async fn run_sync_task_with_context(
    account_id: String,
    user_id: String,
    mut rx: mpsc::Receiver<SyncCommand>,
    self_tx: mpsc::Sender<SyncCommand>,
    app_state: Arc<dyn SyncAppState>,
    context: SyncTaskContext,
) {
    info!("sync task starting: account={account_id}");

    // Initial sync
    do_sync(&account_id, &user_id, &app_state).await;

    let mut ticker = time::interval(time::Duration::from_secs(context.interval_secs as u64));
    // A cycle that outlasts the interval must not be followed by a burst of
    // catch-up ticks; one poll after the next full interval is enough.
    ticker.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    ticker.reset();

    // In idle mode a dedicated IMAP connection triggers an immediate poll for
    // INBOX activity. Keep the periodic ticker as a safety net for changes in
    // other folders/labels, because one IMAP IDLE connection watches only one
    // selected mailbox. API-only providers use the same periodic path.
    let idle_mode = context.sync_mode == "idle"
        && ProviderKind::parse(&context.provider_kind).syncs_over_imap();
    // The guard aborts the IDLE child when this sync task shuts down or is dropped.
    let _idle_guard = if idle_mode {
        let handle = tokio::spawn(
            run_idle_task(
                account_id.clone(),
                user_id.clone(),
                app_state.clone(),
                self_tx.clone(),
            )
            .in_current_span(),
        );
        Some(AbortOnDrop(handle))
    } else {
        None
    };

    loop {
        // Wait for one wake-up, then take everything already queued behind it.
        // Queued commands run before the poll (a move should reach the server
        // before the cycle that reconciles it), and any number of poll requests
        // — IDLE pokes, moves, manual refreshes — collapse into a single cycle
        // instead of one full sync each.
        let mut poll = false;
        let mut commands = Vec::new();
        tokio::select! {
            _ = ticker.tick() => poll = true,
            cmd = rx.recv() => match cmd {
                Some(SyncCommand::Shutdown) | None => break,
                Some(SyncCommand::ForcePoll) => poll = true,
                Some(cmd) => commands.push(cmd),
            }
        }
        let mut shutdown = false;
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                SyncCommand::Shutdown => {
                    shutdown = true;
                    break;
                }
                SyncCommand::ForcePoll => poll = true,
                cmd => commands.push(cmd),
            }
        }

        // Both flush commands carry no payload, so a burst of them (one per
        // deleted row) collapses into a single pass over the outbox tables.
        let mut flushed_flags = false;
        let mut flushed_ops = false;
        for cmd in commands {
            match &cmd {
                SyncCommand::FlushFlags { .. } if flushed_flags => continue,
                SyncCommand::FlushFlags { .. } => flushed_flags = true,
                SyncCommand::FlushMessageOps { .. } if flushed_ops => continue,
                SyncCommand::FlushMessageOps { .. } => flushed_ops = true,
                _ => {}
            }
            run_queued_command(&account_id, cmd, &app_state).await;
        }
        if poll {
            do_sync(&account_id, &user_id, &app_state).await;
        }
        if shutdown {
            break;
        }
    }
    info!("sync task stopping: account={account_id}");
}

/// Execute one queued provider command (flag flush, message-op flush).
/// Failures are logged, never propagated: one bad command must not take the
/// task down.
async fn run_queued_command(account_id: &str, cmd: SyncCommand, app_state: &Arc<dyn SyncAppState>) {
    match cmd {
        SyncCommand::FlushFlags { user_id: uid } => {
            if let Err(e) = do_flush_pending_flags(account_id, &uid, app_state).await {
                warn!("flag flush failed: account={account_id} user={uid} err={e}");
            }
        }
        SyncCommand::FlushMessageOps { user_id: uid } => {
            if let Err(e) = do_flush_pending_message_ops(account_id, &uid, app_state).await {
                warn!("message op flush failed: account={account_id} user={uid} err={e}");
            }
        }
        // Handled by the task loop itself.
        SyncCommand::Shutdown | SyncCommand::ForcePoll => {}
    }
}

async fn do_sync(account_id: &str, user_id: &str, app: &Arc<dyn SyncAppState>) {
    if app.sync_manager().account_status(account_id).await.state == "reauth_required" {
        return;
    }

    // Mark syncing but keep the last known progress counters — sync_account
    // recomputes them as soon as it has the new totals. Resetting to 0/0 here
    // would make a manual refresh flash "0 / 0" until that recompute lands.
    app.sync_manager()
        .set_state(account_id, "syncing", None, None)
        .await;
    publish_sync_status(account_id, user_id, app).await;

    // Hard ceiling per cycle: a hung connection (dead NAT path, stalled TLS)
    // otherwise blocks this account's task forever — the ticker, IDLE pokes
    // and queued IMAP commands all wait on this await. Interrupting is safe:
    // every chunk commits its progress, so the next tick resumes where this
    // cycle stopped.
    const SYNC_CYCLE_TIMEOUT: time::Duration = time::Duration::from_secs(30 * 60);
    let result = match time::timeout(SYNC_CYCLE_TIMEOUT, sync_account(account_id, user_id, app))
        .await
    {
        Ok(result) => result,
        Err(_) => Err("sync cycle timed out after 30 minutes".into()),
    };

    match result {
        Ok(()) => {
            app.sync_manager()
                .set_state(
                    account_id,
                    "idle",
                    Some(chrono::Utc::now().to_rfc3339()),
                    None,
                )
                .await;
        }
        Err(e) => {
            let error = e.to_string();
            if error.starts_with("oauth_reauthentication_required:") {
                warn!("sync paused for account={account_id}: OAuth reauthentication required");
                app.sync_manager()
                    .set_state(account_id, "reauth_required", None, Some(error))
                    .await;
            } else {
                error!("sync error for account={account_id}: {error}");
                app.sync_manager()
                    .set_state(account_id, "error", None, Some(error))
                    .await;
            }
        }
    }
    publish_sync_status(account_id, user_id, app).await;
}

async fn publish_sync_status(account_id: &str, user_id: &str, app: &Arc<dyn SyncAppState>) {
    let status = app.sync_manager().account_status(account_id).await;
    let notification = crate::manager::SyncStatusNotification {
        account_id: account_id.to_owned(),
        state: status.state,
        last_synced_at: status.last_synced_at,
        error: status.error,
        synced: status.synced,
        total: status.total,
    };
    if let Err(error) = app.notify_sync_status(user_id, notification).await {
        warn!("sync status SSE failed: account={account_id} error={error}");
    }
}

async fn sync_account(
    account_id: &str,
    user_id: &str,
    app: &Arc<dyn SyncAppState>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let db = app.user_db(user_id).await?;

    let (body_sync_mode, provider_kind, auth_scheme, creds_enc): (String, String, String, Vec<u8>) =
        sqlx::query_as(
            "SELECT body_sync_mode, provider_kind, imap_auth_scheme, credentials_encrypted \
             FROM email_accounts WHERE id = ?",
        )
        .bind(account_id)
        .fetch_optional(&db)
        .await?
        .ok_or("account not found")?;
    let provider_kind = ProviderKind::parse(&provider_kind);
    // XOAUTH2 accounts authenticate with an OAuth grant, so an IMAP auth
    // rejection means the user has to reconnect, not retype a password. Read
    // the provider from the encrypted credentials to name it in the status.
    let oauth_provider = if auth_scheme == "xoauth2" {
        app.credential_key()
            .decrypt(&creds_enc)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|creds| creds["provider"].as_str().map(str::to_owned))
    } else {
        None
    };

    let mut provider = open_provider(account_id, user_id, app).await?;

    // Push locally queued flag changes first: the reconciliation below copies
    // server flags over local rows, so an unpushed "mark read" would otherwise
    // be reverted right here.
    flush_pending_flags(account_id, provider.as_mut(), &db).await;
    // Same for moves/expunges: whatever a nudge or a restart lost reaches the
    // server here, before the folder sync re-reads the affected folders.
    flush_pending_message_ops(account_id, provider.as_mut(), &db).await;

    // Discover folders (task 4.1). Every folder is upserted so it stays visible
    // and toggle-able in settings, regardless of whether it's synced.
    let folders = provider
        .list_folders()
        .await
        .map_err(|error| normalize_provider_error(provider_kind, oauth_provider.as_deref(), error))?;
    let stored_folders: HashMap<String, (String, String)> =
        sqlx::query_as("SELECT full_path, name, folder_type FROM folders WHERE account_id = ?")
            .bind(account_id)
            .fetch_all(&db)
            .await?
            .into_iter()
            .map(|(full_path, name, folder_type)| (full_path, (name, folder_type)))
            .collect();
    let changed_folders: Vec<&crate::session::FolderInfo> = folders
        .iter()
        .filter(|folder| match stored_folders.get(&folder.full_path) {
            Some((name, folder_type)) => name != &folder.name || folder_type != &folder.folder_type,
            None => true,
        })
        .collect();
    if !changed_folders.is_empty() {
        let mut folder_tx = db.begin().await?;
        for folder in changed_folders {
            let default_sync_enabled =
                default_folder_sync_enabled(provider_kind, &folder.folder_type);
            sqlx::query(
                "INSERT INTO folders (account_id, name, full_path, folder_type, sync_enabled) VALUES (?, ?, ?, ?, ?) ON CONFLICT(account_id, full_path) DO UPDATE SET name = excluded.name, folder_type = excluded.folder_type",
            )
            .bind(account_id)
            .bind(&folder.name)
            .bind(&folder.full_path)
            .bind(&folder.folder_type)
            .bind(default_sync_enabled as i64)
            .execute(&mut *folder_tx)
            .await?;
        }
        folder_tx.commit().await?;
    }

    // Drop folders the server no longer advertises — including ones that
    // stopped being listed because they are \Noselect containers (e.g.
    // "[Gmail]") — but never ones that still hold local messages.
    let discovered: std::collections::HashSet<&str> =
        folders.iter().map(|f| f.full_path.as_str()).collect();
    for stale_path in stored_folders
        .keys()
        .filter(|path| !discovered.contains(path.as_str()))
    {
        sqlx::query(
            "DELETE FROM folders WHERE account_id = ? AND full_path = ?
             AND NOT EXISTS (SELECT 1 FROM messages WHERE messages.folder_id = folders.id)",
        )
        .bind(account_id)
        .bind(stale_path)
        .execute(&db)
        .await?;
    }

    // Only sync folders the user kept enabled (sync_enabled defaults to 1).
    let enabled: std::collections::HashSet<String> = sqlx::query_scalar(
        "SELECT full_path FROM folders WHERE account_id = ? AND sync_enabled = 1",
    )
    .bind(account_id)
    .fetch_all(&db)
    .await
    .unwrap_or_default()
    .into_iter()
    .collect();
    let mut synced_folders: Vec<&crate::session::FolderInfo> = folders
        .iter()
        .filter(|f| enabled.contains(&f.full_path))
        .collect();
    synced_folders.sort_by_key(|f| folder_sync_priority(&f.folder_type));

    // Progress total: sum of server-reported message counts across synced
    // folders. A cheap status pre-pass gives a stable denominator before the
    // backfill starts inserting rows.
    //
    // On a server that tracks changes (CONDSTORE) the pre-pass is a STATUS per
    // folder rather than a SELECT, and its snapshot later tells `sync_folder`
    // whether the folder changed at all since it was last synced.
    let mut total: i64 = 0;
    let mut snapshots: HashMap<&str, FolderSnapshot> = HashMap::new();
    for folder in &synced_folders {
        match provider.folder_snapshot(&folder.full_path).await {
            Ok(Some(snapshot)) => {
                total += i64::from(snapshot.exists);
                snapshots.insert(folder.full_path.as_str(), snapshot);
                continue;
            }
            Ok(None) => {}
            Err(error) => {
                if let Some(error) =
                    oauth_reauthentication_error(provider_kind, oauth_provider.as_deref(), &error)
                {
                    return Err(error.into());
                }
            }
        }
        match provider.folder_status(&folder.full_path).await {
            Ok(status) => total += status.exists as i64,
            Err(error) => {
                if let Some(error) =
                    oauth_reauthentication_error(provider_kind, oauth_provider.as_deref(), &error)
                {
                    return Err(error.into());
                }
            }
        }
    }
    // Count over the same set `total` covers: synced (enabled) folders, live
    // messages only. Counting every folder or including soft-deleted rows made
    // `synced` exceed `total` (e.g. "519 / 226").
    let already: i64 = sqlx::query_scalar(db::queries::SYNCED_MESSAGE_COUNT_SQL)
        .bind(account_id)
        .fetch_one(&db)
        .await
        .unwrap_or(0);
    app.sync_manager()
        .set_progress(account_id, already, total)
        .await;
    publish_sync_status(account_id, user_id, app).await;

    // Sync each enabled folder
    for folder in &synced_folders {
        if let Err(e) = sync_folder(
            account_id,
            user_id,
            &folder.full_path,
            &body_sync_mode,
            provider_kind,
            total,
            snapshots.get(folder.full_path.as_str()).copied(),
            provider.as_mut(),
            &db,
            app,
        )
        .await
        {
            if let Some(error) =
                oauth_reauthentication_error(provider_kind, oauth_provider.as_deref(), e.as_ref())
            {
                return Err(error.into());
            }
            warn!(
                "folder sync error: account={account_id} folder={} folder_type={} err={e}",
                folder.full_path, folder.folder_type
            );
        }
    }

    let _ = provider.close().await;
    Ok(())
}

fn normalize_provider_error(
    provider_kind: ProviderKind,
    oauth_provider: Option<&str>,
    error: ProviderError,
) -> Box<dyn std::error::Error + Send + Sync> {
    match oauth_reauthentication_error(provider_kind, oauth_provider, &error) {
        Some(error) => error.into(),
        None => Box::new(error),
    }
}

fn oauth_reauthentication_error(
    provider_kind: ProviderKind,
    oauth_provider: Option<&str>,
    error: &(dyn std::error::Error + Send + Sync + 'static),
) -> Option<&'static str> {
    // An XOAUTH2 login rejected by an IMAP server means the grant is no longer
    // valid, exactly like a 401 from a provider API. The provider is only
    // known for OAuth accounts; password accounts keep the ordinary error.
    if let Some(ProviderError::Session(crate::session::SessionError::Auth(_))) =
        error.downcast_ref::<ProviderError>()
    {
        return oauth_reauthentication_tag(oauth_provider);
    }

    let ProviderError::Http { status: 401, .. } = error.downcast_ref::<ProviderError>()? else {
        return None;
    };

    oauth_reauthentication_tag(oauth_provider).or(match provider_kind {
        ProviderKind::GmailApi => Some("oauth_reauthentication_required:google"),
        ProviderKind::OutlookApi => Some("oauth_reauthentication_required:microsoft"),
        ProviderKind::Imap | ProviderKind::GmailImap => None,
    })
}

fn oauth_reauthentication_tag(provider: Option<&str>) -> Option<&'static str> {
    match provider {
        Some("google") => Some("oauth_reauthentication_required:google"),
        Some("microsoft") => Some("oauth_reauthentication_required:microsoft"),
        _ => None,
    }
}

fn default_folder_sync_enabled(provider_kind: ProviderKind, folder_type: &str) -> bool {
    if provider_kind == ProviderKind::GmailApi {
        // Gmail API drafts are special resources and can return transport/body
        // decode errors through the messages endpoint. Keep the primary sync
        // focused on real mailbox traffic; Drafts can be enabled manually after
        // the API path grows first-class draft support.
        matches!(folder_type, "INBOX" | "SENT")
    } else if provider_kind == ProviderKind::GmailImap {
        // Gmail exposes labels as IMAP folders, including "[Gmail]/All Mail"
        // as ARCHIVE. Syncing every label by default duplicates messages across
        // folders and makes first backfill painfully slow. Keep the mailbox
        // useful immediately; custom labels and All Mail remain opt-in in
        // Settings > Accounts > Synced folders.
        matches!(folder_type, "INBOX" | "SENT" | "DRAFTS")
    } else {
        true
    }
}

fn folder_sync_priority(folder_type: &str) -> u8 {
    match folder_type {
        "INBOX" => 0,
        "DRAFTS" => 1,
        "SENT" => 2,
        "ARCHIVE" => 3,
        "CUSTOM" => 4,
        "SPAM" => 5,
        "TRASH" => 6,
        _ => 7,
    }
}

/// Load the connection config for an account, plus its provider kind. Shared by
/// the polling path ([`open_provider`]) and the IMAP IDLE task.
async fn load_provider_config(
    account_id: &str,
    user_id: &str,
    app: &Arc<dyn SyncAppState>,
) -> Result<(ProviderConfig, ProviderKind), Box<dyn std::error::Error + Send + Sync>> {
    let db = app.user_db(user_id).await?;
    let row: Option<(Vec<u8>, String, String, i64, String, Option<String>, String)> = sqlx::query_as(
        "SELECT credentials_encrypted, primary_email, imap_host, imap_port, imap_auth_scheme, imap_tls_cert, provider_kind FROM email_accounts WHERE id = ?",
    )
    .bind(account_id)
    .fetch_optional(&db)
    .await?;

    let (creds_enc, primary_email, host, port, auth_scheme, tls_cert, kind) =
        row.ok_or("account not found")?;
    let creds_bytes = app.credential_key().decrypt(&creds_enc)?;
    let creds: serde_json::Value = serde_json::from_slice(&creds_bytes)?;

    // Prefer a freshly refreshed OAuth token over the stored one (the stored
    // access token may be expired; the api layer refreshes and persists it).
    let oauth_access_token = match app
        .fresh_oauth_token(user_id, account_id)
        .await
        .map_err(std::io::Error::other)?
    {
        Some(token) => Some(token),
        None => creds["oauth_access_token"].as_str().map(|s| s.to_owned()),
    };

    let mut username = creds["imap_username"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&primary_email)
        .trim()
        .to_owned();
    if auth_scheme == "xoauth2" && username == "oauth@pending" {
        return Err(
            "OAuth account is still pending; reconnect it to store the real mailbox address".into(),
        );
    }
    if auth_scheme == "xoauth2" && username.is_empty() {
        return Err("OAuth account is missing an IMAP username; reconnect it".into());
    }
    username.make_ascii_lowercase();

    let config = ProviderConfig {
        host,
        port: port as u16,
        username,
        password: creds["imap_password"].as_str().unwrap_or("").to_owned(),
        oauth_access_token,
        auth_scheme,
        trusted_cert_der: crate::session::decode_trusted_cert(tls_cert.as_deref()),
        db: Some(db),
        account_id: account_id.to_owned(),
    };
    Ok((config, ProviderKind::parse(&kind)))
}

/// Open the account's mailbox backend (IMAP or one of the API providers,
/// chosen by `email_accounts.provider_kind`).
async fn open_provider(
    account_id: &str,
    user_id: &str,
    app: &Arc<dyn SyncAppState>,
) -> Result<Box<dyn MailProvider>, Box<dyn std::error::Error + Send + Sync>> {
    let (config, kind) = load_provider_config(account_id, user_id, app).await?;
    provider::connect(kind, &config)
        .await
        .map_err(|e| Box::new(e) as _)
}

/// Aborts the wrapped task when dropped — ties the IMAP IDLE task's lifetime to
/// its parent sync task, whether that ends gracefully or is aborted.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Per-account IMAP IDLE loop: holds a dedicated connection on INBOX and asks
/// the sync task to poll whenever the server reports activity. Reconnects with
/// exponential backoff; exits cleanly once the sync task's command channel is
/// gone.
async fn run_idle_task(
    account_id: String,
    user_id: String,
    app: Arc<dyn SyncAppState>,
    tx: mpsc::Sender<SyncCommand>,
) {
    // Refresh well under the RFC 2177 29-minute ceiling.
    const MAX_WAIT: time::Duration = time::Duration::from_secs(25 * 60);
    let mut backoff = time::Duration::from_secs(5);
    // The first connection follows the task's own initial sync, so no catch-up
    // poll is needed; reconnects do poll once to pick up anything missed.
    let mut catch_up = false;

    loop {
        match idle_session_loop(&account_id, &user_id, &app, &tx, MAX_WAIT, catch_up).await {
            Ok(()) => {
                info!("idle task stopping: account={account_id}");
                return;
            }
            Err(e) => {
                warn!(
                    "idle: account={account_id} connection error: {e}; reconnecting in {backoff:?}"
                );
                time::sleep(backoff).await;
                backoff = (backoff * 2).min(time::Duration::from_secs(300));
                catch_up = true;
            }
        }
    }
}

/// One IMAP IDLE connection's lifetime. Returns `Ok(())` when there is nothing
/// to idle on (non-IMAP) or the sync task has gone away; returns `Err` on any
/// connection error so the caller reconnects.
async fn idle_session_loop(
    account_id: &str,
    user_id: &str,
    app: &Arc<dyn SyncAppState>,
    tx: &mpsc::Sender<SyncCommand>,
    max_wait: time::Duration,
    catch_up: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (config, kind) = load_provider_config(account_id, user_id, app).await?;
    if !kind.syncs_over_imap() {
        return Ok(());
    }

    // Silence is what an idle INBOX looks like, so this connection's stream
    // only gives up after a whole wait plus the usual margin. The commands
    // around the wait are bounded individually.
    let mut session = crate::session::connect_imap_with_stall_timeout(
        &config.host,
        config.port,
        &config.username,
        &config.password,
        config.oauth_access_token.as_deref(),
        &config.auth_scheme,
        config.trusted_cert_der.as_deref(),
        max_wait + crate::session::COMMAND_STALL_TIMEOUT,
    )
    .await?;
    crate::session::within_stall_timeout(
        "SELECT",
        crate::session::select_folder(&mut session, "INBOX"),
    )
    .await??;
    info!("idle: account={account_id} watching INBOX");

    // Reconnecting after a drop — poll once to pick up mail that arrived while
    // the IDLE connection was down.
    if catch_up && tx.send(SyncCommand::ForcePoll).await.is_err() {
        let _ = session.logout().await;
        return Ok(());
    }

    loop {
        let (next, activity) = crate::session::idle_once(session, max_wait).await?;
        session = next;
        if activity {
            info!("idle: account={account_id} reported activity, triggering poll");
            if tx.send(SyncCommand::ForcePoll).await.is_err() {
                // Sync task is gone — stop without reconnecting.
                let _ = session.logout().await;
                return Ok(());
            }
        }
        // On timeout, just re-issue IDLE to keep the session under 29 minutes.
    }
}

// Spam and trash get new mail constantly; never push-notify for them.
// Sent/Drafts also never push-notify: a message can legitimately exist in
// both INBOX and a Sent-type folder (mailing lists, self-CC, auto-forward
// copies) — without this, the same message notifies once per folder it lands
// in.
fn notify_allowed_for_folder_type(folder_type: Option<&str>) -> bool {
    !matches!(
        folder_type,
        Some("SPAM") | Some("TRASH") | Some("SENT") | Some("DRAFTS")
    )
}

#[allow(clippy::too_many_arguments)]
async fn sync_folder(
    account_id: &str,
    user_id: &str,
    folder_path: &str,
    body_sync_mode: &str,
    provider_kind: ProviderKind,
    total: i64,
    snapshot: Option<FolderSnapshot>,
    provider: &mut dyn MailProvider,
    db: &sqlx::SqlitePool,
    app: &Arc<dyn SyncAppState>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Get stored folder info
    #[allow(clippy::type_complexity)]
    let folder_row: Option<(
        String,
        Option<i64>,
        Option<i64>,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
    )> = sqlx::query_as(
        "SELECT id, uidvalidity, last_uid, folder_type, synced_modseq, synced_uidnext, synced_exists FROM folders WHERE account_id = ? AND full_path = ?",
    )
    .bind(account_id)
    .bind(folder_path)
    .fetch_optional(db)
    .await?;

    let (
        folder_id,
        stored_uidvalidity,
        last_uid,
        folder_type,
        synced_modseq,
        synced_uidnext,
        synced_exists,
    ) = folder_row.ok_or("folder not found")?;

    // The server state this folder was last synced at, if it was ever synced
    // completely on a server that tracks changes.
    let synced_snapshot = stored_snapshot(
        stored_uidvalidity,
        synced_modseq,
        synced_uidnext,
        synced_exists,
    );
    // Same state as then: no new mail, no expunge, no flag change. Nothing to
    // fetch and nothing to reconcile, so the folder is not even selected.
    if snapshot.is_some() && snapshot == synced_snapshot {
        return Ok(());
    }

    let notify_allowed = notify_allowed_for_folder_type(folder_type.as_deref());

    // Folder status (IMAP: SELECT; APIs: metadata lookup)
    let server_uidvalidity = provider.folder_status(folder_path).await?.uidvalidity;

    // Handle UIDVALIDITY change — purge and full re-sync (task 4.5)
    if let Some(sv) = stored_uidvalidity {
        if sv != server_uidvalidity as i64 {
            warn!(
                "UIDVALIDITY changed: account={account_id} folder={folder_path} old={sv} new={server_uidvalidity}; purging and re-syncing"
            );
            sqlx::query("DELETE FROM messages WHERE folder_id = ?")
                .bind(&folder_id)
                .execute(db)
                .await?;
            sqlx::query(
                "UPDATE folders SET uidvalidity = ?, last_uid = NULL, synced_modseq = NULL, synced_uidnext = NULL, synced_exists = NULL WHERE id = ?",
            )
                .bind(server_uidvalidity as i64)
                .bind(&folder_id)
                .execute(db)
                .await?;
        }
    } else {
        sqlx::query("UPDATE folders SET uidvalidity = ? WHERE id = ?")
            .bind(server_uidvalidity as i64)
            .bind(&folder_id)
            .execute(db)
            .await?;
    }

    // Incremental sync in bounded UID chunks (task 4.5). Fetching the whole
    // `uid_start:*` range at once buffers every message before a single row is
    // written — on large mailboxes (tens of thousands of messages) that stalls
    // or times out, so nothing is committed. Chunking keeps each fetch small,
    // commits progress per chunk, and lets messages stream into the UI.
    let uid_chunk: u32 = if provider_kind == ProviderKind::GmailApi {
        200
    } else {
        500
    };
    // IMAP UIDs are u32; last_uid is stored as i64. Work in u32 for the walk.
    let prev_last_uid: u32 = last_uid.unwrap_or(0).clamp(0, u32::MAX as i64) as u32;
    let uid_start: u32 = prev_last_uid + 1;
    // First-ever backfill of this folder (no prior cursor): every message is
    // "new", so suppress push notifications — they should only fire for mail
    // that actually arrives after the initial sync.
    let initial_sync = prev_last_uid == 0;

    // Reconcile read/flagged state of already-synced messages with the server.
    // Header backfill below only fetches NEW uids, so server-side flag changes on
    // existing messages (e.g. read on another device) would otherwise never sync.
    if prev_last_uid > 0 {
        reconcile_folder_flags(
            account_id,
            &folder_id,
            folder_path,
            prev_last_uid,
            synced_snapshot,
            snapshot,
            provider,
            db,
        )
        .await?;
    }

    // Highest UID currently in the mailbox bounds the chunk walk.
    let highest = match provider.highest_uid(folder_path).await? {
        Some(h) if h >= uid_start => h,
        _ => {
            // No new messages; flags already reconciled — refresh unread and finish.
            update_unread_count(&folder_id, db).await?;
            store_synced_snapshot(account_id, &folder_id, folder_path, snapshot, db).await?;
            return Ok(());
        }
    };

    let mut max_uid = last_uid.unwrap_or(0);
    let account_name =
        sqlx::query_scalar::<_, String>("SELECT display_name FROM email_accounts WHERE id = ?")
            .bind(account_id)
            .fetch_optional(db)
            .await?
            .unwrap_or_else(|| "Mail account".to_owned());

    let mut chunk_start = uid_start;
    while chunk_start <= highest {
        let chunk_end = chunk_start.saturating_add(uid_chunk - 1).min(highest);
        let uid_set = format!("{}:{}", chunk_start, chunk_end);

        let mut messages = if body_sync_mode == "full" {
            // Full sync: fetch complete raw messages (task 4.3)
            provider.fetch_full(folder_path, &uid_set).await?
        } else {
            // Lazy sync: fetch headers only (task 4.2)
            provider.fetch_headers(folder_path, &uid_set).await?
        };
        messages.sort_by_key(|msg| msg.uid);

        // Thread state for JWZ, looked up for the ids this chunk refers to.
        let existing_threads = referenced_threads(account_id, &messages, db).await?;

        let imported_messages = persist_message_metadata_chunk(
            account_id,
            &folder_id,
            folder_path,
            chunk_start,
            chunk_end,
            body_sync_mode,
            &messages,
            &existing_threads,
            db,
        )
        .await?;

        let mut phishing_batch: Vec<(String, &[u8])> = Vec::new();
        for (message_index, msg_db_id, is_new_message) in imported_messages {
            let msg = &messages[message_index];

            // For full sync mode, store body in blob store (task 4.3)
            if body_sync_mode == "full" {
                if let Some(ref raw_body) = msg.body {
                    let parsed = parse_mime(raw_body).unwrap_or_default();

                    // Compress and store body
                    let body_json = serde_json::json!({
                        "html": parsed.html,
                        "text": parsed.text,
                    });
                    let body_bytes = serde_json::to_vec(&body_json).unwrap();
                    let compressed = mailquill_core::compression::compress_body(&body_bytes);
                    let blob = bytes::Bytes::from(compressed.clone());

                    let internal_date = chrono::NaiveDate::from_ymd_opt(2000, 1, 1).unwrap();
                    let blob_key =
                        mailquill_core::blob::blob_key_body(account_id, msg.uid, internal_date);

                    if let Ok(()) = app.blob_store().put(&blob_key, blob).await {
                        let _ = sqlx::query(
                        "INSERT OR IGNORE INTO message_bodies (message_id, blob_key, size_bytes, size_bytes_uncompressed) VALUES (?, ?, ?, ?)",
                    )
                    .bind(&msg_db_id)
                    .bind(&blob_key)
                    .bind(compressed.len() as i64)
                    .bind(body_bytes.len() as i64)
                    .execute(db)
                    .await;
                    }

                    // Store attachments (task 4.8)
                    for (i, att) in parsed.attachments.iter().enumerate() {
                        let att_key = mailquill_core::blob::blob_key_attachment(
                            account_id,
                            msg.uid,
                            internal_date,
                            i,
                        );
                        let att_blob = bytes::Bytes::from(att.data.clone());
                        if let Ok(()) = app.blob_store().put(&att_key, att_blob).await {
                            let _ = sqlx::query(
                            "INSERT OR IGNORE INTO attachments (message_id, filename, content_type, content_id, size_bytes, blob_key) VALUES (?, ?, ?, ?, ?, ?)",
                        )
                        .bind(&msg_db_id)
                        .bind(att.filename.as_deref())
                        .bind(&att.content_type)
                        .bind(att.content_id.as_deref())
                        .bind(att.data.len() as i64)
                        .bind(&att_key)
                        .execute(db)
                        .await;
                        }
                    }

                    if parsed.has_calendar {
                        process_calendar_parts(db, &msg_db_id, &parsed.calendar_parts).await;
                    }

                    // FTS index (task 4.9)
                    let body_text = parsed.text.as_deref().unwrap_or("");
                    // FTS5 rejects ON CONFLICT/UPSERT on a virtual table, so use
                    // INSERT OR REPLACE to refresh the row keyed by rowid.
                    let _ = sqlx::query(
                    "INSERT OR REPLACE INTO messages_fts(rowid, subject, from_addr, body_text) VALUES ((SELECT rowid FROM messages WHERE id = ?), ?, ?, ?)",
                )
                .bind(&msg_db_id)
                .bind(&msg.subject)
                .bind(&msg.from_addr)
                .bind(body_text)
                .execute(db)
                .await;
                }
            }

            // Phishing analysis on every new message (full sync: complete raw
            // message; lazy sync: header block — body checks don't fire).
            if is_new_message {
                if let Some(ref raw) = msg.body {
                    phishing_batch.push((msg_db_id.clone(), raw));
                }
            }

            let should_notify = is_new_message
                && notify_allowed
                && !msg.is_seen
                && !msg.is_deleted
                && !initial_sync;

            if should_notify {
                let notification = NewMessageNotification {
                    message_id: msg_db_id.clone(),
                    account_id: account_id.to_owned(),
                    account_name: account_name.clone(),
                    sender: msg.from_addr.clone(),
                    subject: msg.subject.clone(),
                };
                if let Err(e) = app.notify_new_message(user_id, notification).await {
                    warn!(
                        "web push notification failed: account={account_id} folder={folder_path} message={msg_db_id} err={e}"
                    );
                }
            }
        }

        let phishing_inputs: Vec<(&str, &[u8])> = phishing_batch
            .iter()
            .map(|(message_id, raw)| (message_id.as_str(), *raw))
            .collect();
        phishing::analyse_and_store_batch(db, &phishing_inputs).await;

        // Persist progress after each chunk (task 4.14) so messages stream into
        // the UI and an interrupted sync resumes from the last committed UID.
        //
        // IMAP: a successful UID FETCH response is authoritative for the
        // requested range — uids the server did not return are expunged, not
        // pending, so the cursor advances to the chunk end. Gmail mailboxes
        // routinely start at high uids (huge expunge gaps); the contiguous
        // rule pinned last_uid at 0 there and re-scanned the whole mailbox
        // every cycle. API providers keep the contiguous rule: they may
        // return partial chunks during quota/backpressure events, and moving
        // past a gap would permanently skip those messages.
        if provider_kind.syncs_over_imap() {
            max_uid = max_uid.max(chunk_end as i64);
        } else {
            let chunk_uids: Vec<i64> = sqlx::query_scalar(
                "SELECT uid FROM messages WHERE folder_id = ? AND uid BETWEEN ? AND ? ORDER BY uid",
            )
            .bind(&folder_id)
            .bind(chunk_start as i64)
            .bind(chunk_end as i64)
            .fetch_all(db)
            .await
            .unwrap_or_default();
            max_uid = contiguous_uid(max_uid, &chunk_uids);
        }

        let unread_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM messages WHERE folder_id = ? AND is_read = 0 AND is_deleted = 0",
        )
        .bind(&folder_id)
        .fetch_one(db)
        .await
        .unwrap_or(0);

        sqlx::query(
            "UPDATE folders SET last_uid = ?, unread_count = ? WHERE id = ? AND (last_uid IS NOT ? OR unread_count <> ?)",
        )
            .bind(max_uid)
            .bind(unread_count)
            .bind(&folder_id)
            .bind(max_uid)
            .bind(unread_count)
            .execute(db)
            .await?;

        // Report sync progress (synced / total) for the live UI indicator.
        // Match the denominator: enabled folders, live messages only.
        let synced: i64 = sqlx::query_scalar(db::queries::SYNCED_MESSAGE_COUNT_SQL)
            .bind(account_id)
            .fetch_one(db)
            .await
            .unwrap_or(0);
        app.sync_manager()
            .set_progress(account_id, synced, total)
            .await;
        publish_sync_status(account_id, user_id, app).await;

        if chunk_end >= highest {
            break;
        }
        chunk_start = chunk_end + 1;
    }

    store_synced_snapshot(account_id, &folder_id, folder_path, snapshot, db).await?;
    Ok(())
}

/// Reconcile the flags of a folder's already-synced messages with the server,
/// by the cheapest query that is still complete.
///
/// With a snapshot from the last complete sync (`then`) and proof that nothing
/// was expunged since, only the flags that changed are fetched. In every other
/// case the whole folder is compared, which also finds the expunged messages.
#[allow(clippy::too_many_arguments)]
async fn reconcile_folder_flags(
    account_id: &str,
    folder_id: &str,
    folder_path: &str,
    up_to_uid: u32,
    then: Option<FolderSnapshot>,
    now: Option<FolderSnapshot>,
    provider: &mut dyn MailProvider,
    db: &sqlx::SqlitePool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let changed_since = match (then, now) {
        (Some(then), Some(now)) if nothing_expunged_between(&then, &now) => {
            Some(then.highest_modseq)
        }
        _ => None,
    };
    if let Some(modseq) = changed_since {
        match provider
            .fetch_flags_changed_since(folder_path, up_to_uid, modseq)
            .await
        {
            Ok(Some(flags)) => {
                return apply_changed_flags(account_id, folder_id, folder_path, flags, db).await;
            }
            Ok(None) => {}
            Err(error) => warn!(
                "changed-flags fetch failed: account={account_id} folder={folder_path} err={error}; comparing the whole folder"
            ),
        }
    }
    reconcile_flags(account_id, folder_id, folder_path, up_to_uid, provider, db).await
}

/// The snapshot stored with a folder, when all of its parts are present.
fn stored_snapshot(
    uidvalidity: Option<i64>,
    modseq: Option<i64>,
    uidnext: Option<i64>,
    exists: Option<i64>,
) -> Option<FolderSnapshot> {
    Some(FolderSnapshot {
        uidvalidity: u32::try_from(uidvalidity?).ok()?,
        exists: u32::try_from(exists?).ok()?,
        uid_next: u32::try_from(uidnext?).ok()?,
        highest_modseq: u64::try_from(modseq?).ok()?,
    })
}

/// Whether the two snapshots of one folder prove that no message was expunged
/// between them.
///
/// Every arriving message takes at least one uid, so at most
/// `now.uid_next - then.uid_next` messages arrived. If the message count grew
/// by exactly that number, all of them are still there and none of the older
/// ones is missing. Any other difference may hide an expunge.
fn nothing_expunged_between(then: &FolderSnapshot, now: &FolderSnapshot) -> bool {
    then.uidvalidity == now.uidvalidity
        && now.uid_next >= then.uid_next
        && i64::from(now.exists) - i64::from(then.exists)
            == i64::from(now.uid_next - then.uid_next)
}

/// Record the server state a folder has just been synced at, so the next
/// cycle can skip the folder while that state holds.
///
/// `snapshot` was taken before the sync started: a change that arrived while
/// it ran makes the next snapshot differ and is picked up then. Nothing is
/// stored while a local flag change still waits for its push. The
/// reconciliation kept the local value for that message, and if the push is
/// later given up, the server's value must be read again.
async fn store_synced_snapshot(
    account_id: &str,
    folder_id: &str,
    folder_path: &str,
    snapshot: Option<FolderSnapshot>,
    db: &sqlx::SqlitePool,
) -> Result<(), sqlx::Error> {
    let Some(snapshot) = snapshot else {
        return Ok(());
    };
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pending_flag_ops WHERE account_id = ? AND folder_path = ?",
    )
    .bind(account_id)
    .bind(folder_path)
    .fetch_one(db)
    .await?;
    if pending > 0 {
        return Ok(());
    }
    sqlx::query(
        "UPDATE folders SET synced_modseq = ?, synced_uidnext = ?, synced_exists = ? WHERE id = ? AND uidvalidity = ?",
    )
    .bind(i64::try_from(snapshot.highest_modseq).unwrap_or(i64::MAX))
    .bind(i64::from(snapshot.uid_next))
    .bind(i64::from(snapshot.exists))
    .bind(folder_id)
    .bind(i64::from(snapshot.uidvalidity))
    .execute(db)
    .await?;
    Ok(())
}

/// Thread ids of the stored messages a fetched chunk refers to, keyed by
/// Message-ID — what JWZ threading needs to attach replies to existing
/// conversations.
///
/// Only the ids named in the chunk's In-Reply-To and References headers are
/// looked up. Loading the account's whole Message-ID → thread map instead
/// grew with the mailbox and was rebuilt for every folder with new mail in
/// every cycle: a 100k-row read to thread a handful of new messages.
async fn referenced_threads(
    account_id: &str,
    messages: &[crate::session::FetchedMessage],
    db: &sqlx::SqlitePool,
) -> Result<HashMap<String, String>, sqlx::Error> {
    let strip = |id: &str| id.trim_matches(|c| c == '<' || c == '>').to_owned();
    let mut wanted: HashSet<String> = HashSet::new();
    for msg in messages {
        if let Some(irt) = msg.in_reply_to.as_deref() {
            wanted.insert(strip(irt));
        }
        if let Some(refs) = msg.references.as_deref() {
            wanted.extend(refs.split_whitespace().map(strip));
        }
    }
    wanted.remove("");

    let wanted: Vec<String> = wanted.into_iter().collect();
    let mut found = HashMap::with_capacity(wanted.len());
    // Keep each IN list comfortably under SQLite's bound-parameter limit.
    for batch in wanted.chunks(500) {
        let placeholders = vec!["?"; batch.len()].join(",");
        let sql = format!(
            "SELECT message_id_header, thread_id FROM messages WHERE account_id = ? AND thread_id IS NOT NULL AND message_id_header IN ({placeholders})"
        );
        let mut query = sqlx::query_as::<_, (String, String)>(sqlx::AssertSqlSafe(sql.as_str())).bind(account_id);
        for id in batch {
            query = query.bind(id);
        }
        for (message_id, thread_id) in query.fetch_all(db).await? {
            if !thread_id.is_empty() {
                found.insert(message_id, thread_id);
            }
        }
    }
    Ok(found)
}

/// Persist one fetched chunk in short write transactions. SQLite permits only
/// one writer, so limiting each transaction to a small metadata batch prevents
/// one busy account from blocking body loads and other account syncs for
/// seconds. CPU-heavy MIME parsing happens before a transaction starts; blob
/// and notification I/O happens after this function returns.
#[allow(clippy::too_many_arguments)]
async fn persist_message_metadata_chunk(
    account_id: &str,
    folder_id: &str,
    folder_path: &str,
    chunk_start: u32,
    chunk_end: u32,
    body_sync_mode: &str,
    messages: &[crate::session::FetchedMessage],
    existing_threads: &HashMap<String, String>,
    db: &sqlx::SqlitePool,
) -> Result<Vec<(usize, String, bool)>, sqlx::Error> {
    // Determine newness once for the whole fetched range instead of issuing
    // one EXISTS query per message.
    let existing_uids: HashSet<i64> =
        sqlx::query_scalar("SELECT uid FROM messages WHERE folder_id = ? AND uid BETWEEN ? AND ?")
            .bind(folder_id)
            .bind(i64::from(chunk_start))
            .bind(i64::from(chunk_end))
            .fetch_all(db)
            .await?
            .into_iter()
            .collect();
    let prepared_metadata: Vec<(String, String, String)> = messages
        .iter()
        .map(|msg| {
            let thread_id = assign_thread_id(
                msg.message_id.as_deref(),
                msg.in_reply_to.as_deref(),
                msg.references.as_deref(),
                msg.list_id.as_deref(),
                &msg.subject,
                existing_threads,
            );
            let subject_normalized = crate::threading::normalize_subject(&msg.subject);
            let snippet = if let Some(ref body) = msg.body {
                if let Ok(parsed) = parse_mime(body) {
                    compute_snippet(&msg.subject, parsed.text.as_deref())
                } else {
                    compute_snippet(&msg.subject, None)
                }
            } else {
                compute_snippet(&msg.subject, None)
            };
            (thread_id, subject_normalized, snippet)
        })
        .collect();

    const WRITE_BATCH_SIZE: usize = 100;
    let mut imported_messages = Vec::with_capacity(messages.len());
    for batch_start in (0..messages.len()).step_by(WRITE_BATCH_SIZE) {
        let batch_end = (batch_start + WRITE_BATCH_SIZE).min(messages.len());
        let mut metadata_tx = db.begin().await?;
        for message_index in batch_start..batch_end {
            let msg = &messages[message_index];
            let (thread_id, subject_normalized, snippet) = &prepared_metadata[message_index];
            let is_new_message = !existing_uids.contains(&i64::from(msg.uid));
            let msg_id: Option<String> = sqlx::query_scalar(
            "INSERT INTO messages (account_id, folder_id, uid, message_id_header, thread_id, in_reply_to, \"references\", list_id, subject, subject_normalized, snippet, from_addr, to_addrs, cc_addrs, date, internal_date, is_read, is_flagged, is_deleted) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(folder_id, uid) DO UPDATE SET thread_id = excluded.thread_id, is_read = excluded.is_read, is_flagged = excluded.is_flagged, is_deleted = MAX(excluded.is_deleted, messages.is_deleted), subject = excluded.subject, subject_normalized = excluded.subject_normalized, snippet = excluded.snippet, from_addr = excluded.from_addr, to_addrs = excluded.to_addrs, cc_addrs = excluded.cc_addrs RETURNING id",
        )
        .bind(account_id)
        .bind(folder_id)
        .bind(i64::from(msg.uid))
        .bind(msg.message_id.as_deref())
        .bind(thread_id)
        .bind(msg.in_reply_to.as_deref())
        .bind(msg.references.as_deref())
        .bind(msg.list_id.as_deref())
        .bind(&msg.subject)
        .bind(subject_normalized)
        .bind(snippet)
        .bind(&msg.from_addr)
        .bind(&msg.to_addrs)
        .bind(&msg.cc_addrs)
        .bind(msg.date.as_deref())
        .bind(utc_internal_date(&msg.internal_date))
        .bind(msg.is_seen as i64)
        .bind(msg.is_flagged as i64)
        .bind(msg.is_deleted as i64)
        .fetch_optional(&mut *metadata_tx)
        .await?
        .flatten();

            let Some(msg_db_id) = msg_id else {
                continue;
            };

            if body_sync_mode == "lazy" {
                // OR IGNORE keeps any existing row containing a downloaded body.
                // FTS5 virtual tables do not support ON CONFLICT.
                sqlx::query(
                    "INSERT OR IGNORE INTO messages_fts(rowid, subject, from_addr, body_text) VALUES ((SELECT rowid FROM messages WHERE id = ?), ?, ?, '')",
                )
                .bind(&msg_db_id)
                .bind(&msg.subject)
                .bind(&msg.from_addr)
                .execute(&mut *metadata_tx)
                .await?;
            }

            imported_messages.push((message_index, msg_db_id, is_new_message));
        }

        let remote_mappings: Vec<&crate::session::FetchedMessage> = messages
            [batch_start..batch_end]
            .iter()
            .filter(|message| message.remote_id.is_some())
            .collect();
        if !remote_mappings.is_empty() {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "INSERT INTO remote_message_ids (account_id, folder_path, uid, remote_id) ",
            );
            query.push_values(remote_mappings, |mut row, message| {
                row.push_bind(account_id)
                    .push_bind(folder_path)
                    .push_bind(i64::from(message.uid))
                    .push_bind(message.remote_id.as_deref().expect("filtered remote id"));
            });
            query.push(
                " ON CONFLICT(account_id, folder_path, uid) DO UPDATE SET remote_id = excluded.remote_id WHERE remote_message_ids.remote_id <> excluded.remote_id",
            );
            query.build().execute(&mut *metadata_tx).await?;
        }
        metadata_tx.commit().await?;
    }
    // The upsert above copies the server's flags onto every re-imported row.
    // Restore flags whose local change is still queued for the server, so a
    // message read right after it arrived doesn't jump back to unread.
    reapply_pending_flags(account_id, folder_id, folder_path, chunk_start, chunk_end, db).await?;
    Ok(imported_messages)
}

/// Re-assert pending local flag values on rows a metadata chunk just rewrote.
async fn reapply_pending_flags(
    account_id: &str,
    folder_id: &str,
    folder_path: &str,
    chunk_start: u32,
    chunk_end: u32,
    db: &sqlx::SqlitePool,
) -> Result<(), sqlx::Error> {
    const RESTORE_SEEN: &str = "UPDATE messages SET is_read = (
             SELECT p.value FROM pending_flag_ops p
             WHERE p.account_id = ? AND p.folder_path = ? AND p.flag = 'seen' AND p.uid = messages.uid
         )
         WHERE folder_id = ? AND uid BETWEEN ? AND ? AND EXISTS (
             SELECT 1 FROM pending_flag_ops p
             WHERE p.account_id = ? AND p.folder_path = ? AND p.flag = 'seen' AND p.uid = messages.uid
         )";
    const RESTORE_FLAGGED: &str = "UPDATE messages SET is_flagged = (
             SELECT p.value FROM pending_flag_ops p
             WHERE p.account_id = ? AND p.folder_path = ? AND p.flag = 'flagged' AND p.uid = messages.uid
         )
         WHERE folder_id = ? AND uid BETWEEN ? AND ? AND EXISTS (
             SELECT 1 FROM pending_flag_ops p
             WHERE p.account_id = ? AND p.folder_path = ? AND p.flag = 'flagged' AND p.uid = messages.uid
         )";
    for sql in [RESTORE_SEEN, RESTORE_FLAGGED] {
        sqlx::query(sql)
            .bind(account_id)
            .bind(folder_path)
            .bind(folder_id)
            .bind(i64::from(chunk_start))
            .bind(i64::from(chunk_end))
            .bind(account_id)
            .bind(folder_path)
            .execute(db)
            .await?;
    }
    Ok(())
}

fn contiguous_uid(current: i64, sorted_uids: &[i64]) -> i64 {
    let mut next = current;
    for uid in sorted_uids {
        if *uid <= next {
            continue;
        }
        if *uid == next + 1 {
            next = *uid;
        } else {
            break;
        }
    }
    next
}

async fn process_calendar_parts(db: &sqlx::SqlitePool, message_id: &str, parts: &[String]) {
    for raw_ical in parts {
        let method = calendar_sync::parse_method(raw_ical).unwrap_or_else(|| "PUBLISH".to_owned());
        let events = calendar_sync::parse_icalendar_events(raw_ical);
        for event in events {
            if event.uid.is_empty() {
                continue;
            }
            let attendees = event
                .attendees_json
                .clone()
                .unwrap_or_else(|| "[]".to_owned());
            match method.as_str() {
                "REQUEST" => {
                    let _ = sqlx::query(
                        "DELETE FROM meeting_invitations WHERE message_id = ? AND uid = ?",
                    )
                    .bind(message_id)
                    .bind(&event.uid)
                    .execute(db)
                    .await;
                    let _ = sqlx::query(
                        "INSERT INTO meeting_invitations \
                         (message_id, method, uid, summary, start_dt, end_dt, organizer_email, attendees, user_rsvp_status, raw_ical, ms_teams_url, updated_at) \
                         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?, datetime('now'))",
                    )
                    .bind(message_id)
                    .bind(&method)
                    .bind(&event.uid)
                    .bind(&event.title)
                    .bind(&event.starts_at)
                    .bind(&event.ends_at)
                    .bind(&event.organizer_email)
                    .bind(&attendees)
                    .bind(raw_ical)
                    .bind(&event.ms_teams_url)
                    .execute(db)
                    .await;
                }
                "CANCEL" => {
                    let _ = sqlx::query(
                        "UPDATE calendar_events SET status = 'cancelled', updated_at = datetime('now') WHERE uid = ?",
                    )
                    .bind(&event.uid)
                    .execute(db)
                    .await;
                    let _ = sqlx::query(
                        "DELETE FROM meeting_invitations WHERE message_id = ? AND uid = ?",
                    )
                    .bind(message_id)
                    .bind(&event.uid)
                    .execute(db)
                    .await;
                    let _ = sqlx::query(
                        "INSERT INTO meeting_invitations \
                         (message_id, method, uid, summary, start_dt, end_dt, organizer_email, attendees, user_rsvp_status, raw_ical, ms_teams_url, updated_at) \
                         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'cancelled', ?, ?, datetime('now'))",
                    )
                    .bind(message_id)
                    .bind(&method)
                    .bind(&event.uid)
                    .bind(&event.title)
                    .bind(&event.starts_at)
                    .bind(&event.ends_at)
                    .bind(&event.organizer_email)
                    .bind(&attendees)
                    .bind(raw_ical)
                    .bind(&event.ms_teams_url)
                    .execute(db)
                    .await;
                }
                "REPLY" => {
                    let _ = sqlx::query(
                        "UPDATE calendar_events SET attendees = ?, updated_at = datetime('now') WHERE uid = ?",
                    )
                    .bind(&attendees)
                    .bind(&event.uid)
                    .execute(db)
                    .await;
                }
                _ => {}
            }
        }
    }
}

/// One pending flag row: the change the user made locally, still to be pushed.
type PendingFlagOp = (i64, String, i64, String, bool, i64);

/// Which flags of a message have an unconfirmed local push.
#[derive(Clone, Copy, Default)]
struct PendingFlags {
    seen: bool,
    flagged: bool,
}

/// Give up on a flag the server keeps rejecting instead of retrying forever
/// (e.g. the uid was expunged remotely, or the folder is read-only).
const MAX_FLAG_PUSH_ATTEMPTS: i64 = 10;

/// Every flag change queued for an account that the server has not confirmed.
async fn pending_flag_ops(
    account_id: &str,
    db: &sqlx::SqlitePool,
) -> Result<Vec<PendingFlagOp>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, folder_path, uid, flag, value, attempts FROM pending_flag_ops WHERE account_id = ? ORDER BY id",
    )
    .bind(account_id)
    .fetch_all(db)
    .await
}

/// Pending flags of one folder's uid range, keyed by uid, for the
/// reconciliation to skip.
async fn pending_flags_by_uid(
    account_id: &str,
    folder_path: &str,
    uid_range: std::ops::RangeInclusive<u32>,
    db: &sqlx::SqlitePool,
) -> HashMap<i64, PendingFlags> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT uid, flag FROM pending_flag_ops WHERE account_id = ? AND folder_path = ? AND uid BETWEEN ? AND ?",
    )
    .bind(account_id)
    .bind(folder_path)
    .bind(i64::from(*uid_range.start()))
    .bind(i64::from(*uid_range.end()))
    .fetch_all(db)
    .await
    .unwrap_or_default();
    let mut pending: HashMap<i64, PendingFlags> = HashMap::new();
    for (uid, flag) in rows {
        let entry = pending.entry(uid).or_default();
        match flag.as_str() {
            "seen" => entry.seen = true,
            "flagged" => entry.flagged = true,
            _ => {}
        }
    }
    pending
}

/// Push the pending flag changes of an account to the server, clearing each row
/// the server accepted.
///
/// Runs before anything reads flags back, so the reconciliation sees the state
/// the user asked for. A failed push keeps its row (and its protection against
/// being reverted) until the retry budget is spent; a single bad uid must not
/// abort the sync cycle, so errors are logged, not propagated.
async fn flush_pending_flags(account_id: &str, provider: &mut dyn MailProvider, db: &sqlx::SqlitePool) {
    let ops = match pending_flag_ops(account_id, db).await {
        Ok(ops) => ops,
        Err(error) => {
            warn!("pending flag ops unreadable: account={account_id} err={error}");
            return;
        }
    };
    for (id, folder_path, uid, flag, value, attempts) in ops {
        let uid = uid.clamp(0, u32::MAX as i64) as u32;
        match provider.set_flag(&folder_path, uid, &flag, value).await {
            Ok(()) => {
                let _ = sqlx::query("DELETE FROM pending_flag_ops WHERE id = ?")
                    .bind(id)
                    .execute(db)
                    .await;
            }
            Err(error) => {
                let attempts = attempts + 1;
                warn!(
                    "flag push failed: account={account_id} folder={folder_path} uid={uid} flag={flag} value={value} attempt={attempts} err={error}"
                );
                let query = if attempts >= MAX_FLAG_PUSH_ATTEMPTS {
                    sqlx::query("DELETE FROM pending_flag_ops WHERE id = ?").bind(id)
                } else {
                    sqlx::query("UPDATE pending_flag_ops SET attempts = ? WHERE id = ?")
                        .bind(attempts)
                        .bind(id)
                };
                let _ = query.execute(db).await;
            }
        }
    }
}

/// Reconcile read/flagged state of stored messages (UIDs `1..=up_to_uid`) with
/// the server by fetching FLAGS in chunks and updating rows that exist locally.
async fn reconcile_flags(
    account_id: &str,
    folder_id: &str,
    folder_path: &str,
    up_to_uid: u32,
    provider: &mut dyn MailProvider,
    db: &sqlx::SqlitePool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Preferred: the whole folder's flags in a constant number of round trips.
    // A backend without that answer, or a server that rejects the searches,
    // takes the chunked FLAGS path below.
    match provider.search_flags(folder_path).await {
        Ok(Some(mut flags)) => {
            flags.retain(|(uid, ..)| *uid <= up_to_uid);
            return apply_flag_reconciliation(
                account_id,
                folder_id,
                folder_path,
                1..=up_to_uid,
                flags,
                db,
            )
            .await;
        }
        Ok(None) => {}
        Err(error) => warn!(
            "flag search failed: account={account_id} folder={folder_path} err={error}; falling back to chunked FLAGS fetch"
        ),
    }

    const FLAG_CHUNK: u32 = 1000;
    let mut start: u32 = 1;
    while start <= up_to_uid {
        let end = start.saturating_add(FLAG_CHUNK - 1).min(up_to_uid);
        let flags = provider
            .fetch_flags(folder_path, &format!("{}:{}", start, end))
            .await?;
        apply_flag_reconciliation(account_id, folder_id, folder_path, start..=end, flags, db)
            .await?;
        if end >= up_to_uid {
            break;
        }
        start = end + 1;
    }
    Ok(())
}

/// Bring the stored rows of `uid_range` in line with the server's flags for
/// that range: changed flags are copied, uids the server no longer returned
/// are hidden as expunged.
async fn apply_flag_reconciliation(
    account_id: &str,
    folder_id: &str,
    folder_path: &str,
    uid_range: std::ops::RangeInclusive<u32>,
    server_flags: Vec<(u32, bool, bool, bool)>,
    db: &sqlx::SqlitePool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Flags the user changed locally whose push has not been confirmed yet.
    // The server's value for those is stale by definition, so keep the local
    // one instead of reverting the user's action. Read *after* the server
    // fetch: a folder walk can take a while, and a flag flipped while it runs
    // must not be reverted just because the pending row did not exist when
    // the walk started.
    let pending = pending_flags_by_uid(account_id, folder_path, uid_range.clone(), db).await;
    let stored_flags: HashMap<i64, (bool, bool, bool)> = sqlx::query_as::<
        _,
        (i64, bool, bool, bool),
    >(
        "SELECT uid, is_read, is_flagged, is_deleted FROM messages WHERE folder_id = ? AND uid BETWEEN ? AND ?",
    )
    .bind(folder_id)
    .bind(i64::from(*uid_range.start()))
    .bind(i64::from(*uid_range.end()))
    .fetch_all(db)
    .await?
    .into_iter()
    .map(|(uid, seen, flagged, deleted)| (uid, (seen, flagged, deleted)))
    .collect();
    let expunged = expunged_uids(&server_flags, &stored_flags);
    let changed_flags = changed_message_flags(server_flags, &stored_flags, &pending);
    write_flag_changes(folder_id, changed_flags, expunged, db).await
}

/// Copy the server's flags onto the stored rows of the messages a
/// `CHANGEDSINCE` fetch returned. Unlike [`apply_flag_reconciliation`] this
/// reads only those rows and hides nothing: the answer does not cover the
/// messages that did not change.
async fn apply_changed_flags(
    account_id: &str,
    folder_id: &str,
    folder_path: &str,
    server_flags: Vec<(u32, bool, bool, bool)>,
    db: &sqlx::SqlitePool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (Some(lowest), Some(highest)) = (
        server_flags.iter().map(|(uid, ..)| *uid).min(),
        server_flags.iter().map(|(uid, ..)| *uid).max(),
    ) else {
        return Ok(());
    };
    // Read after the server fetch, for the reason given in
    // `apply_flag_reconciliation`.
    let pending = pending_flags_by_uid(account_id, folder_path, lowest..=highest, db).await;
    let mut stored_flags: HashMap<i64, (bool, bool, bool)> =
        HashMap::with_capacity(server_flags.len());
    // Keep each IN list comfortably under SQLite's bound-parameter limit.
    for batch in server_flags.chunks(500) {
        let placeholders = vec!["?"; batch.len()].join(",");
        let sql = format!(
            "SELECT uid, is_read, is_flagged, is_deleted FROM messages WHERE folder_id = ? AND uid IN ({placeholders})"
        );
        let mut query =
            sqlx::query_as::<_, (i64, bool, bool, bool)>(sqlx::AssertSqlSafe(sql.as_str()))
                .bind(folder_id);
        for (uid, ..) in batch {
            query = query.bind(i64::from(*uid));
        }
        for (uid, seen, flagged, deleted) in query.fetch_all(db).await? {
            stored_flags.insert(uid, (seen, flagged, deleted));
        }
    }
    let changed_flags = changed_message_flags(server_flags, &stored_flags, &pending);
    write_flag_changes(folder_id, changed_flags, Vec::new(), db).await
}

/// Write reconciled flags and hide expunged uids of one folder in a single
/// transaction.
async fn write_flag_changes(
    folder_id: &str,
    changed_flags: Vec<(u32, bool, bool, bool)>,
    expunged: Vec<i64>,
    db: &sqlx::SqlitePool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if changed_flags.is_empty() && expunged.is_empty() {
        return Ok(());
    }

    let mut tx = db.begin().await?;
    for (uid, seen, flagged, deleted) in changed_flags {
        // Hide messages the server has marked \Deleted (e.g. left behind by a
        // copy-then-flag move) without un-hiding a locally deleted row.
        sqlx::query(
            "UPDATE messages SET is_read = ?, is_flagged = ?, is_deleted = MAX(?, is_deleted) WHERE folder_id = ? AND uid = ?",
        )
        .bind(seen as i64)
        .bind(flagged as i64)
        .bind(deleted as i64)
        .bind(folder_id)
        .bind(uid as i64)
        .execute(&mut *tx)
        .await?;
    }
    for uid in expunged {
        sqlx::query("UPDATE messages SET is_deleted = 1 WHERE folder_id = ? AND uid = ?")
            .bind(folder_id)
            .bind(uid)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Locally live uids the server no longer returned for a fully fetched range.
///
/// A successful flag fetch is authoritative for its uid range: IMAP omits
/// expunged uids from the response, the API providers report vanished messages
/// as deleted. A live local row the server did not return is therefore gone
/// remotely and would otherwise stay live forever (it also skews the
/// synced/total progress counters).
fn expunged_uids(
    server_flags: &[(u32, bool, bool, bool)],
    stored_flags: &HashMap<i64, (bool, bool, bool)>,
) -> Vec<i64> {
    let server_uids: std::collections::HashSet<i64> =
        server_flags.iter().map(|(uid, ..)| i64::from(*uid)).collect();
    stored_flags
        .iter()
        .filter(|(uid, (_, _, deleted))| !deleted && !server_uids.contains(uid))
        .map(|(uid, _)| *uid)
        .collect()
}

fn changed_message_flags(
    server_flags: Vec<(u32, bool, bool, bool)>,
    stored_flags: &HashMap<i64, (bool, bool, bool)>,
    pending: &HashMap<i64, PendingFlags>,
) -> Vec<(u32, bool, bool, bool)> {
    server_flags
        .into_iter()
        .filter_map(|(uid, seen, flagged, deleted)| {
            let stored = stored_flags.get(&i64::from(uid))?;
            // A pending local push wins over the server's pre-push value.
            let pending = pending.get(&i64::from(uid)).copied().unwrap_or_default();
            let seen = if pending.seen { stored.0 } else { seen };
            let flagged = if pending.flagged { stored.1 } else { flagged };
            let effective_deleted = deleted || stored.2;
            (stored != &(seen, flagged, effective_deleted)).then_some((uid, seen, flagged, deleted))
        })
        .collect()
}

/// Recompute and persist a folder's unread count.
async fn update_unread_count(
    folder_id: &str,
    db: &sqlx::SqlitePool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let unread: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM messages WHERE folder_id = ? AND is_read = 0 AND is_deleted = 0",
    )
    .bind(folder_id)
    .fetch_one(db)
    .await
    .unwrap_or(0);
    let stored_unread: Option<i64> =
        sqlx::query_scalar("SELECT unread_count FROM folders WHERE id = ?")
            .bind(folder_id)
            .fetch_optional(db)
            .await?;
    if stored_unread == Some(unread) {
        return Ok(());
    }
    sqlx::query("UPDATE folders SET unread_count = ? WHERE id = ? AND unread_count <> ?")
        .bind(unread)
        .bind(folder_id)
        .bind(unread)
        .execute(db)
        .await?;
    Ok(())
}

// ── queued flag/move operations (provider-agnostic) ──────────────────────────

/// Map a logical destination ("Trash"/"Archive"/"Spam") to the account's real
/// folder. IMAP servers localize these ("Papierkorb", "INBOX.Trash"), so a
/// literal name won't match — we look the path up by folder_type instead. Any
/// other value is treated as an explicit folder path and passed through.
async fn resolve_dest_folder(account_id: &str, dest: &str, db: &sqlx::SqlitePool) -> String {
    let folder_type = match dest {
        "Trash" => "TRASH",
        "Archive" => "ARCHIVE",
        "Spam" | "Junk" => "SPAM",
        _ => return dest.to_owned(),
    };
    if let Ok(Some(path)) = sqlx::query_scalar::<_, String>(
        "SELECT full_path FROM folders WHERE account_id = ? AND folder_type = ? ORDER BY full_path LIMIT 1",
    )
    .bind(account_id)
    .bind(folder_type)
    .fetch_optional(db)
    .await
    {
        return path;
    }
    dest.to_owned()
}

/// Open a connection just to drain the pending flag outbox (immediate push
/// after the user flipped a flag; the next sync cycle drains it as well).
async fn do_flush_pending_flags(
    account_id: &str,
    user_id: &str,
    app: &Arc<dyn SyncAppState>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let db = app.user_db(user_id).await?;
    if pending_flag_ops(account_id, &db).await?.is_empty() {
        return Ok(());
    }
    let mut provider = open_provider(account_id, user_id, app).await?;
    flush_pending_flags(account_id, provider.as_mut(), &db).await;
    let _ = provider.close().await;
    Ok(())
}

/// Open a connection just to drain the pending move/expunge outbox (immediate
/// push after the user deleted, archived or moved mail; every sync cycle
/// drains it as well).
async fn do_flush_pending_message_ops(
    account_id: &str,
    user_id: &str,
    app: &Arc<dyn SyncAppState>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let db = app.user_db(user_id).await?;
    if pending_message_ops(account_id, &db).await?.is_empty() {
        return Ok(());
    }
    let mut provider = open_provider(account_id, user_id, app).await?;
    flush_pending_message_ops(account_id, provider.as_mut(), &db).await;
    let _ = provider.close().await;
    Ok(())
}

/// One row of `pending_message_ops`: `(id, folder_path, uid, op, dest_folder, attempts)`.
type PendingMessageOp = (i64, String, i64, String, Option<String>, i64);

/// Give up on a move/expunge the server keeps rejecting and bring the local
/// row back, so the user sees that the action did not happen instead of a
/// message that silently lives on at the server.
const MAX_MESSAGE_OP_ATTEMPTS: i64 = 10;

/// Largest uid set handed to the provider in one command. Keeps the IMAP
/// command line well below common server limits even for non-contiguous uids.
const MESSAGE_OP_BATCH: usize = 200;

/// Every move/expunge queued for an account that the server has not confirmed.
async fn pending_message_ops(
    account_id: &str,
    db: &sqlx::SqlitePool,
) -> Result<Vec<PendingMessageOp>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, folder_path, uid, op, dest_folder, attempts FROM pending_message_ops WHERE account_id = ? ORDER BY id",
    )
    .bind(account_id)
    .fetch_all(db)
    .await
}

/// A run of consecutive outbox rows that one provider command can serve:
/// same source folder, same operation, same destination.
struct MessageOpBatch {
    folder_path: String,
    op: String,
    dest_folder: Option<String>,
    rows: Vec<(i64, u32, i64)>,
}

/// Group the outbox rows into batches, preserving their order. A batch never
/// exceeds [`MESSAGE_OP_BATCH`] rows.
fn batch_message_ops(ops: Vec<PendingMessageOp>) -> Vec<MessageOpBatch> {
    let mut batches: Vec<MessageOpBatch> = Vec::new();
    for (id, folder_path, uid, op, dest_folder, attempts) in ops {
        let uid = uid.clamp(0, u32::MAX as i64) as u32;
        let fits = batches.last().is_some_and(|b| {
            b.folder_path == folder_path
                && b.op == op
                && b.dest_folder == dest_folder
                && b.rows.len() < MESSAGE_OP_BATCH
        });
        if fits {
            batches.last_mut().unwrap().rows.push((id, uid, attempts));
        } else {
            batches.push(MessageOpBatch {
                folder_path,
                op,
                dest_folder,
                rows: vec![(id, uid, attempts)],
            });
        }
    }
    batches
}

/// Push the pending moves/expunges of an account to the server, clearing each
/// row the server accepted.
///
/// Rows are grouped per folder/operation/destination so a bulk delete of a
/// whole folder costs one connection and a handful of commands instead of one
/// login per message. A batch the server rejects is retried uid by uid, so a
/// single bad uid cannot hold back the rest; a row that keeps failing is
/// dropped after [`MAX_MESSAGE_OP_ATTEMPTS`] and its local message un-hidden.
/// Errors are logged, not propagated: the sync cycle must go on.
async fn flush_pending_message_ops(
    account_id: &str,
    provider: &mut dyn MailProvider,
    db: &sqlx::SqlitePool,
) {
    let ops = match pending_message_ops(account_id, db).await {
        Ok(ops) => ops,
        Err(error) => {
            warn!("pending message ops unreadable: account={account_id} err={error}");
            return;
        }
    };
    if ops.is_empty() {
        return;
    }

    let mut dest_cache: HashMap<String, String> = HashMap::new();
    for batch in batch_message_ops(ops) {
        let dest = match &batch.dest_folder {
            Some(logical) => match dest_cache.get(logical) {
                Some(path) => Some(path.clone()),
                None => {
                    let path = resolve_dest_folder(account_id, logical, db).await;
                    dest_cache.insert(logical.clone(), path.clone());
                    Some(path)
                }
            },
            None => None,
        };
        let uids: Vec<u32> = batch.rows.iter().map(|(_, uid, _)| *uid).collect();

        let whole = run_message_op(provider, &batch.op, &batch.folder_path, &uids, dest.as_deref()).await;
        match whole {
            Ok(()) => {
                for (id, ..) in &batch.rows {
                    let _ = sqlx::query("DELETE FROM pending_message_ops WHERE id = ?")
                        .bind(id)
                        .execute(db)
                        .await;
                }
                continue;
            }
            Err(error) => warn!(
                "message op batch failed, retrying per uid: account={account_id} folder={} op={} dest={:?} uids={} err={error}",
                batch.folder_path,
                batch.op,
                dest,
                uids.len()
            ),
        }

        for (id, uid, attempts) in &batch.rows {
            match run_message_op(provider, &batch.op, &batch.folder_path, &[*uid], dest.as_deref()).await {
                Ok(()) => {
                    let _ = sqlx::query("DELETE FROM pending_message_ops WHERE id = ?")
                        .bind(id)
                        .execute(db)
                        .await;
                }
                Err(error) => {
                    let attempts = attempts + 1;
                    warn!(
                        "message op failed: account={account_id} folder={} uid={uid} op={} dest={:?} attempt={attempts} err={error}",
                        batch.folder_path, batch.op, dest
                    );
                    if attempts >= MAX_MESSAGE_OP_ATTEMPTS {
                        abandon_message_op(account_id, *id, &batch.folder_path, *uid, db).await;
                    } else {
                        let _ = sqlx::query("UPDATE pending_message_ops SET attempts = ? WHERE id = ?")
                            .bind(attempts)
                            .bind(id)
                            .execute(db)
                            .await;
                    }
                }
            }
        }
    }
}

/// Issue one move or expunge for a uid set.
async fn run_message_op(
    provider: &mut dyn MailProvider,
    op: &str,
    folder_path: &str,
    uids: &[u32],
    dest: Option<&str>,
) -> Result<(), ProviderError> {
    match (op, dest) {
        ("expunge", _) => provider.delete_permanently_many(folder_path, uids).await,
        ("move", Some(dest)) => provider.move_messages(folder_path, uids, dest).await,
        ("move", None) => Err(ProviderError::Other("move without destination".into())),
        (other, _) => Err(ProviderError::Other(format!("unknown message op {other}"))),
    }
}

/// Drop an outbox row whose retry budget is spent and show its message again.
/// The next flag reconciliation hides it once more should the server have
/// removed it after all. The folder's snapshot is forgotten for that: with it,
/// the next cycle would skip the folder or ask for changed flags only, and
/// neither notices a message that is already gone.
async fn abandon_message_op(
    account_id: &str,
    id: i64,
    folder_path: &str,
    uid: u32,
    db: &sqlx::SqlitePool,
) {
    let _ = sqlx::query("DELETE FROM pending_message_ops WHERE id = ?")
        .bind(id)
        .execute(db)
        .await;
    let _ = sqlx::query(
        "UPDATE messages SET is_deleted = 0 WHERE uid = ? AND folder_id IN (SELECT id FROM folders WHERE account_id = ? AND full_path = ?)",
    )
    .bind(i64::from(uid))
    .bind(account_id)
    .bind(folder_path)
    .execute(db)
    .await;
    let _ = sqlx::query(
        "UPDATE folders SET synced_modseq = NULL, synced_uidnext = NULL, synced_exists = NULL WHERE account_id = ? AND full_path = ?",
    )
    .bind(account_id)
    .bind(folder_path)
    .execute(db)
    .await;
}

/// The form `messages.internal_date` is stored in: UTC, whole seconds, a fixed
/// `+00:00` suffix. The column is sorted and paged as text, so every row must
/// share one offset and one shape; servers report the time in their own zone.
/// A value that is not RFC 3339 is kept as it is.
fn utc_internal_date(raw: &str) -> String {
    match chrono::DateTime::parse_from_rfc3339(raw) {
        Ok(date) => date
            .with_timezone(&chrono::Utc)
            .format("%Y-%m-%dT%H:%M:%S+00:00")
            .to_string(),
        Err(_) => raw.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        changed_message_flags, default_folder_sync_enabled, folder_sync_priority,
        load_sync_task_context, notify_allowed_for_folder_type, oauth_reauthentication_error,
        persist_message_metadata_chunk, utc_internal_date, PendingFlags, ProviderError, ProviderKind, SyncTaskContext,
    };
    use crate::session::FetchedMessage;
    use sqlx::sqlite::SqlitePoolOptions;
    use std::collections::HashMap;

    #[test]
    fn internal_dates_are_stored_in_one_sortable_utc_form() {
        // 19:53 CET reported by a UTC server and 19:34 CET reported by a CET
        // server: as text the raw values sort the wrong way round.
        let later = utc_internal_date("2026-11-16T18:53:00+00:00");
        let earlier = utc_internal_date("2026-11-16T19:34:00+01:00");
        assert_eq!(later, "2026-11-16T18:53:00+00:00");
        assert_eq!(earlier, "2026-11-16T18:34:00+00:00");
        assert!(later > earlier);
        assert_eq!(
            utc_internal_date("2026-07-18T15:00:00.662959125Z"),
            "2026-07-18T15:00:00+00:00"
        );
        assert_eq!(utc_internal_date("not a date"), "not a date");
    }

    #[test]
    fn notify_allowed_excludes_spam_trash_sent_drafts() {
        for blocked in ["SPAM", "TRASH", "SENT", "DRAFTS"] {
            assert!(
                !notify_allowed_for_folder_type(Some(blocked)),
                "expected {blocked} to be excluded from push-notify"
            );
        }
        for allowed in ["INBOX", "ARCHIVE", "CUSTOM"] {
            assert!(
                notify_allowed_for_folder_type(Some(allowed)),
                "expected {allowed} to still push-notify"
            );
        }
        assert!(notify_allowed_for_folder_type(None));
    }

    #[tokio::test]
    async fn sync_task_context_loads_readable_account_identity() {
        let db = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE email_accounts (
                 id TEXT PRIMARY KEY,
                 display_name TEXT NOT NULL,
                 primary_email TEXT NOT NULL,
                 sync_interval_secs INTEGER NOT NULL,
                 provider_kind TEXT NOT NULL,
                 sync_mode TEXT NOT NULL
             );
             INSERT INTO email_accounts VALUES (
                 'account-id', 'Personal Gmail', 'person@example.test', 300, 'gmail_imap', 'idle'
             );",
        )
        .execute(&db)
        .await
        .unwrap();

        let context = load_sync_task_context(&db, "account-id").await.unwrap();
        assert_eq!(
            context,
            Some(SyncTaskContext {
                account_name: "Personal Gmail".to_owned(),
                account_email: "person@example.test".to_owned(),
                interval_secs: 300,
                provider_kind: "gmail_imap".to_owned(),
                sync_mode: "idle".to_owned(),
            })
        );
    }

    #[tokio::test]
    async fn message_chunk_rolls_back_when_gmail_mapping_upsert_fails() {
        let db = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE messages (
                 id TEXT NOT NULL PRIMARY KEY DEFAULT (lower(hex(randomblob(16)))),
                 account_id TEXT NOT NULL,
                 folder_id TEXT NOT NULL,
                 uid INTEGER NOT NULL,
                 message_id_header TEXT,
                 thread_id TEXT,
                 in_reply_to TEXT,
                 \"references\" TEXT,
                 list_id TEXT,
                 subject TEXT NOT NULL DEFAULT '',
                 subject_normalized TEXT NOT NULL DEFAULT '',
                 snippet TEXT NOT NULL DEFAULT '',
                 from_addr TEXT NOT NULL DEFAULT '',
                 to_addrs TEXT NOT NULL DEFAULT '',
                 cc_addrs TEXT NOT NULL DEFAULT '',
                 date TEXT,
                 internal_date TEXT NOT NULL,
                 is_read INTEGER NOT NULL DEFAULT 0,
                 is_flagged INTEGER NOT NULL DEFAULT 0,
                 is_deleted INTEGER NOT NULL DEFAULT 0,
                 UNIQUE(folder_id, uid)
             );
             CREATE VIRTUAL TABLE messages_fts USING fts5(
                 subject, from_addr, body_text, content='', contentless_delete=1
             );
             CREATE TABLE remote_message_ids (
                 account_id TEXT NOT NULL,
                 folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL,
                 remote_id TEXT NOT NULL,
                 PRIMARY KEY (account_id, folder_path, uid),
                 UNIQUE (account_id, folder_path, remote_id)
             );
             CREATE TRIGGER reject_second_gmail_mapping
             BEFORE INSERT ON remote_message_ids WHEN NEW.uid = 2
             BEGIN
                 SELECT RAISE(ABORT, 'injected chunk failure');
             END;",
        )
        .execute(&db)
        .await
        .unwrap();

        let messages = vec![
            FetchedMessage {
                uid: 1,
                remote_id: Some("gmail-1".to_owned()),
                subject: "first".to_owned(),
                from_addr: "first@example.test".to_owned(),
                internal_date: "2026-07-18T15:00:00Z".to_owned(),
                ..FetchedMessage::default()
            },
            FetchedMessage {
                uid: 2,
                remote_id: Some("gmail-2".to_owned()),
                subject: "second".to_owned(),
                from_addr: "second@example.test".to_owned(),
                internal_date: "2026-07-18T15:01:00Z".to_owned(),
                ..FetchedMessage::default()
            },
        ];

        let result = persist_message_metadata_chunk(
            "account",
            "inbox",
            "INBOX",
            1,
            2,
            "lazy",
            &messages,
            &HashMap::new(),
            &db,
        )
        .await;

        assert!(result.is_err());
        let message_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
            .fetch_one(&db)
            .await
            .unwrap();
        let fts_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages_fts")
            .fetch_one(&db)
            .await
            .unwrap();
        let mapping_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM remote_message_ids")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(message_count, 0, "the first row must be rolled back");
        assert_eq!(fts_count, 0, "its FTS row must be rolled back as well");
        assert_eq!(mapping_count, 0, "Gmail ids must share the rollback");
    }

    #[test]
    fn flag_reconciliation_skips_unchanged_and_unknown_messages() {
        let stored = HashMap::from([(1, (true, false, false)), (2, (false, true, false))]);

        let changed = changed_message_flags(
            vec![
                (1, true, false, false),
                (2, true, true, false),
                (3, false, false, false),
            ],
            &stored,
            &HashMap::new(),
        );

        assert_eq!(changed, vec![(2, true, true, false)]);
    }

    #[test]
    fn flag_reconciliation_never_restores_locally_deleted_messages() {
        let stored = HashMap::from([(1, (true, false, true))]);

        let changed = changed_message_flags(vec![(1, true, false, false)], &stored, &HashMap::new());

        assert!(changed.is_empty());
    }

    #[test]
    fn flag_reconciliation_keeps_local_state_while_a_push_is_pending() {
        // Read locally, not yet pushed: the server still reports it unseen.
        let stored = HashMap::from([(1, (true, false, false))]);
        let pending = HashMap::from([(
            1,
            PendingFlags {
                seen: true,
                flagged: false,
            },
        )]);

        let changed = changed_message_flags(vec![(1, false, false, false)], &stored, &pending);

        assert!(changed.is_empty(), "a pending push must not be reverted");
    }

    #[test]
    fn flag_reconciliation_still_applies_flags_without_a_pending_push() {
        let stored = HashMap::from([(1, (true, false, false))]);
        let pending = HashMap::from([(
            1,
            PendingFlags {
                seen: true,
                flagged: false,
            },
        )]);

        // \Flagged has no pending push, so the server's value wins — while the
        // pending \Seen keeps the local read state.
        let changed = changed_message_flags(vec![(1, false, true, false)], &stored, &pending);

        assert_eq!(changed, vec![(1, true, true, false)]);
    }

    #[test]
    fn expunge_detection_marks_only_live_rows_missing_from_the_response() {
        let stored = HashMap::from([
            (1, (true, false, false)),  // still on the server
            (2, (false, false, false)), // expunged remotely
            (3, (true, false, true)),   // already deleted locally — leave alone
        ]);

        let expunged = super::expunged_uids(&[(1, true, false, false)], &stored);

        assert_eq!(expunged, vec![2]);
    }

    #[test]
    fn gmail_defaults_skip_archive_and_custom_labels() {
        assert!(default_folder_sync_enabled(
            ProviderKind::GmailImap,
            "INBOX"
        ));
        assert!(default_folder_sync_enabled(ProviderKind::GmailImap, "SENT"));
        assert!(default_folder_sync_enabled(
            ProviderKind::GmailImap,
            "DRAFTS"
        ));
        assert!(!default_folder_sync_enabled(
            ProviderKind::GmailImap,
            "ARCHIVE"
        ));
        assert!(!default_folder_sync_enabled(
            ProviderKind::GmailImap,
            "CUSTOM"
        ));
        assert!(!default_folder_sync_enabled(
            ProviderKind::GmailApi,
            "CUSTOM"
        ));
        assert!(!default_folder_sync_enabled(
            ProviderKind::GmailApi,
            "DRAFTS"
        ));
        assert!(default_folder_sync_enabled(ProviderKind::Imap, "CUSTOM"));
    }

    #[test]
    fn sync_priority_starts_with_inbox() {
        assert!(folder_sync_priority("INBOX") < folder_sync_priority("SENT"));
        assert!(folder_sync_priority("SENT") < folder_sync_priority("CUSTOM"));
        assert!(folder_sync_priority("CUSTOM") < folder_sync_priority("TRASH"));
    }

    #[test]
    fn contiguous_uid_stops_before_gaps() {
        assert_eq!(super::contiguous_uid(10, &[11, 12, 14, 15]), 12);
        assert_eq!(super::contiguous_uid(10, &[8, 10, 11, 12]), 12);
        assert_eq!(super::contiguous_uid(10, &[12, 13]), 10);
    }

    #[test]
    fn api_unauthorized_errors_require_oauth_reauthentication() {
        let unauthorized = ProviderError::Http {
            status: 401,
            body: "invalid credentials".into(),
        };

        assert_eq!(
            oauth_reauthentication_error(ProviderKind::GmailApi, None, &unauthorized),
            Some("oauth_reauthentication_required:google")
        );
        assert_eq!(
            oauth_reauthentication_error(ProviderKind::OutlookApi, None, &unauthorized),
            Some("oauth_reauthentication_required:microsoft")
        );
        assert_eq!(
            oauth_reauthentication_error(ProviderKind::Imap, None, &unauthorized),
            None
        );
    }

    #[test]
    fn xoauth2_imap_auth_rejection_requires_reauthentication() {
        let rejected = ProviderError::Session(crate::session::SessionError::Auth(
            "invalid credentials".into(),
        ));

        assert_eq!(
            oauth_reauthentication_error(ProviderKind::GmailImap, Some("google"), &rejected),
            Some("oauth_reauthentication_required:google")
        );
        assert_eq!(
            oauth_reauthentication_error(ProviderKind::Imap, Some("microsoft"), &rejected),
            Some("oauth_reauthentication_required:microsoft")
        );
        // A password account's rejected login is an ordinary sync error.
        assert_eq!(
            oauth_reauthentication_error(ProviderKind::Imap, None, &rejected),
            None
        );
    }

    #[test]
    fn non_authentication_http_errors_remain_folder_errors() {
        let forbidden = ProviderError::Http {
            status: 403,
            body: "quota exceeded".into(),
        };

        assert_eq!(
            oauth_reauthentication_error(ProviderKind::GmailApi, None, &forbidden),
            None
        );
    }
}

#[cfg(test)]
mod reconciliation_tests {
    use super::*;
    use crate::session::FetchedMessage;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn db() -> sqlx::SqlitePool {
        let db = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE messages (
                 id TEXT NOT NULL PRIMARY KEY DEFAULT (lower(hex(randomblob(16)))),
                 account_id TEXT NOT NULL,
                 folder_id TEXT NOT NULL,
                 uid INTEGER NOT NULL,
                 message_id_header TEXT,
                 thread_id TEXT,
                 is_read INTEGER NOT NULL DEFAULT 0,
                 is_flagged INTEGER NOT NULL DEFAULT 0,
                 is_deleted INTEGER NOT NULL DEFAULT 0,
                 UNIQUE(folder_id, uid)
             );
             CREATE TABLE pending_flag_ops (
                 id INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
                 account_id TEXT NOT NULL,
                 folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL,
                 flag TEXT NOT NULL,
                 value INTEGER NOT NULL,
                 attempts INTEGER NOT NULL DEFAULT 0,
                 UNIQUE (account_id, folder_path, uid, flag)
             );
             CREATE TABLE pending_message_ops (
                 id INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
                 account_id TEXT NOT NULL,
                 folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL,
                 op TEXT NOT NULL,
                 dest_folder TEXT,
                 attempts INTEGER NOT NULL DEFAULT 0,
                 UNIQUE (account_id, folder_path, uid)
             );
             CREATE TABLE folders (
                 id TEXT NOT NULL PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 full_path TEXT NOT NULL,
                 folder_type TEXT NOT NULL DEFAULT 'CUSTOM',
                 uidvalidity INTEGER,
                 synced_modseq INTEGER,
                 synced_uidnext INTEGER,
                 synced_exists INTEGER
             );
             INSERT INTO folders (id, account_id, full_path, folder_type, uidvalidity) VALUES ('f1', 'acc', 'INBOX', 'INBOX', 7), ('ft', 'acc', 'Papierkorb', 'TRASH', 7), ('fa', 'acc', 'Archiv', 'ARCHIVE', 7);",
        )
        .execute(&db)
        .await
        .unwrap();
        db
    }

    /// Records every move/expunge it is asked for; `fail_batches` makes any
    /// call with more than one uid fail, `fail_uids` makes those uids fail
    /// even on their own.
    #[derive(Default)]
    struct RecordingProvider {
        calls: Vec<(String, String, Vec<u32>, Option<String>)>,
        fail_batches: bool,
        fail_uids: Vec<u32>,
        /// Answer of `search_flags` (the whole folder), when set.
        folder_flags: Option<Vec<(u32, bool, bool, bool)>>,
        /// Answer of `fetch_flags_changed_since`, when set.
        changed_flags: Option<Vec<(u32, bool, bool, bool)>>,
        /// The flag queries that were asked, in order.
        flag_queries: Vec<String>,
    }

    fn unused<T>() -> Result<T, ProviderError> {
        Err(ProviderError::Other("unused in test".into()))
    }

    #[async_trait::async_trait]
    impl MailProvider for RecordingProvider {
        async fn list_folders(&mut self) -> Result<Vec<crate::session::FolderInfo>, ProviderError> {
            unused()
        }
        async fn folder_status(&mut self, _: &str) -> Result<provider::FolderStatus, ProviderError> {
            unused()
        }
        async fn highest_uid(&mut self, _: &str) -> Result<Option<u32>, ProviderError> {
            unused()
        }
        async fn fetch_flags(&mut self, _: &str, _: &str) -> Result<Vec<(u32, bool, bool, bool)>, ProviderError> {
            unused()
        }
        async fn search_flags(&mut self, _: &str) -> Result<Option<Vec<(u32, bool, bool, bool)>>, ProviderError> {
            self.flag_queries.push("whole folder".into());
            Ok(self.folder_flags.clone())
        }
        async fn fetch_flags_changed_since(
            &mut self,
            _: &str,
            up_to_uid: u32,
            modseq: u64,
        ) -> Result<Option<Vec<(u32, bool, bool, bool)>>, ProviderError> {
            self.flag_queries.push(format!("changed since {modseq} up to {up_to_uid}"));
            Ok(self.changed_flags.clone())
        }
        async fn fetch_headers(&mut self, _: &str, _: &str) -> Result<Vec<FetchedMessage>, ProviderError> {
            unused()
        }
        async fn fetch_full(&mut self, _: &str, _: &str) -> Result<Vec<FetchedMessage>, ProviderError> {
            unused()
        }
        async fn fetch_raw(&mut self, _: &str, _: u32) -> Result<Vec<u8>, ProviderError> {
            unused()
        }
        async fn set_flag(&mut self, _: &str, _: u32, _: &str, _: bool) -> Result<(), ProviderError> {
            unused()
        }
        async fn move_message(&mut self, src: &str, uid: u32, dest: &str) -> Result<(), ProviderError> {
            self.move_messages(src, &[uid], dest).await
        }
        async fn move_messages(&mut self, src: &str, uids: &[u32], dest: &str) -> Result<(), ProviderError> {
            self.calls.push(("move".into(), src.into(), uids.to_vec(), Some(dest.into())));
            self.outcome(uids)
        }
        async fn delete_permanently(&mut self, folder: &str, uid: u32) -> Result<(), ProviderError> {
            self.delete_permanently_many(folder, &[uid]).await
        }
        async fn delete_permanently_many(&mut self, folder: &str, uids: &[u32]) -> Result<(), ProviderError> {
            self.calls.push(("expunge".into(), folder.into(), uids.to_vec(), None));
            self.outcome(uids)
        }
        async fn append_sent(&mut self, _: &[u8]) -> Result<(), ProviderError> {
            unused()
        }
        async fn close(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
    }

    impl RecordingProvider {
        fn outcome(&self, uids: &[u32]) -> Result<(), ProviderError> {
            if (self.fail_batches && uids.len() > 1) || uids.iter().any(|u| self.fail_uids.contains(u)) {
                Err(ProviderError::Transport("connection reset".into()))
            } else {
                Ok(())
            }
        }
    }

    async fn queue_op(db: &sqlx::SqlitePool, folder: &str, uid: i64, op: &str, dest: Option<&str>) {
        sqlx::query(
            "INSERT INTO pending_message_ops (account_id, folder_path, uid, op, dest_folder) VALUES ('acc', ?, ?, ?, ?)",
        )
        .bind(folder)
        .bind(uid)
        .bind(op)
        .bind(dest)
        .execute(db)
        .await
        .unwrap();
    }

    async fn pending(db: &sqlx::SqlitePool) -> Vec<(i64, i64)> {
        sqlx::query_as("SELECT uid, attempts FROM pending_message_ops ORDER BY uid")
            .fetch_all(db)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn message_ops_of_one_folder_go_out_as_a_single_batch_and_are_cleared() {
        let db = db().await;
        for uid in [3, 1, 2] {
            queue_op(&db, "Papierkorb", uid, "expunge", None).await;
        }
        queue_op(&db, "INBOX", 10, "move", Some("Archive")).await;
        queue_op(&db, "INBOX", 11, "move", Some("Archive")).await;
        queue_op(&db, "INBOX", 12, "move", Some("Trash")).await;
        let mut provider = RecordingProvider::default();

        flush_pending_message_ops("acc", &mut provider, &db).await;

        assert_eq!(
            provider.calls,
            vec![
                ("expunge".into(), "Papierkorb".into(), vec![3, 1, 2], None),
                ("move".into(), "INBOX".into(), vec![10, 11], Some("Archiv".into())),
                ("move".into(), "INBOX".into(), vec![12], Some("Papierkorb".into())),
            ],
            "one command per folder/op/destination run, logical destinations resolved by folder type"
        );
        assert!(pending(&db).await.is_empty(), "accepted ops leave the outbox");
    }

    #[tokio::test]
    async fn a_rejected_batch_is_retried_per_uid_and_only_the_bad_uid_stays_pending() {
        let db = db().await;
        for uid in [1, 2, 3] {
            queue_op(&db, "Papierkorb", uid, "expunge", None).await;
        }
        let mut provider = RecordingProvider {
            fail_batches: true,
            fail_uids: vec![2],
            ..Default::default()
        };

        flush_pending_message_ops("acc", &mut provider, &db).await;

        assert_eq!(provider.calls.len(), 4, "the batch, then one call per uid");
        assert_eq!(pending(&db).await, vec![(2, 1)], "uid 2 keeps its row with one attempt counted");
    }

    #[tokio::test]
    async fn an_op_that_keeps_failing_is_dropped_and_its_message_shown_again() {
        let db = db().await;
        sqlx::query("INSERT INTO messages (id, account_id, folder_id, uid, is_deleted) VALUES ('m7', 'acc', 'ft', 7, 1)")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("UPDATE folders SET synced_modseq = 40, synced_uidnext = 8, synced_exists = 1")
            .execute(&db)
            .await
            .unwrap();
        queue_op(&db, "Papierkorb", 7, "expunge", None).await;
        sqlx::query("UPDATE pending_message_ops SET attempts = ?")
            .bind(MAX_MESSAGE_OP_ATTEMPTS - 1)
            .execute(&db)
            .await
            .unwrap();
        let mut provider = RecordingProvider {
            fail_uids: vec![7],
            ..Default::default()
        };

        flush_pending_message_ops("acc", &mut provider, &db).await;

        assert!(pending(&db).await.is_empty(), "retry budget spent: the op is dropped");
        let hidden: bool = sqlx::query_scalar("SELECT is_deleted FROM messages WHERE id = 'm7'")
            .fetch_one(&db)
            .await
            .unwrap();
        assert!(!hidden, "the local row is un-hidden so the user sees the delete did not happen");
        let compared_in_full: Vec<String> =
            sqlx::query_scalar("SELECT id FROM folders WHERE synced_modseq IS NULL")
                .fetch_all(&db)
                .await
                .unwrap();
        assert_eq!(compared_in_full, ["ft"], "the next cycle compares that folder with the server");
    }

    async fn flags(db: &sqlx::SqlitePool, uid: i64) -> (bool, bool, bool) {
        sqlx::query_as("SELECT is_read, is_flagged, is_deleted FROM messages WHERE folder_id = 'f1' AND uid = ?")
            .bind(uid)
            .fetch_one(db)
            .await
            .unwrap()
    }

    fn snapshot(exists: u32, uid_next: u32, highest_modseq: u64) -> FolderSnapshot {
        FolderSnapshot {
            uidvalidity: 7,
            exists,
            uid_next,
            highest_modseq,
        }
    }

    #[test]
    fn an_expunge_between_two_snapshots_is_never_ruled_out_wrongly() {
        let then = snapshot(100, 500, 40);
        assert!(nothing_expunged_between(&then, &snapshot(100, 500, 41)), "flags only");
        assert!(nothing_expunged_between(&then, &snapshot(103, 503, 44)), "three arrivals");
        assert!(!nothing_expunged_between(&then, &snapshot(99, 500, 40)), "one expunged");
        assert!(
            !nothing_expunged_between(&then, &snapshot(100, 501, 42)),
            "one arrived, one expunged: same count"
        );
        assert!(
            !nothing_expunged_between(&then, &snapshot(101, 503, 42)),
            "uids were used up by messages that are gone again"
        );
        let other_generation = FolderSnapshot {
            uidvalidity: 8,
            ..snapshot(100, 500, 41)
        };
        assert!(!nothing_expunged_between(&then, &other_generation));
    }

    #[test]
    fn a_stored_snapshot_needs_all_of_its_parts() {
        assert_eq!(stored_snapshot(Some(7), Some(40), Some(500), Some(100)), Some(snapshot(100, 500, 40)));
        assert_eq!(stored_snapshot(Some(7), None, Some(500), Some(100)), None);
        assert_eq!(stored_snapshot(None, Some(40), Some(500), Some(100)), None);
    }

    async fn three_inbox_messages(db: &sqlx::SqlitePool) {
        sqlx::raw_sql(
            "INSERT INTO messages (account_id, folder_id, uid, is_read, is_flagged, is_deleted) VALUES
                 ('acc', 'f1', 1, 0, 0, 0),
                 ('acc', 'f1', 2, 0, 0, 0),
                 ('acc', 'f1', 3, 0, 0, 0);",
        )
        .execute(db)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn only_changed_flags_are_fetched_when_nothing_was_expunged() {
        let db = db().await;
        three_inbox_messages(&db).await;
        let mut provider = RecordingProvider {
            // uid 2 was read elsewhere; uid 9 is not stored locally.
            changed_flags: Some(vec![(2, true, false, false), (9, true, true, false)]),
            ..Default::default()
        };

        reconcile_folder_flags(
            "acc",
            "f1",
            "INBOX",
            3,
            Some(snapshot(3, 4, 40)),
            Some(snapshot(3, 4, 41)),
            &mut provider,
            &db,
        )
        .await
        .unwrap();

        assert_eq!(provider.flag_queries, vec!["changed since 40 up to 3"]);
        assert_eq!(flags(&db, 2).await, (true, false, false));
        assert_eq!(
            flags(&db, 1).await,
            (false, false, false),
            "a message the answer does not list is unchanged, not expunged"
        );
        assert_eq!(flags(&db, 3).await, (false, false, false));
    }

    #[tokio::test]
    async fn a_possible_expunge_compares_the_whole_folder() {
        let db = db().await;
        three_inbox_messages(&db).await;
        let mut provider = RecordingProvider {
            folder_flags: Some(vec![(1, false, false, false), (3, true, false, false)]),
            changed_flags: Some(vec![(3, true, false, false)]),
            ..Default::default()
        };

        reconcile_folder_flags(
            "acc",
            "f1",
            "INBOX",
            3,
            Some(snapshot(3, 4, 40)),
            Some(snapshot(2, 4, 41)),
            &mut provider,
            &db,
        )
        .await
        .unwrap();

        assert_eq!(provider.flag_queries, vec!["whole folder"]);
        assert_eq!(flags(&db, 2).await, (false, false, true), "uid 2 is gone from the server");
        assert_eq!(flags(&db, 3).await, (true, false, false));
    }

    #[tokio::test]
    async fn without_a_stored_snapshot_or_server_support_the_whole_folder_is_compared() {
        let db = db().await;
        three_inbox_messages(&db).await;
        let all = vec![(1, false, false, false), (2, false, false, false), (3, false, false, false)];

        // Never synced with a snapshot before.
        let mut provider = RecordingProvider {
            folder_flags: Some(all.clone()),
            changed_flags: Some(Vec::new()),
            ..Default::default()
        };
        reconcile_folder_flags("acc", "f1", "INBOX", 3, None, Some(snapshot(3, 4, 41)), &mut provider, &db)
            .await
            .unwrap();
        assert_eq!(provider.flag_queries, vec!["whole folder"]);

        // The backend has no changed-since query after all.
        let mut provider = RecordingProvider {
            folder_flags: Some(all),
            ..Default::default()
        };
        reconcile_folder_flags(
            "acc",
            "f1",
            "INBOX",
            3,
            Some(snapshot(3, 4, 40)),
            Some(snapshot(3, 4, 41)),
            &mut provider,
            &db,
        )
        .await
        .unwrap();
        assert_eq!(provider.flag_queries, vec!["changed since 40 up to 3", "whole folder"]);
    }

    #[tokio::test]
    async fn a_changed_flag_with_a_pending_local_push_keeps_the_local_value() {
        let db = db().await;
        three_inbox_messages(&db).await;
        sqlx::raw_sql(
            "UPDATE messages SET is_read = 1 WHERE folder_id = 'f1' AND uid = 2;
             INSERT INTO pending_flag_ops (account_id, folder_path, uid, flag, value) VALUES ('acc', 'INBOX', 2, 'seen', 1);",
        )
        .execute(&db)
        .await
        .unwrap();

        apply_changed_flags("acc", "f1", "INBOX", vec![(2, false, true, false)], &db)
            .await
            .unwrap();

        assert_eq!(flags(&db, 2).await, (true, true, false), "read stays, flagged is taken from the server");
    }

    async fn synced_state(db: &sqlx::SqlitePool) -> (Option<i64>, Option<i64>, Option<i64>) {
        sqlx::query_as("SELECT synced_modseq, synced_uidnext, synced_exists FROM folders WHERE id = 'f1'")
            .fetch_one(db)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_synced_snapshot_is_stored_unless_a_flag_push_is_pending() {
        let db = db().await;
        sqlx::query("INSERT INTO pending_flag_ops (account_id, folder_path, uid, flag, value) VALUES ('acc', 'INBOX', 2, 'seen', 1)")
            .execute(&db)
            .await
            .unwrap();

        store_synced_snapshot("acc", "f1", "INBOX", Some(snapshot(3, 4, 41)), &db)
            .await
            .unwrap();
        assert_eq!(synced_state(&db).await, (None, None, None), "the folder must be read again next cycle");

        sqlx::query("DELETE FROM pending_flag_ops").execute(&db).await.unwrap();
        store_synced_snapshot("acc", "f1", "INBOX", Some(snapshot(3, 4, 41)), &db)
            .await
            .unwrap();
        assert_eq!(synced_state(&db).await, (Some(41), Some(4), Some(3)));

        // A snapshot of another UIDVALIDITY than the folder's is not stored.
        let other_generation = FolderSnapshot {
            uidvalidity: 8,
            ..snapshot(9, 9, 99)
        };
        store_synced_snapshot("acc", "f1", "INBOX", Some(other_generation), &db)
            .await
            .unwrap();
        assert_eq!(synced_state(&db).await, (Some(41), Some(4), Some(3)));
    }

    #[tokio::test]
    async fn whole_folder_reconciliation_applies_server_flags_keeps_pending_and_hides_expunged() {
        let db = db().await;
        sqlx::raw_sql(
            "INSERT INTO messages (account_id, folder_id, uid, is_read, is_flagged, is_deleted) VALUES
                 ('acc', 'f1', 1, 0, 0, 0),   -- server now says seen + flagged
                 ('acc', 'f1', 2, 1, 0, 0),   -- read locally, push pending, server still unseen
                 ('acc', 'f1', 3, 0, 0, 0),   -- gone from the server
                 ('acc', 'f1', 4, 0, 0, 1),   -- deleted locally; server still lists it live
                 ('acc', 'f1', 9, 0, 0, 0);   -- beyond the reconciled range: untouched
             INSERT INTO pending_flag_ops (account_id, folder_path, uid, flag, value)
                 VALUES ('acc', 'INBOX', 2, 'seen', 1);",
        )
        .execute(&db)
        .await
        .unwrap();

        apply_flag_reconciliation(
            "acc",
            "f1",
            "INBOX",
            1..=4,
            vec![
                (1, true, true, false),
                (2, false, false, false),
                (4, true, false, false),
            ],
            &db,
        )
        .await
        .unwrap();

        assert_eq!(flags(&db, 1).await, (true, true, false), "server flags copied");
        assert_eq!(flags(&db, 2).await, (true, false, false), "pending local read state kept");
        assert_eq!(flags(&db, 3).await, (false, false, true), "missing uid marked expunged");
        assert_eq!(flags(&db, 4).await, (true, false, true), "local delete never undone");
        assert_eq!(flags(&db, 9).await, (false, false, false), "out-of-range rows untouched");
    }

    #[tokio::test]
    async fn referenced_threads_resolves_only_the_ids_a_chunk_names() {
        let db = db().await;
        sqlx::raw_sql(
            "INSERT INTO messages (account_id, folder_id, uid, message_id_header, thread_id) VALUES
                 ('acc', 'f1', 1, 'root@example.test', 'thread-root'),
                 ('acc', 'f1', 2, 'other@example.test', 'thread-other'),
                 ('acc', 'f1', 3, 'orphan@example.test', NULL),
                 ('other-account', 'f9', 1, 'foreign@example.test', 'thread-foreign');",
        )
        .execute(&db)
        .await
        .unwrap();

        let chunk = vec![
            FetchedMessage {
                uid: 10,
                in_reply_to: Some("<root@example.test>".into()),
                ..FetchedMessage::default()
            },
            FetchedMessage {
                uid: 11,
                references: Some("<a@example.test> <orphan@example.test> <foreign@example.test>".into()),
                ..FetchedMessage::default()
            },
        ];

        let found = referenced_threads("acc", &chunk, &db).await.unwrap();
        assert_eq!(found.get("root@example.test").map(String::as_str), Some("thread-root"));
        assert!(!found.contains_key("other@example.test"), "unreferenced ids are not loaded");
        assert!(!found.contains_key("orphan@example.test"), "rows without a thread are skipped");
        assert!(!found.contains_key("foreign@example.test"), "other accounts are never consulted");
        assert_eq!(found.len(), 1);
    }

    #[tokio::test]
    async fn referenced_threads_handles_chunks_without_references() {
        let db = db().await;
        let chunk = vec![FetchedMessage::default()];
        assert!(referenced_threads("acc", &chunk, &db).await.unwrap().is_empty());
    }
}

/// One folder through several sync cycles against a scripted server, on the
/// real mail schema: which cycles talk to the server, and how much.
#[cfg(test)]
mod folder_cycle_tests {
    use super::*;
    use crate::manager::SyncManager;
    use crate::session::{FetchedMessage, FolderInfo};
    use sqlx::sqlite::SqlitePoolOptions;

    struct NoBlobs;

    #[async_trait::async_trait]
    impl mailquill_core::blob::BlobStore for NoBlobs {
        async fn put(&self, _: &str, _: bytes::Bytes) -> mailquill_core::blob::Result<()> {
            Ok(())
        }
        async fn get(&self, _: &str) -> mailquill_core::blob::Result<bytes::Bytes> {
            Ok(bytes::Bytes::new())
        }
        async fn delete(&self, _: &str) -> mailquill_core::blob::Result<()> {
            Ok(())
        }
        async fn exists(&self, _: &str) -> mailquill_core::blob::Result<bool> {
            Ok(false)
        }
    }

    struct App {
        db: sqlx::SqlitePool,
        manager: Arc<SyncManager>,
    }

    #[async_trait::async_trait]
    impl SyncAppState for App {
        async fn user_db(&self, _: &str) -> Result<sqlx::SqlitePool, String> {
            Ok(self.db.clone())
        }
        fn blob_store(&self) -> Arc<dyn mailquill_core::blob::BlobStore> {
            Arc::new(NoBlobs)
        }
        fn credential_key(&self) -> Arc<mailquill_core::crypto::CredentialKey> {
            Arc::new(mailquill_core::crypto::CredentialKey([0; 32]))
        }
        fn sync_manager(&self) -> Arc<SyncManager> {
            self.manager.clone()
        }
    }

    /// A mailbox held in memory: `(uid, seen)` per message, plus the commands
    /// the sync issued against it.
    #[derive(Default)]
    struct Server {
        messages: Vec<(u32, bool)>,
        changed_since: Vec<(u32, bool, bool, bool)>,
        commands: Vec<String>,
    }

    fn unused<T>() -> Result<T, ProviderError> {
        Err(ProviderError::Other("unused in test".into()))
    }

    #[async_trait::async_trait]
    impl MailProvider for Server {
        async fn list_folders(&mut self) -> Result<Vec<FolderInfo>, ProviderError> {
            unused()
        }
        async fn folder_status(&mut self, _: &str) -> Result<provider::FolderStatus, ProviderError> {
            self.commands.push("select".into());
            Ok(provider::FolderStatus {
                uidvalidity: 7,
                exists: self.messages.len() as u32,
            })
        }
        async fn highest_uid(&mut self, _: &str) -> Result<Option<u32>, ProviderError> {
            self.commands.push("highest uid".into());
            Ok(self.messages.iter().map(|(uid, _)| *uid).max())
        }
        async fn fetch_flags(&mut self, _: &str, _: &str) -> Result<Vec<(u32, bool, bool, bool)>, ProviderError> {
            unused()
        }
        async fn search_flags(&mut self, _: &str) -> Result<Option<Vec<(u32, bool, bool, bool)>>, ProviderError> {
            self.commands.push("all flags".into());
            Ok(Some(
                self.messages
                    .iter()
                    .map(|(uid, seen)| (*uid, *seen, false, false))
                    .collect(),
            ))
        }
        async fn fetch_flags_changed_since(
            &mut self,
            _: &str,
            _: u32,
            modseq: u64,
        ) -> Result<Option<Vec<(u32, bool, bool, bool)>>, ProviderError> {
            self.commands.push(format!("flags changed since {modseq}"));
            Ok(Some(self.changed_since.clone()))
        }
        async fn fetch_headers(&mut self, _: &str, uid_set: &str) -> Result<Vec<FetchedMessage>, ProviderError> {
            self.commands.push(format!("headers {uid_set}"));
            let (start, end) = uid_set.split_once(':').unwrap();
            let range = start.parse::<u32>().unwrap()..=end.parse::<u32>().unwrap();
            Ok(self
                .messages
                .iter()
                .filter(|(uid, _)| range.contains(uid))
                .map(|(uid, seen)| FetchedMessage {
                    uid: *uid,
                    subject: format!("message {uid}"),
                    from_addr: "sender@example.test".to_owned(),
                    internal_date: "2026-11-16T18:53:00+00:00".to_owned(),
                    is_seen: *seen,
                    ..FetchedMessage::default()
                })
                .collect())
        }
        async fn fetch_full(&mut self, _: &str, _: &str) -> Result<Vec<FetchedMessage>, ProviderError> {
            unused()
        }
        async fn fetch_raw(&mut self, _: &str, _: u32) -> Result<Vec<u8>, ProviderError> {
            unused()
        }
        async fn set_flag(&mut self, _: &str, _: u32, _: &str, _: bool) -> Result<(), ProviderError> {
            unused()
        }
        async fn move_message(&mut self, _: &str, _: u32, _: &str) -> Result<(), ProviderError> {
            unused()
        }
        async fn delete_permanently(&mut self, _: &str, _: u32) -> Result<(), ProviderError> {
            unused()
        }
        async fn append_sent(&mut self, _: &[u8]) -> Result<(), ProviderError> {
            unused()
        }
        async fn close(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
    }

    fn snapshot(exists: u32, uid_next: u32, highest_modseq: u64) -> Option<FolderSnapshot> {
        Some(FolderSnapshot {
            uidvalidity: 7,
            exists,
            uid_next,
            highest_modseq,
        })
    }

    /// Run one cycle of the INBOX and return the commands it issued.
    async fn cycle(
        server: &mut Server,
        snapshot: Option<FolderSnapshot>,
        app: &Arc<dyn SyncAppState>,
        db: &sqlx::SqlitePool,
    ) -> Vec<String> {
        server.commands.clear();
        sync_folder(
            "acc",
            "user",
            "INBOX",
            "lazy",
            ProviderKind::Imap,
            0,
            snapshot,
            server,
            db,
            app,
        )
        .await
        .unwrap();
        server.commands.clone()
    }

    async fn live_uids_unread(db: &sqlx::SqlitePool) -> Vec<(i64, bool)> {
        sqlx::query_as(
            "SELECT uid, is_read = 0 FROM messages WHERE is_deleted = 0 ORDER BY uid",
        )
        .fetch_all(db)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn an_unchanged_folder_costs_nothing_and_a_changed_one_only_its_changes() {
        let db = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        db::migrations::run_mail_migrations(&db).await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO email_accounts
                 (id, display_name, primary_email, imap_host, imap_port, imap_auth_scheme,
                  smtp_host, smtp_port, smtp_auth_scheme, credentials_encrypted)
                 VALUES ('acc', 'Account', 'a@example.test', 'imap', 993, 'plain', 'smtp', 465, 'plain', X'00');
             INSERT INTO folders (id, account_id, name, full_path, folder_type) VALUES ('f1', 'acc', 'INBOX', 'INBOX', 'INBOX');",
        )
        .execute(&db)
        .await
        .unwrap();
        let app: Arc<dyn SyncAppState> = Arc::new(App {
            db: db.clone(),
            manager: Arc::new(SyncManager::new()),
        });
        let mut server = Server {
            messages: vec![(1, false), (2, false), (3, false)],
            ..Server::default()
        };

        // First sync: everything is new.
        let commands = cycle(&mut server, snapshot(3, 4, 10), &app, &db).await;
        assert_eq!(commands, vec!["select", "highest uid", "headers 1:3"]);
        assert_eq!(live_uids_unread(&db).await, vec![(1, true), (2, true), (3, true)]);

        // Same snapshot: the server is not asked anything.
        let commands = cycle(&mut server, snapshot(3, 4, 10), &app, &db).await;
        assert!(commands.is_empty(), "unexpected commands: {commands:?}");

        // A flag changed elsewhere: only the changed flags are fetched.
        server.messages[1].1 = true;
        server.changed_since = vec![(2, true, false, false)];
        let commands = cycle(&mut server, snapshot(3, 4, 11), &app, &db).await;
        assert_eq!(commands, vec!["select", "flags changed since 10", "highest uid"]);
        assert_eq!(live_uids_unread(&db).await, vec![(1, true), (2, false), (3, true)]);

        // New mail and nothing else: changed flags since the last snapshot,
        // then the new uid.
        server.messages.push((4, false));
        server.changed_since = Vec::new();
        let commands = cycle(&mut server, snapshot(4, 5, 12), &app, &db).await;
        assert_eq!(
            commands,
            vec!["select", "flags changed since 11", "highest uid", "headers 4:4"]
        );

        // A message was expunged: the whole folder is compared again.
        server.messages.remove(0);
        let commands = cycle(&mut server, snapshot(3, 5, 12), &app, &db).await;
        assert_eq!(commands, vec!["select", "all flags", "highest uid"]);
        assert_eq!(live_uids_unread(&db).await, vec![(2, false), (3, true), (4, true)]);

        // Without a snapshot (no CONDSTORE) every cycle compares the folder.
        let commands = cycle(&mut server, None, &app, &db).await;
        assert_eq!(commands, vec!["select", "all flags", "highest uid"]);
    }
}
