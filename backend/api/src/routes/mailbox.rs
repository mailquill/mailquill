//! Mailbox views: the cross-account unified inbox, per-folder message pages,
//! folder lists and sync toggles, and server-side bulk actions.

use axum::{
    extract::{Extension, Path, Query, State},
    response::IntoResponse,
    Json,
};
use serde::Deserialize;
use serde_json::json;

use crate::{error::AppError, middleware::UserId, state::AppState};

const PAGE_SIZE: i64 = 50;

/// Query of the message list endpoints: opaque `cursor`, `limit` (default 50,
/// max 100) and view filters.
#[derive(Deserialize)]
pub struct PaginationQuery {
    cursor: Option<String>,
    limit: Option<i64>,
    #[serde(rename = "folder")]
    _folder: Option<String>,
    /// Cross-account view: inbox (default), starred, sent, drafts, archive,
    /// spam, trash.
    view: Option<String>,
    /// Optional: scope the view to a single account (per-mailbox starred list).
    account_id: Option<String>,
    /// When true, return only unread messages (server-side Ungelesen filter).
    unread: Option<bool>,
}

/// `GET /api/mailbox/unified`: a cursor-paged slice of the selected
/// cross-account view, optionally scoped to one account or to unread mail.
pub async fn unified_inbox(
    State(state): State<AppState>,
    Extension(user): Extension<UserId>,
    Query(q): Query<PaginationQuery>,
) -> Result<impl IntoResponse, AppError> {
    let user_db = state.user_db_pool.get(&user.0).await?;
    let limit = q.limit.unwrap_or(PAGE_SIZE).min(100);

    let page = db::queries::unified_page(
        &user_db,
        q.view.as_deref(),
        q.account_id.as_deref(),
        q.cursor.as_deref(),
        limit,
        q.unread.unwrap_or(false),
    )
    .await?;

    Ok(Json(json!({
        "items": page.items,
        "total": page.total,
        "next_cursor": page.next_cursor,
    })))
}

/// Unread/flagged counts per cross-account view, for the unified sidebar badges.
pub async fn unified_counts(
    State(state): State<AppState>,
    Extension(user): Extension<UserId>,
) -> Result<impl IntoResponse, AppError> {
    let user_db = state.user_db_pool.get(&user.0).await?;

    // Unread totals grouped by folder type across all accounts.
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT folder_type, COALESCE(SUM(unread_count), 0) FROM folders GROUP BY folder_type",
    )
    .fetch_all(&user_db)
    .await?;
    let unread = |t: &str| {
        rows.iter()
            .find(|(ft, _)| ft == t)
            .map(|(_, c)| *c)
            .unwrap_or(0)
    };

    let starred: i64 = sqlx::query_scalar(db::queries::STARRED_COUNT_SQL)
        .fetch_one(&user_db)
        .await
        .unwrap_or(0);

    Ok(Json(json!({
        "inbox": unread("INBOX"),
        "starred": starred,
        "sent": unread("SENT"),
        "drafts": unread("DRAFTS"),
        "archive": unread("ARCHIVE"),
        "spam": unread("SPAM"),
        "trash": unread("TRASH"),
    })))
}

/// Body of `POST /api/mailbox/bulk`.
#[derive(Deserialize)]
pub struct BulkActionRequest {
    /// "read" | "archive" | "delete"
    action: String,
    /// Unified view scope (inbox/starred/sent/…). Used when no folder is given.
    view: Option<String>,
    /// Single-folder scope.
    account_id: Option<String>,
    folder: Option<String>,
}

