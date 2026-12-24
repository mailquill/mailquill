# Mail Sync

How mail reaches the local database, how local actions reach the mail
server, and how the web client learns about either. Code: `backend/mail-sync`
(sync task, providers), `backend/api/src/routes/messages.rs`, `threads.rs`,
`mailbox.rs` (local actions), `backend/api/src/sync_impl.rs` (events),
`frontend/src/shared/hooks/useMailNotifications.ts` and
`frontend/src/shared/lib/mailListCache.ts` (client side).

## One task per account

`SyncManager::start_account` spawns a Tokio task per mail account. The task
owns a bounded command channel (32 slots) and runs `run_sync_task_with_context`:

1. an initial full cycle,
2. a periodic ticker at the account's `sync_interval_secs` (missed ticks are
   not replayed; one poll after the next full interval is enough),
3. in `idle` sync mode an IMAP IDLE child on INBOX that requests a poll on
   server activity and reconnects with exponential backoff.

Each loop iteration waits for one wake-up (tick or command), then drains
everything already queued behind it. Queued provider commands run first, then
at most one sync cycle. Any number of poll requests (IDLE pokes, moves,
manual refreshes) collapse into that single cycle.

## A sync cycle

`do_sync` marks the account `syncing`, publishes the status, and runs
`sync_account` under a 30-minute ceiling (a hung connection must not block
the task forever; every chunk commits, so the next cycle resumes).

IMAP has no timeouts of its own, so the session adds them
(`session.rs`):

- opening a session (TCP connect, TLS handshake, greeting, login) fails
  after `CONNECT_TIMEOUT` (30 s);
- every stream is a `TimedStream`: a read or write that makes no progress
  for `COMMAND_STALL_TIMEOUT` (120 s) fails with `TimedOut`. This bounds
  silence, not duration, so a large fetch that keeps delivering is never cut
  off;
- the socket has TCP keepalive (first probe after 60 s of silence), so a
  peer that vanished is noticed even while nothing is being read;
- the IDLE connection's stream tolerates silence for a whole wait, and the
  commands around the wait (`SELECT`, `IDLE`, `DONE`) are bounded by
  `COMMAND_STALL_TIMEOUT` each. `DONE` is thereby the liveness check after
  every wait.

A timeout is an ordinary error: the cycle ends as `error` and the next one
opens a new connection; the IDLE task reconnects with backoff.

`sync_account`:

- pushes pending flag changes and pending moves/expunges first (see below),
  so the reconciliation that follows cannot revert them;
- lists folders, upserts them into `folders` (new folders get the provider's
  default `sync_enabled`), and drops folders the server no longer lists
  unless they still hold local messages;
- runs a cheap status pre-pass over the enabled folders to get a stable
  progress denominator (`total`), publishes `synced / total`. On an IMAP
  server with CONDSTORE this is one `STATUS` per folder, and its answer is
  the folder's snapshot for this cycle (see "Skipping unchanged folders");
- syncs enabled folders in priority order (INBOX, Drafts, Sent, Archive,
  custom, Spam, Trash).

`sync_folder` for one folder:

- returns at once, without a single command, when the folder's snapshot
  equals the one stored at its last complete sync;
- SELECTs the folder; a changed UIDVALIDITY purges and re-syncs it;
- reconciles flags of already stored messages (`reconcile_folder_flags`);
- asks for the highest UID and backfills new UIDs in chunks (500 for IMAP,
  200 for the Gmail API), headers only in `lazy` body mode, full messages in
  `full` mode;
- persists each chunk in 100-row write transactions so API writes are never
  blocked for long, re-applies pending local flags on the rewritten rows,
  updates `folders.last_uid` and the unread counter, and publishes progress;
- sends new-message notifications for mail that arrived after the initial
  backfill and is not in Spam, Trash, Sent or Drafts;
- stores the cycle's snapshot with the folder once all of the above
  succeeded.

Threading (`assign_thread_id`) attaches a message to an existing conversation
when its In-Reply-To or References name a stored Message-ID. Only the IDs a
chunk actually refers to are looked up (`referenced_threads`).

