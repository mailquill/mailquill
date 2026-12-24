//! Single-message operations: detail view with on-demand body download,
//! flag changes, archive, delete, move, spam handling, re-analysis and
//! attachment download. Server-side changes are queued to the account's sync
//! task; the local row is updated first so the UI reflects the action at once.

use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::Deserialize;
use serde_json::json;

use crate::{error::AppError, middleware::UserId, state::AppState};

#[derive(sqlx::FromRow)]
struct MessageRow {
    id: String,
    account_id: String,
    folder_id: String,
    folder_type: Option<String>,
    uid: i64,
    message_id_header: Option<String>,
    thread_id: Option<String>,
    in_reply_to: Option<String>,
    references: Option<String>,
    list_id: Option<String>,
    subject: String,
    from_addr: String,
    to_addrs: String,
    cc_addrs: String,
    snippet: String,
    date: Option<String>,
    internal_date: String,
    is_read: bool,
    is_flagged: bool,
    is_deleted: bool,
    is_local_draft: bool,
}

/// Body of `POST /api/messages/{id}/move`: the destination folder id.
#[derive(Deserialize)]
pub struct MoveRequest {
    folder_id: String,
}

/// Body of `PATCH /api/messages/{id}/read`.
#[derive(Deserialize)]
pub struct ReadRequest {
    is_read: bool,
}

/// Body of `PATCH /api/messages/{id}/flag`.
#[derive(Deserialize)]
pub struct FlagRequest {
    is_flagged: bool,
}