/// Server-side bulk action over a whole view or folder — the "select all N"
/// path, so the client never enumerates thousands of ids. The local state
/// change is a single UPDATE (RETURNING the affected rows); IMAP propagation is
/// queued in a background task so the response stays fast.
pub async fn bulk_action(
    State(state): State<AppState>,
    Extension(user): Extension<UserId>,
    Json(req): Json<BulkActionRequest>,
) -> Result<impl IntoResponse, AppError> {
    let user_db = state.user_db_pool.get(&user.0).await?;

    // Resolve the scope into a WHERE predicate plus its bind values.
    let (where_sql, binds): (String, Vec<String>) = if let (Some(account_id), Some(folder)) =
        (&req.account_id, &req.folder)
    {
        let fid: Option<String> = sqlx::query_scalar(
            "SELECT id FROM folders WHERE account_id = ? AND full_path = ? COLLATE NOCASE LIMIT 1",
        )
        .bind(account_id)
        .bind(folder)
        .fetch_optional(&user_db)
        .await?;
        (
            "folder_id = ? AND is_deleted = 0".into(),
            vec![fid.ok_or(AppError::NotFound)?],
        )
    } else {
        let (mut pred, mut binds): (String, Vec<String>) = match req
            .view
            .as_deref()
            .unwrap_or("inbox")
        {
            "starred" => ("is_flagged = 1 AND is_deleted = 0".into(), vec![]),
            v => {
                let ft = match v {
                    "sent" => "SENT",
                    "drafts" => "DRAFTS",
                    "archive" => "ARCHIVE",
                    "spam" => "SPAM",
                    "trash" => "TRASH",
                    _ => "INBOX",
                };
                (
                            "folder_id IN (SELECT id FROM folders WHERE folder_type = ?) AND is_deleted = 0".into(),
                            vec![ft.to_string()],
                        )
            }
        };
        // Scope a view to one account (per-mailbox starred select-all) so the
        // action never spills over to other accounts' messages.
        if let Some(account_id) = &req.account_id {
            pred.push_str(" AND account_id = ?");
            binds.push(account_id.clone());
        }
        (pred, binds)
    };

    let affected = apply_bulk_action(&user_db, &req.action, &where_sql, &binds).await?;

    // One nudge per touched account; the sync task drains the whole outbox in
    // a single pass over one connection.
    let accounts: std::collections::HashSet<&String> = affected.iter().collect();
    for account_id in accounts {
        match req.action.as_str() {
            "read" | "flag" => {
                state
                    .sync_manager
                    .queue_flag_flush(user.0.clone(), account_id)
                    .await
            }
            _ => {
                state
                    .sync_manager
                    .queue_message_op_flush(user.0.clone(), account_id)
                    .await
            }
        }
    }

    Ok(Json(json!({ "affected": affected.len() })))
}

/// Apply a bulk action to the messages matching `where_sql` and record the
/// server-side operations it needs. Returns the account id of every changed
/// row. A delete also covers the Gmail copies of the matching messages (see
/// [`db::queries::delete_scope_sql`]).
async fn apply_bulk_action(
    db: &sqlx::SqlitePool,
    action: &str,
    where_sql: &str,
    binds: &[String],
) -> Result<Vec<String>, AppError> {
    // `messages` is the only table the predicate names, so the selected ids
    // feed both statements through a sub-select.
    let scope_sql = if action == "delete" {
        db::queries::delete_scope_sql(where_sql)
    } else {
        format!("SELECT id FROM messages WHERE {where_sql}")
    };

    // The outbox rows go in first, in the same transaction as the local
    // change: whatever the UPDATE hides is guaranteed to have a server-side
    // operation waiting, even if the process dies right after the commit.
    let (outbox_sql, set_sql): (String, &str) = match action {
        "read" | "flag" => {
            let flag = if action == "read" { "seen" } else { "flagged" };
            (
                format!(
                    "INSERT INTO pending_flag_ops (account_id, folder_path, uid, flag, value) \
                     SELECT m.account_id, f.full_path, m.uid, '{flag}', 1 FROM messages m JOIN folders f ON f.id = m.folder_id \
                     WHERE m.is_local_draft = 0 AND m.id IN ({scope_sql}) \
                     ON CONFLICT(account_id, folder_path, uid, flag) DO UPDATE SET value = excluded.value, attempts = 0"
                ),
                if flag == "seen" { "is_read = 1" } else { "is_flagged = 1" },
            )
        }
        // Archive and delete both hide the rows locally now; the queued move
        // (or expunge for mail already in the trash — detected by folder
        // type, since localized servers call it "Papierkorb", "Corbeille",
        // etc.) and the next sync reconcile their real location.
        "archive" | "delete" => {
            let (op, dest) = if action == "archive" {
                ("'move'", "'Archive'")
            } else {
                (
                    "CASE WHEN f.folder_type = 'TRASH' THEN 'expunge' ELSE 'move' END",
                    "CASE WHEN f.folder_type = 'TRASH' THEN NULL ELSE 'Trash' END",
                )
            };
            (
                format!(
                    "INSERT INTO pending_message_ops (account_id, folder_path, uid, op, dest_folder) \
                     SELECT m.account_id, f.full_path, m.uid, {op}, {dest} FROM messages m JOIN folders f ON f.id = m.folder_id \
                     WHERE m.is_local_draft = 0 AND m.id IN ({scope_sql}) \
                     ON CONFLICT(account_id, folder_path, uid) DO UPDATE SET op = excluded.op, dest_folder = excluded.dest_folder, attempts = 0"
                ),
                "is_deleted = 1",
            )
        }
        _ => return Err(AppError::Unprocessable("invalid action".into())),
    };
    let update_sql =
        format!("UPDATE messages SET {set_sql} WHERE id IN ({scope_sql}) RETURNING account_id");

    let mut tx = db.begin().await?;
    let mut q = sqlx::query(sqlx::AssertSqlSafe(outbox_sql.as_str()));
    for b in binds {
        q = q.bind(b);
    }
    q.execute(&mut *tx).await?;
    let mut q = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(update_sql.as_str()));
    for b in binds {
        q = q.bind(b);
    }
    let affected = q.fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(affected)
}

