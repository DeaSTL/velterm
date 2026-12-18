//! Headless Unix socket transport for `veltermd`: `flock`-protected single-instance claiming,
//! live status & event broadcast, async `wait_session`, and newline-delimited JSON RPC.
//!
//! The per-connection protocol handler is transport-generic so the tailnet gateway
//! (`gateway.rs`) can serve the same protocol over TCP.

use crate::media::MediaLibrary;
use crate::mesh::MeshManager;
use crate::pty::{ClientBatch, PTY_REPLAY_CHUNK_SIZE, PtyManager, PtySize};
use velterm_core::model::{DaemonStatus, SessionStatus, is_local_host};
use velterm_core::protocol::{
    IPC_MAX_LINE_BYTES, MEDIA_MAX_BYTES, PTY_FRAME_DATA, PTY_FRAME_ERROR, PTY_FRAME_EXITED,
    PTY_FRAME_RESIZE, Request, Response, decode_pty_resize, drain_pty_frames, encode_pty_frame,
    encode_pty_resize, is_media_id, socket_path,
};
use anyhow::{Context, Result};
use base64::Engine as _;
use std::fs::{DirBuilder, File, OpenOptions};
use std::future::Future;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Semaphore, broadcast, mpsc, oneshot, watch};

const MAX_IPC_CONNECTIONS: usize = 64;
const MAX_INFLIGHT_MUX_RPCS: usize = 16;
/// Upper bound on raw image bytes inlined as base64 inside `Response::MediaInline` (stays safely
/// inside `IPC_MAX_LINE_BYTES` after ~4/3 base64 expansion). Larger images use dedicated `GetMedia`.
const MEDIA_INLINE_MAX_BYTES: u64 = 5 * 1024 * 1024;

pub type Incoming = (Request, Reply);
pub type Sink = mpsc::Sender<Incoming>;

type ReplyPayload = (Response, Option<oneshot::Sender<()>>);

#[derive(Debug)]
pub struct Reply(Option<oneshot::Sender<ReplyPayload>>);

impl Reply {
    pub fn send(mut self, response: Response) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send((response, None));
        }
    }

    pub fn send_and_ack(
        mut self,
        response: Response,
    ) -> impl Future<Output = ()> + Send + 'static {
        let ack_rx = self.0.take().and_then(|tx| {
            let (ack_tx, ack_rx) = oneshot::channel();
            tx.send((response, Some(ack_tx))).ok()?;
            Some(ack_rx)
        });
        async move {
            if let Some(rx) = ack_rx {
                let _ = tokio::time::timeout(Duration::from_millis(200), rx).await;
            }
        }
    }
}

/// Decides whether a parsed request may be served on a connection. `Err` carries the message
/// returned to the client; the connection stays open.
pub type RequestFilter = fn(&Request) -> std::result::Result<(), &'static str>;

/// The local Unix socket serves every request.
fn allow_all(_: &Request) -> std::result::Result<(), &'static str> {
    Ok(())
}

/// Daemon handles a client connection needs, independent of the transport it arrived on.
#[derive(Clone)]
pub struct ConnDeps {
    sink: Sink,
    pty: Arc<PtyManager>,
    remote: Option<Arc<MeshManager>>,
    media: Option<Arc<MediaLibrary>>,
    status: watch::Receiver<DaemonStatus>,
    events: broadcast::Sender<Response>,
    /// When true (inbound `PeerRole::Peer` connections), `Status` and `Watch` only emit this
    /// Node's own local groups & sessions so multi-Node meshes stay strictly 1-hop with zero loops.
    local_only_watch: bool,
}

impl ConnDeps {
    /// Subscribes to daemon events; done per connection so each client gets its own queue.
    pub fn subscribe_events(&self) -> broadcast::Receiver<Response> {
        self.events.subscribe()
    }

    pub fn with_local_only_watch(mut self, local_only: bool) -> Self {
        self.local_only_watch = local_only;
        self
    }
}

pub struct Hub {
    path: PathBuf,
    _lock_file: File,
    closed: AtomicBool,
    listener: Mutex<Option<UnixListener>>,
    status: watch::Sender<DaemonStatus>,
    events: broadcast::Sender<Response>,
}

pub enum Claim {
    Running,
    Ours(Arc<Hub>),
}

pub fn claim() -> Result<Claim> {
    claim_at(socket_path())
}

pub fn claim_at(path: PathBuf) -> Result<Claim> {
    if let Some(parent) = path.parent() {
        let mut builder = DirBuilder::new();
        builder.recursive(true).mode(0o700);
        let _ = builder.create(parent);
        // Enforce 0700 on dedicated velterm directories (e.g. /tmp/velterm-<uid>) before bind
        // so there is zero TOCTOU window between bind() and chmod().
        if parent
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|name| name == "velterm" || name.starts_with("velterm-"))
        {
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    // Exclusive non-blocking flock eliminates concurrent daemon startup TOCTOU races.
    let lock_path = path.with_extension("lock");
    let lock_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| format!("couldn't open lock {}", lock_path.display()))?;
    let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Ok(Claim::Running);
    }

    if UnixStream::connect(&path).is_ok() {
        return Ok(Claim::Running);
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)
        .with_context(|| format!("couldn't listen on {}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let (events, _) = broadcast::channel(64);
    Ok(Claim::Ours(Arc::new(Hub {
        path,
        _lock_file: lock_file,
        closed: AtomicBool::new(false),
        listener: Mutex::new(Some(listener)),
        status: watch::Sender::new(DaemonStatus::default()),
        events,
    })))
}

impl Hub {
    pub fn publish_status(&self, status: DaemonStatus) {
        self.status.send_if_modified(|cur| {
            let changed = *cur != status;
            *cur = status;
            changed
        });
    }

    pub fn broadcast(&self, event: Response) {
        let _ = self.events.send(event);
    }

    pub fn conn_deps(
        &self,
        sink: Sink,
        pty: Arc<PtyManager>,
        remote: Option<Arc<MeshManager>>,
        media: Option<Arc<MediaLibrary>>,
    ) -> ConnDeps {
        ConnDeps {
            sink,
            pty,
            remote,
            media,
            status: self.status.subscribe(),
            events: self.events.clone(),
            local_only_watch: false,
        }
    }

    pub fn spawn_socket(
        &self,
        sink: Sink,
        pty: Arc<PtyManager>,
        remote: Option<Arc<MeshManager>>,
        media: Option<Arc<MediaLibrary>>,
    ) {
        let listener = self.listener.lock().ok().and_then(|mut l| l.take());
        let Some(listener) = listener else {
            return;
        };
        match tokio::net::UnixListener::from_std(listener) {
            Ok(listener) => {
                tokio::spawn(accept(listener, self.conn_deps(sink, pty, remote, media)));
            }
            Err(e) => eprintln!("veltermd: control socket unavailable: {e}"),
        }
    }

    pub fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.close();
    }
}

