//! Regression tests for "database is locked": linking contact sources has to
//! wait for a writer on another connection, such as the mail sync, instead of
//! failing. SQLite's busy timeout does not cover a transaction that reads first
//! and writes later.

use contact_sync::{
    repository::{link_legacy_source, reconcile_mailbox_source, MailboxSource},
    ContactProvider,
};
use sqlx::SqlitePool;
use std::{future::Future, path::PathBuf, time::Duration};

/// A mail database file with one account, removed when the test ends.
/// Connections to an in-memory database do not compete for the write lock.
struct MailDb {
    dir: PathBuf,
    pool: SqlitePool,
}

impl MailDb {
    async fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("mailquill-lock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let options = db::migrations::connect_options(dir.join("mail.db")).create_if_missing(true);
        let pool = SqlitePool::connect_with(options).await.unwrap();
        db::migrations::run_mail_migrations(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO email_accounts
             (id, display_name, primary_email, imap_host, imap_port, imap_auth_scheme,
              smtp_host, smtp_port, smtp_auth_scheme, credentials_encrypted)
             VALUES ('mailbox', 'Mailbox', 'owner@example.com', 'imap.example.com', 993,
                     'plain', 'smtp.example.com', 465, 'plain', X'00')",
        )
        .execute(&pool)
        .await
        .unwrap();
        Self { dir, pool }
    }

    /// Run `action` while another connection holds the write lock, and release
    /// the lock a moment later. `join!` polls `action` first, so the moment
    /// starts only once `action` waits for the database.
    async fn during_a_write<T>(&self, action: impl Future<Output = T>) -> T {
        let writer = self.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let release = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            writer.commit().await.unwrap();
        };
        tokio::join!(action, release).0
    }

    /// Id of the contact source linked to the account.
    async fn linked_source(&self) -> String {
        sqlx::query_scalar("SELECT id FROM contact_accounts WHERE email_account_id = 'mailbox'")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

impl Drop for MailDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn reconciling_a_mailbox_source_waits_for_another_writer() {
    let db = MailDb::new().await;
    let source = MailboxSource {
        email_account_id: "mailbox".into(),
        display_name: "Mailbox contacts".into(),
        provider: ContactProvider::Google,
        base_url: None,
        enabled: true,
        capability_state: "pending".into(),
        capability_reason: None,
    };

    let id = db
        .during_a_write(reconcile_mailbox_source(&db.pool, &source))
        .await
        .expect("waits instead of failing");

    assert_eq!(db.linked_source().await, id);
}

#[tokio::test]
async fn linking_a_legacy_source_waits_for_another_writer() {
    let db = MailDb::new().await;
    sqlx::query(
        "INSERT INTO contact_accounts (id, display_name, type, auth_scheme, credentials_encrypted)
         VALUES ('legacy', 'Legacy', 'google', 'oauth2', X'01')",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let linked = db
        .during_a_write(link_legacy_source(&db.pool, "legacy", "mailbox"))
        .await
        .expect("waits instead of failing");

    assert!(linked);
    assert_eq!(db.linked_source().await, "legacy");
}