/// `GET /api/messages/{id}`: full message detail.
///
/// Returns the headers, the HTML and text body (read from the blob store, or
/// downloaded from the provider on demand for lazily synced messages, with
/// `body_available: false` when neither works), phishing analysis, thread
/// counts, attachments and draft recipients. 404 when the message is unknown.
pub async fn get_message(
    State(state): State<AppState>,
    Extension(user): Extension<UserId>,
    Path(message_id): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let user_db = state.user_db_pool.get(&user.0).await?;

    let row: Option<MessageRow> = sqlx::query_as(
        "SELECT m.id, m.account_id, m.folder_id, f.folder_type, m.uid, m.message_id_header, m.thread_id, m.in_reply_to, \
         m.\"references\", m.list_id, m.subject, m.from_addr, m.to_addrs, m.cc_addrs, m.snippet, m.date, \
         m.internal_date, m.is_read, m.is_flagged, m.is_deleted, m.is_local_draft FROM messages m LEFT JOIN folders f ON f.id = m.folder_id WHERE m.id = ?",
    )
    .bind(&message_id)
    .fetch_optional(&user_db)
    .await?;

    let row = row.ok_or(AppError::NotFound)?;

    // Check if body is available (task 4.10/4.11)
    let body_row: Option<(String, Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT blob_key, size_bytes, size_bytes_uncompressed FROM message_bodies WHERE message_id = ?",
    )
    .bind(&message_id)
    .fetch_optional(&user_db)
    .await?;

    let (body_html, body_text, body_available) =
        if let Some((blob_key, _size, _size_uncompressed)) = body_row {
            // Read body from blob store and decompress
            match state.blob_store.get(&blob_key).await {
                Ok(compressed) => {
                    match mailquill_core::compression::decompress_body(&compressed) {
                        Ok(decompressed) => {
                            // Parse as JSON to get html/text parts
                            if let Ok(v) =
                                serde_json::from_slice::<serde_json::Value>(&decompressed)
                            {
                                let html = v["html"].as_str().map(|s| s.to_owned());
                                let text = v["text"].as_str().map(|s| s.to_owned());
                                (html, text, true)
                            } else {
                                // Raw bytes — treat as text
                                let text = String::from_utf8_lossy(&decompressed).into_owned();
                                (None, Some(text), true)
                            }
                        }
                        Err(_) => (None, None, false),
                    }
                }
                Err(_) => {
                    // Body not in blob store yet — trigger on-demand IMAP fetch
                    match fetch_body_on_demand(
                        &state,
                        &user.0,
                        &user_db,
                        &message_id,
                        row.account_id.clone(),
                        row.folder_id.clone(),
                        row.uid as u32,
                    )
                    .await
                    {
                        Ok((html, text)) => (html, text, true),
                        Err(_) => (None, None, false),
                    }
                }
            }
        } else {
            // No body record — trigger on-demand fetch
            match fetch_body_on_demand(
                &state,
                &user.0,
                &user_db,
                &message_id,
                row.account_id.clone(),
                row.folder_id.clone(),
                row.uid as u32,
            )
            .await
            {
                Ok((html, text)) => (html, text, true),
                Err(_) => (None, None, false),
            }
        };

    // Phishing analysis: messages synced before the analyser existed (or in
    // lazy mode without an on-demand fetch above) have no verdict yet — fetch
    // the raw message once to backfill. analyse_and_store sets the verdict, so
    // this runs at most once per message.
    let verdict: Option<Option<String>> =
        sqlx::query_scalar("SELECT phishing_verdict FROM messages WHERE id = ?")
            .bind(&message_id)
            .fetch_optional(&user_db)
            .await?;
    if verdict.flatten().is_none() {
        let _ = fetch_body_on_demand(
            &state,
            &user.0,
            &user_db,
            &message_id,
            row.account_id.clone(),
            row.folder_id.clone(),
            row.uid as u32,
        )
        .await;
    }

    let phishing: Option<(i32, String, String)> = sqlx::query_as(
        "SELECT score, verdict, checks_json FROM phishing_analysis WHERE message_id = ?",
    )
    .bind(&message_id)
    .fetch_optional(&user_db)
    .await?;
    let (phishing_score, phishing_verdict, phishing_checks) = match phishing {
        Some((score, verdict, checks_json)) => (
            Some(score),
            Some(verdict),
            serde_json::from_str::<serde_json::Value>(&checks_json).unwrap_or_else(|_| json!([])),
        ),
        None => (None, None, json!([])),
    };

    // Inline images: the HTML references cid: parts. If no attachment with a
    // Content-ID is stored — either the body was fetched before attachment
    // storage existed (it sits in the blob store and the path above never
    // re-fetches), or it was synced before the content_id column — pull the
    // raw message once to backfill the attachment rows.
    let references_cid = body_html.as_deref().is_some_and(|h| h.contains("cid:"));
    if references_cid {
        let have_inline: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM attachments WHERE message_id = ? AND content_id IS NOT NULL",
        )
        .bind(&message_id)
        .fetch_one(&user_db)
        .await
        .unwrap_or(0);
        if have_inline == 0 {
            let _ = fetch_body_on_demand(
                &state,
                &user.0,
                &user_db,
                &message_id,
                row.account_id.clone(),
                row.folder_id.clone(),
                row.uid as u32,
            )
            .await;
        }
    }

    // Thread summary
    let (thread_size, thread_unread) = if let Some(ref tid) = row.thread_id {
        let size: i64 = sqlx::query_scalar(
            "SELECT COUNT(DISTINCT COALESCE(message_id_header, id)) FROM messages INDEXED BY idx_msg_thread_folder_identity_undeleted WHERE thread_id = ? AND folder_id = ? AND is_deleted = 0",
        )
        .bind(tid)
        .bind(&row.folder_id)
        .fetch_one(&user_db)
        .await
        .unwrap_or(1);
        let unread: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM messages WHERE thread_id = ? AND folder_id = ? AND is_read = 0 AND is_deleted = 0",
        )
        .bind(tid)
        .bind(&row.folder_id)
        .fetch_one(&user_db)
        .await
        .unwrap_or(0);
        (size, unread)
    } else {
        (1, if row.is_read { 0 } else { 1 })
    };

    // Attachments
    let attachments: Vec<(String, Option<String>, String, Option<String>, Option<i64>)> = sqlx::query_as(
        "SELECT id, filename, content_type, content_id, size_bytes FROM attachments WHERE message_id = ?",
    )
    .bind(&message_id)
    .fetch_all(&user_db)
    .await
    .unwrap_or_default();
    let local_draft: Option<(String, String, String, String)> = if row.is_local_draft {
        sqlx::query_as(
            "SELECT to_addrs_json, cc_addrs_json, bcc_addrs_json, attachments_json FROM local_drafts WHERE message_id = ?",
        )
        .bind(&message_id)
        .fetch_optional(&user_db)
        .await?
    } else {
        None
    };
    let (draft_to, draft_cc, draft_bcc, draft_attachments) = local_draft
        .map(|(to, cc, bcc, attachments)| {
            (
                serde_json::from_str::<serde_json::Value>(&to).unwrap_or_else(|_| json!([])),
                serde_json::from_str::<serde_json::Value>(&cc).unwrap_or_else(|_| json!([])),
                serde_json::from_str::<serde_json::Value>(&bcc).unwrap_or_else(|_| json!([])),
                serde_json::from_str::<serde_json::Value>(&attachments)
                    .unwrap_or_else(|_| json!([])),
            )
        })
        .unwrap_or_else(|| (json!([]), json!([]), json!([]), json!([])));

    Ok(Json(json!({
        "id": row.id,
        "account_id": row.account_id,
        "folder_id": row.folder_id,
        "folder_type": row.folder_type,
        "uid": row.uid,
        "message_id_header": row.message_id_header,
        "thread_id": row.thread_id,
        "in_reply_to": row.in_reply_to,
        "references": row.references,
        "list_id": row.list_id,
        "subject": row.subject,
        "from_addr": row.from_addr,
        "to_addrs": row.to_addrs,
        "cc_addrs": row.cc_addrs,
        "snippet": row.snippet,
        "date": row.date,
        "internal_date": row.internal_date,
        "is_read": row.is_read,
        "is_flagged": row.is_flagged,
        "is_deleted": row.is_deleted,
        "is_local_draft": row.is_local_draft,
        "body_html": body_html,
        "body_text": body_text,
        "body_available": body_available,
        "phishing_verdict": phishing_verdict,
        "phishing_score": phishing_score,
        "phishing_checks": phishing_checks,
        "thread_size": thread_size,
        "thread_unread": thread_unread,
        "attachments": attachments.into_iter().map(|(id, filename, content_type, content_id, size)| json!({
            "id": id,
            "filename": filename,
            "content_type": content_type,
            "content_id": content_id,
            "size_bytes": size,
        })).collect::<Vec<_>>(),
        "draft_to": draft_to,
        "draft_cc": draft_cc,
        "draft_bcc": draft_bcc,
        "draft_attachments": draft_attachments,
    })))
}

