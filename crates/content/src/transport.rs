//! Local trusted-host transport. Socket possession is not actor authentication:
//! credentials are reloaded and checked for every bounded framed request.
use crate::{
    api::{Request, Response},
    auth::Credentials,
    ContentError, Service,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        io::AsRawFd,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

pub const MAX_REQUEST_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 256 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(2);
// How long an idle server waits for a client before it looks at the stop flag.
const IDLE_WAIT: Duration = Duration::from_millis(20);
const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub token: String,
    pub request: Request,
}
fn transport_error() -> ContentError {
    ContentError::new("transport_error", "Local content transport failed")
}

pub fn credentials(path: &Path) -> Result<Credentials, ContentError> {
    let file = fs::File::open(path)
        .map_err(|_| ContentError::new("configuration", "Cannot read credentials"))?;
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| transport_error())?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(ContentError::new(
            "configuration",
            "Credential file too large",
        ));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| ContentError::new("configuration", "Invalid credentials"))
}
// One deadline covers the entire frame, so a byte-at-a-time sender cannot keep
// the single-flight server occupied indefinitely.
fn read_exact(stream: &mut UnixStream, bytes: &mut [u8], deadline: Instant) -> std::io::Result<()> {
    let mut at = 0;
    while at < bytes.len() {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::TimedOut))?;
        stream.set_read_timeout(Some(remaining))?;
        match stream.read(&mut bytes[at..]) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => at += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
fn read_frame(
    stream: &mut UnixStream,
    max: usize,
    timeout: Duration,
) -> Result<Vec<u8>, ContentError> {
    let deadline = Instant::now() + timeout;
    let mut header = [0u8; 4];
    read_exact(stream, &mut header, deadline).map_err(|_| transport_error())?;
    let size = u32::from_be_bytes(header) as usize;
    if size == 0 || size > max {
        return Err(ContentError::new("invalid_request", "Invalid frame length"));
    }
    let mut body = vec![0; size];
    read_exact(stream, &mut body, deadline).map_err(|_| transport_error())?;
    Ok(body)
}
fn write_frame(stream: &mut UnixStream, bytes: &[u8], max: usize) -> Result<(), ContentError> {
    if bytes.len() > max {
        return Err(ContentError::new(
            "response_too_large",
            "Response exceeds transport bound",
        ));
    }
    let deadline = Instant::now() + IO_TIMEOUT;
    let header = (bytes.len() as u32).to_be_bytes();
    for part in [&header[..], bytes] {
        let mut at = 0;
        while at < part.len() {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(transport_error)?;
            stream
                .set_write_timeout(Some(remaining))
                .map_err(|_| transport_error())?;
            match stream.write(&part[at..]) {
                Ok(0) => return Err(transport_error()),
                Ok(n) => at += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return Err(transport_error()),
            }
        }
    }
    Ok(())
}
pub fn call(socket: &Path, token: String, request: Request) -> Result<Response, ContentError> {
    let mut stream = UnixStream::connect(socket).map_err(|_| transport_error())?;
    let bytes = serde_json::to_vec(&Envelope { token, request }).map_err(|_| transport_error())?;
    write_frame(&mut stream, &bytes, MAX_REQUEST_BYTES)?;
    let bytes = read_frame(&mut stream, MAX_RESPONSE_BYTES, Duration::from_secs(120))?;
    serde_json::from_slice(&bytes).map_err(|_| transport_error())
}

// An exact control frame on the private socket. It cannot contain an operation,
// identity or credential. The response carries only one bit of state.
const HEALTH: &[u8] = b"content-health";
const READY: &[u8] = b"ready";

/// Ask the serving process to verify its inputs. The CLI also bounds connect()
/// and the entire exchange from outside this blocking call.
pub fn check_health(socket: &Path) -> Result<(), ContentError> {
    let mut stream = UnixStream::connect(socket).map_err(|_| transport_error())?;
    write_frame(&mut stream, HEALTH, HEALTH.len())?;
    if read_frame(&mut stream, READY.len(), IO_TIMEOUT)? != READY {
        return Err(transport_error());
    }
    Ok(())
}

