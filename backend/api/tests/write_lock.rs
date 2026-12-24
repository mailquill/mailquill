//! Regression tests for "database is locked": user actions have to wait for a
//! writer on another connection, such as a sync cycle, instead of failing.
//!
//! SQLite's busy timeout does not cover a transaction that reads first and
//! writes later. These tests need a database file, because connections to an
//! in-memory database do not compete for the write lock.

use api::{
    middleware::UserId,
    passwords::reset_password,
    routes::{mailbox::bulk_action, messages::delete_message},
    state::AppState,
};
use axum::{
    extract::{Path, State},
    Extension, Json,
};
use db::{
    migrations::{connect_options, run_app_migrations},
    pool::UserDbPool,
};
use sqlx::SqlitePool;
use std::{
    future::Future,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

const USER: &str = "user-1";
const MESSAGES: i64 = 40;

/// A data directory that is removed when the test ends.
struct DataDir(PathBuf);

impl DataDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("mailquill-lock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for DataDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Application state on real database files. The user has one account with
/// [`MESSAGES`] mails in the inbox, `m1` onwards.
async fn state(dir: &DataDir) -> (AppState, SqlitePool) {
    let app_db =
        SqlitePool::connect_with(connect_options(dir.0.join("app.db")).create_if_missing(true))
            .await
            .unwrap();
    run_app_migrations(&app_db).await.unwrap();

    let user_db_pool = UserDbPool::new(&dir.0);
    let mail_db = user_db_pool.get(USER).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO email_accounts
         (id, display_name, primary_email, imap_host, imap_port, imap_auth_scheme,
          smtp_host, smtp_port, smtp_auth_scheme, credentials_encrypted)
         VALUES ('a', 'A', 'a@example.org', 'imap.example.org', 993, 'plain',
                 'smtp.example.org', 465, 'plain', X'00');
         INSERT INTO folders (id, account_id, name, full_path, folder_type)
         VALUES ('inbox', 'a', 'INBOX', 'INBOX', 'INBOX');",
    )
    .execute(&mail_db)
    .await
    .unwrap();
    sqlx::query(
        "WITH RECURSIVE n(uid) AS (SELECT 1 UNION ALL SELECT uid + 1 FROM n WHERE uid < ?)
         INSERT INTO messages (id, account_id, folder_id, uid, message_id_header, subject, snippet, from_addr, to_addrs, internal_date)
         SELECT 'm' || uid, 'a', 'inbox', uid, '<' || uid || '@example.org>', '', '', '', '', '2026-01-01T00:00:00Z' FROM n",
    )
    .bind(MESSAGES)
    .execute(&mail_db)
    .await
    .unwrap();

    let state = AppState {
        app_db,
        user_db_pool,
        blob_store: Arc::new(mailquill_core::blob::LocalBlobStore::new(
            dir.0.join("blobs"),
        )),
        sync_manager: Arc::new(mail_sync::manager::SyncManager::new()),
        contact_sync_manager: Arc::new(contact_sync::ContactSyncManager::new()),
        credential_key: Arc::new(mailquill_core::crypto::CredentialKey([0; 32])),
        jwt_key: Arc::new(mailquill_core::jwt::JwtKey::from_secret(b"test")),
        vapid: None,
        web_push_client: None,
        events: tokio::sync::broadcast::channel(1).0,
        body_fetch_limiter: Arc::default(),
        login_limiter: Arc::default(),
        secure_cookies: false,
        remote_image_proxy_enabled: false,
        registration_enabled: false,
    };
    (state, mail_db)
}

/// Run `action` while another connection holds the write lock, and release the
/// lock a moment later. `join!` polls `action` first, so the moment starts only
/// once `action` waits for the database.
async fn during_a_write<T>(db: &SqlitePool, action: impl Future<Output = T>) -> T {
    let writer = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let release = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        writer.commit().await.unwrap();
    };
    tokio::join!(action, release).0
}

async fn delete(state: AppState, id: String) -> Result<(), String> {
    delete_message(State(state), Extension(UserId(USER.into())), Path(id))
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Number of hidden messages and of moves waiting for the server.
async fn deleted(db: &SqlitePool) -> (i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM messages WHERE is_deleted = 1),
                (SELECT COUNT(*) FROM pending_message_ops WHERE op = 'move')",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_delete_waits_for_another_writer() {
    let dir = DataDir::new();
    let (state, db) = state(&dir).await;

    let result = during_a_write(&db, delete(state, "m1".into())).await;

    assert_eq!(result, Ok(()));
    assert_eq!(deleted(&db).await, (1, 1));
}

/// Many single deletes at once while a sync commits one chunk after another.
/// The commits also make snapshots stale, which SQLite reports as code 517.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_burst_of_deletes_during_a_sync_loses_none() {
    let dir = DataDir::new();
    let (state, db) = state(&dir).await;
    let done = Arc::new(AtomicBool::new(false));
    let sync = tokio::spawn({
        let (db, done) = (db.clone(), done.clone());
        async move {
            while !done.load(Ordering::Relaxed) {
                let mut tx = db.begin().await.unwrap();
                sqlx::query("UPDATE folders SET unread_count = unread_count + 1")
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
                tx.commit().await.unwrap();
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
    });

    let deletes: Vec<_> = (1..=MESSAGES)
        .map(|n| tokio::spawn(delete(state.clone(), format!("m{n}"))))
        .collect();
    let mut errors = Vec::new();
    for task in deletes {
        errors.extend(task.await.unwrap().err());
    }
    done.store(true, Ordering::Relaxed);
    sync.await.unwrap();

    assert_eq!(errors, Vec::<String>::new());
    assert_eq!(deleted(&db).await, (MESSAGES, MESSAGES));
}

#[tokio::test]
async fn a_bulk_delete_waits_for_another_writer() {
    let dir = DataDir::new();
    let (state, db) = state(&dir).await;
    let request =
        serde_json::from_value(serde_json::json!({ "action": "delete", "view": "inbox" })).unwrap();

    let result = during_a_write(
        &db,
        bulk_action(State(state), Extension(UserId(USER.into())), Json(request)),
    )
    .await;

    assert_eq!(result.err().map(|error| error.to_string()), None);
    assert_eq!(deleted(&db).await, (MESSAGES, MESSAGES));
}

#[tokio::test]
async fn a_password_reset_waits_for_another_writer() {
    let dir = DataDir::new();
    let (state, _) = state(&dir).await;
    let db = state.app_db;
    sqlx::query(
        "INSERT INTO users (id, email, password_hash) VALUES (?, 'user@example.org', 'old')",
    )
    .bind(USER)
    .execute(&db)
    .await
    .unwrap();

    let result = during_a_write(&db, reset_password(&db, "user@example.org", "new-password")).await;

    assert_eq!(result.err().map(|error| error.to_string()), None);
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM users")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_ne!(hash, "old");
}