/// Raw attachment bytes with their content type — used for downloads and for
/// resolving inline cid: images in the reader.
pub async fn download_attachment(
    State(state): State<AppState>,
    Extension(user): Extension<UserId>,
    Path(attachment_id): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let user_db = state.user_db_pool.get(&user.0).await?;

    let row: Option<(String, String, Option<String>)> =
        sqlx::query_as("SELECT blob_key, content_type, filename FROM attachments WHERE id = ?")
            .bind(&attachment_id)
            .fetch_optional(&user_db)
            .await?;
    let (blob_key, content_type, filename) = row.ok_or(AppError::NotFound)?;

    let bytes = state
        .blob_store
        .get(&blob_key)
        .await
        .map_err(|_| AppError::NotFound)?;

    let (content_type, disposition) = attachment_headers(&content_type, filename.as_deref());

    Ok((
        [
            (axum::http::header::CONTENT_TYPE, content_type),
            (axum::http::header::CONTENT_DISPOSITION, disposition),
            (
                axum::http::header::X_CONTENT_TYPE_OPTIONS,
                "nosniff".to_owned(),
            ),
        ],
        bytes,
    ))
}

/// Content types a browser would run or parse as a document. An attachment
/// of such a type must never render on our origin: it is mail-controlled
/// markup, and a stored HTML or SVG attachment would otherwise be a script
/// injection into the app the moment it is opened in a tab.
fn is_active_content(content_type: &str) -> bool {
    let kind = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(
        kind.as_str(),
        "text/html"
            | "application/xhtml+xml"
            | "image/svg+xml"
            | "text/xml"
            | "application/xml"
            | "text/javascript"
            | "application/javascript"
            | "application/x-javascript"
            | "application/ecmascript"
            | "text/css"
    ) || kind.ends_with("+xml")
}

/// Response headers for serving an attachment: active content is forced to a
/// download as an opaque binary, everything else may render inline. The file
/// name is cleaned of characters that would break or extend the header.
fn attachment_headers(content_type: &str, filename: Option<&str>) -> (String, String) {
    let active = is_active_content(content_type);
    let served_type = if active {
        "application/octet-stream".to_owned()
    } else {
        content_type.to_owned()
    };
    let mode = if active { "attachment" } else { "inline" };
    let disposition = match filename {
        Some(name) => {
            let safe: String = name
                .chars()
                .map(|c| if c.is_control() || matches!(c, '"' | '\\' | ';') { '_' } else { c })
                .collect();
            format!("{mode}; filename=\"{safe}\"")
        }
        None => mode.to_owned(),
    };
    (served_type, disposition)
}

#[cfg(test)]
mod attachment_header_tests {
    use super::attachment_headers;

    #[test]
    fn active_content_is_downloaded_as_opaque_binary() {
        for kind in ["text/html; charset=utf-8", "image/svg+xml", "application/xhtml+xml", "text/xml"] {
            let (served, disposition) = attachment_headers(kind, Some("page.html"));
            assert_eq!(served, "application/octet-stream", "{kind}");
            assert!(disposition.starts_with("attachment;"), "{kind}");
        }
    }

    #[test]
    fn passive_content_stays_inline_with_a_clean_name() {
        let (served, disposition) = attachment_headers("application/pdf", Some("a\"b;c\r\n.pdf"));
        assert_eq!(served, "application/pdf");
        assert_eq!(disposition, "inline; filename=\"a_b_c__.pdf\"");
    }
}

/// Re-run phishing analysis (e.g. after a brands-list update). Fetches the
/// raw message via IMAP; analyse_and_store overwrites the previous result.
pub async fn reanalyse_message(
    State(state): State<AppState>,
    Extension(user): Extension<UserId>,
    Path(message_id): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let user_db = state.user_db_pool.get(&user.0).await?;
    let row: Option<(String, String, i64)> =
        sqlx::query_as("SELECT account_id, folder_id, uid FROM messages WHERE id = ?")
            .bind(&message_id)
            .fetch_optional(&user_db)
            .await?;
    let (account_id, folder_id, uid) = row.ok_or(AppError::NotFound)?;

    fetch_body_on_demand(
        &state,
        &user.0,
        &user_db,
        &message_id,
        account_id,
        folder_id,
        uid as u32,
    )
    .await
    .map_err(|_| AppError::Internal("reanalysis fetch failed".into()))?;

    let result: Option<(i32, String, String)> = sqlx::query_as(
        "SELECT score, verdict, checks_json FROM phishing_analysis WHERE message_id = ?",
    )
    .bind(&message_id)
    .fetch_optional(&user_db)
    .await?;
    let (score, verdict, checks_json) = result.ok_or(AppError::NotFound)?;

    Ok(Json(json!({
        "score": score,
        "verdict": verdict,
        "checks": serde_json::from_str::<serde_json::Value>(&checks_json).unwrap_or_else(|_| json!([])),
    })))
}

/// `PATCH /api/messages/{id}/read`: set or clear the seen flag. The pending
/// IMAP flag push is recorded before the local flag flips so flag
/// reconciliation does not revert it. 404 when the message is unknown.
pub async fn mark_read(
    State(state): State<AppState>,
    Extension(user): Extension<UserId>,
    Path(message_id): Path<String>,
    Json(req): Json<ReadRequest>,
) -> Result<impl IntoResponse, AppError> {
    let user_db = state.user_db_pool.get(&user.0).await?;
    require_message_exists(&user_db, &message_id).await?;

    // Record the pending push *before* flipping the local flag: the flag
    // reconciliation treats a local value without a pending row as stale and
    // copies the server's (still old) value back over it.
    for id in message_and_copies(&user_db, &message_id).await? {
        queue_imap_flag(&state, &user.0, &user_db, &id, "seen", req.is_read).await;
        sqlx::query("UPDATE messages SET is_read = ? WHERE id = ?")
            .bind(req.is_read)
            .bind(&id)
            .execute(&user_db)
            .await?;
    }

    Ok(Json(json!({ "ok": true })))
}

