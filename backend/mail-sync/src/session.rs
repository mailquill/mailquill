use async_imap::{error::Error as ImapError, Authenticator, Session};
use base64::Engine;
use futures::TryStreamExt;
use mailquill_core::header::decode_header_words;
use rustls::pki_types::ServerName;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

/// An authenticated IMAP session over implicit TLS, failing instead of
/// waiting forever when the server falls silent.
pub type ImapSession = Session<TimedStream<TlsStream<TcpStream>>>;

/// Ceiling for opening a session: TCP connect, TLS handshake, the server
/// greeting and the login together.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a session may wait for the next bytes of a response, or for the
/// server to accept bytes of a command. This bounds silence, not the duration
/// of a command: a large fetch that keeps delivering data is never cut off.
pub const COMMAND_STALL_TIMEOUT: Duration = Duration::from_secs(120);

/// A stream that turns a stalled read or write into an
/// [`io::ErrorKind::TimedOut`] error.
///
/// IMAP has no timeouts of its own, and a connection whose peer vanished
/// without closing it (NAT entry dropped, server hung) never becomes readable
/// again: the read would wait until the caller gives up, which for a sync
/// cycle is 30 minutes and for the IDLE connection never.
///
/// The read clock starts when a read first has to wait and stops when data
/// arrives. Writing restarts it, so each command gets a full window for its
/// response even if an earlier, abandoned read left the clock running.
pub struct TimedStream<S> {
    inner: S,
    stall_timeout: Duration,
    read_deadline: Option<Pin<Box<tokio::time::Sleep>>>,
    write_deadline: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<S> TimedStream<S> {
    /// Wrap `inner`; a read or write that makes no progress for
    /// `stall_timeout` fails.
    pub fn new(inner: S, stall_timeout: Duration) -> Self {
        Self {
            inner,
            stall_timeout,
            read_deadline: None,
            write_deadline: None,
        }
    }
}

impl<S> std::fmt::Debug for TimedStream<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TimedStream")
            .field("stall_timeout", &self.stall_timeout)
            .finish_non_exhaustive()
    }
}

