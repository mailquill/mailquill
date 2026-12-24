# SQLite Databases

Mailquill stores structured data in SQLite. There are **two separate database
schemas**, kept in separate files so that one user's mail data is physically
isolated from every other user's.

For where these files live on disk, see [filesystem-layout.md](filesystem-layout.md).
The database files are not encrypted by the application — protect them at rest
with volume-level encryption (LUKS/dm-crypt, gocryptfs, or an encrypted cloud
volume). IMAP/SMTP credentials inside `mail.db` are encrypted with
`CREDENTIAL_ENCRYPTION_KEY`.

## Connection configuration (WAL)

All connections open with the same WAL configuration
([backend/db/src/migrations.rs](../backend/db/src/migrations.rs#L11)), which
produces the `-wal` and `-shm` sidecar files next to each `.db`:

```
PRAGMA journal_mode=WAL;
PRAGMA synchronous=NORMAL;
PRAGMA cache_size=-65536;     # 64 MiB page cache
PRAGMA mmap_size=268435456;   # 256 MiB mmap
PRAGMA temp_store=MEMORY;
PRAGMA foreign_keys=ON;
PRAGMA busy_timeout=30000;    # wait for another writer instead of failing
```

The busy timeout does not cover a transaction that reads first and writes
later: SQLite fails its first write with "database is locked" at once when
another connection is writing or has written since the read. Start such a
transaction with `begin_with("BEGIN IMMEDIATE")`.

## `app.db` — global database

One file at `<data_dir>/app.db`, opened at startup
([backend/api/src/main.rs](../backend/api/src/main.rs#L231)). Holds
cross-user, account-level state. Migrations:
[backend/db/migrations/app/](../backend/db/migrations/app/).

| Table | Purpose |
|-------|---------|
| `users` | account records (id, email, password hash) |
| `refresh_tokens` | issued JWT refresh tokens, with grace-window support |
| `push_subscriptions` | Web Push (VAPID) browser subscriptions |
| `user_settings` | per-user preferences |
| `image_sender_allowlist` | senders allowed to load remote images |

The `id` in `users` is a 16-byte random value rendered as 32 lowercase hex
characters. **That hex string is the `<user_id>` used as the `users/` directory
name** for per-user databases and blobs.

## `mail.db` — per-user database

One file per user at `<data_dir>/users/<user_id>/mail.db`. Pools are opened
on demand and cached in an LRU
([backend/db/src/pool.rs](../backend/db/src/pool.rs)): at most 32 user pools are
kept open at once, and a pool idle for more than 600 s is evicted and reopened
on next use. Migrations:
[backend/db/migrations/mail/](../backend/db/migrations/mail/).

| Table / object | Purpose |
|----------------|---------|
| `email_accounts` | IMAP/SMTP accounts (encrypted credentials live here) |
| `account_aliases` | send-from aliases per account |
| `folders` | synced IMAP folders, their sync settings, the trigger-maintained `unread_count` / `live_message_count` the list totals and sidebar badges read, and the server snapshot of the last complete sync (`synced_modseq`, `synced_uidnext`, `synced_exists`; see [mail-sync.md](mail-sync.md)) |
| `messages` | message metadata (headers, flags, thread keys). `internal_date` is always UTC in the form `2026-11-16T18:53:00+00:00`: the lists sort and page on it as text, so a row with another offset would sort out of place |
| `pending_flag_ops` | outbox of read/flagged changes not yet confirmed by the server; protects them from being reverted by the next flag reconciliation (see [mail-sync.md](mail-sync.md)) |
| `local_drafts` | recipient and attachment JSON of drafts composed locally (the draft itself is a `messages` row with `is_local_draft = 1`) |
| `message_bodies` | pointer (`blob_key`) + sizes for each body in the blob store |
| `attachments` | attachment metadata + blob pointers |
| `remote_message_ids` | provider/UID ↔ local id mapping for sync |
| `messages_fts`, `messages_vocab` | FTS5 full-text search index over subject, sender and body (written by the sync) + its vocabulary for typo correction |
| `messages_addr_fts`, `messages_subject_tri` | FTS5 search indexes over the To/Cc headers (word prefixes) and the subject (trigram, for substring matches); external-content tables over `messages`, kept current by triggers |
| `phishing_analysis` | cached phishing verdicts per message |
| `phishing_trusted_senders` | sender domains the user marked "not spam"; analyses short-circuit on them |
| `pgp_keys`, `contact_keys` | PGP key material |
| `contacts`, `contact_accounts`, `contact_books`, `contact_groups`, `contact_group_members` | contacts (CardDAV) |
| `calendars`, `calendar_accounts`, `calendar_events`, `meeting_invitations` | calendar (CalDAV) |
| `inbox_rules` | server-side / Sieve-style rules |
| `user_brand_entries` | user-defined brand entries for phishing checks |

Message *content* is **not** stored in these tables — only metadata and a blob
key. The bytes live in the [blob store](blob-store.md).
