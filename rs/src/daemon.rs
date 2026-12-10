//! Warm per-session Unix-socket Python worker daemon, one-shot pipe fallback, and Rust IPC dispatcher.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::codemap::build_codemap;
use crate::fs_ops::{
    FsOpError, GrepOptions, append_notes, edit_text, grep_files, list_files, read_lines, write_text,
};
use crate::jobs::{handle_jobs, kill_all_live};
use crate::state::stop_daemon;
use crate::text::{decode_netstrings, encode_netstrings};

/// Default warm worker idle timeout in seconds (5 minutes).
const DEFAULT_DAEMON_IDLE_SECS: &str = "300";

/// Maximum byte length of a Unix socket path safely supported on macOS (`sun_path` is 104 bytes).
const MAX_UNIX_SOCK_BYTES: usize = 96;

/// Wait budget for a freshly spawned warm worker to bind its socket.
const DAEMON_START_TIMEOUT: Duration = Duration::from_millis(400);

static WORKER_PID: AtomicI32 = AtomicI32::new(0);

unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

extern "C" fn forward_signal(sig: i32) {
    if sig == 2 {
        return;
    }
    let pid = WORKER_PID.load(Ordering::SeqCst);
    if pid > 0 {
        // SAFETY: Forward SIGTERM/SIGHUP to active child worker PID.
        unsafe {
            kill(pid, sig);
        }
    }
}

fn install_signal_handlers() {
    for sig in [1, 2, 15] {
        // SAFETY: Installs a simple async-signal-safe handler forwarding SIGTERM/SIGHUP to the worker.
        unsafe {
            signal(sig, forward_signal);
        }
    }
}

/// Dispatch one netstring-framed helper request from the Python worker into native Rust.
#[must_use]
pub fn answer(req: &[u8]) -> Vec<u8> {
    let f = decode_netstrings(req).unwrap_or_default();
    let s = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    let err_reply = |e: FsOpError| -> Vec<u8> {
        let code = match &e {
            FsOpError::Value(_) => "2",
            FsOpError::Runtime(_) => "3",
            FsOpError::Io(_) => "1",
        };
        format!("{code}\n{e}").into_bytes()
    };

    match f.first().copied() {
        Some(b"jobs") => handle_jobs(&f[1..]),
        Some(b"note") if f.len() > 1 => {
            let facts: Vec<String> = f[2..].iter().map(|x| s(x)).collect();
            match append_notes(Path::new(OsStr::from_bytes(f[1])), &facts) {
                Ok(()) => b"0\n".to_vec(),
                Err(e) => format!("1\n{e}").into_bytes(),
            }
        }
        Some(b"codemap") if f.len() > 3 => {
            let exts: Vec<String> = f[4..].iter().map(|x| s(x)).collect();
            let per = s(f[3]).parse().unwrap_or(40);
            match build_codemap(
                Path::new(OsStr::from_bytes(f[1])),
                Path::new(OsStr::from_bytes(f[2])),
                per,
                &exts,
            ) {
                Ok(n) => format!("0 {n}\n").into_bytes(),
                Err(e) => format!("1\n{e}").into_bytes(),
            }
        }
        Some(b"read") if f.len() >= 5 => {
            let path = s(f[1]);
            let a = s(f[2]).parse::<usize>().ok();
            let b = s(f[3]).parse::<usize>().ok();
            let numbered = f[4] != b"0";
            match read_lines(&path, a, b, numbered) {
                Ok(txt) => {
                    let mut out = b"0\n".to_vec();
                    out.extend_from_slice(txt.as_bytes());
                    out
                }
                Err(e) => err_reply(e),
            }
        }
        Some(b"write") if f.len() >= 3 => {
            let path = s(f[1]);
            let text = s(f[2]);
            match write_text(&path, &text) {
                Ok(n) => format!("0 {n}\n").into_bytes(),
                Err(e) => err_reply(e),
            }
        }
        Some(b"edit") if f.len() >= 5 => {
            let path = s(f[1]);
            let old = s(f[2]);
            let new = s(f[3]);
            let count = s(f[4]).parse::<usize>().unwrap_or(1);
            match edit_text(&path, &old, &new, count) {
                Ok(k) => format!("0 {k}\n").into_bytes(),
                Err(e) => err_reply(e),
            }
        }
        Some(b"files") if f.len() >= 4 => {
            let pat = s(f[1]);
            let root = s(f[2]);
            let limit = s(f[3]).parse::<usize>().unwrap_or(2000);
            let list = list_files(&pat, &root, limit);
            let refs: Vec<&[u8]> = list.iter().map(String::as_bytes).collect();
            let mut out = b"0\n".to_vec();
            out.extend_from_slice(&encode_netstrings(&refs));
            out
        }
        Some(b"grep") if f.len() >= 7 => {
            let pattern = s(f[1]);
            let ignore_case = f[2] != b"0";
            let fixed = f[3] != b"0";
            let glob_str = s(f[4]);
            let glob = (!glob_str.is_empty()).then_some(glob_str.as_str());
            let ctx = s(f[5]).parse::<usize>().unwrap_or(0);
            let limit = s(f[6]).parse::<usize>().unwrap_or(200);
            let paths: Vec<String> = f[7..].iter().map(|x| s(x)).collect();
            let opts = GrepOptions {
                pattern: &pattern,
                paths: &paths,
                ignore_case,
                fixed,
                glob,
                ctx,
                limit,
            };
            match grep_files(&opts) {
                Ok(lines) => {
                    let refs: Vec<&[u8]> = lines.iter().map(String::as_bytes).collect();
                    let mut out = b"0\n".to_vec();
                    out.extend_from_slice(&encode_netstrings(&refs));
                    out
                }
                Err(e) => err_reply(e),
            }
        }
        _ => b"1\nbad request".to_vec(),
    }
}