/// `GET /api/accounts/{id}/folders`: folders of the account with unread counts
/// and sync flags; 404 when the account is unknown.
pub async fn list_folders(
    State(state): State<AppState>,
    Extension(user): Extension<UserId>,
    Path(account_id): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let user_db = state.user_db_pool.get(&user.0).await?;

    // Check account exists
    let exists: Option<String> = sqlx::query_scalar("SELECT id FROM email_accounts WHERE id = ?")
        .bind(&account_id)
        .fetch_optional(&user_db)
        .await?;
    if exists.is_none() {
        return Err(AppError::NotFound);
    }

    let provider_kind: String =
        sqlx::query_scalar("SELECT provider_kind FROM email_accounts WHERE id = ?")
            .bind(&account_id)
            .fetch_one(&user_db)
            .await?;
    let uses_provider_ids = matches!(provider_kind.as_str(), "gmail_api" | "outlook_api");

    let rows: Vec<(String, String, String, String, i64, i64)> = sqlx::query_as(
        "SELECT id, name, full_path, folder_type, unread_count, sync_enabled FROM folders WHERE account_id = ? ORDER BY folder_type, full_path",
    )
    .bind(&account_id)
    .fetch_all(&user_db)
    .await?;

    let folders: Vec<_> = rows
        .into_iter()
        .map(
            |(id, name, full_path, folder_type, unread_count, sync_enabled)| {
                // `full_path` stays the provider-native identifier used for
                // routing/commands. API providers use opaque IDs there, so the
                // display path must come from the provider's folder/label name.
                let display_path = if uses_provider_ids {
                    name.clone()
                } else {
                    full_path.clone()
                };
                let raw_leaf = display_path
                    .rsplit('/')
                    .next()
                    .unwrap_or(&display_path)
                    .to_string();
                let folder_name = if uses_provider_ids {
                    raw_leaf.clone()
                } else {
                    crate::imap_utf7::decode(&raw_leaf)
                };
                json!({
                    "id": id,
                    "name": name,
                    "full_path": full_path,
                    "folder_display_path": display_path,
                    "folder_name": folder_name,
                    "folder_name_server": raw_leaf,
                    "folder_type": folder_type,
                    "unread_count": unread_count,
                    "sync_enabled": sync_enabled != 0,
                    "account_id": account_id,
                })
            },
        )
        .collect();

    Ok(Json(folders))
}

/// Body of the folder sync toggles.
#[derive(Deserialize)]
pub struct FolderSyncRequest {
    sync_enabled: bool,
}

/// Toggle whether a folder is synced. Disabling stops future syncs for it (its
/// already-fetched messages stay); enabling triggers an immediate poll so it
/// backfills now instead of waiting for the next cycle.
pub async fn set_folder_sync(
    State(state): State<AppState>,
    Extension(user): Extension<UserId>,
    Path((account_id, folder_path)): Path<(String, String)>,
    Json(req): Json<FolderSyncRequest>,
) -> Result<impl IntoResponse, AppError> {
    let user_db = state.user_db_pool.get(&user.0).await?;
    let folder_path = urlencoding::decode(&folder_path)
        .unwrap_or_else(|_| std::borrow::Cow::Borrowed(&folder_path))
        .into_owned();

    let res =
        sqlx::query("UPDATE folders SET sync_enabled = ? WHERE account_id = ? AND full_path = ?")
            .bind(req.sync_enabled as i64)
            .bind(&account_id)
            .bind(&folder_path)
            .execute(&user_db)
            .await?;
    if res.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }

    if req.sync_enabled {
        state.sync_manager.force_poll(&account_id).await;
    }

    Ok(Json(json!({ "sync_enabled": req.sync_enabled })))
}

/// Enable or disable syncing for every folder of the account at once (the
/// all/none quick selection in settings). Same semantics as the per-folder
/// toggle: enabling triggers an immediate poll.
pub async fn set_all_folders_sync(
    State(state): State<AppState>,
    Extension(user): Extension<UserId>,
    Path(account_id): Path<String>,
    Json(req): Json<FolderSyncRequest>,
) -> Result<impl IntoResponse, AppError> {
    let user_db = state.user_db_pool.get(&user.0).await?;
    sqlx::query("UPDATE folders SET sync_enabled = ? WHERE account_id = ?")
        .bind(req.sync_enabled as i64)
        .bind(&account_id)
        .execute(&user_db)
        .await?;

    if req.sync_enabled {
        state.sync_manager.force_poll(&account_id).await;
    }

    Ok(Json(json!({ "sync_enabled": req.sync_enabled })))
}

