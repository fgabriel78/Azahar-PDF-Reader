use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eframe::egui;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
const IO_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_LINE_BYTES: u64 = 16 * 1024;
const MAX_RESPONSE_BYTES: u64 = 64;

fn default_lock_path() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA")
            .map(|base| PathBuf::from(base).join("AzaharPDFReader").join("instance.lock"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::var_os("HOME").map(|home| {
            PathBuf::from(home)
                .join(".config")
                .join("azahar-pdf-reader")
                .join("instance.lock")
        })
    }
}

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn generate_token() -> String {
    let stack_marker = 0u8;
    let stack_addr = (&stack_marker as *const u8) as usize as u64;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u64;
    let mut state = (nanos as u64)
        ^ ((nanos >> 64) as u64).rotate_left(17)
        ^ pid.rotate_left(32)
        ^ stack_addr;
    let hi = splitmix64(&mut state);
    let lo = splitmix64(&mut state);
    format!("{hi:016x}{lo:016x}")
}

fn tokens_equal(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// True when the instance advertised by the lock file accepts connections.
#[cfg(target_os = "macos")]
pub fn existing_instance_alive() -> bool {
    let Some(raw) = default_lock_path().and_then(|p| std::fs::read_to_string(p).ok()) else {
        return false;
    };
    let Some(port) = raw
        .split_once('\t')
        .and_then(|(port, _)| port.parse::<u16>().ok())
        .filter(|&p| p != 0)
    else {
        return false;
    };
    TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), CONNECT_TIMEOUT).is_ok()
}

pub fn try_forward_to_existing(pdf: Option<&Path>) -> bool {
    let Some(lock_path) = default_lock_path() else {
        return false;
    };
    try_forward_at(&lock_path, pdf)
}

pub fn try_forward_at(lock_path: &Path, pdf: Option<&Path>) -> bool {
    let Ok(raw) = std::fs::read_to_string(lock_path) else {
        return false;
    };
    let Some((port_str, token)) = raw.trim_end_matches(['\r', '\n']).split_once('\t') else {
        return false;
    };
    let Ok(port) = port_str.parse::<u16>() else {
        return false;
    };
    if port == 0 || token.is_empty() {
        return false;
    }

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

    let path_str = pdf
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let payload = format!("{token}\t{path_str}\n");
    if stream.write_all(payload.as_bytes()).is_err() || stream.flush().is_err() {
        return false;
    }

    let mut resp = String::new();
    if BufReader::new(stream.take(MAX_RESPONSE_BYTES))
        .read_line(&mut resp)
        .is_err()
    {
        return false;
    }
    resp.trim() == "OK"
}

pub struct SingleInstanceServer {
    lock_path: Option<PathBuf>,
    expected_content: String,
}

impl SingleInstanceServer {
    pub fn start(
        tx: Sender<Option<PathBuf>>,
        wake_ctx: Arc<Mutex<Option<egui::Context>>>,
    ) -> Option<Self> {
        let lock_path = default_lock_path()?;
        Self::start_at(lock_path, tx, wake_ctx)
    }

    pub fn start_at(
        lock_path: PathBuf,
        tx: Sender<Option<PathBuf>>,
        wake_ctx: Arc<Mutex<Option<egui::Context>>>,
    ) -> Option<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).ok()?;
        let port = listener.local_addr().ok()?.port();
        let token = generate_token();
        let expected_content = format!("{port}\t{token}\n");

        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent).ok()?;
        }
        std::fs::write(&lock_path, &expected_content).ok()?;

        let spawn_res = std::thread::Builder::new()
            .name("azahar-ipc".to_string())
            .spawn(move || {
                for incoming in listener.incoming() {
                    let Ok(mut stream) = incoming else {
                        continue;
                    };
                    if !handle_client(&mut stream, &token, &tx, &wake_ctx) {
                        break;
                    }
                }
            });

        if spawn_res.is_err() {
            if let Ok(current) = std::fs::read_to_string(&lock_path) {
                if current == expected_content {
                    let _ = std::fs::remove_file(&lock_path);
                }
            }
            return None;
        }

        Some(Self {
            lock_path: Some(lock_path),
            expected_content,
        })
    }
}