/// Poll `deadline`, arming it first if it is not running. `Ready` means the
/// operation it guards has stalled for the whole timeout.
fn poll_stall(
    deadline: &mut Option<Pin<Box<tokio::time::Sleep>>>,
    timeout: Duration,
    direction: &str,
    cx: &mut Context<'_>,
) -> Poll<io::Error> {
    let sleep = deadline.get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
    match sleep.as_mut().poll(cx) {
        Poll::Ready(()) => {
            *deadline = None;
            Poll::Ready(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "IMAP connection stalled: no {direction} progress for {} s",
                    timeout.as_secs()
                ),
            ))
        }
        Poll::Pending => Poll::Pending,
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for TimedStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(result) => {
                this.read_deadline = None;
                Poll::Ready(result)
            }
            Poll::Pending => {
                poll_stall(&mut this.read_deadline, this.stall_timeout, "read", cx).map(Err)
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> TimedStream<S> {
    fn guard_write<T>(
        &mut self,
        cx: &mut Context<'_>,
        result: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        match result {
            Poll::Ready(result) => {
                self.write_deadline = None;
                // A command is going out: its response gets a fresh window.
                self.read_deadline = None;
                Poll::Ready(result)
            }
            Poll::Pending => {
                poll_stall(&mut self.write_deadline, self.stall_timeout, "write", cx).map(Err)
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for TimedStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_write(cx, buf);
        this.guard_write(cx, result)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_flush(cx);
        this.guard_write(cx, result)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_shutdown(cx);
        this.guard_write(cx, result)
    }
}

/// One selectable folder (or label) as reported by the provider.
#[derive(Debug)]
pub struct FolderInfo {
    /// Display name.
    pub name: String,
    /// Provider-native path/id used to address the folder on every call.
    pub full_path: String,
    /// Normalized role: INBOX, SENT, DRAFTS, ARCHIVE, SPAM, TRASH or CUSTOM.
    pub folder_type: String,
}

/// Envelope, flags and optionally the body of one fetched message, as the
/// sync pipeline persists it.
#[derive(Debug, Default)]
pub struct FetchedMessage {
    /// Provider-native uid within its folder.
    pub uid: u32,
    /// Provider-native message id correlated during fetch. Gmail-over-IMAP
    /// supplies X-GM-MSGID here so the sync chunk can persist it atomically
    /// with the message instead of opening a separate SQLite transaction.
    pub remote_id: Option<String>,
    /// `Message-ID` header, as sent (with angle brackets).
    pub message_id: Option<String>,
    /// `In-Reply-To` header, as sent.
    pub in_reply_to: Option<String>,
    /// `References` header, as sent.
    pub references: Option<String>,
    /// `List-Id` header, as sent.
    pub list_id: Option<String>,
    /// Subject with RFC 2047 encoded words decoded; empty if absent.
    pub subject: String,
    /// First `From` address formatted as `Name <addr>` or `addr`.
    pub from_addr: String,
    /// Comma-separated formatted `To` addresses.
    pub to_addrs: String,
    /// Comma-separated formatted `Cc` addresses.
    pub cc_addrs: String,
    /// Raw `Date` header, if present.
    pub date: Option<String>,
    /// Server receive time as RFC 3339; falls back to now when unavailable.
    pub internal_date: String,
    /// `\Seen` flag set on the server.
    pub is_seen: bool,
    /// `\Flagged` flag set on the server.
    pub is_flagged: bool,
    /// Server has the `\Deleted` flag set (awaiting EXPUNGE) — import as hidden
    /// so a message moved-by-copy doesn't linger as a live duplicate.
    pub is_deleted: bool,
    /// Full RFC 822 message on a full fetch; only the raw header block on a
    /// header fetch (so phishing analysis can still inspect it).
    pub body: Option<Vec<u8>>,
}

/// Failure while connecting to or talking to an IMAP server.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// Protocol-level error reported by `async-imap`.
    #[error("IMAP error: {0}")]
    Imap(#[from] ImapError),
    /// TLS setup failed (bad server name, handshake, certificate).
    #[error("TLS error: {0}")]
    Tls(String),
    /// Socket-level failure.
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    /// LOGIN or XOAUTH2 authentication was rejected or misconfigured.
    #[error("auth error: {0}")]
    Auth(String),
    /// Anything else, e.g. a response missing an expected item.
    #[error("{0}")]
    Other(String),
}

struct XOAuth2Authenticator {
    sasl: String,
}

impl Authenticator for XOAuth2Authenticator {
    type Response = String;

    fn process(&mut self, _challenge: &[u8]) -> Self::Response {
        self.sasl.clone()
    }
}

/// Decode a stored trust-exception certificate (base64 DER, as kept in
/// `email_accounts.imap_tls_cert`/`smtp_tls_cert`). Invalid values are treated
/// as absent so a corrupt row degrades to strict verification, never weaker.
pub fn decode_trusted_cert(b64: Option<&str>) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(b64?.trim())
        .ok()
}

/// Open TLS IMAP session.
///
/// `trusted_cert_der` is a user-approved trust exception (DER certificate
/// accepted in the account wizard): the connection is pinned to exactly that
/// certificate, mirroring Thunderbird's security exceptions. `None` keeps
/// strict WebPKI verification against the bundled Mozilla roots.
///
/// Opening the session is bounded by [`CONNECT_TIMEOUT`], every later read
/// and write by [`COMMAND_STALL_TIMEOUT`].
pub async fn connect_imap(
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    oauth_token: Option<&str>,
    auth_scheme: &str,
    trusted_cert_der: Option<&[u8]>,
) -> Result<ImapSession, SessionError> {
    connect_imap_with_stall_timeout(
        host,
        port,
        username,
        password,
        oauth_token,
        auth_scheme,
        trusted_cert_der,
        COMMAND_STALL_TIMEOUT,
    )
    .await
}

/// [`connect_imap`] with a chosen stall timeout. The IDLE connection needs
/// one longer than its wait: silence is what an idle mailbox looks like.
#[allow(clippy::too_many_arguments)]
pub async fn connect_imap_with_stall_timeout(
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    oauth_token: Option<&str>,
    auth_scheme: &str,
    trusted_cert_der: Option<&[u8]>,
    stall_timeout: Duration,
) -> Result<ImapSession, SessionError> {
    let open = open_session(
        host,
        port,
        username,
        password,
        oauth_token,
        auth_scheme,
        trusted_cert_der,
        stall_timeout,
    );
    match tokio::time::timeout(CONNECT_TIMEOUT, open).await {
        Ok(result) => result,
        Err(_) => Err(SessionError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "connecting to {host}:{port} took longer than {} s",
                CONNECT_TIMEOUT.as_secs()
            ),
        ))),
    }
}

/// Have the kernel probe a silent connection, so that a peer that vanished
/// without closing it is noticed within about two minutes even while nothing
/// is being read (between sync cycles, during IDLE). Best effort: a platform
/// that refuses the option still has the stall timeout.
fn enable_keepalive(stream: &TcpStream) {
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(60))
        .with_interval(Duration::from_secs(20));
    let _ = socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive);
}

#[allow(clippy::too_many_arguments)]
async fn open_session(
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    oauth_token: Option<&str>,
    auth_scheme: &str,
    trusted_cert_der: Option<&[u8]>,
    stall_timeout: Duration,
) -> Result<ImapSession, SessionError> {
    let config = match trusted_cert_der {
        Some(der) => mailquill_core::tls::pinned_client_config(der.to_vec()),
        None => mailquill_core::tls::webpki_client_config(),
    };
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config));

    let addr = format!("{host}:{port}");
    let stream = TcpStream::connect(&addr).await?;
    enable_keepalive(&stream);
    let server_name = ServerName::try_from(host.to_string())
        .map_err(|e| SessionError::Tls(format!("invalid server name: {e}")))?;
    let tls_stream = tls.connect(server_name, stream).await?;

    let mut client = async_imap::Client::new(TimedStream::new(tls_stream, stall_timeout));
    // consume server greeting
    let _ = client.read_response().await;

    let session = match auth_scheme {
        "xoauth2" => {
            let token = oauth_token
                .ok_or_else(|| SessionError::Auth("XOAUTH2 requires oauth_token".into()))?;
            let sasl = build_xoauth2_sasl(username, token);
            client
                .authenticate("XOAUTH2", XOAuth2Authenticator { sasl })
                .await
                .map_err(|(e, _)| SessionError::Auth(e.to_string()))?
        }
        _ => client
            .login(username, password)
            .await
            .map_err(|(e, _)| SessionError::Auth(e.to_string()))?,
    };

    Ok(session)
}