### Skipping unchanged folders

A server that advertises CONDSTORE (RFC 7162) keeps a modification sequence
per mailbox. `folder_snapshot` reads UIDVALIDITY, UIDNEXT, MESSAGES and
HIGHESTMODSEQ with one `STATUS`, and `sync_folder` compares that snapshot
with `folders.uidvalidity` / `synced_uidnext` / `synced_exists` /
`synced_modseq`:

- equal: no message arrived (UIDNEXT), none was expunged (MESSAGES) and no
  flag changed (HIGHESTMODSEQ). The folder is skipped.
- different, but `nothing_expunged_between` holds (the message count grew by
  exactly the number of UIDs handed out): the flags come from `UID FETCH
  1:<last_uid> (UID FLAGS) (CHANGEDSINCE <synced_modseq>)`, which lists only
  the messages that changed.
- anything else, including a first sync and a rejected `CHANGEDSINCE`: the
  whole-folder reconciliation below, which also finds expunged messages.

The snapshot is taken before the folder is synced, so a change that arrives
during the sync makes the next snapshot differ. It is not stored while the
folder has rows in `pending_flag_ops`: the reconciliation kept the local
value for those messages, and the folder must be read again. `STATUS` for
the mailbox the session has selected is preceded by a `NOOP`, because a
server answers it from the session's own, possibly stale view.

Servers without CONDSTORE, mailboxes that report `HIGHESTMODSEQ 0`, and the
API providers have no snapshot and take the whole-folder path every cycle.
The first connection of each account logs `imap capabilities: account=…
condstore=… qresync=…`. QRESYNC is not used.

### Flag reconciliation

Header backfill only covers new UIDs, so read/flagged/deleted changes made
elsewhere have to be pulled explicitly:

- IMAP providers answer `search_flags` with four `UID SEARCH` queries (ALL,
  UNSEEN, FLAGGED, DELETED). Round trips stay constant in the folder size,
  and the ALL set is authoritative for which UIDs still exist, so UIDs that
  vanished are marked `is_deleted` locally (expunge detection).
- If the search fails or the provider cannot answer it (API providers), the
  chunked path fetches FLAGS for 1000 UIDs at a time.
- `apply_flag_reconciliation` copies server flags onto stored rows, never
  un-deletes a locally deleted row (`is_deleted = MAX(...)`), and keeps the
  local value of any flag that has a pending push (read per chunk, after the
  server fetch).

### Pending flag ops

Marking a message read or flagged must survive a missing sync task, a
process restart, or a failed IMAP command, and must not be reverted by the
next reconciliation. The API therefore writes a row to `pending_flag_ops`
*before* flipping the local flag, then nudges the task with `FlushFlags`.
Rows are deleted once the server accepts the flag; a flag the server keeps
rejecting is dropped after 10 attempts.

### Pending message ops

Moves and permanent deletes get the same treatment in `pending_message_ops`
(one row per message: `move` with a destination, or `expunge`). The API
writes the row, hides the local row (`is_deleted = 1`) and nudges the task
with `FlushMessageOps`. The task drains the table in order, grouping
consecutive rows with the same folder, operation and destination into one
provider call (`move_messages` / `delete_permanently_many`, at most 200 uids;
IMAP sends a single `UID MOVE` or `UID STORE` + `EXPUNGE` over the set, the
API providers loop on one connection). Logical destinations ("Trash",
"Archive") resolve to the account's folder of that type at flush time. A
rejected batch is retried uid by uid so one bad uid cannot block the rest;
a row still failing after 10 attempts is dropped and its message un-hidden,
so the user sees that the action did not happen, and its folder's snapshot is
cleared so the next cycle compares the whole folder. The table is also drained at
the start of every sync cycle, which covers a lost nudge or a restart.

## Local actions

