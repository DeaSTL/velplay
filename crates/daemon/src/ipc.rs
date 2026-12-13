//! Headless Unix socket transport for `velplayd`: single-instance claiming,
//! status publication to watchers/MPRIS, and newline-delimited JSON RPC.

use anyhow::{Context, Result};
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use velplay_core::control::{
    Command, Request, Response, Status, TransportRequest, UiRequest, WindowCommand, socket_path,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};

const MAX_IPC_CONNECTIONS: usize = 64;

/// Requests forwarded past the socket transport to the daemon event loop.
#[derive(Debug, Clone)]
pub enum IncomingRequest {
    Window(WindowCommand),
    Command(Command),
    Ui(UiRequest),
}

/// A request arriving from a socket client or MPRIS, paired with its reply channel.
pub type Incoming = (IncomingRequest, Reply);
pub type Sink = mpsc::Sender<Incoming>;

type ReplyPayload = (Response, Option<oneshot::Sender<()>>);

/// Answers one incoming request. At most one response is sent.
#[derive(Debug)]
pub struct Reply(Option<oneshot::Sender<ReplyPayload>>);

impl Reply {
    pub fn is_closed(&self) -> bool {
        self.0.as_ref().is_none_or(oneshot::Sender::is_closed)
    }

    pub fn send(mut self, response: Response) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send((response, None));
        }
    }

    /// Sends `response` and resolves once the transport has flushed it to the
    /// peer (bounded by a short timeout so a stalled peer can't hang shutdown).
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

/// What's published to `watch` clients and MPRIS.
#[derive(Debug, Clone, Default)]
pub struct Published {
    pub status: Status,
    /// Bumped whenever the position jumps (seeks, restarts).
    pub seeks: u64,
}

/// Owns the Unix control socket while this daemon is the running instance.
pub struct Hub {
    path: PathBuf,
    closed: AtomicBool,
    listener: Mutex<Option<UnixListener>>,
    status: watch::Sender<Published>,
}

pub enum Claim {
    /// Another instance is already listening on the socket.
    Running,
    /// This process claimed the socket.
    Ours(Arc<Hub>),
}

/// Claims the default control socket unless another instance is already listening.
pub fn claim() -> Result<Claim> {
    claim_at(socket_path())
}

/// Claims `path` unless another process is already listening there.
pub fn claim_at(path: PathBuf) -> Result<Claim> {
    if UnixStream::connect(&path).is_ok() {
        return Ok(Claim::Running);
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Nobody is listening, so any leftover socket file is stale from a prior crash.
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)
        .with_context(|| format!("couldn't listen on {}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok(Claim::Ours(Arc::new(Hub {
        path,
        closed: AtomicBool::new(false),
        listener: Mutex::new(Some(listener)),
        status: watch::Sender::new(Published::default()),
    })))
}

impl Hub {
    /// Notifies watchers unless only `position` moved; `position` is still kept
    /// up to date for direct `Status` queries.
    pub fn publish(&self, status: Status, seeks: u64) {
        self.status.send_if_modified(|current| {
            let changed = current.status.differs(&status) || current.seeks != seeks;
            *current = Published { status, seeks };
            changed
        });
    }

    pub fn subscribe(&self) -> watch::Receiver<Published> {
        self.status.subscribe()
    }

    /// Starts accepting JSON-lines socket clients on the current Tokio runtime.
    pub fn spawn_socket(&self, sink: Sink) {
        let listener = self.listener.lock().ok().and_then(|mut l| l.take());
        let Some(listener) = listener else {
            return;
        };
        match tokio::net::UnixListener::from_std(listener) {
            Ok(listener) => {
                tokio::spawn(accept(listener, sink, self.subscribe()));
            }
            Err(e) => eprintln!("velplayd: control socket unavailable: {e}"),
        }
    }

    /// Unlinks the control socket so new callers stop seeing this instance.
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

async fn accept(
    listener: tokio::net::UnixListener,
    sink: Sink,
    status: watch::Receiver<Published>,
) {
    let gate = Arc::new(Semaphore::new(MAX_IPC_CONNECTIONS));
    loop {
        let Ok(permit) = Arc::clone(&gate).acquire_owned().await else {
            break;
        };
        match listener.accept().await {
            Ok((stream, _)) => {
                let sink = sink.clone();
                let status = status.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = connection(stream, sink, status).await;
                });
            }
            Err(_) => {
                drop(permit);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn connection(
    stream: tokio::net::UnixStream,
    sink: Sink,
    mut status: watch::Receiver<Published>,
) -> std::io::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut lines = tokio::io::BufReader::new(read).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let (response, ack) = match serde_json::from_str::<Request>(&line) {
            Err(e) => (Response::error(format!("couldn't read the request: {e}")), None),
            Ok(Request::Transport(TransportRequest::Status)) => (
                Response::Status(Box::new(status.borrow().status.clone())),
                None,
            ),
            Ok(Request::Transport(TransportRequest::Watch)) => loop {
                let now = status.borrow_and_update().status.clone();
                write_line(&mut write, &Response::Status(Box::new(now))).await?;
                if status.changed().await.is_err() {
                    return Ok(());
                }
            },
            Ok(Request::Window(w)) => ask_with_ack(&sink, IncomingRequest::Window(w)).await,
            Ok(Request::Command(c)) => ask_with_ack(&sink, IncomingRequest::Command(c)).await,
            Ok(Request::Ui(u)) => ask_with_ack(&sink, IncomingRequest::Ui(u)).await,
        };
        write_line(&mut write, &response).await?;
        if let Some(ack) = ack {
            let _ = ack.send(());
        }
    }
    Ok(())
}

/// Sends a request to the daemon loop and waits for its response (used by MPRIS).
pub async fn ask(sink: &Sink, request: IncomingRequest) -> Response {
    let (response, ack) = ask_with_ack(sink, request).await;
    if let Some(ack) = ack {
        let _ = ack.send(());
    }
    response
}

async fn ask_with_ack(
    sink: &Sink,
    request: IncomingRequest,
) -> (Response, Option<oneshot::Sender<()>>) {
    let (tx, rx) = oneshot::channel();
    if sink.send((request, Reply(Some(tx)))).await.is_err() {
        return (Response::error("velplay is shutting down"), None);
    }
    rx.await
        .unwrap_or_else(|_| (Response::error("velplay didn't answer"), None))
}

async fn write_line(
    write: &mut tokio::net::unix::OwnedWriteHalf,
    response: &Response,
) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(response)?;
    line.push(b'\n');
    write.write_all(&line).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;
    use std::io::{BufRead, BufReader, Write};
    use std::path::Path;
    use velplay_core::control::PlayState;
    use velplay_core::queue::Repeat;