/// Run one IMAP IDLE cycle on the currently selected folder. Returns the
/// session (IDLE is left via DONE so it stays usable) plus whether the server
/// reported activity — new mail, a flag change, an expunge. A timeout returns
/// `false`. IDLE must be refreshed at least every 29 min (RFC 2177), so keep
/// `max_wait` under that and re-issue in a loop.
pub async fn idle_once(
    session: ImapSession,
    max_wait: std::time::Duration,
) -> Result<(ImapSession, bool), SessionError> {
    use async_imap::extensions::idle::IdleResponse;

    let mut handle = session.idle();
    within_stall_timeout("IDLE", handle.init()).await??;
    let activity = {
        // `wait` borrows `handle`; `_interrupt` stays alive until the borrow ends.
        let (wait, _interrupt) = handle.wait_with_timeout(max_wait);
        matches!(wait.await?, IdleResponse::NewData(_))
    };
    // Leaving IDLE is the liveness check of this connection: a server that
    // went away during the wait never answers DONE.
    let session = within_stall_timeout("DONE", handle.done()).await??;
    Ok((session, activity))
}

/// Bound one command on the IDLE connection by [`COMMAND_STALL_TIMEOUT`].
///
/// That connection's stream tolerates silence for a whole IDLE wait (see
/// [`connect_imap_with_stall_timeout`]), which is far too long for the
/// commands around the wait.
pub async fn within_stall_timeout<T>(
    command: &str,
    future: impl std::future::Future<Output = T>,
) -> Result<T, SessionError> {
    tokio::time::timeout(COMMAND_STALL_TIMEOUT, future)
        .await
        .map_err(|_| {
            SessionError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "IMAP server did not answer {command} within {} s",
                    COMMAND_STALL_TIMEOUT.as_secs()
                ),
            ))
        })
}

/// Build the raw XOAUTH2 SASL payload. `async-imap` base64-encodes the
/// authenticator response before sending it to the server.
pub fn build_xoauth2_sasl(username: &str, token: &str) -> String {
    format!("user={username}\x01auth=Bearer {token}\x01\x01")
}

/// List all IMAP folders.
pub async fn list_folders(session: &mut ImapSession) -> Result<Vec<FolderInfo>, SessionError> {
    let mailboxes: Vec<_> = session.list(None, Some("*")).await?.try_collect().await?;
    let mut folders = Vec::new();
    for mb in &mailboxes {
        // \Noselect marks namespace containers (e.g. Gmail's "[Gmail]") that
        // cannot be SELECTed; syncing them fails with NONEXISTENT.
        if mb
            .attributes()
            .iter()
            .any(|a| matches!(a, async_imap::types::NameAttribute::NoSelect))
        {
            continue;
        }
        let name = mb.name().to_string();
        // Prefer the server's RFC 6154 SPECIAL-USE attributes (\Trash, \Junk,
        // \Archive, …) so localized folders like "Papierkorb" still classify
        // correctly. Fall back to name heuristics when none are advertised.
        let folder_type = special_use_type(mb.attributes())
            .map(str::to_owned)
            .unwrap_or_else(|| classify_folder(&name));
        folders.push(FolderInfo {
            name: name.clone(),
            full_path: name,
            folder_type,
        });
    }
    Ok(folders)
}