/// Return when a client is waiting or the timeout ends. A signal does not
/// restart the wait, so the stop flag it sets is read on time.
fn wait_for_client(listener: &UnixListener, timeout: Duration) -> std::io::Result<()> {
    let deadline = Instant::now() + timeout;
    let mut ready = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if unsafe { libc::poll(&mut ready, 1, remaining.as_millis() as libc::c_int) } >= 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

pub struct Server {
    listener: UnixListener,
    path: PathBuf,
    inode: u64,
    service: Service,
    credentials: PathBuf,
    // Held for the server's lifetime; dropped after the socket is removed.
    _lock: crate::grant::ServeLock,
}
impl Server {
    /// `lock` is `store`'s `ServeLock`, taken by the caller before binding.
    pub fn bind(
        store: &Path,
        credentials_path: &Path,
        socket: &Path,
        lock: crate::grant::ServeLock,
    ) -> Result<Self, ContentError> {
        credentials(credentials_path)?;
        let parent = socket
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let metadata = fs::symlink_metadata(parent).map_err(|_| transport_error())?;
        if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
            return Err(ContentError::new(
                "configuration",
                "Socket parent must be a private host directory",
            ));
        }
        let service = Service::open(store)?;
        // Bind fails on any existing path, including stale sockets and symlinks.
        let listener = UnixListener::bind(socket).map_err(|_| transport_error())?;
        let metadata = fs::symlink_metadata(socket).map_err(|_| transport_error())?;
        let server = Self {
            listener,
            path: socket.into(),
            inode: metadata.ino(),
            service,
            credentials: credentials_path.into(),
            _lock: lock,
        };
        fs::set_permissions(socket, fs::Permissions::from_mode(0o600))
            .map_err(|_| transport_error())?;
        server
            .listener
            .set_nonblocking(true)
            .map_err(|_| transport_error())?;
        Ok(server)
    }
    pub fn run(&self, stop: Arc<AtomicBool>) -> Result<(), ContentError> {
        self.serve(&stop, IDLE_WAIT)
    }
    fn serve(&self, stop: &AtomicBool, idle_wait: Duration) -> Result<(), ContentError> {
        while !stop.load(Ordering::SeqCst) {
            let (mut stream, _) = match self.listener.accept() {
                Ok(v) => v,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    wait_for_client(&self.listener, idle_wait).map_err(|_| transport_error())?;
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(transport_error()),
            };
            // BSD/macOS can inherit the listener's nonblocking mode. Framed
            // deadlines below require blocking accepted sockets on every Unix.
            stream
                .set_nonblocking(false)
                .map_err(|_| transport_error())?;
            // One connection may issue repeated requests. Idle/slow peers get a
            // fixed frame deadline; shutdown drains at most the current request.
            for _ in 0..16 {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let body = match read_frame(&mut stream, MAX_REQUEST_BYTES, IO_TIMEOUT) {
                    Ok(body) => body,
                    Err(error) => {
                        let _ = write_frame(
                            &mut stream,
                            &serde_json::to_vec(&Response::failure(error)).unwrap(),
                            MAX_RESPONSE_BYTES,
                        );
                        break;
                    }
                };
                if body == HEALTH {
                    let ready = credentials(&self.credentials).is_ok()
                        && crate::storage::check_ready(&self.service.root).is_ok();
                    let reply = if ready { READY } else { b"error" };
                    let _ = write_frame(&mut stream, reply, READY.len());
                    break;
                }
                let response = (|| {
                    let envelope: Envelope = serde_json::from_slice(&body).map_err(|_| {
                        ContentError::new("invalid_request", "Invalid transport JSON")
                    })?;
                    let who = credentials(&self.credentials)?.authenticate(&envelope.token)?;
                    Ok(self.service.execute(&who, envelope.request))
                })()
                .unwrap_or_else(Response::failure);
                let mut bytes = serde_json::to_vec(&response).map_err(|_| transport_error())?;
                if bytes.len() > MAX_RESPONSE_BYTES {
                    bytes = serde_json::to_vec(&Response::failure(ContentError::new(
                        "response_too_large",
                        "Response exceeds transport bound",
                    )))
                    .unwrap();
                }
                if write_frame(&mut stream, &bytes, MAX_RESPONSE_BYTES).is_err() {
                    break;
                }
            }
        }
        Ok(())
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|m| m.ino() == self.inode) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread};

    const PATIENCE: Duration = Duration::from_secs(10);

    struct Running {
        root: PathBuf,
        socket: PathBuf,
        stop: Arc<AtomicBool>,
        ended: mpsc::Receiver<Result<(), ContentError>>,
    }
    impl Running {
        fn start(name: &str, idle_wait: Duration) -> Self {
            let root = std::env::temp_dir().join(format!("mcw-{}-{name}", std::process::id()));
            fs::create_dir(&root).unwrap();
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
            let (store, socket) = (root.join("store"), root.join("s"));
            let credentials = root.join("credentials.json");
            fs::write(&credentials, r#"{"credentials":[]}"#).unwrap();
            Service::open(&store).unwrap();
            let lock = crate::grant::ServeLock::acquire(&store).unwrap();
            let server = Server::bind(&store, &credentials, &socket, lock).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let (send, ended) = mpsc::channel();
            let server_stop = stop.clone();
            thread::spawn(move || {
                let result = server.serve(&server_stop, idle_wait);
                drop(server);
                let _ = send.send(result);
            });
            Self {
                root,
                socket,
                stop,
                ended,
            }
        }
        /// Any reply proves that the server took the connection.
        fn answers(&self) -> bool {
            let mut stream = UnixStream::connect(&self.socket).unwrap();
            write_frame(&mut stream, HEALTH, HEALTH.len()).unwrap();
            read_frame(&mut stream, READY.len(), PATIENCE).is_ok()
        }
        fn stops(&self) {
            self.stop.store(true, Ordering::SeqCst);
            self.ended.recv_timeout(PATIENCE).unwrap().unwrap();
            assert!(!self.socket.exists());
        }
    }
    impl Drop for Running {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    // The idle wait is far longer than the client's patience, so only a server
    // that wakes for the connection itself can answer.
    #[test]
    fn a_client_ends_the_idle_wait() {
        let server = Running::start("wake", Duration::from_secs(600));
        thread::sleep(Duration::from_millis(200));
        assert!(server.answers());
        thread::sleep(Duration::from_millis(200));
        assert!(server.answers());
        server.stop.store(true, Ordering::SeqCst);
        drop(UnixStream::connect(&server.socket));
        server.stops();
    }

    #[test]
    fn an_idle_server_stops_without_a_client() {
        let server = Running::start("stop", IDLE_WAIT);
        thread::sleep(Duration::from_millis(200));
        server.stops();
    }

    #[test]
    fn a_silent_client_gives_way_to_the_next_one() {
        let server = Running::start("silent", IDLE_WAIT);
        let mut silent = UnixStream::connect(&server.socket).unwrap();
        assert!(server.answers());
        let reply = read_frame(&mut silent, 4096, PATIENCE).unwrap();
        let reply: serde_json::Value = serde_json::from_slice(&reply).unwrap();
        assert_eq!(reply["error"]["code"], "transport_error");
        server.stops();
    }
}