async fn accept(listener: tokio::net::UnixListener, deps: ConnDeps) {
    let gate = Arc::new(Semaphore::new(MAX_IPC_CONNECTIONS));
    loop {
        let Ok(permit) = Arc::clone(&gate).acquire_owned().await else {
            break;
        };
        match listener.accept().await {
            Ok((stream, _)) => {
                let deps = deps.clone();
                let event_rx = deps.subscribe_events();
                tokio::spawn(async move {
                    let _permit = permit;
                    let (read, write) = stream.into_split();
                    let _ =
                        Box::pin(connection(read, write, deps, event_rx, allow_all)).await;
                });
            }
            Err(_) => {
                drop(permit);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

enum ReadLineOutcome {
    Line,
    Eof,
    TooLarge,
}

async fn read_bounded_line<R: AsyncRead + Unpin>(
    reader: &mut tokio::io::BufReader<R>,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<ReadLineOutcome> {
    out.clear();
    read_bounded_line_continue(reader, out, max_bytes).await
}

/// Cancel-safe bounded line reader: preserves partial bytes already accumulated in `out` if
/// cancelled inside `tokio::select!`. Caller must clear `out` after consuming `Line`/`TooLarge`.
async fn read_bounded_line_continue<R: AsyncRead + Unpin>(
    reader: &mut tokio::io::BufReader<R>,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<ReadLineOutcome> {
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            return Ok(if out.is_empty() {
                ReadLineOutcome::Eof
            } else {
                ReadLineOutcome::Line
            });
        }
        if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            let take = nl + 1;
            if out.len().saturating_add(take) > max_bytes {
                reader.consume(take);
                out.clear();
                return Ok(ReadLineOutcome::TooLarge);
            }
            out.extend_from_slice(&buf[..take]);
            reader.consume(take);
            return Ok(ReadLineOutcome::Line);
        }
        let avail = buf.len();
        if out.len().saturating_add(avail) > max_bytes {
            out.clear();
            return Ok(ReadLineOutcome::TooLarge);
        }
        out.extend_from_slice(buf);
        reader.consume(avail);
    }
}

/// Serves one client: JSON-lines requests until EOF, or until an `Attach` upgrades the
/// stream to framed PTY I/O. `filter` runs on every parsed request before it is served.
pub async fn connection<R, W>(
    read: R,
    mut write: W,
    deps: ConnDeps,
    mut events: broadcast::Receiver<Response>,
    filter: RequestFilter,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send,
{
    let ConnDeps {
        sink,
        pty,
        remote,
        media,
        mut status,
        local_only_watch,
        ..
    } = deps;
    let mut reader = tokio::io::BufReader::new(read);
    let mut line_buf: Vec<u8> = Vec::with_capacity(1024);
    loop {
        match read_bounded_line(&mut reader, &mut line_buf, IPC_MAX_LINE_BYTES).await? {
            ReadLineOutcome::Eof => break,
            ReadLineOutcome::TooLarge => {
                let _ = write_line(
                    &mut write,
                    &Response::error(format!(
                        "request line exceeds max length ({IPC_MAX_LINE_BYTES} bytes)"
                    )),
                )
                .await;
                break;
            }
            ReadLineOutcome::Line => {}
        }
        let parsed: std::result::Result<Option<Request>, String> = match std::str::from_utf8(&line_buf) {
            Err(e) => Err(format!("invalid utf-8 request: {e}")),
            Ok(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    Ok(None)
                } else {
                    serde_json::from_str::<Request>(trimmed)
                        .map(Some)
                        .map_err(|e| format!("invalid request: {e}"))
                }
            }
        };
        if line_buf.capacity() > 64 * 1024 {
            line_buf.clear();
            line_buf.shrink_to(16 * 1024);
        }
        let req = match parsed {
            Ok(Some(r)) => r,
            Ok(None) => continue,
            Err(msg) => {
                write_line(&mut write, &Response::error(msg)).await?;
                continue;
            }
        };
        if let Err(msg) = filter(&req) {
            write_line(&mut write, &Response::error(msg)).await?;
            continue;
        }

        match req {
            Request::Attach {
                host_id,
                session_id,
                cols,
                rows,
                xpixel,
                ypixel,
                mirror,
            } => {
                let pre_buf = reader.buffer().to_vec();
                let raw_read = reader.into_inner();
                return Box::pin(run_attach_stream(
                    raw_read,
                    write,
                    pre_buf,
                    pty,
                    remote,
                    &status,
                    host_id.as_deref(),
                    &session_id,
                    PtySize {
                        cols,
                        rows,
                        xpixel,
                        ypixel,
                    },
                    mirror,
                ))
                .await;
            }
            Request::Status => {
                let mut snap = status.borrow().clone();
                if local_only_watch {
                    snap = filter_status_local_only(snap);
                }
                write_line(&mut write, &Response::Status(Box::new(snap))).await?;
            }
            Request::Watch => {
                let mut snap = status.borrow_and_update().clone();
                let mut last_local_only = if local_only_watch {
                    snap = filter_status_local_only(snap);
                    Some(local_only_fingerprint(&snap))
                } else {
                    None
                };
                write_line(&mut write, &Response::Status(Box::new(snap))).await?;
                let (mux_tx, mut mux_rx) = mpsc::channel::<Response>(MAX_INFLIGHT_MUX_RPCS * 2);
                let mux_sem = Arc::new(Semaphore::new(MAX_INFLIGHT_MUX_RPCS));
                let mut watch_line_buf: Vec<u8> = Vec::with_capacity(1024);
                let mut watch_read_open = true;
                loop {
                    tokio::select! {
                        res = status.changed() => {
                            if res.is_err() {
                                return Ok(());
                            }
                            let mut now = status.borrow_and_update().clone();
                            if local_only_watch {
                                now = filter_status_local_only(now);
                                let fp = local_only_fingerprint(&now);
                                if last_local_only.as_ref() == Some(&fp) {
                                    continue;
                                }
                                last_local_only = Some(fp);
                            }
                            write_line(&mut write, &Response::Status(Box::new(now))).await?;
                        }
                        ev = events.recv() => {
                            match ev {
                                Ok(resp) => write_line(&mut write, &resp).await?,
                                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(broadcast::error::RecvError::Closed) => return Ok(()),
                            }
                        }
                        Some(reply) = mux_rx.recv() => {
                            write_line(&mut write, &reply).await?;
                        }
                        read_res = read_bounded_line_continue(&mut reader, &mut watch_line_buf, IPC_MAX_LINE_BYTES), if watch_read_open => {
                            match read_res? {
                                ReadLineOutcome::Eof => {
                                    // Half-closed write end: keep streaming Watch updates.
                                    watch_read_open = false;
                                }
                                ReadLineOutcome::TooLarge => {
                                    watch_line_buf.clear();
                                    write_line(
                                        &mut write,
                                        &Response::error(format!(
                                            "mux request line exceeds max length ({IPC_MAX_LINE_BYTES} bytes)"
                                        )),
                                    )
                                    .await?;
                                }
                                ReadLineOutcome::Line => {
                                    let raw_line = std::mem::take(&mut watch_line_buf);
                                    let parsed = std::str::from_utf8(&raw_line)
                                        .map_err(|e| format!("invalid utf-8 request: {e}"))
                                        .and_then(|s| {
                                            let trimmed = s.trim();
                                            if trimmed.is_empty() {
                                                Ok(None)
                                            } else {
                                                serde_json::from_str::<Request>(trimmed)
                                                    .map(Some)
                                                    .map_err(|e| format!("invalid request: {e}"))
                                            }
                                        });
                                    match parsed {
                                        Ok(None) => {}
                                        Err(msg) => {
                                            write_line(&mut write, &Response::error(msg)).await?;
                                        }
                                        Ok(Some(Request::Mux { req_id, request })) => {
                                            if let Err(msg) = filter(&request) {
                                                write_line(
                                                    &mut write,
                                                    &Response::MuxReply {
                                                        req_id,
                                                        response: Box::new(Response::error(msg)),
                                                    },
                                                )
                                                .await?;
                                                continue;
                                            }
                                            let Ok(permit) = Arc::clone(&mux_sem).try_acquire_owned() else {
                                                write_line(
                                                    &mut write,
                                                    &Response::MuxReply {
                                                        req_id,
                                                        response: Box::new(Response::error(
                                                            "too many concurrent multiplexed requests",
                                                        )),
                                                    },
                                                )
                                                .await?;
                                                continue;
                                            };
                                            let sink_c = sink.clone();
                                            let media_c = media.clone();
                                            let remote_c = remote.clone();
                                            let status_c = status.clone();
                                            let tx_c = mux_tx.clone();
                                            tokio::spawn(async move {
                                                let _permit = permit;
                                                let resp = execute_mux_request(
                                                    *request,
                                                    sink_c,
                                                    media_c,
                                                    remote_c,
                                                    status_c,
                                                    local_only_watch,
                                                )
                                                .await;
                                                let _ = tx_c
                                                    .send(Response::MuxReply {
                                                        req_id,
                                                        response: Box::new(resp),
                                                    })
                                                    .await;
                                            });
                                        }
                                        Ok(Some(_)) => {
                                            write_line(
                                                &mut write,
                                                &Response::error(
                                                    "only `mux` requests are allowed on an active `watch` stream",
                                                ),
                                            )
                                            .await?;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Request::Mux { req_id, request } => {
                let resp = execute_mux_request(
                    *request,
                    sink.clone(),
                    media.clone(),
                    remote.clone(),
                    status.clone(),
                    local_only_watch,
                )
                .await;
                write_line(
                    &mut write,
                    &Response::MuxReply {
                        req_id,
                        response: Box::new(resp),
                    },
                )
                .await?;
            }
            Request::ListMedia {
                host_id,
                session_id,
            } => {
                let resp = list_media(
                    media.as_ref(),
                    remote.as_ref(),
                    &status,
                    host_id.as_deref(),
                    &session_id,
                )
                .await;
                write_line(&mut write, &resp).await?;
            }
            Request::GetMedia {
                host_id,
                session_id,
                id,
            } => {
                send_media(
                    &mut write,
                    media.as_ref(),
                    remote.as_ref(),
                    &status,
                    host_id.as_deref(),
                    &session_id,
                    &id,
                )
                .await?;
            }
            Request::WaitSession {
                host_id,
                session_id,
                until,
                timeout_secs,
            } => {
                let resp = wait_for_session(
                    &mut status,
                    host_id.as_deref(),
                    &session_id,
                    &until,
                    timeout_secs,
                )
                .await;
                write_line(&mut write, &resp).await?;
            }
            other => {
                let (tx, rx) = oneshot::channel();
                if sink.send((other, Reply(Some(tx)))).await.is_err() {
                    write_line(&mut write, &Response::error("veltermd is shutting down")).await?;
                    continue;
                }
                let (response, ack) = rx
                    .await
                    .unwrap_or_else(|_| (Response::error("veltermd didn't answer"), None));
                write_line(&mut write, &response).await?;
                if let Some(ack) = ack {
                    let _ = ack.send(());
                }
            }
        }
    }
    Ok(())
}

pub const MEDIA_REMOTE_UNSUPPORTED: &str = "media from remote hosts isn't supported yet";

fn filter_status_local_only(mut status: DaemonStatus) -> DaemonStatus {
    status.hosts.retain(|h| is_local_host(&h.id));
    status.groups.retain(|g| is_local_host(&g.host_id));
    status.sessions.retain(|s| is_local_host(s.effective_host()));
    status
}

/// Normalizes a filtered local-only snapshot for change detection so remote-only
/// revision bumps do not echo back to watching Peers in a feedback loop.
fn local_only_fingerprint(status: &DaemonStatus) -> DaemonStatus {
    let mut fp = status.clone();
    fp.revision = 0;
    fp
}

async fn execute_mux_request(
    req: Request,
    sink: Sink,
    media: Option<Arc<MediaLibrary>>,
    remote: Option<Arc<MeshManager>>,
    mut status: watch::Receiver<DaemonStatus>,
    local_only_watch: bool,
) -> Response {
    match req {
        Request::Attach { .. } | Request::Watch | Request::Mux { .. } => {
            Response::error("streaming requests cannot be multiplexed inside `mux`")
        }
        Request::Status => {
            let mut snap = status.borrow().clone();
            if local_only_watch {
                snap = filter_status_local_only(snap);
            }
            Response::Status(Box::new(snap))
        }
        Request::ListMedia {
            host_id,
            session_id,
        } => {
            list_media(
                media.as_ref(),
                remote.as_ref(),
                &status,
                host_id.as_deref(),
                &session_id,
            )
            .await
        }
        Request::GetMedia {
            host_id,
            session_id,
            id,
        } => {
            get_media_inline(
                media.as_ref(),
                &status,
                host_id.as_deref(),
                &session_id,
                &id,
            )
            .await
        }
        Request::WaitSession {
            host_id,
            session_id,
            until,
            timeout_secs,
        } => {
            wait_for_session(
                &mut status,
                host_id.as_deref(),
                &session_id,
                &until,
                timeout_secs,
            )
            .await
        }
        other => {
            let (tx, rx) = oneshot::channel();
            if sink.send((other, Reply(Some(tx)))).await.is_err() {
                return Response::error("veltermd is shutting down");
            }
            let (response, ack) = rx
                .await
                .unwrap_or_else(|_| (Response::error("veltermd didn't answer"), None));
            if let Some(ack) = ack {
                let _ = ack.send(());
            }
            response
        }
    }
}

async fn get_media_inline(
    media: Option<&Arc<MediaLibrary>>,
    status: &watch::Receiver<DaemonStatus>,
    host_hint: Option<&str>,
    target: &str,
    id: &str,
) -> Response {
    if !is_media_id(id) {
        return Response::error("invalid media id (expected 64 hex digits)");
    }
    let (media, session_id) = match resolve_media_target(media, status, host_hint, target) {
        Ok(ResolvedMediaTarget::Local { media, session_id }) => (media, session_id),
        Ok(ResolvedMediaTarget::Remote { .. }) => {
            return Response::error(
                "remote inline media must be requested directly from the owning node",
            );
        }
        Err(msg) => return Response::error(msg),
    };
    let (sid, mid) = (session_id.clone(), id.to_owned());
    let blob = tokio::task::spawn_blocking(move || media.blob(&sid, &mid))
        .await
        .ok()
        .flatten();
    let Some(blob) = blob else {
        return Response::error(format!("no media {id} in session {session_id}"));
    };
    if blob.bytes > MEDIA_INLINE_MAX_BYTES {
        return Response::error(format!(
            "media {id} exceeds inline limit ({} bytes > {MEDIA_INLINE_MAX_BYTES}); use dedicated get_media stream",
            blob.bytes
        ));
    }
    let bytes = match tokio::fs::read(&blob.path).await {
        Ok(b) if b.len() as u64 == blob.bytes => b,
        Ok(_) => return Response::error(format!("cached media {id} is damaged")),
        Err(e) => return Response::error(format!("media {id} is no longer cached: {e}")),
    };
    let data_base64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Response::MediaInline {
        session_id,
        id: id.to_owned(),
        mime: blob.mime,
        data_base64,
    }
}

enum ResolvedMediaTarget {
    Local {
        media: Arc<MediaLibrary>,
        session_id: String,
    },
    Remote {
        host_id: String,
        session_id: String,
    },
}

/// Resolves a media request's target to either the local `MediaLibrary` or a federated Peer.
fn resolve_media_target(
    media: Option<&Arc<MediaLibrary>>,
    status: &watch::Receiver<DaemonStatus>,
    host_hint: Option<&str>,
    target: &str,
) -> std::result::Result<ResolvedMediaTarget, String> {
    let (host_id, session_id) = {
        let snap = status.borrow();
        let s = snap.resolve_session_target(host_hint, target)?;
        (s.effective_host().to_owned(), s.id.clone())
    };
    if !is_local_host(&host_id) {
        return Ok(ResolvedMediaTarget::Remote {
            host_id,
            session_id,
        });
    }
    let media = media.ok_or("media previews are unavailable on this daemon")?;
    Ok(ResolvedMediaTarget::Local {
        media: Arc::clone(media),
        session_id,
    })
}

async fn list_media(
    media: Option<&Arc<MediaLibrary>>,
    remote: Option<&Arc<MeshManager>>,
    status: &watch::Receiver<DaemonStatus>,
    host_hint: Option<&str>,
    target: &str,
) -> Response {
    match resolve_media_target(media, status, host_hint, target) {
        Ok(ResolvedMediaTarget::Local { media, session_id }) => {
            let sid = session_id.clone();
            match tokio::task::spawn_blocking(move || media.list(&sid)).await {
                Ok(items) => Response::Media { session_id, items },
                Err(e) => Response::error(format!("couldn't read the media index: {e}")),
            }
        }
        Ok(ResolvedMediaTarget::Remote {
            host_id,
            session_id,
        }) => {
            let Some(mesh) = remote else {
                return Response::error(MEDIA_REMOTE_UNSUPPORTED);
            };
            mesh.forward_rpc(
                &host_id,
                Request::ListMedia {
                    host_id: None,
                    session_id,
                },
            )
            .await
        }
        Err(msg) => Response::error(msg),
    }
}

/// Answers `GetMedia`: an error line, or a `media_data` header line followed by exactly
/// `bytes` raw bytes (see `Request::GetMedia`). An `Err` closes the connection: it means the
/// payload could not be sent in full and the stream can't be resynchronised.
async fn send_media<W: AsyncWrite + Unpin>(
    write: &mut W,
    media: Option<&Arc<MediaLibrary>>,
    remote: Option<&Arc<MeshManager>>,
    status: &watch::Receiver<DaemonStatus>,
    host_hint: Option<&str>,
    target: &str,
    id: &str,
) -> std::io::Result<()> {
    if !is_media_id(id) {
        return write_line(write, &Response::error("invalid media id (expected 64 hex digits)")).await;
    }
    let (media, session_id) = match resolve_media_target(media, status, host_hint, target) {
        Ok(ResolvedMediaTarget::Local { media, session_id }) => (media, session_id),
        Ok(ResolvedMediaTarget::Remote {
            host_id,
            session_id,
        }) => {
            let Some(mesh) = remote else {
                return write_line(write, &Response::error(MEDIA_REMOTE_UNSUPPORTED)).await;
            };
            return mesh
                .proxy_get_media(&host_id, &session_id, id, write)
                .await;
        }
        Err(msg) => return write_line(write, &Response::error(msg)).await,
    };
    let (sid, mid) = (session_id.clone(), id.to_owned());
    let blob = tokio::task::spawn_blocking(move || media.blob(&sid, &mid))
        .await
        .ok()
        .flatten();
    let Some(blob) = blob else {
        return write_line(
            write,
            &Response::error(format!("no media {id} in session {session_id}")),
        )
        .await;
    };
    let file = match tokio::fs::File::open(&blob.path).await {
        Ok(f) => f,
        Err(e) => {
            return write_line(
                write,
                &Response::error(format!("media {id} is no longer cached: {e}")),
            )
            .await;
        }
    };
    let len = match file.metadata().await {
        Ok(m) if m.len() == blob.bytes && m.len() <= MEDIA_MAX_BYTES => m.len(),
        _ => {
            return write_line(write, &Response::error(format!("cached media {id} is damaged"))).await;
        }
    };
    write_line(
        write,
        &Response::MediaData {
            session_id,
            id: id.to_ascii_lowercase(),
            mime: blob.mime,
            bytes: len,
        },
    )
    .await?;
    let sent = tokio::io::copy(&mut file.take(len), write).await?;
    if sent != len {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "cached media shrank while sending",
        ));
    }
    write.flush().await
}

async fn wait_for_session(
    status: &mut watch::Receiver<DaemonStatus>,
    host_hint: Option<&str>,
    target: &str,
    until: &[SessionStatus],
    timeout_secs: u64,
) -> Response {
    let matches_target = |st: SessionStatus| -> bool {
        if until.is_empty() {
            st.is_resting()
        } else {
            until.contains(&st)
        }
    };

    // Resolve target -> canonical (host_id, session_id) once so renames mid-wait never break.
    let resolved = {
        let snap = status.borrow_and_update();
        snap.resolve_session_target(host_hint, target)
            .map(|s| (s.effective_host().to_owned(), s.id.clone()))
    };
    let (host_id, id) = match resolved {
        Ok(pair) => pair,
        Err(msg) => return Response::error(msg),
    };

    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs.clamp(1, 300));
    loop {
        let found = {
            let snap = status.borrow_and_update();
            snap.sessions
                .iter()
                .find(|s| s.id == id && s.effective_host().eq_ignore_ascii_case(&host_id))
                .map(|s| (s.status, s.summary.clone()))
        };
        let Some((st, summary)) = found else {
            return Response::error(format!("session deleted while waiting: {id}"));
        };
        if matches_target(st) {
            return Response::WaitResult {
                host_id: if is_local_host(&host_id) {
                    String::new()
                } else {
                    host_id
                },
                session_id: id,
                status: st,
                timed_out: false,
                summary,
            };
        }
        match tokio::time::timeout_at(deadline, status.changed()).await {
            Ok(Ok(())) => continue,
            Ok(Err(_)) => return Response::error("veltermd shut down while waiting"),
            Err(_) => {
                let snap = status.borrow();
                let (st, summary) = snap
                    .sessions
                    .iter()
                    .find(|s| s.id == id && s.effective_host().eq_ignore_ascii_case(&host_id))
                    .map(|s| (s.status, s.summary.clone()))
                    .unwrap_or((SessionStatus::Dead, String::new()));
                return Response::WaitResult {
                    host_id: if is_local_host(&host_id) {
                        String::new()
                    } else {
                        host_id
                    },
                    session_id: id,
                    status: st,
                    timed_out: true,
                    summary,
                };
            }
        }
    }
}

async fn write_line<W: AsyncWrite + Unpin>(
    write: &mut W,
    response: &Response,
) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(response)?;
    line.push(b'\n');
    write.write_all(&line).await
}

async fn write_chunked_pty_data<W: AsyncWrite + Unpin>(
    write: &mut W,
    data: &[u8],
    out_frame: &mut Vec<u8>,
) -> std::io::Result<()> {
    for chunk in data.chunks(PTY_REPLAY_CHUNK_SIZE) {
        out_frame.clear();
        encode_pty_frame(out_frame, PTY_FRAME_DATA, chunk);
        write.write_all(out_frame).await?;
    }
    Ok(())
}

fn encode_size_frame(out: &mut Vec<u8>, size: PtySize) {
    encode_pty_resize(out, size.cols, size.rows, size.xpixel, size.ypixel);
}

#[allow(clippy::too_many_arguments)]
async fn run_attach_stream<R, W>(
    mut read: R,
    mut write: W,
    mut in_buf: Vec<u8>,
    pty: Arc<PtyManager>,
    remote: Option<Arc<MeshManager>>,
    status: &watch::Receiver<DaemonStatus>,
    host_hint: Option<&str>,
    target: &str,
    size: PtySize,
    mirror: bool,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send,
{
    let resolved = {
        let snap = status.borrow();
        snap.resolve_session_target(host_hint, target)
            .map(|s| (s.effective_host().to_owned(), s.id.clone()))
    };
    let (host_id, session_id) = match resolved {
        Ok(pair) => pair,
        Err(msg) => {
            let mut frame = Vec::new();
            encode_pty_frame(&mut frame, PTY_FRAME_ERROR, msg.as_bytes());
            let _ = write.write_all(&frame).await;
            return Ok(());
        }
    };

    if !is_local_host(&host_id) {
        if let Some(rm) = remote {
            return Box::pin(rm.proxy_attach(
                &host_id,
                &session_id,
                size.cols,
                size.rows,
                size.xpixel,
                size.ypixel,
                mirror,
                read,
                write,
                in_buf,
            ))
            .await;
        }
        let mut frame = Vec::new();
        encode_pty_frame(
            &mut frame,
            PTY_FRAME_ERROR,
            format!("remote host '{host_id}' unavailable").as_bytes(),
        );
        let _ = write.write_all(&frame).await;
        return Ok(());
    }

    let mut handle = match pty.attach(
        &session_id,
        size.cols,
        size.rows,
        size.xpixel,
        size.ypixel,
        mirror,
    ) {
        Ok(h) => h,
        Err(e) => {
            let mut frame = Vec::new();
            encode_pty_frame(&mut frame, PTY_FRAME_ERROR, format!("{e:#}").as_bytes());
            let _ = write.write_all(&frame).await;
            return Ok(());
        }
    };

    let mut out_frame = Vec::with_capacity(8192);
    if let Some(current) = handle.mirror_size {
        // Mirror clients learn the session's size before the replay rendered at it.
        encode_size_frame(&mut out_frame, current);
        write.write_all(&out_frame).await?;
        out_frame.clear();
    }
    if !handle.initial_replay.is_empty() {
        write_chunked_pty_data(&mut write, &handle.initial_replay, &mut out_frame).await?;
        out_frame.clear();
    }

    // Decouple PTY stdin writes into a bounded worker task so a child that stops reading stdin
    // can never block this attach stream's PTY output loop or resize handling.
    let (write_tx, mut write_rx) = mpsc::channel::<Vec<u8>>(64);
    let writer_session = Arc::clone(&handle.session);
    let writer_task = tokio::spawn(async move {
        while let Some(data) = write_rx.recv().await {
            if writer_session.write_all(&data).await.is_err() {
                break;
            }
        }
    });

    if let Some(seq) = handle.in_band_resize_notify.take() {
        let _ = write_tx.try_send(seq);
    }

    // Drain any client frames pipelined immediately after the Attach JSON line.
    if !process_client_frames(&mut in_buf, &handle.session, mirror, &write_tx).await {
        writer_task.abort();
        return Ok(());
    }

    let mut tmp = [0u8; 16 * 1024];
    loop {
        tokio::select! {
            batch = handle.next_batch(128 * 1024) => {
                match batch {
                    ClientBatch::Data(chunk) => {
                        if write_chunked_pty_data(&mut write, &chunk, &mut out_frame).await.is_err() {
                            break;
                        }
                    }
                    ClientBatch::Size(current) => {
                        out_frame.clear();
                        encode_size_frame(&mut out_frame, current);
                        if write.write_all(&out_frame).await.is_err() {
                            break;
                        }
                    }
                    ClientBatch::Resync(current, chunk) => {
                        if mirror {
                            out_frame.clear();
                            encode_size_frame(&mut out_frame, current);
                            if write.write_all(&out_frame).await.is_err() {
                                break;
                            }
                        }
                        if write_chunked_pty_data(&mut write, &chunk, &mut out_frame).await.is_err() {
                            break;
                        }
                    }
                    ClientBatch::Exited => {
                        out_frame.clear();
                        if let Some(code) = handle.session.exit_code() {
                            encode_pty_frame(&mut out_frame, PTY_FRAME_EXITED, &code.to_le_bytes());
                        } else {
                            encode_pty_frame(&mut out_frame, PTY_FRAME_EXITED, &[]);
                        }
                        let _ = write.write_all(&out_frame).await;
                        break;
                    }
                }
            }
            res = read.read(&mut tmp) => {
                match res {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        in_buf.extend_from_slice(&tmp[..n]);
                        if !process_client_frames(&mut in_buf, &handle.session, mirror, &write_tx).await {
                            break;
                        }
                    }
                }
            }
        }
    }
    drop(write_tx);
    writer_task.abort();
    Ok(())
}

/// Applies buffered client frames: DATA is written to the PTY; RESIZE resizes the session
/// unless this is a `mirror` client (mirror clients never change the session size).
async fn process_client_frames(
    in_buf: &mut Vec<u8>,
    session: &crate::pty::PtySession,
    mirror: bool,
    write_tx: &mpsc::Sender<Vec<u8>>,
) -> bool {
    let mut coalesced_input = Vec::new();
    let ok = drain_pty_frames(in_buf, |tag, payload| {
        match tag {
            PTY_FRAME_DATA => {
                if !payload.is_empty() {
                    coalesced_input.extend_from_slice(payload);
                }
            }
            PTY_FRAME_RESIZE if !mirror => {
                if let Some((cols, rows, xpixel, ypixel)) = decode_pty_resize(payload)
                    && let Some(seq) = session.resize(cols, rows, xpixel, ypixel)
                {
                    coalesced_input.extend_from_slice(&seq);
                }
            }
            _ => {}
        }
        true
    });
    if ok.is_err() {
        return false;
    }
    if in_buf.is_empty() && in_buf.capacity() > 64 * 1024 {
        in_buf.shrink_to(16 * 1024);
    }
    if !coalesced_input.is_empty() {
        match write_tx.try_send(coalesced_input) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(data)) => {
                // Bounded wait so a momentarily full stdin pipe backpressures briefly
                // without hanging the attach stream's output loop indefinitely.
                let _ = tokio::time::timeout(Duration::from_millis(50), write_tx.send(data)).await;
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use velterm_core::model::{Group, Session};
    use std::collections::HashMap;
    use std::path::Path;
    use std::process::{Command as StdCommand, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempTestDir {
        path: PathBuf,
    }

    impl TempTestDir {
        fn new(label: &str) -> Self {
            let seq = TEST_DIR_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "velterm-ipc-{label}-{}-{seq}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    struct TestServer {
        dir: TempTestDir,
        sock_path: PathBuf,
        hub: Arc<Hub>,
        pty: Arc<PtyManager>,
        media: Arc<MediaLibrary>,
        media_rx: mpsc::UnboundedReceiver<crate::media::MediaUpdate>,
        deps: ConnDeps,
        handler: tokio::task::JoinHandle<()>,
    }

    impl TestServer {
        fn start(label: &str) -> Self {
            let dir = TempTestDir::new(label);
            let sock_path = dir.path().join("velterm-test.sock");
            let Claim::Ours(hub) = claim_at(sock_path.clone()).expect("claim_at failed") else {
                panic!("expected Claim::Ours on fresh socket path");
            };
            let (exited_tx, _exited_rx) = mpsc::unbounded_channel();
            let pty = PtyManager::new(exited_tx);
            let (tx, mut rx) = mpsc::channel::<Incoming>(128);
            let (media, media_rx) =
                MediaLibrary::start(crate::media::MediaPaths::under(&dir.path().join("media")));
            let deps = hub.conn_deps(tx.clone(), Arc::clone(&pty), None, Some(Arc::clone(&media)));
            hub.spawn_socket(tx, Arc::clone(&pty), None, Some(Arc::clone(&media)));

            let hub_task = Arc::clone(&hub);
            let pty_task = Arc::clone(&pty);
            let handler = tokio::spawn(async move {
                let mut status = DaemonStatus::default();
                let mut next_id: u64 = 1;
                let mut session_cmds: HashMap<String, String> = HashMap::new();

                while let Some((req, reply)) = rx.recv().await {
                    match req {
                        Request::CreateGroup {
                            name, directory, ..
                        } => {
                            let id = format!("g{next_id}");
                            next_id += 1;
                            let group = Group {
                                id,
                                name,
                                directory,
                                collapsed: false,
                                host_id: String::new(),
                            };
                            status.groups.push(group.clone());
                            status.revision += 1;
                            hub_task.publish_status(status.clone());
                            reply.send(Response::Group(Box::new(group)));
                        }
                        Request::RenameGroup { group_id, name, .. } => {
                            if let Some(g) = status.groups.iter_mut().find(|g| g.id == group_id) {
                                g.name = name;
                                let updated = g.clone();
                                status.revision += 1;
                                hub_task.publish_status(status.clone());
                                reply.send(Response::Group(Box::new(updated)));
                            } else {
                                reply.send(Response::error(format!("group not found: {group_id}")));
                            }
                        }
                        Request::DeleteGroup { group_id, .. } => {
                            if let Some(pos) = status.groups.iter().position(|g| g.id == group_id) {
                                let removed = status.groups.remove(pos);
                                status.revision += 1;
                                hub_task.publish_status(status.clone());
                                reply.send(Response::ok(format!("deleted {}", removed.name)));
                            } else {
                                reply.send(Response::error(format!("group not found: {group_id}")));
                            }
                        }
                        Request::CreateSession {
                            name,
                            tool,
                            directory,
                            group_id,
                            prompt,
                            ..
                        } => {
                            let id = format!("s{next_id}");
                            next_id += 1;
                            let dir = directory.unwrap_or_else(|| "/tmp".to_owned());
                            let shell_cmd = prompt.unwrap_or_default();
                            let spawn_res = if shell_cmd.is_empty() {
                                Ok(())
                            } else {
                                pty_task.spawn(&id, &dir, &shell_cmd, &[]).map(|_| ())
                            };
                            match spawn_res {
                                Ok(()) => {
                                    session_cmds.insert(id.clone(), shell_cmd);
                                    let sess = Session {
                                        id,
                                        name: name.unwrap_or_else(|| "test".to_owned()),
                                        tool: tool.unwrap_or_else(|| "shell".to_owned()),
                                        group_id: group_id.unwrap_or_default(),
                                        directory: dir,
                                        agent_session_id: None,
                                        worktree_branch: None,
                                        worktree_repo: None,
                                        status: SessionStatus::Working,
                                        summary: String::new(),
                                        archived: false,
                                        created_at: 0,
                                        updated_at: 0,
                                        host_id: String::new(),
                                        media_count: 0,
                                        media_revision: 0,
                                    };
                                    status.sessions.push(sess.clone());
                                    status.revision += 1;
                                    hub_task.publish_status(status.clone());
                                    reply.send(Response::Session(Box::new(sess)));
                                }
                                Err(e) => reply.send(Response::error(format!("{e:#}"))),
                            }
                        }
                        Request::ReadPane {
                            session_id,
                            lines,
                            ansi,
                            ..
                        } => match pty_task.capture_pane(&session_id, lines, ansi) {
                            Ok(content) => {
                                let st = status
                                    .find_session(&session_id)
                                    .map_or(SessionStatus::Dead, |s| s.status);
                                reply.send(Response::Pane {
                                    host_id: String::new(),
                                    session_id,
                                    status: st,
                                    content,
                                });
                            }
                            Err(e) => reply.send(Response::error(format!("{e:#}"))),
                        },
                        Request::SendKeys {
                            session_id, keys, ..
                        } => {
                            let pty_c = Arc::clone(&pty_task);
                            tokio::spawn(async move {
                                match pty_c.send_keys(&session_id, &keys).await {
                                    Ok(()) => reply.send(Response::ok("keys sent")),
                                    Err(e) => reply.send(Response::error(format!("{e:#}"))),
                                }
                            });
                        }
                        Request::RestartSession { session_id, .. } => {
                            if let Some(s) = status.sessions.iter_mut().find(|s| s.id == session_id)
                            {
                                pty_task.kill_and_wait(&session_id).await;
                                let cmd = session_cmds
                                    .get(&session_id)
                                    .cloned()
                                    .unwrap_or_default();
                                match pty_task.spawn(&session_id, &s.directory, &cmd, &[]) {
                                    Ok(_) => {
                                        s.status = SessionStatus::Working;
                                        let updated = s.clone();
                                        status.revision += 1;
                                        hub_task.publish_status(status.clone());
                                        reply.send(Response::Session(Box::new(updated)));
                                    }
                                    Err(e) => reply.send(Response::error(format!("{e:#}"))),
                                }
                            } else {
                                reply.send(Response::error(format!(
                                    "session not found: {session_id}"
                                )));
                            }
                        }
                        Request::KillSession { session_id, .. } => {
                            if let Some(s) = status.sessions.iter_mut().find(|s| s.id == session_id)
                            {
                                pty_task.kill_and_wait(&session_id).await;
                                s.status = SessionStatus::Dead;
                                status.revision += 1;
                                hub_task.publish_status(status.clone());
                                reply.send(Response::ok("session killed"));
                            } else {
                                reply.send(Response::error(format!(
                                    "session not found: {session_id}"
                                )));
                            }
                        }
                        Request::GetDiff { session_id, .. } => {
                            let found = status
                                .find_session(&session_id)
                                .map(|s| (s.id.clone(), s.directory.clone()));
                            if let Some((sid, dir)) = found {
                                tokio::spawn(async move {
                                    let res = tokio::task::spawn_blocking(move || {
                                        crate::git::collect_session_diff(&sid, &dir)
                                    })
                                    .await;
                                    match res {
                                        Ok(Ok(diff)) => reply.send(Response::Diff(Box::new(diff))),
                                        Ok(Err(e)) => reply.send(Response::error(format!("{e:#}"))),
                                        Err(e) => reply.send(Response::error(format!("{e}"))),
                                    }
                                });
                            } else {
                                reply.send(Response::error(format!(
                                    "session not found: {session_id}"
                                )));
                            }
                        }
                        Request::Show { session_id, .. } => {
                            if let Some(sid) = session_id {
                                hub_task.broadcast(Response::FocusSession {
                                    host_id: String::new(),
                                    session_id: sid,
                                });
                            }
                            reply.send(Response::ok("shown"));
                        }
                        Request::AcknowledgeSession { session_id, .. } => {
                            if let Some(s) = status.sessions.iter_mut().find(|s| s.id == session_id)
                            {
                                s.status = SessionStatus::Finished;
                                s.summary = "done".to_owned();
                                status.revision += 1;
                                hub_task.publish_status(status.clone());
                                reply.send(Response::ok("acknowledged"));
                            } else {
                                reply.send(Response::error(format!(
                                    "session not found: {session_id}"
                                )));
                            }
                        }
                        Request::Quit => {
                            reply.send_and_ack(Response::ok("bye")).await;
                            break;
                        }
                        other => {
                            reply.send(Response::error(format!("unhandled in test: {other:?}")));
                        }
                    }
                }
            });

            Self {
                dir,
                sock_path,
                hub,
                pty,
                media,
                media_rx,
                deps,
                handler,
            }
        }

        async fn shutdown(self) {
            self.pty.kill_all_and_wait().await;
            self.handler.abort();
            self.hub.close();
        }
    }

    struct TestClient {
        reader: tokio::io::BufReader<Box<dyn AsyncRead + Unpin + Send>>,
        write: Box<dyn AsyncWrite + Unpin + Send>,
        buf: Vec<u8>,
    }

    impl TestClient {
        fn from_halves(
            read: impl AsyncRead + Unpin + Send + 'static,
            write: impl AsyncWrite + Unpin + Send + 'static,
        ) -> Self {
            Self {
                reader: tokio::io::BufReader::new(Box::new(read)),
                write: Box::new(write),
                buf: Vec::with_capacity(1024),
            }
        }

        async fn connect(sock_path: &Path) -> Self {
            let stream = tokio::net::UnixStream::connect(sock_path)
                .await
                .expect("connect to test unix socket");
            let (read, write) = stream.into_split();
            Self::from_halves(read, write)
        }

        async fn connect_tcp(addr: std::net::SocketAddr) -> Self {
            let stream = tokio::net::TcpStream::connect(addr)
                .await
                .expect("connect to test tcp listener");
            let (read, write) = stream.into_split();
            Self::from_halves(read, write)
        }

        async fn send(&mut self, req: &Request) -> Response {
            let mut line = serde_json::to_vec(req).expect("serialize request");
            line.push(b'\n');
            self.write.write_all(&line).await.expect("write request");
            self.read_response().await
        }

        async fn send_raw(&mut self, bytes: &[u8]) -> Response {
            self.write.write_all(bytes).await.expect("write raw bytes");
            self.read_response().await
        }

        async fn read_response(&mut self) -> Response {
            let outcome = tokio::time::timeout(
                Duration::from_secs(3),
                read_bounded_line(&mut self.reader, &mut self.buf, IPC_MAX_LINE_BYTES),
            )
            .await
            .expect("timed out reading IPC response")
            .expect("io error reading IPC response");
            assert!(matches!(outcome, ReadLineOutcome::Line));
            let s = std::str::from_utf8(&self.buf).expect("utf-8 response");
            serde_json::from_str::<Response>(s.trim()).expect("deserialize response")
        }
    }

    #[tokio::test]
    async fn ipc_claim_lock_groups_status_watch_and_wait_rpcs() {
        let server = TestServer::start("groups");

        // Second claim on the same socket path must detect the running instance via flock.
        assert!(matches!(
            claim_at(server.sock_path.clone()).expect("second claim_at"),
            Claim::Running
        ));

        let mut client = TestClient::connect(&server.sock_path).await;

        // Initial Status RPC.
        let Response::Status(st0) = client.send(&Request::Status).await else {
            panic!("expected Status");
        };
        assert!(st0.groups.is_empty());
        assert!(st0.sessions.is_empty());

        // Subscribe a Watch client and consume its initial snapshot.
        let mut watcher = TestClient::connect(&server.sock_path).await;
        let Response::Status(w0) = watcher.send(&Request::Watch).await else {
            panic!("expected initial Watch Status");
        };
        assert!(w0.groups.is_empty());

        // CreateGroup -> Status + Watch update.
        let Response::Group(created) = client
            .send(&Request::CreateGroup {
                host_id: None,
                name: "backend".to_owned(),
                directory: "/tmp".to_owned(),
            })
            .await
        else {
            panic!("expected Group response");
        };
        assert_eq!(created.name, "backend");

        let Response::Status(w1) = watcher.read_response().await else {
            panic!("expected Watch Status after CreateGroup");
        };
        assert_eq!(w1.groups.len(), 1);
        assert_eq!(w1.groups[0].name, "backend");

        // RenameGroup -> verified via Status.
        let Response::Group(renamed) = client
            .send(&Request::RenameGroup {
                host_id: None,
                group_id: created.id.clone(),
                name: "platform".to_owned(),
            })
            .await
        else {
            panic!("expected Group response on rename");
        };
        assert_eq!(renamed.name, "platform");
        let _ = watcher.read_response().await;

        let Response::Status(st1) = client.send(&Request::Status).await else {
            panic!("expected Status");
        };
        assert_eq!(st1.groups[0].name, "platform");

        // Broadcast FocusSession via Show -> Watch receives it.
        let Response::Ok { .. } = client
            .send(&Request::Show {
                host_id: None,
                session_id: Some("sess-focus".to_owned()),
            })
            .await
        else {
            panic!("expected Ok on Show");
        };
        let Response::FocusSession { session_id, .. } = watcher.read_response().await else {
            panic!("expected FocusSession broadcast");
        };
        assert_eq!(session_id, "sess-focus");

        // DeleteGroup -> removed from Status.
        let Response::Ok { .. } = client
            .send(&Request::DeleteGroup {
                host_id: None,
                group_id: created.id,
            })
            .await
        else {
            panic!("expected Ok on DeleteGroup");
        };
        let Response::Status(st2) = client.send(&Request::Status).await else {
            panic!("expected Status");
        };
        assert!(st2.groups.is_empty());

        // WaitSession: missing session returns Error; live session resolves on status transition.
        let Response::Error { message } = client
            .send(&Request::WaitSession {
                host_id: None,
                session_id: "nonexistent".to_owned(),
                until: vec![],
                timeout_secs: 1,
            })
            .await
        else {
            panic!("expected Error for missing WaitSession target");
        };
        assert!(message.contains("session not found"));

        let Response::Session(sess) = client
            .send(&Request::CreateSession {
                host_id: None,
                name: Some("wait-target".to_owned()),
                tool: Some("shell".to_owned()),
                directory: Some("/tmp".to_owned()),
                group_id: None,
                prompt: None,
                saved_prompt: None,
                worktree: false,
            })
            .await
        else {
            panic!("expected Session");
        };
        let sock_for_wait = server.sock_path.clone();
        let wait_sid = sess.id.clone();
        let wait_task = tokio::spawn(async move {
            let mut waiter = TestClient::connect(&sock_for_wait).await;
            waiter
                .send(&Request::WaitSession {
                    host_id: None,
                    session_id: wait_sid,
                    until: vec![SessionStatus::Finished],
                    timeout_secs: 5,
                })
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        let Response::Ok { .. } = client
            .send(&Request::AcknowledgeSession {
                host_id: None,
                session_id: sess.id.clone(),
            })
            .await
        else {
            panic!("expected Ok on AcknowledgeSession");
        };
        let Response::WaitResult {
            session_id: waited_id,
            status: waited_status,
            timed_out,
            summary,
            ..
        } = wait_task.await.expect("wait task join")
        else {
            panic!("expected WaitResult");
        };
        assert_eq!(waited_id, sess.id);
        assert_eq!(waited_status, SessionStatus::Finished);
        assert!(!timed_out);
        assert_eq!(summary, "done");

        server.shutdown().await;
    }

    #[tokio::test]
    async fn ipc_malformed_json_and_invalid_utf8_recover_cleanly() {
        let server = TestServer::start("malformed");
        let mut client = TestClient::connect(&server.sock_path).await;

        // 1) Malformed JSON returns structured Response::Error.
        let Response::Error { message } = client.send_raw(b"{not valid json\n").await else {
            panic!("expected Error on malformed JSON");
        };
        assert!(
            message.contains("invalid request"),
            "unexpected error message: {message}"
        );

        // 2) Blank lines are ignored and subsequent valid RPCs succeed on the same connection.
        client
            .write
            .write_all(b"   \n\n")
            .await
            .expect("write blank lines");
        let Response::Status(_) = client.send(&Request::Status).await else {
            panic!("expected valid Status after malformed JSON");
        };

        // 3) Invalid UTF-8 bytes return structured Response::Error without crashing the connection.
        let Response::Error { message: utf8_err } =
            client.send_raw(&[0xff, 0xfe, b'\n']).await
        else {
            panic!("expected Error on invalid UTF-8");
        };
        assert!(
            utf8_err.contains("invalid utf-8"),
            "unexpected utf-8 error message: {utf8_err}"
        );

        let Response::Status(_) = client.send(&Request::Status).await else {
            panic!("expected valid Status after invalid UTF-8");
        };

        server.shutdown().await;
    }

    #[tokio::test]
    async fn ipc_concurrent_clients_parallel_rpcs() {
        let server = TestServer::start("concurrent");
        let sock = server.sock_path.clone();

        let worker = |idx: usize| {
            let sock = sock.clone();
            async move {
                let mut c = TestClient::connect(&sock).await;
                let Response::Group(g) = c
                    .send(&Request::CreateGroup {
                        host_id: None,
                        name: format!("grp-{idx}"),
                        directory: "/tmp".to_owned(),
                    })
                    .await
                else {
                    panic!("expected Group in worker {idx}");
                };
                let Response::Status(st) = c.send(&Request::Status).await else {
                    panic!("expected Status in worker {idx}");
                };
                assert!(st.groups.iter().any(|item| item.id == g.id));
                let Response::Group(renamed) = c
                    .send(&Request::RenameGroup {
                        host_id: None,
                        group_id: g.id.clone(),
                        name: format!("grp-{idx}-renamed"),
                    })
                    .await
                else {
                    panic!("expected renamed Group in worker {idx}");
                };
                assert_eq!(renamed.name, format!("grp-{idx}-renamed"));
                let Response::Ok { .. } = c
                    .send(&Request::DeleteGroup {
                        host_id: None,
                        group_id: g.id,
                    })
                    .await
                else {
                    panic!("expected Ok deleting group in worker {idx}");
                };
            }
        };

        tokio::join!(
            worker(0),
            worker(1),
            worker(2),
            worker(3),
            worker(4),
            worker(5),
            worker(6),
            worker(7),
        );

        let mut verify = TestClient::connect(&server.sock_path).await;
        let Response::Status(final_st) = verify.send(&Request::Status).await else {
            panic!("expected final Status");
        };
        assert!(
            final_st.groups.is_empty(),
            "all concurrently created groups should have been deleted cleanly"
        );

        server.shutdown().await;
    }

    #[tokio::test]
    async fn ipc_session_lifecycle_attach_stream_restart_and_kill() {
        let server = TestServer::start("pty-lifecycle");
        let mut client = TestClient::connect(&server.sock_path).await;

        // 1) Spawn a live PTY session via CreateSession.
        let Response::Session(sess) = client
            .send(&Request::CreateSession {
                host_id: None,
                name: Some("ipc-sh".to_owned()),
                tool: Some("shell".to_owned()),
                directory: Some("/tmp".to_owned()),
                group_id: None,
                prompt: Some("printf 'hello_ipc\\n'; exec cat".to_owned()),
                saved_prompt: None,
                worktree: false,
            })
            .await
        else {
            panic!("expected Session on CreateSession");
        };

        // 2) Poll ReadPane until initial output arrives.
        let mut pane = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if let Response::Pane { content, .. } = client
                .send(&Request::ReadPane {
                    host_id: None,
                    session_id: sess.id.clone(),
                    lines: 40,
                    ansi: false,
                })
                .await
                && content.contains("hello_ipc")
            {
                pane = content;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(pane.contains("hello_ipc"), "unexpected pane: {pane:?}");

        // 3) SendKeys into the live PTY and confirm echoed text via ReadPane.
        let Response::Ok { .. } = client
            .send(&Request::SendKeys {
                host_id: None,
                session_id: sess.id.clone(),
                keys: vec!["from_send_keys".to_owned(), "Enter".to_owned()],
            })
            .await
        else {
            panic!("expected Ok on SendKeys");
        };
        let mut saw_keys = false;
        let keys_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < keys_deadline {
            if let Response::Pane { content, .. } = client
                .send(&Request::ReadPane {
                    host_id: None,
                    session_id: sess.id.clone(),
                    lines: 40,
                    ansi: false,
                })
                .await
                && content.contains("from_send_keys")
            {
                saw_keys = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(saw_keys, "expected SendKeys payload in ReadPane");

        // 4) Attach to nonexistent session returns PTY_FRAME_ERROR cleanly.
        {
            let mut bad_stream = tokio::net::UnixStream::connect(&server.sock_path)
                .await
                .expect("connect bad attach");
            let mut req_line = serde_json::to_vec(&Request::Attach {
                host_id: None,
                session_id: "does-not-exist".to_owned(),
                cols: 80,
                rows: 24,
                xpixel: 640,
                ypixel: 384,
                mirror: false,
            })
            .unwrap();
            req_line.push(b'\n');
            bad_stream.write_all(&req_line).await.unwrap();
            let mut rx_buf = Vec::new();
            let mut tmp = [0u8; 1024];
            let mut err_frame = None;
            let err_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while tokio::time::Instant::now() < err_deadline && err_frame.is_none() {
                let n = tokio::time::timeout(Duration::from_millis(500), bad_stream.read(&mut tmp))
                    .await
                    .unwrap()
                    .unwrap();
                if n == 0 {
                    break;
                }
                rx_buf.extend_from_slice(&tmp[..n]);
                drain_pty_frames(&mut rx_buf, |tag, payload| {
                    if tag == PTY_FRAME_ERROR {
                        err_frame = Some(String::from_utf8_lossy(payload).into_owned());
                    }
                    true
                })
                .unwrap();
            }
            assert!(
                err_frame
                    .as_deref()
                    .is_some_and(|m| m.contains("session not found")),
                "expected PTY_FRAME_ERROR, got {err_frame:?}"
            );
        }

        // 5) Attach to live session: verify initial replay + resize + live output + clean detach.
        {
            let attach_stream = tokio::net::UnixStream::connect(&server.sock_path)
                .await
                .expect("connect live attach");
            let (mut a_read, mut a_write) = attach_stream.into_split();
            let mut req_line = serde_json::to_vec(&Request::Attach {
                host_id: None,
                session_id: sess.id.clone(),
                cols: 80,
                rows: 24,
                xpixel: 640,
                ypixel: 384,
                mirror: false,
            })
            .unwrap();
            req_line.push(b'\n');
            a_write.write_all(&req_line).await.unwrap();

            let mut frame_buf = Vec::new();
            let mut collected = Vec::new();
            let mut tmp = [0u8; 4096];
            let replay_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while tokio::time::Instant::now() < replay_deadline {
                let n = tokio::time::timeout(Duration::from_millis(500), a_read.read(&mut tmp))
                    .await
                    .unwrap()
                    .unwrap();
                assert!(n > 0, "attach stream closed unexpectedly during replay");
                frame_buf.extend_from_slice(&tmp[..n]);
                drain_pty_frames(&mut frame_buf, |tag, payload| {
                    assert_eq!(tag, PTY_FRAME_DATA);
                    collected.extend_from_slice(payload);
                    true
                })
                .unwrap();
                let s = String::from_utf8_lossy(&collected);
                if s.contains("hello_ipc") && s.contains("from_send_keys") {
                    break;
                }
            }
            let replay_text = String::from_utf8_lossy(&collected);
            assert!(replay_text.contains("hello_ipc"));
            assert!(replay_text.contains("from_send_keys"));
            assert!(server.pty.has_clients(&sess.id));

            // Send binary RESIZE + DATA frames and verify live echoed PTY output arrives.
            let mut out_frames = Vec::new();
            encode_pty_resize(&mut out_frames, 100, 30, 800, 480);
            encode_pty_frame(&mut out_frames, PTY_FRAME_DATA, b"from_attach_live\n");
            a_write.write_all(&out_frames).await.unwrap();

            let live_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while tokio::time::Instant::now() < live_deadline {
                let n = tokio::time::timeout(Duration::from_millis(500), a_read.read(&mut tmp))
                    .await
                    .unwrap()
                    .unwrap();
                assert!(n > 0, "attach stream closed unexpectedly during live read");
                frame_buf.extend_from_slice(&tmp[..n]);
                drain_pty_frames(&mut frame_buf, |tag, payload| {
                    assert_eq!(tag, PTY_FRAME_DATA);
                    collected.extend_from_slice(payload);
                    true
                })
                .unwrap();
                if String::from_utf8_lossy(&collected).contains("from_attach_live") {
                    break;
                }
            }
            assert!(String::from_utf8_lossy(&collected).contains("from_attach_live"));
            // Dropping a_read / a_write detaches cleanly.
        }

        // Wait briefly for server attach task to observe EOF and detach client.
        let detach_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < detach_deadline && server.pty.has_clients(&sess.id) {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            !server.pty.has_clients(&sess.id),
            "detached client must be removed from PtySession"
        );

        // 6) RestartSession respawns a fresh PTY cleanly.
        let Response::Session(restarted) = client
            .send(&Request::RestartSession {
                host_id: None,
                session_id: sess.id.clone(),
            })
            .await
        else {
            panic!("expected Session on RestartSession");
        };
        assert_eq!(restarted.id, sess.id);
        let mut restarted_pane = String::new();
        let restart_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < restart_deadline {
            if let Response::Pane { content, .. } = client
                .send(&Request::ReadPane {
                    host_id: None,
                    session_id: sess.id.clone(),
                    lines: 40,
                    ansi: false,
                })
                .await
                && content.contains("hello_ipc")
            {
                restarted_pane = content;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(restarted_pane.contains("hello_ipc"));
        assert!(
            !restarted_pane.contains("from_attach_live"),
            "restarted session must have a fresh terminal buffer"
        );

        // 7) KillSession terminates the PTY and marks session Dead.
        let Response::Ok { .. } = client
            .send(&Request::KillSession {
                host_id: None,
                session_id: sess.id.clone(),
            })
            .await
        else {
            panic!("expected Ok on KillSession");
        };
        assert!(!server.pty.is_live(&sess.id));
        let Response::Status(st_after_kill) = client.send(&Request::Status).await else {
            panic!("expected Status after KillSession");
        };
        assert_eq!(
            st_after_kill.find_session(&sess.id).map(|s| s.status),
            Some(SessionStatus::Dead)
        );

        server.shutdown().await;
    }

    type FrameReader = tokio::net::unix::OwnedReadHalf;

    /// Opens an attach stream by writing `attach_json` verbatim as the request line.
    async fn open_attach(
        sock_path: &Path,
        attach_json: &[u8],
    ) -> (FrameReader, tokio::net::unix::OwnedWriteHalf) {
        let stream = tokio::net::UnixStream::connect(sock_path)
            .await
            .expect("connect attach");
        let (read, mut write) = stream.into_split();
        let mut line = attach_json.to_vec();
        line.push(b'\n');
        write.write_all(&line).await.unwrap();
        (read, write)
    }

    /// Reads frames into `frames` until `done(frames)` holds (3 s deadline).
    async fn read_frames_until(
        read: &mut FrameReader,
        buf: &mut Vec<u8>,
        frames: &mut Vec<(u8, Vec<u8>)>,
        what: &str,
        done: impl Fn(&[(u8, Vec<u8>)]) -> bool,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut tmp = [0u8; 4096];
        while !done(frames) {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!left.is_zero(), "timed out waiting for {what}; frames: {frames:?}");
            let Ok(res) = tokio::time::timeout(left, read.read(&mut tmp)).await else {
                continue;
            };
            let n = res.expect("attach read");
            assert!(n > 0, "attach stream closed while waiting for {what}");
            buf.extend_from_slice(&tmp[..n]);
            drain_pty_frames(buf, |tag, payload| {
                frames.push((tag, payload.to_vec()));
                true
            })
            .unwrap();
        }
    }

    fn data_text(frames: &[(u8, Vec<u8>)]) -> String {
        frames
            .iter()
            .filter(|(tag, _)| *tag == PTY_FRAME_DATA)
            .map(|(_, p)| String::from_utf8_lossy(p).into_owned())
            .collect()
    }

    fn size_frames(frames: &[(u8, Vec<u8>)]) -> Vec<(u16, u16)> {
        frames
            .iter()
            .filter(|(tag, _)| *tag == PTY_FRAME_RESIZE)
            .map(|(_, p)| {
                let (c, r, _, _) = decode_pty_resize(p).expect("8-byte size payload");
                (c, r)
            })
            .collect()
    }

    fn attach_json(session_id: &str, cols: u16, rows: u16, mirror: bool) -> Vec<u8> {
        serde_json::to_vec(&Request::Attach {
            host_id: None,
            session_id: session_id.to_owned(),
            cols,
            rows,
            xpixel: 0,
            ypixel: 0,
            mirror,
        })
        .unwrap()
    }

    async fn wait_session_size(session: &crate::pty::PtySession, cols: u16, rows: u16) {
        let want = ((cols as usize, rows as usize), (cols, rows));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while session.term_and_winsize() != want && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(session.term_and_winsize(), want, "Term / TIOCGWINSZ size");
    }

    #[tokio::test]
    async fn ipc_mirror_attach_keeps_session_size_and_streams_size_frames() {
        let server = TestServer::start("pty-mirror");
        let mut client = TestClient::connect(&server.sock_path).await;
        let Response::Session(sess) = client
            .send(&Request::CreateSession {
                host_id: None,
                name: Some("mirror-sh".to_owned()),
                tool: Some("shell".to_owned()),
                directory: Some("/tmp".to_owned()),
                group_id: None,
                prompt: Some("printf 'mirror_ready\\n'; exec cat".to_owned()),
                saved_prompt: None,
                worktree: false,
            })
            .await
        else {
            panic!("expected Session on CreateSession");
        };
        let session = server.pty.get(&sess.id).expect("live PTY session");

        // 1) A normal (desktop) client sets the session to a known size.
        let (mut desk_read, mut desk_write) =
            open_attach(&server.sock_path, &attach_json(&sess.id, 100, 30, false)).await;
        let (mut desk_buf, mut desk_frames) = (Vec::new(), Vec::new());
        read_frames_until(&mut desk_read, &mut desk_buf, &mut desk_frames, "desk replay", |f| {
            data_text(f).contains("mirror_ready")
        })
        .await;
        wait_session_size(&session, 100, 30).await;

        // 2) A mirror client asking for 50x10 leaves the session at 100x30 and is told so
        //    in its very first frame, ahead of the replay.
        let (mut mir_read, mut mir_write) =
            open_attach(&server.sock_path, &attach_json(&sess.id, 50, 10, true)).await;
        let (mut mir_buf, mut mir_frames) = (Vec::new(), Vec::new());
        read_frames_until(&mut mir_read, &mut mir_buf, &mut mir_frames, "mirror replay", |f| {
            data_text(f).contains("mirror_ready")
        })
        .await;
        assert_eq!(mir_frames[0].0, PTY_FRAME_RESIZE, "first mirror frame: {mir_frames:?}");
        assert_eq!(size_frames(&mir_frames), vec![(100, 30)]);
        wait_session_size(&session, 100, 30).await;

        // 3) Mirror resize frames are ignored; mirror input reaches the PTY like any client's.
        let mut out = Vec::new();
        encode_pty_resize(&mut out, 40, 12, 0, 0);
        encode_pty_frame(&mut out, PTY_FRAME_DATA, b"typed_on_phone\n");
        mir_write.write_all(&out).await.unwrap();
        read_frames_until(&mut desk_read, &mut desk_buf, &mut desk_frames, "mirror input", |f| {
            data_text(f).contains("typed_on_phone")
        })
        .await;
        read_frames_until(&mut mir_read, &mut mir_buf, &mut mir_frames, "mirror echo", |f| {
            data_text(f).contains("typed_on_phone")
        })
        .await;
        wait_session_size(&session, 100, 30).await;
        assert_eq!(size_frames(&mir_frames), vec![(100, 30)]);

        // 4) Another normal client attaches with old-style JSON (no `mirror` field): it still
        //    resizes the session as before, and the mirror client is told the new size.
        let (mut old_read, _old_write) = open_attach(
            &server.sock_path,
            format!(r#"{{"cmd":"attach","session_id":"{}","cols":90,"rows":20}}"#, sess.id)
                .as_bytes(),
        )
        .await;
        let (mut old_buf, mut old_frames) = (Vec::new(), Vec::new());
        read_frames_until(&mut old_read, &mut old_buf, &mut old_frames, "old replay", |f| {
            data_text(f).contains("typed_on_phone")
        })
        .await;
        wait_session_size(&session, 90, 20).await;
        read_frames_until(&mut mir_read, &mut mir_buf, &mut mir_frames, "size 90x20", |f| {
            size_frames(f).contains(&(90, 20))
        })
        .await;

        // 5) The desktop resizes and then types: the mirror sees the new size before the
        //    output that follows it.
        let mut out = Vec::new();
        encode_pty_resize(&mut out, 110, 32, 0, 0);
        encode_pty_frame(&mut out, PTY_FRAME_DATA, b"after_resize\n");
        desk_write.write_all(&out).await.unwrap();
        read_frames_until(&mut mir_read, &mut mir_buf, &mut mir_frames, "after_resize", |f| {
            data_text(f).contains("after_resize")
        })
        .await;
        wait_session_size(&session, 110, 32).await;
        assert_eq!(size_frames(&mir_frames), vec![(100, 30), (90, 20), (110, 32)]);
        let resize_at = mir_frames
            .iter()
            .position(|(t, p)| *t == PTY_FRAME_RESIZE && decode_pty_resize(p).unwrap().0 == 110)
            .unwrap();
        let output_at = mir_frames
            .iter()
            .position(|(t, p)| *t == PTY_FRAME_DATA && p.windows(12).any(|w| w == b"after_resize"))
            .unwrap();
        assert!(resize_at < output_at, "size frame must precede later output: {mir_frames:?}");

        // Normal clients never receive size frames.
        read_frames_until(&mut desk_read, &mut desk_buf, &mut desk_frames, "desk echo", |f| {
            data_text(f).contains("after_resize")
        })
        .await;
        assert!(size_frames(&desk_frames).is_empty());
        assert!(size_frames(&old_frames).is_empty());

        server.shutdown().await;
    }

    #[tokio::test]
    async fn ipc_mirror_client_does_not_suppress_headless_query_replies() {
        // `cat` echoes the OSC 11 query typed into it back out as real output; any reply the
        // daemon writes to the PTY is then echoed by the tty and shows up in the stream.
        const REPLY: &str = "0d0d/1111/1717";
        let server = TestServer::start("pty-mirror-query");
        let mut client = TestClient::connect(&server.sock_path).await;
        let Response::Session(sess) = client
            .send(&Request::CreateSession {
                host_id: None,
                name: Some("mirror-query".to_owned()),
                tool: Some("shell".to_owned()),
                directory: Some("/tmp".to_owned()),
                group_id: None,
                prompt: Some("printf 'query_ready\\n'; exec cat".to_owned()),
                saved_prompt: None,
                worktree: false,
            })
            .await
        else {
            panic!("expected Session on CreateSession");
        };

        // 1) Only a mirror client attached: the daemon answers OSC 11 itself.
        let (mut mir_read, mut mir_write) =
            open_attach(&server.sock_path, &attach_json(&sess.id, 80, 24, true)).await;
        let (mut mir_buf, mut mir_frames) = (Vec::new(), Vec::new());
        read_frames_until(&mut mir_read, &mut mir_buf, &mut mir_frames, "ready", |f| {
            data_text(f).contains("query_ready")
        })
        .await;
        let mut out = Vec::new();
        encode_pty_frame(&mut out, PTY_FRAME_DATA, b"\x1b]11;?\x07\n");
        mir_write.write_all(&out).await.unwrap();
        read_frames_until(&mut mir_read, &mut mir_buf, &mut mir_frames, "OSC 11 reply", |f| {
            data_text(f).contains(REPLY)
        })
        .await;
        // The reply sits in `cat`'s line buffer; flush it out so it can't leak into step 2.
        let mut out = Vec::new();
        encode_pty_frame(&mut out, PTY_FRAME_DATA, b"\n");
        mir_write.write_all(&out).await.unwrap();
        read_frames_until(&mut mir_read, &mut mir_buf, &mut mir_frames, "flushed reply", |f| {
            data_text(f).matches(REPLY).count() >= 2
        })
        .await;

        // 2) A normal client attached as well: it is the responder, so the daemon stays silent.
        let (mut desk_read, _desk_write) =
            open_attach(&server.sock_path, &attach_json(&sess.id, 80, 24, false)).await;
        let (mut desk_buf, mut desk_frames) = (Vec::new(), Vec::new());
        read_frames_until(&mut desk_read, &mut desk_buf, &mut desk_frames, "desk replay", |f| {
            data_text(f).contains("query_ready")
        })
        .await;
        mir_frames.clear();
        let mut out = Vec::new();
        encode_pty_frame(&mut out, PTY_FRAME_DATA, b"second_query\x1b]11;?\x07\n");
        mir_write.write_all(&out).await.unwrap();
        read_frames_until(&mut mir_read, &mut mir_buf, &mut mir_frames, "second query", |f| {
            data_text(f).matches("second_query").count() >= 2
        })
        .await;
        // Give a (wrongly) written reply time to come back through the tty before the marker.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut out = Vec::new();
        encode_pty_frame(&mut out, PTY_FRAME_DATA, b"query_marker\n");
        mir_write.write_all(&out).await.unwrap();
        read_frames_until(&mut mir_read, &mut mir_buf, &mut mir_frames, "marker", |f| {
            data_text(f).matches("query_marker").count() >= 2
        })
        .await;
        let text = data_text(&mir_frames);
        assert!(!text.contains(REPLY), "daemon answered with a UI client attached: {text:?}");

        server.shutdown().await;
    }

    #[tokio::test]
    async fn ipc_get_diff_on_temporary_git_repo() {
        let server = TestServer::start("git-diff");
        let repo_dir = server.dir.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("create repo dir");

        let run_git = |args: &[&str]| {
            let status = StdCommand::new("git")
                .args(args)
                .current_dir(&repo_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };

        run_git(&["init", "-q"]);
        run_git(&["config", "user.email", "test@velterm.local"]);
        run_git(&["config", "user.name", "velterm-test"]);
        std::fs::write(repo_dir.join("hello.txt"), "line1\nline2\n").unwrap();
        run_git(&["add", "hello.txt"]);
        run_git(&["commit", "-q", "-m", "initial"]);

        // Modify tracked file and add an untracked file.
        std::fs::write(repo_dir.join("hello.txt"), "line1\nline2_modified\nline3\n").unwrap();
        std::fs::write(repo_dir.join("extra.txt"), "brand new\n").unwrap();

        let mut client = TestClient::connect(&server.sock_path).await;
        let Response::Session(sess) = client
            .send(&Request::CreateSession {
                host_id: None,
                name: Some("diff-sess".to_owned()),
                tool: Some("shell".to_owned()),
                directory: Some(repo_dir.to_string_lossy().into_owned()),
                group_id: None,
                prompt: None,
                saved_prompt: None,
                worktree: false,
            })
            .await
        else {
            panic!("expected Session");
        };

        let Response::Diff(diff) = client
            .send(&Request::GetDiff {
                host_id: None,
                session_id: sess.id.clone(),
            })
            .await
        else {
            panic!("expected Diff response");
        };
        assert_eq!(diff.session_id, sess.id);
        let hello_file = diff
            .files
            .iter()
            .find(|f| f.path == "hello.txt")
            .expect("expected modified hello.txt in diff");
        assert!(hello_file.additions >= 2);
        assert!(hello_file.deletions >= 1);
        let extra_file = diff
            .files
            .iter()
            .find(|f| f.path == "extra.txt")
            .expect("expected untracked extra.txt in diff");
        assert!(extra_file.additions >= 1);

        server.shutdown().await;
    }

    #[tokio::test]
    async fn ipc_federated_remote_watch_rpc_and_attach_stream() {
        use crate::mesh::{MeshEvent, MeshManager};
        use velterm_core::config::MeshConfig;
        use velterm_core::mesh::{ClusterKey, PeerEntry, PeerRole};
        use velterm_core::model::HostConnectionState;

        // Start a mock "remote" veltermd on a temp Unix socket + loopback mTLS mesh listener.
        let remote_server = TestServer::start("fed-remote");
        let mut remote_direct = TestClient::connect(&remote_server.sock_path).await;
        let Response::Session(remote_sess) = remote_direct
            .send(&Request::CreateSession {
                host_id: None,
                name: Some("remote-sh".to_owned()),
                tool: Some("shell".to_owned()),
                directory: Some("/tmp".to_owned()),
                group_id: None,
                prompt: Some("printf 'hello_remote_fed\\n'; exec cat".to_owned()),
                saved_prompt: None,
                worktree: false,
            })
            .await
        else {
            panic!("expected remote Session");
        };

        let cluster = ClusterKey::generate();
        let (remote_ev_tx, _remote_ev_rx) = mpsc::unbounded_channel::<MeshEvent>();
        let remote_mesh = MeshManager::ephemeral(
            "linux-box".to_owned(),
            cluster.clone(),
            MeshConfig {
                enabled: true,
                listen: "127.0.0.1:0".to_owned(),
                name: Some("linux-box".to_owned()),
                relay_url: None,
                relay_token: None,
                lan_discovery: false,
            },
            remote_ev_tx,
        )
        .unwrap();
        let remote_bound = remote_mesh
            .start(remote_server.deps.clone())
            .await
            .unwrap()
            .unwrap();

        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<MeshEvent>();
        let rm = MeshManager::ephemeral(
            "local-box".to_owned(),
            cluster,
            MeshConfig {
                enabled: false,
                ..MeshConfig::default()
            },
            ev_tx,
        )
        .unwrap();

        // Bilateral trust pinning between local-box and linux-box.
        remote_mesh
            .trust_peer(PeerEntry {
                name: "local-box".to_owned(),
                node_id: rm.identity.node_id,
                role: PeerRole::Peer,
                endpoints: Vec::new(),
                color: None,
                trusted_at: None,
            })
            .unwrap();
        rm.trust_peer(PeerEntry {
            name: "linux-box".to_owned(),
            node_id: remote_mesh.identity.node_id,
            role: PeerRole::Peer,
            endpoints: vec![remote_bound.to_string()],
            color: Some("#7aa2f7".to_owned()),
            trusted_at: None,
        })
        .unwrap();

        // Wait until the remote peer reaches Connected and reports `remote-sh`.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut synced = false;
        while tokio::time::Instant::now() < deadline {
            let infos = rm.host_infos();
            let (_, sesses) = rm.merged_remote_groups_and_sessions();
            if infos.iter().any(|h| h.id == "linux-box" && h.state == HostConnectionState::Connected)
                && sesses.iter().any(|s| s.id == remote_sess.id && s.host_id == "linux-box")
            {
                synced = true;
                break;
            }
            let _ = tokio::time::timeout(Duration::from_millis(50), ev_rx.recv()).await;
        }
        assert!(synced, "remote peer failed to connect and sync sessions");

        // Forward an RPC (`CreateGroup`) through MeshManager and confirm host tagging.
        let resp = rm
            .forward_rpc(
                "linux-box",
                Request::CreateGroup {
                    host_id: None,
                    name: "backend".to_owned(),
                    directory: "/tmp".to_owned(),
                },
            )
            .await;
        let Response::Group(g) = resp else {
            panic!("expected Group response from remote forward_rpc, got {resp:?}");
        };
        assert_eq!(g.name, "backend");
        assert_eq!(g.host_id, "linux-box");

        // Start a local Hub backed by `rm` and attach to the remote session through the local socket!
        let local_dir = TempTestDir::new("fed-local");
        let local_sock = local_dir.path().join("local.sock");
        let Claim::Ours(local_hub) = claim_at(local_sock.clone()).expect("claim local hub") else {
            panic!("expected Claim::Ours");
        };
        let (local_exit_tx, _local_exit_rx) = mpsc::unbounded_channel();
        let local_pty = PtyManager::new(local_exit_tx);
        let (local_tx, _local_rx) = mpsc::channel::<Incoming>(32);
        local_hub.spawn_socket(local_tx, Arc::clone(&local_pty), Some(Arc::clone(&rm)), None);

        // Publish merged status onto local Hub.
        let (rg, rs) = rm.merged_remote_groups_and_sessions();
        local_hub.publish_status(DaemonStatus {
            groups: rg,
            sessions: rs,
            hosts: rm.host_infos(),
            ..DaemonStatus::default()
        });

        let attach_stream = tokio::net::UnixStream::connect(&local_sock)
            .await
            .expect("connect local hub for remote attach");
        let (mut a_read, mut a_write) = attach_stream.into_split();
        let mut req_line = serde_json::to_vec(&Request::Attach {
            host_id: Some("linux-box".to_owned()),
            session_id: remote_sess.id.clone(),
            cols: 80,
            rows: 24,
            xpixel: 640,
            ypixel: 384,
            mirror: false,
        })
        .unwrap();
        req_line.push(b'\n');
        a_write.write_all(&req_line).await.unwrap();

        let mut frame_buf = Vec::new();
        let mut collected = Vec::new();
        let mut tmp = [0u8; 4096];
        let replay_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < replay_deadline {
            let n = tokio::time::timeout(Duration::from_millis(500), a_read.read(&mut tmp))
                .await
                .unwrap()
                .unwrap();
            assert!(n > 0);
            frame_buf.extend_from_slice(&tmp[..n]);
            drain_pty_frames(&mut frame_buf, |tag, payload| {
                if tag == PTY_FRAME_DATA {
                    collected.extend_from_slice(payload);
                }
                true
            })
            .unwrap();
            if String::from_utf8_lossy(&collected).contains("hello_remote_fed") {
                break;
            }
        }
        assert!(
            String::from_utf8_lossy(&collected).contains("hello_remote_fed"),
            "expected remote replay over federated attach stream"
        );

        // Send live input through local Hub -> remote daemon -> echoed back!
        let mut live_frame = Vec::new();
        encode_pty_frame(&mut live_frame, PTY_FRAME_DATA, b"federated_echo_ok\n");
        a_write.write_all(&live_frame).await.unwrap();

        let echo_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < echo_deadline {
            let n = tokio::time::timeout(Duration::from_millis(500), a_read.read(&mut tmp))
                .await
                .unwrap()
                .unwrap();
            assert!(n > 0);
            frame_buf.extend_from_slice(&tmp[..n]);
            drain_pty_frames(&mut frame_buf, |tag, payload| {
                if tag == PTY_FRAME_DATA {
                    collected.extend_from_slice(payload);
                }
                true
            })
            .unwrap();
            if String::from_utf8_lossy(&collected).contains("federated_echo_ok") {
                break;
            }
        }
        assert!(String::from_utf8_lossy(&collected).contains("federated_echo_ok"));

        // Shutting down local MeshManager must NOT stop the remote daemon!
        drop(a_read);
        drop(a_write);
        rm.shutdown_all().await;
        remote_mesh.shutdown_all().await;
        let Response::Status(still_alive) = remote_direct.send(&Request::Status).await else {
            panic!("remote daemon should remain alive after local hub disconnect");
        };
        assert_eq!(still_alive.sessions.len(), 1);

        local_hub.close();
        remote_server.shutdown().await;
    }

    #[tokio::test]
    async fn gateway_tcp_serves_status_refuses_quit_and_drops_unauthorized_peers() {
        let server = TestServer::start("gateway");
        let gate = Arc::new(Semaphore::new(4));

        // The authorize step is injected so the test never runs the `tailscale` binary.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let seen = Arc::new(Mutex::new(Vec::<std::net::IpAddr>::new()));
        let seen_by_authorize = Arc::clone(&seen);
        let allow_task = tokio::spawn(crate::gateway::serve(
            listener,
            server.deps.clone(),
            Arc::clone(&gate),
            Arc::new(move |ip| {
                seen_by_authorize.lock().expect("seen lock").push(ip);
                async { Ok(()) }
            }),
        ));

        let mut client = TestClient::connect_tcp(addr).await;
        let Response::Status(_) = client.send(&Request::Status).await else {
            panic!("expected Status over the gateway");
        };
        for denied in [Request::Quit, Request::Hide] {
            let Response::Error { message } = client.send(&denied).await else {
                panic!("expected {denied:?} to be refused over the gateway");
            };
            assert_eq!(message, crate::gateway::DENIED_OVER_GATEWAY);
        }
        // The test handler exits on Quit, so a forwarded request still being answered proves
        // the refused Quit never reached the daemon.
        let Response::Group(group) = client
            .send(&Request::CreateGroup {
                host_id: None,
                name: "remote".to_owned(),
                directory: String::new(),
            })
            .await
        else {
            panic!("expected CreateGroup to be forwarded over the gateway");
        };
        assert_eq!(group.name, "remote");
        assert_eq!(
            *seen.lock().expect("seen lock"),
            vec![std::net::IpAddr::from([127, 0, 0, 1])]
        );

        // The Unix socket stays unfiltered.
        let mut local = TestClient::connect(&server.sock_path).await;
        let Response::Ok { .. } = local
            .send(&Request::Show {
                host_id: None,
                session_id: None,
            })
            .await
        else {
            panic!("expected Show to be served on the Unix socket");
        };

        // A refused peer is closed before anything it sends is read or answered.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let deny_addr = listener.local_addr().expect("local addr");
        let deny_task = tokio::spawn(crate::gateway::serve(
            listener,
            server.deps.clone(),
            Arc::clone(&gate),
            Arc::new(|_ip| async { Err("not the owner".to_owned()) }),
        ));
        let mut stream = tokio::net::TcpStream::connect(deny_addr)
            .await
            .expect("connect to refusing listener");
        let _ = stream.write_all(b"{\"cmd\":\"status\"}\n").await;
        let mut buf = [0u8; 64];
        let read = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf))
            .await
            .expect("refused connection should close promptly");
        assert!(
            matches!(read, Ok(0) | Err(_)),
            "refused peer got a reply: {read:?}"
        );

        allow_task.abort();
        deny_task.abort();
        server.shutdown().await;
    }

    impl TestClient {
        /// Reads the raw `n` payload bytes that follow a `media_data` header line.
        async fn read_payload(&mut self, n: usize) -> Vec<u8> {
            let mut data = vec![0u8; n];
            tokio::time::timeout(Duration::from_secs(3), self.reader.read_exact(&mut data))
                .await
                .expect("timed out reading media payload")
                .expect("io error reading media payload");
            data
        }
    }

    #[tokio::test]
    async fn ipc_list_and_get_media_serve_only_indexed_ids() {
        let mut server = TestServer::start("media");
        let mut client = TestClient::connect(&server.sock_path).await;
        let Response::Session(sess) = client
            .send(&Request::CreateSession {
                host_id: None,
                name: Some("pics".into()),
                tool: Some("shell".into()),
                directory: Some(server.dir.path().to_string_lossy().into_owned()),
                group_id: None,
                prompt: None,
                saved_prompt: None,
                worktree: false,
            })
            .await
        else {
            panic!("expected Session");
        };

        // Empty to begin with.
        let list = Request::ListMedia {
            host_id: None,
            session_id: sess.id.clone(),
        };
        let Response::Media { session_id, items } = client.send(&list).await else {
            panic!("expected Media");
        };
        assert_eq!(session_id, sess.id);
        assert!(items.is_empty());

        // Two images printed by the session, scanned by the media worker.
        let gif = b"GIF89a\x03\x00\x02\x00\x00\x00\x00".to_vec();
        let mut png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
        png.extend_from_slice(&[0, 0, 0, 7, 0, 0, 0, 5, 8, 6, 0, 0, 0]);
        png.extend(std::iter::repeat_n(0xAB, 300_000));
        std::fs::write(server.dir.path().join("a.gif"), &gif).unwrap();
        std::fs::write(server.dir.path().join("b.png"), &png).unwrap();
        server.media.scan_output(
            &sess.id,
            vec!["wrote a.gif".into(), "then ./b.png:1".into()],
            vec![],
            &sess.directory,
        );
        let up = tokio::time::timeout(Duration::from_secs(10), server.media_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!((up.count, up.revision), (2, 2));

        // Newest first; resolvable by session name too.
        let Response::Media { items, .. } = client
            .send(&Request::ListMedia {
                host_id: Some("local".into()),
                session_id: "pics".into(),
            })
            .await
        else {
            panic!("expected Media");
        };
        let shape: Vec<(u64, &str, u32, u32)> = items
            .iter()
            .map(|i| (i.seq, i.mime.as_str(), i.width, i.height))
            .collect();
        assert_eq!(shape, vec![(2, "image/png", 7, 5), (1, "image/gif", 3, 2)]);

        // GetMedia: header line, exactly `bytes` raw bytes, and the connection keeps going.
        for (item, want) in [(&items[0], &png), (&items[1], &gif)] {
            let resp = client
                .send(&Request::GetMedia {
                    host_id: None,
                    session_id: sess.id.clone(),
                    id: item.id.clone(),
                })
                .await;
            let Response::MediaData {
                session_id,
                id,
                mime,
                bytes,
            } = resp
            else {
                panic!("expected MediaData, got {resp:?}");
            };
            assert_eq!((session_id.as_str(), id.as_str()), (sess.id.as_str(), item.id.as_str()));
            assert_eq!(mime, item.mime);
            assert_eq!(bytes, want.len() as u64);
            assert_eq!(&client.read_payload(bytes as usize).await, want);
        }

        // Refused: an unknown id, a non-hex id, a path, and a remote host.
        let refused = [
            ("0".repeat(64), None, "no media"),
            ("z".repeat(64), None, "invalid media id"),
            ("../../../../etc/passwd".to_owned(), None, "invalid media id"),
            (
                server.dir.path().join("a.gif").to_string_lossy().into_owned(),
                None,
                "invalid media id",
            ),
            (items[0].id.clone(), Some("gpu".to_owned()), "not found"),
        ];
        for (id, host_id, want) in refused {
            let resp = client
                .send(&Request::GetMedia {
                    host_id,
                    session_id: sess.id.clone(),
                    id: id.clone(),
                })
                .await;
            let Response::Error { message } = resp else {
                panic!("expected an error for {id}, got {resp:?}");
            };
            assert!(message.contains(want), "{id}: {message}");
        }
        let Response::Error { message } = client
            .send(&Request::ListMedia {
                host_id: Some("gpu".into()),
                session_id: sess.id.clone(),
            })
            .await
        else {
            panic!("expected unknown remote host ListMedia to return error");
        };
        assert!(message.contains("not found"), "{message}");
        let Response::Error { message } = client
            .send(&Request::ListMedia {
                host_id: None,
                session_id: "nope".into(),
            })
            .await
        else {
            panic!("expected unknown session to be refused");
        };
        assert!(message.contains("not found"), "{message}");

        // Still in JSON-lines mode after all of that.
        let Response::Status(_) = client.send(&Request::Status).await else {
            panic!("expected Status");
        };
        server.shutdown().await;
    }

    #[test]
    fn media_target_routes_sessions_on_remote_peers() {
        let mut remote_sess: Session = serde_json::from_str(
            r#"{"id":"r1","name":"far","tool":"shell","directory":"/","host_id":"gpu"}"#,
        )
        .unwrap();
        remote_sess.host_id = "gpu".into();
        let status = DaemonStatus {
            sessions: vec![remote_sess],
            hosts: vec![velterm_core::model::HostInfo {
                id: "gpu".into(),
                ..velterm_core::model::HostInfo::default()
            }],
            ..DaemonStatus::default()
        };
        let (_tx, rx) = watch::channel(status);
        let (media, _updates) = MediaLibrary::start(crate::media::MediaPaths::under(
            &std::env::temp_dir().join("velterm-media-target-unused"),
        ));
        match resolve_media_target(Some(&media), &rx, None, "far").unwrap() {
            ResolvedMediaTarget::Remote { host_id, session_id } => {
                assert_eq!(host_id, "gpu");
                assert_eq!(session_id, "r1");
            }
            ResolvedMediaTarget::Local { .. } => panic!("expected Remote media target"),
        }
        match resolve_media_target(Some(&media), &rx, None, "gpu/r1").unwrap() {
            ResolvedMediaTarget::Remote { host_id, session_id } => {
                assert_eq!(host_id, "gpu");
                assert_eq!(session_id, "r1");
            }
            ResolvedMediaTarget::Local { .. } => panic!("expected Remote media target"),
        }
    }

    #[tokio::test]
    async fn watch_multiplexes_in_band_rpc_while_streaming_status() {
        let server = TestServer::start("mux-watch");
        let mut watcher = TestClient::connect(&server.sock_path).await;

        let Response::Status(initial) = watcher.send(&Request::Watch).await else {
            panic!("expected initial Watch status");
        };
        assert_eq!(initial.revision, 0);

        // Send a multiplexed RPC on the SAME Watch socket without opening a new connection.
        let reply = watcher
            .send(&Request::Mux {
                req_id: "r-42".into(),
                request: Box::new(Request::Status),
            })
            .await;
        match reply {
            Response::MuxReply { req_id, response } => {
                assert_eq!(req_id, "r-42");
                assert!(matches!(*response, Response::Status(_)));
            }
            other => panic!("expected MuxReply, got {other:?}"),
        }

        // Subsequent daemon status change still streams cleanly over the same Watch socket.
        server
            .hub
            .publish_status(DaemonStatus {
                revision: 7,
                ..DaemonStatus::default()
            });
        let next = watcher.read_response().await;
        match next {
            Response::Status(st) => assert_eq!(st.revision, 7),
            other => panic!("expected streamed Status rev=7, got {other:?}"),
        }

        server.shutdown().await;
    }
}