/// `message_id` plus every other live row of the same account that stores the
/// same message (same Message-ID in another folder: a mail that sits in INBOX
/// and in the Archive at once, Gmail's All Mail, a server-side copy). A flag
/// the user flips on one of them has to reach all of them, or the inbox shows
/// the mail read while the archive still lists it unread.
pub async fn message_and_copies(
    db: &sqlx::SqlitePool,
    message_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let mut ids: Vec<String> = sqlx::query_scalar(
        "SELECT c.id FROM messages m JOIN messages c ON c.account_id = m.account_id AND c.message_id_header = m.message_id_header \
         WHERE m.id = ? AND m.message_id_header IS NOT NULL AND m.message_id_header <> '' AND c.id <> ? AND c.is_deleted = 0",
    )
    .bind(message_id)
    .bind(message_id)
    .fetch_all(db)
    .await?;
    ids.insert(0, message_id.to_owned());
    Ok(ids)
}

/// `PATCH /api/messages/{id}/flag`: set or clear the flagged (starred) flag;
/// same ordering guarantees as [`mark_read`].
pub async fn toggle_flag(
    State(state): State<AppState>,
    Extension(user): Extension<UserId>,
    Path(message_id): Path<String>,
    Json(req): Json<FlagRequest>,
) -> Result<impl IntoResponse, AppError> {
    let user_db = state.user_db_pool.get(&user.0).await?;
    require_message_exists(&user_db, &message_id).await?;

    // Pending row first, local flip second — see `mark_read`.
    for id in message_and_copies(&user_db, &message_id).await? {
        queue_imap_flag(&state, &user.0, &user_db, &id, "flagged", req.is_flagged).await;
        sqlx::query("UPDATE messages SET is_flagged = ? WHERE id = ?")
            .bind(req.is_flagged)
            .bind(&id)
            .execute(&user_db)
            .await?;
    }

    Ok(Json(json!({ "ok": true })))
}

/// `POST /api/messages/{id}/archive`: hide the message locally and queue an
/// IMAP move to the Archive folder. Local drafts cannot be archived (422).
/// Returns 204.
pub async fn archive_message(
    State(state): State<AppState>,
    Extension(user): Extension<UserId>,
    Path(message_id): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let user_db = state.user_db_pool.get(&user.0).await?;
    let is_local_draft: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM messages WHERE id = ? AND is_local_draft = 1)",
    )
    .bind(&message_id)
    .fetch_one(&user_db)
    .await?;
    if is_local_draft {
        return Err(AppError::Unprocessable(
            "local drafts cannot be archived".into(),
        ));
    }
    let (account_id, uid, folder_full_path) = get_message_location(&user_db, &message_id).await?;

    // Hide the row before queueing the IMAP side, exactly like delete/move do.
    // Without this the list refetch right after the optimistic removal brings
    // the message back until a later sync cycle notices the server-side move.
    sqlx::query("UPDATE messages SET is_deleted = 1 WHERE id = ?")
        .bind(&message_id)
        .execute(&user_db)
        .await?;

    enqueue_message_op(
        &state,
        &user.0,
        &user_db,
        &account_id,
        uid,
        &folder_full_path,
        Some("Archive"),
    )
    .await;

    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/messages/{id}`: delete a message. Local drafts are removed
/// outright; mail already in the trash folder (by folder type) is expunged;
/// anything else is moved to Trash. On Gmail the message leaves every folder
/// it is listed in, the archive included. The rows are hidden locally first.
/// Returns 204.
pub async fn delete_message(
    State(state): State<AppState>,
    Extension(user): Extension<UserId>,
    Path(message_id): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let user_db = state.user_db_pool.get(&user.0).await?;
    let is_local_draft: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM messages WHERE id = ? AND is_local_draft = 1)",
    )
    .bind(&message_id)
    .fetch_one(&user_db)
    .await?;
    if is_local_draft {
        crate::routes::drafts::delete_local_draft(&state, &user_db, &message_id).await?;
        return Ok(StatusCode::NO_CONTENT);
    }

    // Hide the rows before queueing the IMAP side: queueing waits while the
    // account's sync task is busy, and the delete has to stick even then.
    let hidden = hide_deleted_message(&user_db, &message_id).await?;
    if hidden.is_empty() {
        return Err(AppError::NotFound);
    }
    for row in hidden {
        // Hard delete (expunge) in the trash, soft delete (move to Trash)
        // elsewhere. Detect the trash by the folder's type, not its name:
        // localized servers call it "Papierkorb", "Corbeille", etc.
        let dest = if row.folder_type == "TRASH" { None } else { Some("Trash") };
        enqueue_message_op(
            &state,
            &user.0,
            &user_db,
            &row.account_id,
            row.uid as u32,
            &row.folder_path,
            dest,
        )
        .await;
    }

    Ok(StatusCode::NO_CONTENT)
}

/// Where a row hidden by [`hide_deleted_message`] lives on the server.
#[derive(Debug, PartialEq, sqlx::FromRow)]
struct HiddenRow {
    account_id: String,
    uid: i64,
    folder_path: String,
    folder_type: String,
}

/// Hide a message and, on Gmail, its copies in the other folders (see
/// [`db::queries::delete_scope_sql`]). Returns the hidden rows, each of which
/// still needs its server-side operation; empty when the message is unknown.
async fn hide_deleted_message(
    db: &sqlx::SqlitePool,
    message_id: &str,
) -> Result<Vec<HiddenRow>, sqlx::Error> {
    let scope = db::queries::delete_scope_sql("id = ?");
    let select = format!(
        "SELECT m.account_id, m.uid, f.full_path AS folder_path, f.folder_type \
         FROM messages m JOIN folders f ON f.id = m.folder_id WHERE m.id IN ({scope}) ORDER BY m.id <> ?, f.full_path"
    );
    let update = format!("UPDATE messages SET is_deleted = 1 WHERE id IN ({scope})");

    // Take the write lock up front. A transaction that starts with a read
    // cannot wait for another writer when it turns to writing: SQLite fails it
    // with "database is locked" at once, whatever the busy timeout.
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let rows = sqlx::query_as(sqlx::AssertSqlSafe(select.as_str()))
        .bind(message_id)
        .bind(message_id)
        .fetch_all(&mut *tx)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(update.as_str()))
        .bind(message_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(rows)
}

/// `POST /api/messages/{id}/move`: move the message to another folder of the
/// same account (404 when the folder is unknown or belongs to a different
/// account). The row is hidden locally, the IMAP move queued and a poll
/// forced. Returns 204.
pub async fn move_message(
    State(state): State<AppState>,
    Extension(user): Extension<UserId>,
    Path(message_id): Path<String>,
    Json(req): Json<MoveRequest>,
) -> Result<impl IntoResponse, AppError> {
    let user_db = state.user_db_pool.get(&user.0).await?;
    let (account_id, uid, src_folder) = get_message_location(&user_db, &message_id).await?;

    // Get destination folder path. The target must belong to the same account
    // because IMAP MOVE cannot cross account boundaries.
    let dest_path: Option<String> =
        sqlx::query_scalar("SELECT full_path FROM folders WHERE id = ? AND account_id = ?")
            .bind(&req.folder_id)
            .bind(&account_id)
            .fetch_optional(&user_db)
            .await?;
    let dest_path = dest_path.ok_or(AppError::NotFound)?;

    // Hide the row before queueing, so the move sticks even while the
    // account's sync task is too busy to take the command right away.
    sqlx::query("UPDATE messages SET is_deleted = 1 WHERE id = ?")
        .bind(&message_id)
        .execute(&user_db)
        .await?;

    enqueue_message_op(
        &state,
        &user.0,
        &user_db,
        &account_id,
        uid,
        &src_folder,
        Some(&dest_path),
    )
    .await;
    let _ = state.sync_manager.force_poll(&account_id).await;

    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/messages/{id}/not-spam`: trust the sender for future phishing