/// Map an RFC 6154 SPECIAL-USE attribute to our folder_type, if present.
fn special_use_type(attrs: &[async_imap::types::NameAttribute<'_>]) -> Option<&'static str> {
    use async_imap::types::NameAttribute as A;
    attrs.iter().find_map(|a| match a {
        A::Trash => Some("TRASH"),
        A::Junk => Some("SPAM"),
        A::Archive => Some("ARCHIVE"),
        // Gmail has no \Archive; "All Mail" (\All) is where archived mail lives,
        // so treat it as the archive target. Harmless on non-Gmail servers,
        // which don't advertise \All.
        A::All => Some("ARCHIVE"),
        A::Sent => Some("SENT"),
        A::Drafts => Some("DRAFTS"),
        _ => None,
    })
}

fn classify_folder(name: &str) -> String {
    let lower = name.to_lowercase();
    if lower == "inbox" {
        "INBOX"
    } else if lower.contains("sent") {
        "SENT"
    } else if lower.contains("draft") {
        "DRAFTS"
    } else if lower.contains("trash") || lower.contains("deleted") {
        "TRASH"
    } else if lower.contains("spam") || lower.contains("junk") {
        "SPAM"
    } else if lower.contains("archive") {
        "ARCHIVE"
    } else {
        "CUSTOM"
    }
    .into()
}

/// Select a folder and return (UIDVALIDITY, EXISTS).
pub async fn select_folder(
    session: &mut ImapSession,
    folder: &str,
) -> Result<(u32, u32), SessionError> {
    let mb = session.select(folder).await?;
    let uidvalidity = mb.uid_validity.unwrap_or(0);
    let exists = mb.exists;
    Ok((uidvalidity, exists))
}

/// Highest UID in the currently selected mailbox, or `None` if it is empty.
///
/// `UID FETCH * (UID)` targets the message with the highest sequence number;
/// because UIDs increase monotonically with sequence, its UID is the largest.
/// Used to bound chunked backfill instead of fetching an open-ended `n:*` range.
pub async fn highest_uid(session: &mut ImapSession) -> Result<Option<u32>, SessionError> {
    let msgs: Vec<_> = session.uid_fetch("*", "(UID)").await?.try_collect().await?;
    Ok(msgs.iter().filter_map(|m| m.uid).max())
}

/// Fetch only FLAGS for a UID range, returning `(uid, is_seen, is_flagged,
/// is_deleted)`. Used to reconcile read/flagged/deleted state of already-synced
/// messages with the server, since header backfill only covers new UIDs.
pub async fn fetch_flags(
    session: &mut ImapSession,
    uid_set: &str,
) -> Result<Vec<(u32, bool, bool, bool)>, SessionError> {
    let msgs: Vec<_> = session
        .uid_fetch(uid_set, "(UID FLAGS)")
        .await?
        .try_collect()
        .await?;

    let mut out = Vec::new();
    for m in &msgs {
        if let Some(uid) = m.uid {
            let seen = m
                .flags()
                .any(|f| matches!(f, async_imap::types::Flag::Seen));
            let flagged = m
                .flags()
                .any(|f| matches!(f, async_imap::types::Flag::Flagged));
            let deleted = m
                .flags()
                .any(|f| matches!(f, async_imap::types::Flag::Deleted));
            out.push((uid, seen, flagged, deleted));
        }
    }
    Ok(out)
}

/// Flags of every message in the selected mailbox, from four `UID SEARCH`
/// queries (ALL, UNSEEN, FLAGGED, DELETED), as `(uid, is_seen, is_flagged,
/// is_deleted)` sorted by uid.
///
/// Round trips stay constant in the folder size, where fetching FLAGS in uid
/// chunks needs one per thousand messages, and the responses carry bare uid
/// lists instead of one FETCH line per message. The ALL set is authoritative
/// for which uids still exist, so expunge detection keeps working.
pub async fn search_flags(
    session: &mut ImapSession,
) -> Result<Vec<(u32, bool, bool, bool)>, SessionError> {
    let all = session.uid_search("ALL").await?;
    let unseen = session.uid_search("UNSEEN").await?;
    let flagged = session.uid_search("FLAGGED").await?;
    let deleted = session.uid_search("DELETED").await?;
    let mut out: Vec<(u32, bool, bool, bool)> = all
        .into_iter()
        .map(|uid| {
            (
                uid,
                !unseen.contains(&uid),
                flagged.contains(&uid),
                deleted.contains(&uid),
            )
        })
        .collect();
    out.sort_unstable_by_key(|(uid, ..)| *uid);
    Ok(out)
}

/// State of a mailbox as one `STATUS` reports it, on a server that tracks
/// changes (CONDSTORE, RFC 7162). Two equal snapshots of a mailbox mean that
/// nothing in it changed in between: a new message raises `uid_next`, an
/// expunge lowers `exists`, and any flag change raises `highest_modseq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderSnapshot {
    /// UIDVALIDITY: the generation the uids belong to.
    pub uidvalidity: u32,
    /// Number of messages in the mailbox.
    pub exists: u32,
    /// The uid the next arriving message will get.
    pub uid_next: u32,
    /// Highest modification sequence of any message in the mailbox.
    pub highest_modseq: u64,
}

/// Whether the server advertises CONDSTORE (and QRESYNC, which implies it).
/// Asked after login: servers commonly list these only once authenticated.
pub async fn change_tracking_capabilities(
    session: &mut ImapSession,
) -> Result<(bool, bool), SessionError> {
    let capabilities = session.capabilities().await?;
    let qresync = capabilities.has_str("QRESYNC");
    Ok((capabilities.has_str("CONDSTORE") || qresync, qresync))
}

/// Snapshot of a mailbox from a single `STATUS`, without selecting it.
///
/// `None` when the answer is incomplete: the mailbox keeps no modification
/// sequences (`HIGHESTMODSEQ 0`, RFC 7162 section 3.1.2.2), the server left an
/// item out, or the connection ended before the answer. The caller then takes
/// the path that needs no change tracking.
pub async fn folder_snapshot(
    session: &mut ImapSession,
    folder: &str,
) -> Result<Option<FolderSnapshot>, SessionError> {
    let status = session
        .status(folder, "(MESSAGES UIDNEXT UIDVALIDITY HIGHESTMODSEQ)")
        .await?;
    Ok(
        match (status.uid_validity, status.uid_next, status.highest_modseq) {
            (Some(uidvalidity), Some(uid_next), Some(highest_modseq)) if highest_modseq > 0 => {
                Some(FolderSnapshot {
                    uidvalidity,
                    exists: status.exists,
                    uid_next,
                    highest_modseq,
                })
            }
            _ => None,
        },
    )
}

/// Flags of the messages in the selected mailbox, up to `up_to_uid`, that
/// changed after modification sequence `modseq`: `UID FETCH … (CHANGEDSINCE)`,
/// as `(uid, is_seen, is_flagged, is_deleted)`.
///
/// The answer lists changed messages only. It says nothing about expunged
/// ones, so the caller must know by other means that none were removed.
///
/// Driven by hand: async-imap's fetch stream ends silently both when the
/// server rejects the command and when the connection is gone, and either
/// would read as "nothing changed" here.
pub async fn fetch_flags_changed_since(
    session: &mut ImapSession,
    up_to_uid: u32,
    modseq: u64,
) -> Result<Vec<(u32, bool, bool, bool)>, SessionError> {
    use async_imap::imap_proto::{AttributeValue, Response, Status};

    let id = session
        .run_command(format!(
            "UID FETCH 1:{up_to_uid} (UID FLAGS) (CHANGEDSINCE {modseq})"
        ))
        .await?;
    let mut out = Vec::new();
    loop {
        let Some(resp) = session.read_response().await? else {
            return Err(SessionError::Other(
                "connection closed during UID FETCH CHANGEDSINCE".into(),
            ));
        };
        match resp.parsed() {
            Response::Fetch(_, attrs) => {
                let mut uid = None;
                let mut flags = None;
                for attr in attrs {
                    match attr {
                        AttributeValue::Uid(value) => uid = Some(*value),
                        AttributeValue::Flags(values) => {
                            let has = |name: &str| values.iter().any(|f| f.eq_ignore_ascii_case(name));
                            flags = Some((has("\\Seen"), has("\\Flagged"), has("\\Deleted")));
                        }
                        _ => {}
                    }
                }
                // A FETCH without FLAGS is unrelated unsolicited data.
                if let (Some(uid), Some((seen, flagged, deleted))) = (uid, flags) {
                    if uid <= up_to_uid {
                        out.push((uid, seen, flagged, deleted));
                    }
                }
            }
            Response::Done { tag, status, .. } if *tag == id => {
                if !matches!(status, Status::Ok) {
                    return Err(SessionError::Other(format!(
                        "UID FETCH CHANGEDSINCE rejected by the server ({status:?})"
                    )));
                }
                break;
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Build the criteria of a server-side full-text `UID SEARCH`: one `TEXT` key
/// per term (implicitly ANDed), which covers headers and body. Returns `None`
/// when no term has searchable content.
///
/// The result is the command split at its literals. A single segment is a
/// complete criteria string. With more, every segment but the last ends in a
/// literal announcement (`{n}`): the next segment may only be sent once the
/// server has answered with a continuation request.
///
/// ASCII terms go out as quoted strings, with quotes and backslashes escaped.
/// Terms with non-ASCII characters must be literals (a quoted string is 7-bit
/// only, and servers silently find nothing otherwise) and need `CHARSET
/// UTF-8`, which is declared only then since some servers reject the keyword.
/// Control characters (CR/LF above all) are dropped from every term, so a
/// term can never end the command or inject another one.
pub fn text_search_criteria(terms: &[String]) -> Option<Vec<String>> {
    let terms: Vec<String> = terms
        .iter()
        .map(|term| {
            term.chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
                .trim()
                .to_owned()
        })
        .filter(|term| !term.is_empty())
        .collect();
    if terms.is_empty() {
        return None;
    }
    let mut segments = Vec::new();
    let mut current = if terms.iter().all(|term| term.is_ascii()) {
        String::new()
    } else {
        "CHARSET UTF-8 ".to_owned()
    };
    for (index, term) in terms.iter().enumerate() {
        if index > 0 {
            current.push(' ');
        }
        if term.is_ascii() {
            current.push_str(&format!(
                "TEXT \"{}\"",
                term.replace('\\', "\\\\").replace('"', "\\\"")
            ));
        } else {
            current.push_str(&format!("TEXT {{{}}}", term.len()));
            segments.push(std::mem::replace(&mut current, term.clone()));
        }
    }
    segments.push(current);
    Some(segments)
}

/// Uids of the messages in the selected mailbox whose headers or body contain
/// every term, newest (highest uid) first. Empty when no term is searchable.
pub async fn search_text(
    session: &mut ImapSession,
    terms: &[String],
) -> Result<Vec<u32>, SessionError> {
    use async_imap::imap_proto::{MailboxDatum, Response, Status};

    let Some(segments) = text_search_criteria(terms) else {
        return Ok(Vec::new());
    };
    // Driven by hand rather than through `Session::uid_search`, for two
    // reasons: async-imap cannot send literals, and its search treats a
    // connection the server has closed as an empty result. Here every segment
    // waits for its continuation request, and only the tagged completion ends
    // the command, so a dead session is an error the caller can retry on a new
    // connection, and a live one is fully drained and stays usable.
    let mut pending = segments.iter().skip(1);
    let id = session
        .run_command(format!("UID SEARCH {}", segments[0]))
        .await?;
    let mut uids: Vec<u32> = Vec::new();
    loop {
        let Some(resp) = session.read_response().await? else {
            return Err(SessionError::Other(
                "connection closed during UID SEARCH".into(),
            ));
        };
        match resp.parsed() {
            Response::Continue(_) => match pending.next() {
                Some(segment) => session.run_command_untagged(segment).await?,
                None => {
                    return Err(SessionError::Other(
                        "unexpected continuation request during UID SEARCH".into(),
                    ))
                }
            },
            Response::MailboxData(MailboxDatum::Search(ids)) => uids.extend(ids),
            Response::Done { tag, status, .. } if *tag == id => {
                if !matches!(status, Status::Ok) {
                    return Err(SessionError::Other(format!(
                        "UID SEARCH rejected by the server ({status:?})"
                    )));
                }
                break;
            }
            _ => {}
        }
    }
    uids.sort_unstable_by(|a, b| b.cmp(a));
    uids.dedup();
    Ok(uids)
}

/// Fetch the Gmail `X-GM-MSGID` extension for a uid set, returning
/// `(uid, gmail_message_id_hex)`. The hex form is exactly the Gmail API
/// message id. Issued as a raw command because async-imap's typed `Fetch`
/// doesn't expose the Gmail extension attributes; the response is fully drained
/// up to the tagged completion so the session stays usable afterwards.
///
/// A uid missing from the result is no longer in the folder. A rejected command
/// or a lost connection is therefore an error, never an empty result.
pub async fn fetch_gmail_msgids(
    session: &mut ImapSession,
    uid_set: &str,
) -> Result<Vec<(u32, String)>, SessionError> {
    use async_imap::imap_proto::{AttributeValue, Response, Status};

    let id = session
        .run_command(format!("UID FETCH {uid_set} (UID X-GM-MSGID)"))
        .await?;
    let mut out = Vec::new();
    loop {
        let Some(resp) = session.read_response().await? else {
            return Err(SessionError::Other(
                "connection closed during UID FETCH X-GM-MSGID".into(),
            ));
        };
        match resp.parsed() {
            Response::Fetch(_, attrs) => {
                let mut uid = None;
                let mut gm = None;
                for a in attrs {
                    match a {
                        AttributeValue::Uid(u) => uid = Some(*u),
                        AttributeValue::GmailMsgId(g) => gm = Some(*g),
                        _ => {}
                    }
                }
                if let (Some(u), Some(g)) = (uid, gm) {
                    out.push((u, format!("{g:x}")));
                }
            }
            Response::Done { tag, status, .. } if *tag == id => {
                if !matches!(status, Status::Ok) {
                    return Err(SessionError::Other(format!(
                        "UID FETCH X-GM-MSGID rejected by the server ({status:?})"
                    )));
                }
                break;
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Fetch headers only (lazy sync).
pub async fn fetch_headers(
    session: &mut ImapSession,
    uid_set: &str,
) -> Result<Vec<FetchedMessage>, SessionError> {
    // Items MUST be parenthesised: async-imap forwards the query verbatim, and a
    // bare multi-item list (`UID FLAGS …`) is invalid IMAP, so the server returns
    // nothing. `UID` is included so `Fetch::uid` is populated for `parse_fetch`.
    let msgs: Vec<_> = session
        .uid_fetch(
            uid_set,
            "(UID FLAGS ENVELOPE INTERNALDATE BODY.PEEK[HEADER])",
        )
        .await?
        .try_collect()
        .await?;

    let mut messages = Vec::new();
    for msg in &msgs {
        if let Some(m) = parse_fetch(msg, false) {
            messages.push(m);
        }
    }
    Ok(messages)
}

/// Fetch full RFC822 messages (full sync).
pub async fn fetch_full(
    session: &mut ImapSession,
    uid_set: &str,
) -> Result<Vec<FetchedMessage>, SessionError> {
    // See `fetch_headers`: items must be parenthesised, and UID requested so
    // `Fetch::uid` is populated.
    let msgs: Vec<_> = session
        .uid_fetch(uid_set, "(UID FLAGS INTERNALDATE RFC822)")
        .await?
        .try_collect()
        .await?;

    let mut messages = Vec::new();
    for msg in &msgs {
        if let Some(m) = parse_fetch(msg, true) {
            messages.push(m);
        }
    }
    Ok(messages)
}

fn parse_fetch(msg: &async_imap::types::Fetch, include_body: bool) -> Option<FetchedMessage> {
    let uid = msg.uid?;

    let internal_date = msg
        .internal_date()
        .map(|d| d.to_rfc3339())
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339());

    let is_seen = msg
        .flags()
        .any(|f| matches!(f, async_imap::types::Flag::Seen));
    let is_flagged = msg
        .flags()
        .any(|f| matches!(f, async_imap::types::Flag::Flagged));
    let is_deleted = msg
        .flags()
        .any(|f| matches!(f, async_imap::types::Flag::Deleted));

    let mut fetched = FetchedMessage {
        uid,
        internal_date,
        is_seen,
        is_flagged,
        is_deleted,
        ..Default::default()
    };

    if let Some(env) = msg.envelope() {
        if let Some(subject) = env.subject.as_ref() {
            fetched.subject = decode_header_words(&bytes_to_string(subject));
        }
        if let Some(from) = env.from.as_ref().and_then(|v| v.first()) {
            fetched.from_addr = format_address(from);
        }
        if let Some(to) = env.to.as_ref() {
            fetched.to_addrs = to.iter().map(format_address).collect::<Vec<_>>().join(", ");
        }
        if let Some(cc) = env.cc.as_ref() {
            fetched.cc_addrs = cc.iter().map(format_address).collect::<Vec<_>>().join(", ");
        }
        if let Some(date) = env.date.as_ref() {
            fetched.date = Some(bytes_to_string(date));
        }
        if let Some(mid) = env.message_id.as_ref() {
            fetched.message_id = Some(bytes_to_string(mid));
        }
        if let Some(irt) = env.in_reply_to.as_ref() {
            fetched.in_reply_to = Some(bytes_to_string(irt));
        }
    }

    // Extract References and List-Id from raw headers
    if let Some(header_bytes) = msg.header() {
        if let Ok((headers, _)) = mailparse::parse_headers(header_bytes) {
            use mailparse::MailHeaderMap;
            if let Some(v) = headers.get_first_value("References") {
                fetched.references = Some(v);
            }
            if let Some(v) = headers.get_first_value("List-Id") {
                fetched.list_id = Some(v);
            }
            if fetched.subject.is_empty() {
                if let Some(v) = headers.get_first_value("Subject") {
                    fetched.subject = v;
                }
            }
        }
    }

    if include_body {
        fetched.body = msg.body().map(|b| b.to_vec());
    } else {
        // Header-only fetch (lazy sync): keep the raw header block so
        // sync-time phishing analysis can inspect Authentication-Results,
        // Reply-To, and Return-Path. parse_mime on it yields no body parts,
        // so snippet/blob handling is unaffected.
        fetched.body = msg.header().map(|b| b.to_vec());
    }

    Some(fetched)
}

fn format_address(addr: &async_imap::imap_proto::Address) -> String {
    let mailbox = addr
        .mailbox
        .as_ref()
        .map(|b| bytes_to_string(b))
        .unwrap_or_default();
    let host = addr
        .host
        .as_ref()
        .map(|b| bytes_to_string(b))
        .unwrap_or_default();
    let name = addr
        .name
        .as_ref()
        .map(|b| decode_header_words(&bytes_to_string(b)))
        .unwrap_or_default();

    if name.is_empty() {
        format!("{mailbox}@{host}")
    } else {
        format!("{name} <{mailbox}@{host}>")
    }
}

fn bytes_to_string(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// MOVE a message to another folder.
pub async fn move_message(
    session: &mut ImapSession,
    uid: u32,
    dest_folder: &str,
    expunge_after: bool,
) -> Result<(), SessionError> {
    move_uid_set(session, &uid.to_string(), dest_folder, expunge_after).await
}

/// MOVE every message of an IMAP uid set (`"4,7:9"`) to another folder in one
/// command. Uids the server no longer has are ignored by `UID MOVE`, so a set
/// may name messages another client already removed.
pub async fn move_uid_set(
    session: &mut ImapSession,
    uid_set: &str,
    dest_folder: &str,
    expunge_after: bool,
) -> Result<(), SessionError> {
    let result = session.uid_mv(uid_set, dest_folder).await;

    if result.is_err() {
        // Fallback: COPY + mark deleted + expunge
        session.uid_copy(uid_set, dest_folder).await?;
        session
            .uid_store(uid_set, "+FLAGS.SILENT (\\Deleted)")
            .await?
            .try_collect::<Vec<_>>()
            .await?;
        if expunge_after {
            session.expunge().await?.try_collect::<Vec<_>>().await?;
        }
    }
    Ok(())
}

/// Render uids as a compact IMAP sequence set, folding runs into ranges
/// (`[1, 2, 3, 7]` → `"1:3,7"`). The input is sorted and deduplicated first.
pub fn uid_set(uids: &[u32]) -> String {
    let mut sorted: Vec<u32> = uids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < sorted.len() {
        let start = sorted[i];
        let mut end = start;
        while i + 1 < sorted.len() && sorted[i + 1] == end + 1 {
            i += 1;
            end = sorted[i];
        }
        parts.push(if start == end {
            start.to_string()
        } else {
            format!("{start}:{end}")
        });
        i += 1;
    }
    parts.join(",")
}

/// Set or clear an IMAP flag.
pub async fn set_flag(
    session: &mut ImapSession,
    uid: u32,
    flag: &str,
    set: bool,
) -> Result<(), SessionError> {
    let imap_flag = match flag {
        "seen" => "\\Seen",
        "flagged" => "\\Flagged",
        "deleted" => "\\Deleted",
        other => other,
    };
    let op = if set {
        "+FLAGS.SILENT"
    } else {
        "-FLAGS.SILENT"
    };
    session
        .uid_store(&uid.to_string(), &format!("{op} ({imap_flag})"))
        .await?
        .try_collect::<Vec<_>>()
        .await?;
    Ok(())
}

/// EXPUNGE a specific UID (mark deleted + expunge).
pub async fn expunge_uid(session: &mut ImapSession, uid: u32) -> Result<(), SessionError> {
    expunge_uid_set(session, &uid.to_string()).await
}

/// Mark every message of an IMAP uid set `\Deleted` and EXPUNGE the selected
/// folder once. One round trip pair regardless of how many uids the set names.
pub async fn expunge_uid_set(session: &mut ImapSession, uid_set: &str) -> Result<(), SessionError> {
    session
        .uid_store(uid_set, "+FLAGS.SILENT (\\Deleted)")
        .await?
        .try_collect::<Vec<_>>()
        .await?;
    session.expunge().await?.try_collect::<Vec<_>>().await?;
    Ok(())
}

/// Fetch a single message body by UID.
pub async fn fetch_body_uid(session: &mut ImapSession, uid: u32) -> Result<Vec<u8>, SessionError> {
    let msgs: Vec<_> = session
        .uid_fetch(&uid.to_string(), "BODY[]")
        .await?
        .try_collect()
        .await?;
    for msg in &msgs {
        if let Some(body) = msg.body() {
            return Ok(body.to_vec());
        }
    }
    Err(SessionError::Other(format!("no body for uid {uid}")))
}

/// Append a message to the Sent folder.
pub async fn append_to_sent(
    session: &mut ImapSession,
    raw_message: &[u8],
) -> Result<(), SessionError> {
    let mailboxes: Vec<_> = session.list(None, Some("*")).await?.try_collect().await?;
    let sent_folder = mailboxes
        .iter()
        .find(|mb| mb.name().to_lowercase().contains("sent"))
        .map(|mb| mb.name().to_string());

    if let Some(folder) = sent_folder {
        session
            .append(&folder, Some("(\\Seen)"), None, raw_message)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{build_xoauth2_sasl, text_search_criteria, uid_set, TimedStream};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const STALL: Duration = Duration::from_millis(80);

    #[tokio::test]
    async fn a_read_that_gets_no_data_times_out_instead_of_waiting_forever() {
        let (ours, _theirs) = tokio::io::duplex(64);
        let mut stream = TimedStream::new(ours, STALL);

        let started = std::time::Instant::now();
        let error = stream.read(&mut [0u8; 8]).await.unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() >= STALL);
    }

    #[tokio::test]
    async fn data_that_keeps_arriving_is_never_cut_off() {
        let (ours, mut theirs) = tokio::io::duplex(64);
        let mut stream = TimedStream::new(ours, STALL);
        // Five bytes, each well inside the timeout, together well beyond it.
        tokio::spawn(async move {
            for byte in b"hello" {
                tokio::time::sleep(STALL / 2).await;
                theirs.write_all(&[*byte]).await.unwrap();
            }
        });

        let mut received = [0u8; 5];
        stream.read_exact(&mut received).await.unwrap();

        assert_eq!(&received, b"hello");
    }

    #[tokio::test]
    async fn a_command_gets_a_full_window_after_an_abandoned_read() {
        let (ours, mut theirs) = tokio::io::duplex(64);
        let mut stream = TimedStream::new(ours, STALL);

        // A read is started and dropped (as an IDLE wait is when it ends);
        // its clock keeps running past the timeout.
        let _ = tokio::time::timeout(STALL / 4, stream.read(&mut [0u8; 8])).await;
        tokio::time::sleep(STALL * 2).await;

        // The next command and its prompt answer must not hit that old clock.
        stream.write_all(b"a NOOP\r\n").await.unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(STALL / 2).await;
            theirs.write_all(b"ok").await.unwrap();
            // Keep the peer open until the reader is done.
            tokio::time::sleep(STALL * 4).await;
        });
        let mut received = [0u8; 2];
        stream.read_exact(&mut received).await.unwrap();

        assert_eq!(&received, b"ok");
    }

    #[tokio::test]
    async fn a_write_the_peer_never_drains_times_out() {
        // One byte of buffer and a peer that reads nothing.
        let (ours, _theirs) = tokio::io::duplex(1);
        let mut stream = TimedStream::new(ours, STALL);

        let error = stream.write_all(b"a long command").await.unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn xoauth2_sasl_payload_is_not_preencoded() {
        let sasl = build_xoauth2_sasl("user@example.com", "token");
        assert_eq!(sasl, "user=user@example.com\x01auth=Bearer token\x01\x01");
    }

    #[test]
    fn uid_set_folds_runs_and_ignores_order_and_duplicates() {
        assert_eq!(uid_set(&[]), "");
        assert_eq!(uid_set(&[5]), "5");
        assert_eq!(uid_set(&[3, 1, 2, 7, 7, 10, 11]), "1:3,7,10:11");
    }

    #[test]
    fn text_search_criteria_quotes_terms_and_blocks_injection() {
        let criteria = |raw: &[&str]| {
            text_search_criteria(&raw.iter().map(|t| t.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(
            criteria(&["invoice", "may 2024"]),
            Some(vec![r#"TEXT "invoice" TEXT "may 2024""#.to_string()])
        );
        // Quotes/backslashes are escaped, CR/LF cannot start a new command.
        assert_eq!(
            criteria(&["a\"b\\c", "x\r\nA1 LOGOUT"]),
            Some(vec![r#"TEXT "a\"b\\c" TEXT "xA1 LOGOUT""#.to_string()])
        );
        assert_eq!(criteria(&["\r\n", " "]), None);
    }

    #[test]
    fn text_search_criteria_sends_non_ascii_terms_as_literals() {
        let criteria = |raw: &[&str]| {
            text_search_criteria(&raw.iter().map(|t| t.to_string()).collect::<Vec<_>>())
        };
        // The announced size is the UTF-8 byte length, not the char count.
        assert_eq!(
            criteria(&["büro"]),
            Some(vec![
                "CHARSET UTF-8 TEXT {5}".to_string(),
                "büro".to_string()
            ])
        );
        assert_eq!(
            criteria(&["für", "may", "größe"]),
            Some(vec![
                "CHARSET UTF-8 TEXT {4}".to_string(),
                r#"für TEXT "may" TEXT {7}"#.to_string(),
                "größe".to_string(),
            ])
        );
    }
}
