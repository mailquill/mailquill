//! Mailbox synchronisation for Mailquill.
//!
//! One background task per account pulls folders, headers, flags and bodies
//! from the account's backend (IMAP, Gmail or Microsoft Graph, see
//! [`provider`]) into the user's SQLite database and blob store, and pushes
//! local moves, expunges and flag changes back. [`manager::SyncManager`] owns
//! those tasks; the free functions in this module cover the one-off IMAP
//! operations the api crate needs outside a running sync task.

/// Per-account sync task registry, commands and status reporting.
pub mod manager;
/// MIME parsing into text/HTML bodies, attachments and snippets.
pub mod mime;
/// Backend-agnostic mailbox access ([`provider::MailProvider`]) and its
/// IMAP, Gmail and Outlook implementations.
pub mod provider;
/// Low-level IMAP session helpers built on `async-imap`.
pub mod session;
/// The per-account sync loop: folder discovery, incremental fetch, flag
/// reconciliation and command handling.
pub mod sync;
/// Conversation threading by `References`/`In-Reply-To` and subject.
pub mod threading;

use mailquill_core::blob::BlobStore;
use std::sync::Arc;

pub use session::SessionError;

/// Test IMAP connectivity with given credentials (used during account creation
/// and connection checks).
///
/// `oauth_token` carries a fresh XOAUTH2 access token for OAuth accounts;
/// password accounts leave it `None`.
pub async fn test_imap_connection(
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    oauth_token: Option<&str>,
    auth_scheme: &str,
    trusted_cert_der: Option<&[u8]>,
) -> Result<(), SessionError> {
    let mut sess = session::connect_imap(
        host,
        port,
        username,
        password,
        oauth_token,
        auth_scheme,
        trusted_cert_der,
    )
    .await?;
    let _ = sess.logout().await;
    Ok(())
}

/// On-demand body fetch for a specific message (task 4.10), via the account's
/// configured backend. Returns (html_body, text_body).
#[allow(clippy::too_many_arguments)]
pub async fn fetch_body_by_uid(
    kind: provider::ProviderKind,
    config: &provider::ProviderConfig,
    folder_path: &str,
    uid: u32,
    blob_store: Arc<dyn BlobStore>,
    account_id: &str,
    message_id: &str,
    user_db: &sqlx::SqlitePool,
) -> Result<(Option<String>, Option<String>), Box<dyn std::error::Error + Send + Sync>> {
    let mut prov = provider::connect(kind, config)
        .await
        .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
    let result = fetch_body_with_provider(
        prov.as_mut(),
        folder_path,
        uid,
        blob_store,
        account_id,
        message_id,
        user_db,
    )
    .await;
    let _ = prov.close().await;
    result
}

/// [`fetch_body_by_uid`] on an already open provider session, so a caller
/// serving several body requests for one account can reuse the connection
/// instead of paying TLS + login per message.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_body_with_provider(
    prov: &mut dyn provider::MailProvider,
    folder_path: &str,
    uid: u32,
    blob_store: Arc<dyn BlobStore>,
    account_id: &str,
    message_id: &str,
    user_db: &sqlx::SqlitePool,
) -> Result<(Option<String>, Option<String>), Box<dyn std::error::Error + Send + Sync>> {
    let raw = prov
        .fetch_raw(folder_path, uid)
        .await
        .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;

    let parsed = mime::parse_mime(&raw).map_err(|e| e.to_string())?;

    // Store body in blob store
    let body_json = serde_json::json!({
        "html": parsed.html,
        "text": parsed.text,
    });
    let body_bytes = serde_json::to_vec(&body_json).map_err(|e| e.to_string())?;
    let compressed = mailquill_core::compression::compress_body(&body_bytes);

    let internal_date = chrono::NaiveDate::from_ymd_opt(2000, 1, 1).unwrap();
    let blob_key = mailquill_core::blob::blob_key_body(account_id, uid, internal_date);

    let blob = bytes::Bytes::from(compressed.clone());
    blob_store
        .put(&blob_key, blob)
        .await
        .map_err(|e| e.to_string())?;

    sqlx::query(
        "INSERT OR IGNORE INTO message_bodies (message_id, blob_key, size_bytes, size_bytes_uncompressed) VALUES (?, ?, ?, ?)",
    )
    .bind(message_id)
    .bind(&blob_key)
    .bind(compressed.len() as i64)
    .bind(body_bytes.len() as i64)
    .execute(user_db)
    .await
    .map_err(|e| e.to_string())?;

    // Store attachments (lazy-synced messages only get them here; full sync
    // stores them during the folder walk). Re-stored from scratch each fetch so
    // a re-fetch backfills columns added later (e.g. content_id for inline
    // images) on rows synced before they existed.
    if !parsed.attachments.is_empty() {
        let _ = sqlx::query("DELETE FROM attachments WHERE message_id = ?")
            .bind(message_id)
            .execute(user_db)
            .await;
        for (i, att) in parsed.attachments.iter().enumerate() {
            let att_key =
                mailquill_core::blob::blob_key_attachment(account_id, uid, internal_date, i);
            let att_blob = bytes::Bytes::from(att.data.clone());
            if blob_store.put(&att_key, att_blob).await.is_ok() {
                let _ = sqlx::query(
                    "INSERT OR IGNORE INTO attachments (message_id, filename, content_type, content_id, size_bytes, blob_key) VALUES (?, ?, ?, ?, ?, ?)",
                )
                .bind(message_id)
                .bind(att.filename.as_deref())
                .bind(&att.content_type)
                .bind(att.content_id.as_deref())
                .bind(att.data.len() as i64)
                .bind(&att_key)
                .execute(user_db)
                .await;
            }
        }
    }

    // Update FTS index
    let body_text = parsed.text.as_deref().unwrap_or("");
    if !body_text.is_empty() {
        // FTS5 has no UPSERT; INSERT OR REPLACE refreshes the row by rowid.
        let _ = sqlx::query(
            "INSERT OR REPLACE INTO messages_fts(rowid, subject, from_addr, body_text) VALUES ((SELECT rowid FROM messages WHERE id = ?), (SELECT subject FROM messages WHERE id = ?), (SELECT from_addr FROM messages WHERE id = ?), ?)",
        )
        .bind(message_id)
        .bind(message_id)
        .bind(message_id)
        .bind(body_text)
        .execute(user_db)
        .await;
    }

    // Phishing analysis needs the raw message (headers + body) — this is the
    // only place lazy-synced messages have it.
    phishing::analyse_and_store(user_db, message_id, &raw).await;

    Ok((parsed.html, parsed.text))
}

/// Append raw RFC 2822 message bytes to the IMAP Sent folder.
pub async fn append_to_sent(
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    oauth_token: Option<&str>,
    auth_scheme: &str,
    trusted_cert_der: Option<&[u8]>,
    raw_message: &[u8],
) -> Result<(), SessionError> {
    let mut sess = session::connect_imap(
        host,
        port,
        username,
        password,
        oauth_token,
        auth_scheme,
        trusted_cert_der,
    )
    .await?;
    session::append_to_sent(&mut sess, raw_message).await?;
    let _ = sess.logout().await;
    Ok(())
}