    struct TestConn {
        reader: BufReader<UnixStream>,
        writer: UnixStream,
    }

    impl TestConn {
        fn connect(path: &Path) -> Result<Self> {
            let writer = UnixStream::connect(path)?;
            writer.set_read_timeout(Some(Duration::from_secs(2)))?;
            let reader = BufReader::new(writer.try_clone()?);
            Ok(Self { reader, writer })
        }

        fn ask(&mut self, request: &Request) -> Result<Response> {
            let mut line = serde_json::to_vec(request)?;
            line.push(b'\n');
            self.writer.write_all(&line)?;
            self.next()
        }

        fn next(&mut self) -> Result<Response> {
            use std::io::Read as _;
            let mut buf = Vec::new();
            let n = (&mut self.reader).take(1024 * 1024).read_until(b'\n', &mut buf)?;
            match n {
                0 => bail!("connection closed"),
                _ => Ok(serde_json::from_slice(&buf)?),
            }
        }
    }

    fn temp_sock(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("velplayd-ipc-{}-{name}.sock", std::process::id()))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn claim_status_watch_ui_queue_and_quit_over_temp_socket() {
        let path = temp_sock("roundtrip");
        let _ = std::fs::remove_file(&path);

        let Claim::Ours(hub) = claim_at(path.clone()).unwrap() else {
            panic!("expected fresh socket claim");
        };
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let (sink, mut rx) = mpsc::channel(8);
        hub.spawn_socket(sink);

        // Second claim sees the already-listening instance.
        assert!(matches!(claim_at(path.clone()).unwrap(), Claim::Running));

        // Status is answered directly by the transport without waking the main loop.
        hub.publish(
            Status {
                state: PlayState::Playing,
                volume: 75,
                position: 12.0,
                ..Status::default()
            },
            0,
        );
        let mut conn = TestConn::connect(&path).unwrap();
        let (mut conn, status_resp) = tokio::task::spawn_blocking(move || {
            let r = conn.ask(&Request::from(TransportRequest::Status)).unwrap();
            (conn, r)
        })
        .await
        .unwrap();
        assert!(matches!(
            status_resp,
            Response::Status(ref s) if s.state == PlayState::Playing && s.volume == 75
        ));
        assert!(rx.try_recv().is_err(), "Status must not wake daemon loop");

        // Watch receives initial status, ignores position-only updates, and wakes on volume change.
        let mut watch_conn = TestConn::connect(&path).unwrap();
        let watch_task = tokio::task::spawn_blocking(move || {
            let first = watch_conn
                .ask(&Request::from(TransportRequest::Watch))
                .unwrap();
            let second = watch_conn.next().unwrap();
            (first, second)
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        hub.publish(
            Status {
                state: PlayState::Playing,
                volume: 75,
                position: 99.0,
                ..Status::default()
            },
            0,
        );
        hub.publish(
            Status {
                state: PlayState::Playing,
                volume: 50,
                position: 99.0,
                ..Status::default()
            },
            0,
        );
        let (first, second) = watch_task.await.unwrap();
        assert!(matches!(first, Response::Status(ref s) if s.volume == 75));
        assert!(matches!(second, Response::Status(ref s) if s.volume == 50));

        // UiRequest::UiQueue routes through the daemon loop and returns Response::UiQueue.
        let ui_task = tokio::task::spawn_blocking(move || {
            let r = conn.ask(&Request::from(UiRequest::UiQueue)).unwrap();
            (conn, r)
        });
        let (req, reply) = rx.recv().await.unwrap();
        assert!(matches!(req, IncomingRequest::Ui(UiRequest::UiQueue)));
        reply.send(Response::UiQueue {
            songs: Vec::new(),
            index: None,
            repeat: Repeat::One,
            mix: None,
            position: 42.5,
            state: PlayState::Paused,
            volume: 60,
            muted: false,
        });
        let (mut conn, ui_resp) = ui_task.await.unwrap();
        assert!(matches!(
            ui_resp,
            Response::UiQueue {
                repeat: Repeat::One,
                state: PlayState::Paused,
                volume: 60,
                muted: false,
                ..
            }
        ));

        // WindowCommand::Quit with send_and_ack flushes "quitting" before ack completes.
        let quit_task = tokio::task::spawn_blocking(move || {
            conn.ask(&Request::from(WindowCommand::Quit)).unwrap()
        });
        let (req, reply) = rx.recv().await.unwrap();
        assert!(matches!(req, IncomingRequest::Window(WindowCommand::Quit)));
        reply.send_and_ack(Response::ok("quitting")).await;
        let quit_resp = quit_task.await.unwrap();
        assert!(matches!(
            quit_resp,
            Response::Ok { message: Some(ref m) } if m == "quitting"
        ));

        hub.close();
        assert!(!path.exists());
    }
}