/// Run a script via the warm per-session daemon if available, else fall back to one-shot `python3`.
pub fn run_step(d: &Path, src: Vec<u8>, cm_py: &Path) -> (String, Result<i32, String>) {
    let disable_daemon =
        std::env::var_os("CM_NO_DAEMON").is_some_and(|v| !v.is_empty() && v != "0");
    let sock = d.join("worker.sock");
    if !disable_daemon
        && sock.as_os_str().len() <= MAX_UNIX_SOCK_BYTES
        && let Some(res) = run_via_daemon(d, &sock, &src, cm_py)
    {
        return res;
    }
    run_oneshot(d, src, cm_py)
}

fn connect_or_spawn_daemon(d: &Path, sock: &Path, cm_py: &Path) -> Option<UnixStream> {
    if let Ok(stream) = UnixStream::connect(sock) {
        return Some(stream);
    }
    // Remove stale socket if daemon died
    let _ = fs::remove_file(sock);
    let dir = cm_py.parent().unwrap_or(Path::new("."));
    let idle =
        std::env::var("CM_DAEMON_TTL").unwrap_or_else(|_| DEFAULT_DAEMON_IDLE_SECS.to_string());
    let mut cmd = Command::new("python3");
    cmd.env_remove("CM_FDS")
        .arg("-c")
        .arg("import sys; sys.path[0] = sys.argv[1]; import cm; cm.daemon_main(sys.argv[2], sys.argv[3], float(sys.argv[4]))")
        .arg(dir)
        .arg(sock)
        .arg(d)
        .arg(&idle)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let child = cmd.spawn().ok()?;
    let _ = fs::write(d.join("daemon.pid"), child.id().to_string());

    let deadline = Instant::now() + DAEMON_START_TIMEOUT;
    while Instant::now() < deadline {
        if let Ok(stream) = UnixStream::connect(sock) {
            return Some(stream);
        }
        thread::sleep(Duration::from_millis(2));
    }
    None
}

fn current_env_nul() -> Vec<u8> {
    let mut out = Vec::new();
    for (i, (k, v)) in std::env::vars_os().enumerate() {
        if i > 0 {
            out.push(0);
        }
        out.extend_from_slice(k.as_bytes());
        out.push(b'=');
        out.extend_from_slice(v.as_bytes());
    }
    out
}

fn run_via_daemon(
    d: &Path,
    sock: &Path,
    src: &[u8],
    cm_py: &Path,
) -> Option<(String, Result<i32, String>)> {
    let stream = connect_or_spawn_daemon(d, sock, cm_py)?;
    let writer_stream = stream.try_clone().ok()?;
    let writer = Arc::new(Mutex::new(writer_stream));

    let cwd = std::env::current_dir().unwrap_or_default();
    let env = current_env_nul();
    let payload = encode_netstrings(&[cwd.as_os_str().as_bytes(), &env, src]);
    {
        let mut w = writer.lock().expect("writer lock poisoned");
        if w.write_all(format!("RUN {}\n", payload.len()).as_bytes())
            .and_then(|()| w.write_all(&payload))
            .and_then(|()| w.flush())
            .is_err()
        {
            stop_daemon(d);
            return None;
        }
    }

    let mut reader = BufReader::new(stream);
    let mut result: Option<(String, Result<i32, String>)> = None;
    let mut handles = Vec::new();

    loop {
        let mut head = String::new();
        match reader.read_line(&mut head) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let mut parts = head.split_whitespace();
        match parts.next() {
            Some("REQ") => {
                let (Some(id), Some(len)) = (
                    parts.next().map(str::to_string),
                    parts.next().and_then(|x| x.parse::<usize>().ok()),
                ) else {
                    break;
                };
                let mut req = vec![0u8; len];
                if reader.read_exact(&mut req).is_err() {
                    break;
                }
                let w = Arc::clone(&writer);
                handles.push(thread::spawn(move || {
                    let ans = answer(&req);
                    let mut guard = w.lock().expect("writer lock poisoned");
                    let _ = guard
                        .write_all(format!("ANS {id} {}\n", ans.len()).as_bytes())
                        .and_then(|()| guard.write_all(&ans))
                        .and_then(|()| guard.flush());
                }));
            }
            Some("OUT") => {
                let (Some(code), Some(len)) = (
                    parts.next().and_then(|x| x.parse::<i32>().ok()),
                    parts.next().and_then(|x| x.parse::<usize>().ok()),
                ) else {
                    break;
                };
                let mut text_bytes = vec![0u8; len];
                if reader.read_exact(&mut text_bytes).is_err() {
                    break;
                }
                let text = String::from_utf8_lossy(&text_bytes).into_owned();
                result = Some((text, Ok(code)));
                break;
            }
            _ => break,
        }
    }

    for h in handles {
        let _ = h.join();
    }
    kill_all_live();
    if result.is_none() {
        stop_daemon(d);
    }
    result
}