/// analysis and, only when the message sits in the spam folder, move it back
/// to the inbox. Messages elsewhere are left in place. Returns 204.
pub async fn mark_not_spam(
    State(state): State<AppState>,
    Extension(user): Extension<UserId>,
    Path(message_id): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let user_db = state.user_db_pool.get(&user.0).await?;
    let (account_id, uid, src_folder) = get_message_location(&user_db, &message_id).await?;

    trust_sender_of(&user_db, &message_id).await;

    let inbox: Option<(String, String)> = sqlx::query_as(
        "SELECT id, full_path FROM folders WHERE account_id = ? AND folder_type = 'INBOX' ORDER BY full_path LIMIT 1",
    )
    .bind(&account_id)
    .fetch_optional(&user_db)
    .await?;
    let (inbox_id, inbox_path) = inbox.ok_or(AppError::NotFound)?;

    if src_folder.eq_ignore_ascii_case(&inbox_path) {
        sqlx::query("UPDATE messages SET folder_id = ?, is_deleted = 0 WHERE id = ?")
            .bind(&inbox_id)
            .bind(&message_id)
            .execute(&user_db)
            .await?;
        return Ok(StatusCode::NO_CONTENT);
    }

    // Only mail sitting in the spam folder gets moved. "Not spam" on a
    // flagged message elsewhere (inbox banner, archive) just teaches the
    // filter — yanking it into the inbox would be surprising.
    let src_type: Option<String> =
        sqlx::query_scalar("SELECT folder_type FROM folders WHERE account_id = ? AND full_path = ?")
            .bind(&account_id)
            .bind(&src_folder)
            .fetch_optional(&user_db)
            .await?;
    if src_type.as_deref() != Some("SPAM") {
        return Ok(StatusCode::NO_CONTENT);
    }

    // Hide the row before queueing, so the move sticks even while the
    // account's sync task is too busy to take the command right away.
    sqlx::query("UPDATE messages SET is_deleted = 1 WHERE id = ?")
        .bind(&message_id)
        .execute(&user_db)
        .await?;

    enqueue_message_op(
        &state,
        &user.0,
        &user_db,
        &account_id,
        uid,
        &src_folder,
        Some(&inbox_path),
    )
    .await;
    let _ = state.sync_manager.force_poll(&account_id).await;

    Ok(StatusCode::NO_CONTENT)
}

// ── helpers ───────────────────────────────────────────────────────────────────