fn handle_client(
    stream: &mut TcpStream,
    expected_token: &str,
    tx: &Sender<Option<PathBuf>>,
    wake_ctx: &Arc<Mutex<Option<egui::Context>>>,
) -> bool {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

    let mut line_buf = Vec::new();
    let read_res = {
        let mut reader = BufReader::new((&*stream).take(MAX_LINE_BYTES));
        reader.read_until(b'\n', &mut line_buf)
    };
    if read_res.is_err() || !line_buf.ends_with(b"\n") {
        let _ = stream.write_all(b"ERR\n");
        let _ = stream.flush();
        return true;
    }

    let Ok(line) = String::from_utf8(line_buf) else {
        let _ = stream.write_all(b"ERR\n");
        let _ = stream.flush();
        return true;
    };

    let trimmed = line.trim_end_matches(['\r', '\n']);
    let Some((recv_token, recv_path)) = trimmed.split_once('\t') else {
        let _ = stream.write_all(b"ERR\n");
        let _ = stream.flush();
        return true;
    };

    if !tokens_equal(recv_token, expected_token) {
        let _ = stream.write_all(b"ERR\n");
        let _ = stream.flush();
        return true;
    }

    let doc_path = if recv_path.is_empty() {
        None
    } else {
        Some(PathBuf::from(recv_path))
    };

    if tx.send(doc_path).is_err() {
        let _ = stream.write_all(b"ERR\n");
        let _ = stream.flush();
        return false;
    }

    if let Ok(guard) = wake_ctx.lock() {
        if let Some(ref ctx) = *guard {
            ctx.request_repaint();
        }
    }

    let _ = stream.write_all(b"OK\n");
    let _ = stream.flush();
    true
}

impl Drop for SingleInstanceServer {
    fn drop(&mut self) {
        if let Some(ref path) = self.lock_path {
            if let Ok(current) = std::fs::read_to_string(path) {
                if current == self.expected_content {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn unique_lock_path(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "azahar_ipc_test_{}_{}_{}",
            label,
            std::process::id(),
            nanos
        ));
        dir.join("instance.lock")
    }

    #[test]
    fn forwards_path_with_valid_token() {
        let lock_path = unique_lock_path("valid");
        let (tx, rx) = mpsc::channel();
        let wake_ctx = Arc::new(Mutex::new(None));

        let server = SingleInstanceServer::start_at(lock_path.clone(), tx, wake_ctx)
            .expect("server should start");

        let sample_path = Path::new("/tmp/example document.pdf");
        assert!(try_forward_at(&lock_path, Some(sample_path)));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Some(sample_path.to_path_buf())
        );

        assert!(try_forward_at(&lock_path, None));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), None);

        drop(server);
        assert!(!lock_path.exists());
        if let Some(parent) = lock_path.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }

    #[test]
    fn rejects_invalid_token() {
        let lock_path = unique_lock_path("invalid");
        let (tx, rx) = mpsc::channel();
        let wake_ctx = Arc::new(Mutex::new(None));

        let server = SingleInstanceServer::start_at(lock_path.clone(), tx, wake_ctx)
            .expect("server should start");

        let content = std::fs::read_to_string(&lock_path).unwrap();
        let (port_str, _token) = content.trim_end_matches(['\r', '\n']).split_once('\t').unwrap();
        let port: u16 = port_str.parse().unwrap();

        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        stream
            .write_all(b"00000000000000000000000000000000\t/tmp/evil.pdf\n")
            .unwrap();
        stream.flush().unwrap();

        let mut resp = String::new();
        BufReader::new(stream).read_line(&mut resp).unwrap();
        assert_eq!(resp.trim(), "ERR");
        assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());

        drop(server);
        assert!(!lock_path.exists());
        if let Some(parent) = lock_path.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}