Delete, archive, move and not-spam write the pending op first, then hide the
local row, then nudge the task. Nudging never blocks the HTTP handler: a full
channel hands the send to a background task. The list therefore stays
consistent immediately, and the server-side change lands when the task
flushes the outbox. Messages already in Trash (by folder type) are expunged
instead of moved. Bulk actions (`/mailbox/bulk`) insert the outbox rows and
apply the UPDATE in one transaction, then nudge once per affected account.

On Gmail accounts (`gmail_imap`, `gmail_api`, or plain IMAP on
`imap.gmail.com`) a delete also covers the message's live copies in the
account's other folders, matched by Message-ID (`delete_scope_sql`). Gmail
keeps one message and lists it per label and in "All Mail", which is synced as
the archive, so a deleted inbox mail would otherwise stay in the archive view
until the next sync of All Mail, or for good if that folder is no longer
synced. Each copy gets its own pending op; one whose message has already left
its folder counts as done. Trash is separate in both directions: expunging
from it touches no other folder. On other providers each folder holds its own
message and deleting a single message removes only that one, while deleting a
conversation covers its copies on every provider.

Read and flagged changes apply to every stored copy of the message (same
Message-ID in another folder of the account, e.g. INBOX and Archive), each
with its own pending flag op, so the copies never disagree.

## Status and events

`SyncManager` keeps an in-memory `SyncStatus` per account (`state`,
`last_synced_at`, `error`, `synced`, `total`). It is pushed to open clients
over SSE (`/api/events`, event `sync`) when a cycle starts or ends and after
every persisted chunk; new mail is announced as event `message`. The
`GET /accounts/{id}/sync-status` endpoint derives `synced`/`total` from the
database so a reconnecting client gets consistent numbers.

States: `idle`, `syncing`, `error` (message in `error`), `reauth_required`
(OAuth token rejected; the task skips cycles until the account is
reconnected).

## Client side

The web client holds one SSE connection (`useMailNotifications`) and feeds
it into TanStack Query:

- `sync` events update `['sync-status', accountId]` directly. A state change
  schedules a list refresh; progress-only events are throttled to one refresh
  per 3 s, because every refresh refetches each loaded page of the open
  infinite list.
- `message` and successful `send` events schedule a refresh too. The
  scheduler (`mailRefreshScheduler`) debounces for 500 ms but never waits
  longer than 2 s under a steady stream of events.
- After a reconnect the lists and sync states are refetched once; the stream
  has no replay.

List actions are optimistic (`mailListCache.ts`): rows and sidebar badges
change immediately, a failed request restores the snapshot and shows a toast,
and `onSettled` refetches the lists. Badges only move for changes the backend
confirms synchronously (unread counts are kept exact by database triggers on
`messages`); a destination count such as Trash rises with the next sync.

## On-demand bodies

In `lazy` body mode only headers are stored. Opening a message fetches its
body from the provider (`fetch_body_on_demand`), stores it in the blob store,
indexes it for search and runs the phishing analysis. The list prefetches the
newest message on load and a hovered row after 150 ms of hover intent.
`BodyFetchLimiter` caps concurrent downloads at two per account and keeps
successful sessions for 60 s so consecutive bodies reuse one connection.

## Search

A search is answered in two parts that the client fires together.

`GET /api/search` reads the local indexes only (`messages_fts` for subject,
sender and downloaded bodies, `messages_addr_fts` for recipients,
`messages_subject_tri` for subject substrings) and never scans `messages`.
Every term of the query must match; typo correction applies only to a term
that matches nothing as typed.

`GET /api/search/remote` covers what the local index cannot know: in `lazy`
body mode, the bodies that were never downloaded. Each IMAP account runs
`UID SEARCH TEXT` in its synced, non-empty folders (largest first, at most
25), the uids are mapped back to local rows, the structured filters are
applied in SQL, and messages the local search already returns are left out.
Accounts are searched concurrently on sessions from `BodyFetchLimiter`, so
they share the per-account connection cap with body downloads. A pooled
session the server has closed is detected and the search retried once on a
new connection; an account that still fails or exceeds 25 s is counted in
`failed_accounts` without failing the request. API providers (Gmail API,
Graph) have no server-side search here and are skipped.