/// Learn from a "not spam" click: trust the message's sender domain and clear
/// the phishing verdict on every flagged message from that organisation, so
/// the user corrects a false positive once instead of per message. Future
/// analyses short-circuit on the trusted domain. Best-effort — a failure here
/// must not block the actual not-spam move.
async fn trust_sender_of(user_db: &sqlx::SqlitePool, message_id: &str) {
    let from_addr: Option<String> =
        sqlx::query_scalar("SELECT from_addr FROM messages WHERE id = ?")
            .bind(message_id)
            .fetch_optional(user_db)
            .await
            .ok()
            .flatten();
    let Some(domain) = from_addr.as_deref().and_then(phishing::sender_trust_domain) else {
        return;
    };

    let _ = sqlx::query("INSERT OR IGNORE INTO phishing_trusted_senders (domain) VALUES (?)")
        .bind(&domain)
        .execute(user_db)
        .await;

    // Match flagged messages by registrable domain in Rust — SQL LIKE can't
    // express "same organisation" without over-matching lookalike domains.
    let flagged: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, from_addr FROM messages WHERE phishing_verdict IN ('suspicious', 'phishing')",
    )
    .fetch_all(user_db)
    .await
    .unwrap_or_default();
    for (id, addr) in flagged {
        if phishing::sender_trust_domain(&addr).as_deref() != Some(domain.as_str()) {
            continue;
        }
        let _ = sqlx::query("UPDATE messages SET phishing_verdict = 'clean' WHERE id = ?")
            .bind(&id)
            .execute(user_db)
            .await;
        let _ = sqlx::query("UPDATE phishing_analysis SET verdict = 'clean' WHERE message_id = ?")
            .bind(&id)
            .execute(user_db)
            .await;
    }
}

/// Recompute every folder's cached unread_count from the messages table.
/// The cache is otherwise only refreshed by IMAP sync, so any API mutation
/// that touches is_read or is_deleted must call this or the sidebar badges
/// go stale. A full recompute is cheap (few folders, messages.folder_id is
/// indexed) and stays correct for multi-folder mutations like thread actions.
async fn require_message_exists(db: &sqlx::SqlitePool, message_id: &str) -> Result<(), AppError> {
    let exists: Option<String> = sqlx::query_scalar("SELECT id FROM messages WHERE id = ?")
        .bind(message_id)
        .fetch_optional(db)
        .await?;
    exists.map(|_| ()).ok_or(AppError::NotFound)
}

async fn get_message_location(
    db: &sqlx::SqlitePool,
    message_id: &str,
) -> Result<(String, u32, String), AppError> {
    let row: Option<(String, i64, String)> = sqlx::query_as(
        "SELECT m.account_id, m.uid, f.full_path FROM messages m JOIN folders f ON f.id = m.folder_id WHERE m.id = ?",
    )
    .bind(message_id)
    .fetch_optional(db)
    .await?;

    let (account_id, uid, folder_path) = row.ok_or(AppError::NotFound)?;
    Ok((account_id, uid as u32, folder_path))
}

/// Backend kind and connection settings for an on-demand provider session of
/// one account (body download, server-side search): decrypted credentials and
/// a freshly refreshed OAuth token where the account uses one.
pub(crate) async fn provider_session_config(
    state: &AppState,
    user_db: &sqlx::SqlitePool,
    account_id: &str,
) -> Result<
    (
        mail_sync::provider::ProviderKind,
        mail_sync::provider::ProviderConfig,
    ),
    AppError,
> {
    let row: Option<(Vec<u8>, String, String, i64, String, Option<String>, String)> = sqlx::query_as(
        "SELECT credentials_encrypted, primary_email, imap_host, imap_port, imap_auth_scheme, imap_tls_cert, provider_kind FROM email_accounts WHERE id = ?",
    )
    .bind(account_id)
    .fetch_optional(user_db)
    .await?;

    let (creds_enc, primary_email, host, port, auth_scheme, imap_tls_cert, provider_kind) =
        row.ok_or(AppError::NotFound)?;
    let creds_bytes = state
        .credential_key
        .decrypt(&creds_enc)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let creds: serde_json::Value =
        serde_json::from_slice(&creds_bytes).map_err(|e| AppError::Internal(e.to_string()))?;

    // Prefer a freshly refreshed OAuth token over the (possibly expired) stored one.
    let oauth_access_token =
        match crate::oauth_tokens::fresh_access_token(&state.credential_key, user_db, account_id)
            .await
        {
            Ok(Some(token)) => Some(token),
            Ok(None) => creds["oauth_access_token"].as_str().map(|s| s.to_owned()),
            Err(error) if crate::oauth_tokens::is_reauth_required(&error) => {
                return Err(AppError::Unprocessable(
                    "oauth_reauthentication_required".into(),
                ));
            }
            Err(error) => {
                return Err(AppError::BadGateway(format!(
                    "oauth token refresh failed: {error}"
                )));
            }
        };

    let config = mail_sync::provider::ProviderConfig {
        host,
        port: port as u16,
        username: creds["imap_username"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&primary_email)
            .trim()
            .to_ascii_lowercase(),
        password: creds["imap_password"].as_str().unwrap_or("").to_owned(),
        oauth_access_token,
        auth_scheme,
        trusted_cert_der: mail_sync::session::decode_trusted_cert(imap_tls_cert.as_deref()),
        db: Some(user_db.clone()),
        account_id: account_id.to_owned(),
    };
    Ok((
        mail_sync::provider::ProviderKind::parse(&provider_kind),
        config,
    ))
}

