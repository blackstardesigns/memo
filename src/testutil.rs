//! Helpers shared across the crate's tests.

use std::io::Read;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

/// A uniquely-named temp directory that removes itself (recursively) when
/// dropped — including on test panic/unwind, unlike a manual
/// `fs::remove_dir_all` at the end of a test, which a failed assertion above
/// it would skip. Derefs to `Path` so it drops into existing call sites
/// (`dir.join(...)`, `Store::new(dir.to_path_buf())`, ...).
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(prefix: &str) -> Self {
        Self(std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4())))
    }
}

impl Deref for TempDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Owns a background thread accepting connections on a `TcpListener` and stops
/// it on drop. Without this, each test that starts a mock server leaves its
/// accept loop (blocked forever in `listener.incoming()`) running until the
/// whole test binary process exits.
pub struct MockServer {
    stop: Arc<AtomicBool>,
    addr: SocketAddr,
    handle: Option<JoinHandle<()>>,
}

impl MockServer {
    /// Spawn a thread that calls `handle_conn` for each connection accepted on
    /// `listener`, until this guard is dropped.
    pub fn spawn(
        listener: TcpListener,
        mut handle_conn: impl FnMut(TcpStream) + Send + 'static,
    ) -> Self {
        let addr = listener.local_addr().expect("listener has a local addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let handle = std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                // The stop signal is paired with a throwaway connect (see `Drop`)
                // that unblocks a pending `accept()`; check before handling it so
                // that wake-up connection is never mistaken for a real request.
                if stop_thread.load(Ordering::Relaxed) {
                    break;
                }
                handle_conn(conn);
            }
        });
        MockServer {
            stop,
            addr,
            handle: Some(handle),
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // `TcpListener::incoming()` blocks in `accept()`; a throwaway connection
        // wakes it so the loop can observe the stop flag and exit.
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Read a full HTTP request (headers + any `Content-Length` body) from `stream`.
///
/// Mock servers must consume the entire request before responding and closing,
/// otherwise the client can observe a reset mid-send and the response read fails.
pub fn drain_http_request(stream: &mut TcpStream) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&buf[..p]).to_ascii_lowercase();
            let content_len = headers
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= p + 4 + content_len {
                return;
            }
        }
    }
}

#[cfg(test)]
mod temp_dir_panic_safety_check {
    use super::TempDir;

    #[test]
    fn temp_dir_is_removed_even_when_the_test_panics() {
        let dir = TempDir::new("ant-panic-check");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.to_path_buf();
        assert!(path.exists());
        let result = std::panic::catch_unwind(|| {
            panic!("simulated assertion failure mid-test");
        });
        assert!(result.is_err());
        drop(dir);
        assert!(!path.exists(), "TempDir must clean up even after a panic/unwind");
    }
}