/// `GET /api/accounts/{id}/folders/{folder}/messages`: a cursor-paged slice of
/// one folder. The URL-encoded path is matched exactly, then
/// case-insensitively; 404 when no folder matches.
pub async fn list_folder_messages(
    State(state): State<AppState>,
    Extension(user): Extension<UserId>,
    Path((account_id, folder_path)): Path<(String, String)>,
    Query(q): Query<PaginationQuery>,
) -> Result<impl IntoResponse, AppError> {
    let user_db = state.user_db_pool.get(&user.0).await?;
    let limit = q.limit.unwrap_or(PAGE_SIZE).min(100);

    // Decode URL-encoded folder path
    let folder_path = urlencoding::decode(&folder_path)
        .unwrap_or_else(|_| std::borrow::Cow::Borrowed(&folder_path))
        .into_owned();

    let exact: Option<String> =
        sqlx::query_scalar("SELECT id FROM folders WHERE account_id = ? AND full_path = ?")
            .bind(&account_id)
            .bind(&folder_path)
            .fetch_optional(&user_db)
            .await?;
    // Fall back to a case-insensitive match so a bookmarked/typed `inbox`
    // resolves to the canonical `INBOX` folder instead of 404ing.
    let folder_id = match exact {
        Some(id) => id,
        None => sqlx::query_scalar(
            "SELECT id FROM folders WHERE account_id = ? AND full_path = ? COLLATE NOCASE LIMIT 1",
        )
        .bind(&account_id)
        .bind(&folder_path)
        .fetch_optional(&user_db)
        .await?
        .ok_or(AppError::NotFound)?,
    };

    let page = db::queries::folder_page(
        &user_db,
        &folder_id,
        q.cursor.as_deref(),
        limit,
        q.unread.unwrap_or(false),
    )
    .await?;

    Ok(Json(json!({
        "account_id": account_id,
        "folder_path": folder_path,
        "items": page.items,
        "total": page.total,
        "next_cursor": page.next_cursor,
    })))
}

#[cfg(test)]
mod bulk_tests {
    use super::apply_bulk_action;
    use crate::routes::messages::delete_tests::{db_with_copies, hidden};

    const VIEW: &str =
        "folder_id IN (SELECT id FROM folders WHERE folder_type = ?) AND is_deleted = 0";

    /// The move/expunge outbox as `account folder uid op`, sorted.
    async fn outbox(db: &sqlx::SqlitePool) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT account_id || ' ' || folder_path || ' ' || uid || ' ' || op FROM pending_message_ops ORDER BY 1",
        )
        .fetch_all(db)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn deleting_the_whole_inbox_also_clears_gmail_archive_copies() {
        let db = db_with_copies().await;

        let mut affected = apply_bulk_action(&db, "delete", VIEW, &["INBOX".into()])
            .await
            .unwrap();

        affected.sort();
        assert_eq!(
            affected,
            ["oauth", "oauth", "oauth", "oauth", "other", "other", "password", "password", "password", "password"]
        );
        assert_eq!(
            outbox(&db).await,
            [
                "oauth Archive 11 move",
                "oauth Archive 12 move",
                "oauth INBOX 1 move",
                "oauth INBOX 2 move",
                "other INBOX 1 move",
                "other INBOX 2 move",
                "password Archive 11 move",
                "password Archive 12 move",
                "password INBOX 1 move",
                "password INBOX 2 move",
            ],
            "every hidden row has its server-side operation"
        );
        assert_eq!(hidden(&db).await.len(), affected.len());
    }

    #[tokio::test]
    async fn emptying_the_trash_expunges_only_the_trash() {
        let db = db_with_copies().await;
        apply_bulk_action(&db, "delete", VIEW, &["TRASH".into()])
            .await
            .unwrap();
        assert_eq!(
            outbox(&db).await,
            ["oauth Trash 22 expunge", "other Trash 22 expunge", "password Trash 22 expunge"]
        );
    }

    #[tokio::test]
    async fn archiving_the_inbox_keeps_the_archive_copies() {
        let db = db_with_copies().await;
        apply_bulk_action(&db, "archive", VIEW, &["INBOX".into()])
            .await
            .unwrap();
        assert!(hidden(&db).await.iter().all(|id| id.contains("/INBOX/")));
    }
}