async fn fetch_body_on_demand(
    state: &AppState,
    _user_id: &str,
    user_db: &sqlx::SqlitePool,
    message_id: &str,
    account_id: String,
    folder_id: String,
    uid: u32,
) -> Result<(Option<String>, Option<String>), AppError> {
    // The list prefetches details on hover, so a quick sweep over the rows
    // fires one of these per row. Cap concurrent provider logins per account,
    // and once a slot is free re-check the store: another request may have
    // downloaded this very body in the meantime.
    let _permit = state.body_fetch_limiter.acquire(&account_id).await;
    if let Some(stored) = load_stored_body(state, user_db, message_id).await {
        return Ok(stored);
    }

    // Get folder path
    let folder_path: Option<String> =
        sqlx::query_scalar("SELECT full_path FROM folders WHERE id = ?")
            .bind(&folder_id)
            .fetch_optional(user_db)
            .await?;
    let folder_path = folder_path.ok_or(AppError::NotFound)?;

    let (kind, config) = provider_session_config(state, user_db, &account_id).await?;

    // Reuse a recently used session of this account when there is one; a
    // fresh TLS handshake plus LOGIN per message is most of the time a body
    // takes to open.
    let mut prov = state
        .body_fetch_limiter
        .checkout(&account_id, kind, &config)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let result = mail_sync::fetch_body_with_provider(
        prov.as_mut(),
        &folder_path,
        uid,
        state.blob_store.clone(),
        &account_id,
        message_id,
        user_db,
    )
    .await;
    match result {
        Ok(body) => {
            state.body_fetch_limiter.checkin(&account_id, prov);
            Ok(body)
        }
        Err(e) => {
            // The session may be broken; never hand it to the next request.
            crate::body_fetch::close_in_background(prov);
            Err(AppError::Internal(e.to_string()))
        }
    }
}

/// The already downloaded body of a message, if the blob store has one.
///
/// Mirrors the read path in `get_message`; returns `None` when no body row
/// exists or the blob cannot be read, so the caller falls back to the provider.
async fn load_stored_body(
    state: &AppState,
    user_db: &sqlx::SqlitePool,
    message_id: &str,
) -> Option<(Option<String>, Option<String>)> {
    let blob_key: String =
        sqlx::query_scalar("SELECT blob_key FROM message_bodies WHERE message_id = ?")
            .bind(message_id)
            .fetch_optional(user_db)
            .await
            .ok()
            .flatten()?;
    let compressed = state.blob_store.get(&blob_key).await.ok()?;
    let decompressed = mailquill_core::compression::decompress_body(&compressed).ok()?;
    match serde_json::from_slice::<serde_json::Value>(&decompressed) {
        Ok(v) => Some((
            v["html"].as_str().map(|s| s.to_owned()),
            v["text"].as_str().map(|s| s.to_owned()),
        )),
        Err(_) => Some((
            None,
            Some(String::from_utf8_lossy(&decompressed).into_owned()),
        )),
    }
}

/// Look up the account, uid and folder of `message_id` and record the flag
/// change as a pending IMAP operation via [`enqueue_flag_op`]. Unknown
/// messages are ignored.
pub async fn queue_imap_flag(
    state: &AppState,
    user_id: &str,
    db: &sqlx::SqlitePool,
    message_id: &str,
    flag: &str,
    set: bool,
) {
    if let Ok(Some((account_id, uid, folder_path))) = async {
        let r: Result<Option<(String, i64, String)>, sqlx::Error> = sqlx::query_as(
            "SELECT m.account_id, m.uid, f.full_path FROM messages m JOIN folders f ON f.id = m.folder_id WHERE m.id = ?",
        )
        .bind(message_id)
        .fetch_optional(db)
        .await;
        r
    }.await {
        enqueue_flag_op(state, user_id, db, &account_id, uid, &folder_path, flag, set).await;
    }
}

/// Persist a move or permanent delete for the sync task and nudge it.
///
/// Mirrors [`enqueue_flag_op`]: the row in `pending_message_ops` is what makes
/// the action stick. It survives a missing sync task, a restart and a failed
/// or throttled IMAP command, and the task pushes whole folders in one
/// connection instead of logging in once per message. `dest` is a logical
/// destination ("Trash", "Archive") or an explicit folder path; `None` means
/// expunge in place.
pub async fn enqueue_message_op(
    state: &AppState,
    user_id: &str,
    db: &sqlx::SqlitePool,
    account_id: &str,
    uid: u32,
    folder_path: &str,
    dest: Option<&str>,
) {
    let op = if dest.is_some() { "move" } else { "expunge" };
    let stored = sqlx::query(
        "INSERT INTO pending_message_ops (account_id, folder_path, uid, op, dest_folder) VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(account_id, folder_path, uid) DO UPDATE SET op = excluded.op, dest_folder = excluded.dest_folder, attempts = 0",
    )
    .bind(account_id)
    .bind(folder_path)
    .bind(i64::from(uid))
    .bind(op)
    .bind(dest)
    .execute(db)
    .await;
    if let Err(error) = stored {
        tracing::warn!("pending message op not stored: server copy may stay: {error}");
    }
    state
        .sync_manager
        .queue_message_op_flush(user_id.to_owned(), account_id)
        .await;
}

/// Record a flag change as pending and nudge the account's sync task to push it.
///
/// The row in `pending_flag_ops` is what makes the change survive: the nudge is
/// best-effort (no sync task, full channel, failed IMAP command), and until the
/// server confirms the flag, the pending row also stops the next flag
/// reconciliation from copying the server's stale value back over the local one.
pub async fn enqueue_flag_op(
    state: &AppState,
    user_id: &str,
    db: &sqlx::SqlitePool,
    account_id: &str,
    uid: i64,
    folder_path: &str,
    flag: &str,
    set: bool,
) {
    let stored = sqlx::query(
        "INSERT INTO pending_flag_ops (account_id, folder_path, uid, flag, value) VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(account_id, folder_path, uid, flag) DO UPDATE SET value = excluded.value, attempts = 0",
    )
    .bind(account_id)
    .bind(folder_path)
    .bind(uid)
    .bind(flag)
    .bind(set)
    .execute(db)
    .await;
    if let Err(error) = stored {
        tracing::warn!("pending flag op not stored: message flag may revert: {error}");
    }
    state
        .sync_manager
        .queue_flag_flush(user_id.to_owned(), account_id)
        .await;
}