fn serve_pipes(q: io::PipeReader, a: io::PipeWriter) {
    let a = Arc::new(Mutex::new(a));
    let mut q = BufReader::new(q);
    loop {
        let mut head = String::new();
        if q.read_line(&mut head).unwrap_or(0) == 0 {
            return;
        }
        let mut it = head.split_whitespace();
        let (Some(id), Some(n)) = (
            it.next().map(str::to_string),
            it.next().and_then(|s| s.parse::<usize>().ok()),
        ) else {
            return;
        };
        let mut req = vec![0; n];
        if q.read_exact(&mut req).is_err() {
            return;
        }
        let a = Arc::clone(&a);
        thread::spawn(move || {
            let ans = answer(&req);
            let mut w = a.lock().expect("pipe writer lock poisoned");
            let _ = w
                .write_all(format!("{id} {}\n", ans.len()).as_bytes())
                .and_then(|()| w.write_all(&ans));
        });
    }
}

fn run_oneshot(d: &Path, src: Vec<u8>, cm_py: &Path) -> (String, Result<i32, String>) {
    let dir = cm_py.parent().unwrap_or(Path::new("."));
    let (mut r, w) = match io::pipe() {
        Ok(p) => p,
        Err(e) => return (String::new(), Err(format!("no pipe: {e}"))),
    };
    let w2 = match w.try_clone() {
        Ok(x) => x,
        Err(e) => return (String::new(), Err(format!("no pipe: {e}"))),
    };
    let mut cmd = Command::new("python3");
    cmd.env_remove("CM_FDS");
    let chan = io::pipe()
        .and_then(|(qr, qw)| io::pipe().map(|(ar, aw)| (qr, qw, ar, aw)))
        .ok();
    let mut child_ends = None;
    if let Some((qr, qw, ar, aw)) = chan {
        // SAFETY: Clear FD_CLOEXEC (F_SETFD=2, flags=0) on valid pipe FDs inherited by the child worker.
        unsafe {
            fcntl(qw.as_raw_fd(), 2, 0);
            fcntl(ar.as_raw_fd(), 2, 0);
        }
        cmd.env("CM_FDS", format!("{},{}", ar.as_raw_fd(), qw.as_raw_fd()));
        child_ends = Some((qw, ar));
        thread::spawn(move || serve_pipes(qr, aw));
    }
    cmd.arg("-c")
        .arg("import sys; sys.path[0] = sys.argv[1]; import cm; sys.exit(cm.worker())")
        .arg(dir)
        .env("CM_STATE_DIR", d)
        .stdin(Stdio::piped())
        .stdout(w)
        .stderr(w2);
    install_signal_handlers();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (String::new(), Err(format!("python3 did not start: {e}"))),
    };
    drop(cmd);
    drop(child_ends);
    WORKER_PID.store(i32::try_from(child.id()).unwrap_or(0), Ordering::SeqCst);
    let feed = child
        .stdin
        .take()
        .map(|mut s| thread::spawn(move || drop(s.write_all(&src))));
    let buf = Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = mpsc::channel();
    let b2 = Arc::clone(&buf);
    thread::spawn(move || {
        let mut chunk = [0u8; 65536];
        loop {
            match r.read(&mut chunk) {
                Ok(0) => break,
                Ok(k) => b2
                    .lock()
                    .expect("buf lock poisoned")
                    .extend_from_slice(&chunk[..k]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = tx.send(());
    });
    let status = child.wait();
    WORKER_PID.store(0, Ordering::SeqCst);
    kill_all_live();
    let _ = rx.recv_timeout(Duration::from_millis(300));
    if let Some(t) = feed {
        let _ = t.join();
    }
    let text = String::from_utf8_lossy(&buf.lock().expect("buf lock poisoned")).into_owned();
    let res = match status {
        Ok(s) => s
            .code()
            .ok_or_else(|| format!("python3 killed by signal {}", s.signal().unwrap_or(0))),
        Err(e) => Err(format!("lost the worker: {e}")),
    };
    (text, res)
}