#[cfg(test)]
pub(crate) mod delete_tests {
    use super::hide_deleted_message;

    /// A migrated in-memory mail database with three accounts: `oauth` (Gmail
    /// over OAuth), `password` (Gmail over plain IMAP) and `other` (another
    /// provider). Each has the folders INBOX, Archive and Trash and the same
    /// mail: `one` and `two` in INBOX and Archive, plus a `two` in Trash.
    /// Message ids read `<account>/<folder>/<name>`.
    pub(crate) async fn db_with_copies() -> sqlx::SqlitePool {
        // One connection: every pooled connection would otherwise open its
        // own empty in-memory database.
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        db::migrations::run_mail_migrations(&db).await.unwrap();
        for (account, kind, host) in [
            ("oauth", "gmail_imap", "imap.gmail.com"),
            ("password", "imap", "imap.gmail.com"),
            ("other", "imap", "imap.example.org"),
        ] {
            sqlx::query(
                "INSERT INTO email_accounts
                 (id, display_name, primary_email, imap_host, imap_port, imap_auth_scheme,
                  smtp_host, smtp_port, smtp_auth_scheme, credentials_encrypted, provider_kind)
                 VALUES (?, 'A', 'a@example.org', ?, 993, 'plain', 'smtp', 465, 'plain', X'00', ?)",
            )
            .bind(account)
            .bind(host)
            .bind(kind)
            .execute(&db)
            .await
            .unwrap();
            for folder in ["INBOX", "Archive", "Trash"] {
                sqlx::query("INSERT INTO folders (id, account_id, name, full_path, folder_type) VALUES (?, ?, ?, ?, ?)")
                    .bind(format!("{account}/{folder}"))
                    .bind(account)
                    .bind(folder)
                    .bind(folder)
                    .bind(folder.to_uppercase())
                    .execute(&db)
                    .await
                    .unwrap();
            }
            for (folder, uid, name) in [
                ("INBOX", 1, "one"),
                ("INBOX", 2, "two"),
                ("Archive", 11, "one"),
                ("Archive", 12, "two"),
                ("Trash", 22, "two"),
            ] {
                sqlx::query(
                    "INSERT INTO messages (id, account_id, folder_id, uid, message_id_header, subject, snippet, from_addr, to_addrs, internal_date)
                     VALUES (?, ?, ?, ?, ?, '', '', '', '', '2026-01-01T00:00:00Z')",
                )
                .bind(format!("{account}/{folder}/{name}"))
                .bind(account)
                .bind(format!("{account}/{folder}"))
                .bind(uid)
                .bind(format!("<{name}@example.org>"))
                .execute(&db)
                .await
                .unwrap();
            }
        }
        db
    }

    /// Ids of all hidden rows, sorted.
    pub(crate) async fn hidden(db: &sqlx::SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT id FROM messages WHERE is_deleted = 1 ORDER BY id")
            .fetch_all(db)
            .await
            .unwrap()
    }

    async fn delete(db: &sqlx::SqlitePool, id: &str) -> Vec<(String, i64)> {
        hide_deleted_message(db, id)
            .await
            .unwrap()
            .into_iter()
            .map(|row| (row.folder_path, row.uid))
            .collect()
    }

    #[tokio::test]
    async fn deleting_gmail_mail_from_the_inbox_also_removes_it_from_the_archive() {
        for account in ["oauth", "password"] {
            let db = db_with_copies().await;

            let queued = delete(&db, &format!("{account}/INBOX/one")).await;

            assert_eq!(queued, [("INBOX".to_owned(), 1), ("Archive".to_owned(), 11)]);
            assert_eq!(
                hidden(&db).await,
                [format!("{account}/Archive/one"), format!("{account}/INBOX/one")],
                "other mail and other accounts stay"
            );
        }
    }

    #[tokio::test]
    async fn deleting_mail_elsewhere_leaves_the_separate_archive_message() {
        let db = db_with_copies().await;

        let queued = delete(&db, "other/INBOX/one").await;

        assert_eq!(queued, [("INBOX".to_owned(), 1)]);
        assert_eq!(hidden(&db).await, ["other/INBOX/one"]);
    }

    #[tokio::test]
    async fn the_trash_and_the_mailbox_are_deleted_from_separately() {
        let db = db_with_copies().await;
        assert_eq!(delete(&db, "oauth/Trash/two").await, [("Trash".to_owned(), 22)]);
        assert_eq!(hidden(&db).await, ["oauth/Trash/two"]);

        let db = db_with_copies().await;
        delete(&db, "oauth/INBOX/two").await;
        assert_eq!(hidden(&db).await, ["oauth/Archive/two", "oauth/INBOX/two"]);
    }

    #[tokio::test]
    async fn mail_without_a_message_id_has_no_copies() {
        for header in [None, Some("")] {
            let db = db_with_copies().await;
            sqlx::query("UPDATE messages SET message_id_header = ?")
                .bind(header)
                .execute(&db)
                .await
                .unwrap();
            assert_eq!(delete(&db, "oauth/INBOX/one").await, [("INBOX".to_owned(), 1)]);
            assert_eq!(hidden(&db).await, ["oauth/INBOX/one"]);
        }
    }

    #[tokio::test]
    async fn an_unknown_message_hides_nothing() {
        let db = db_with_copies().await;
        assert!(delete(&db, "missing").await.is_empty());
        assert!(hidden(&db).await.is_empty());
    }
}
