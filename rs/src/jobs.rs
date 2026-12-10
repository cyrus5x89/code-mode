//! Parallel `bash -c` job runner with per-job process-group timeout and active-group cleanup.

use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::Duration;

/// Active child process groups started by the current step so teardown kills stragglers.
static LIVE_GROUPS: Mutex<Vec<i32>> = Mutex::new(Vec::new());

unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

/// Kill every job process group still alive when the worker exits.
pub fn kill_all_live() {
    let mut guard = LIVE_GROUPS.lock().expect("LIVE_GROUPS lock poisoned");
    for pid in guard.drain(..) {
        // SAFETY: SIGKILL to negative PID targets our own child's process group created via `process_group(0)`.
        unsafe {
            kill(-pid, 9);
        }
    }
}

struct Job {
    timeout: f64,
    cwd: Option<String>,
    input: Option<Vec<u8>>,
    cmd: String,
}

struct Done {
    code: i32,
    out: Vec<u8>,
    err: Vec<u8>,
    flag: u8, // 0 ran, 1 killed at timeout, 2 failed to spawn
}

fn read_all(mut r: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut v = Vec::new();
        let _ = r.read_to_end(&mut v);
        v
    })
}

fn run_job(j: &Job, merge: bool, env: &[(&OsStr, &OsStr)]) -> Done {
    let fail = |e: io::Error| Done {
        code: e.raw_os_error().unwrap_or(0),
        out: e.to_string().into_bytes(),
        err: Vec::new(),
        flag: 2,
    };
    let mut c = Command::new("bash");
    c.arg("-c")
        .arg(&j.cmd)
        .process_group(0)
        .env_clear()
        .envs(env.iter().copied());
    if let Some(d) = &j.cwd {
        c.current_dir(d);
    }
    c.stdin(if j.input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let (out_r, out_w) = match io::pipe() {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    let mut err_r = None;
    if merge {
        match out_w.try_clone() {
            Ok(w2) => {
                c.stdout(out_w).stderr(w2);
            }
            Err(e) => return fail(e),
        }
    } else {
        match io::pipe() {
            Ok((er, ew)) => {
                err_r = Some(er);
                c.stdout(out_w).stderr(ew);
            }
            Err(e) => return fail(e),
        }
    }
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => return fail(e),
    };
    drop(c);
    let pid = i32::try_from(child.id()).unwrap_or(0);
    if pid > 0 {
        LIVE_GROUPS
            .lock()
            .expect("LIVE_GROUPS lock poisoned")
            .push(pid);
    }
    let feed = match (child.stdin.take(), j.input.clone()) {
        (Some(mut s), Some(inp)) => Some(thread::spawn(move || drop(s.write_all(&inp)))),
        _ => None,
    };
    let ro = read_all(out_r);
    let re = err_r.map(read_all);
    let (tx, rx) = mpsc::channel::<()>();
    let secs = if j.timeout > 0.0 && j.timeout.is_finite() {
        j.timeout.min(1e9)
    } else {
        1e9
    };
    let killer = thread::spawn(move || {
        if rx.recv_timeout(Duration::from_secs_f64(secs)) == Err(mpsc::RecvTimeoutError::Timeout) {
            if pid > 0 {
                // SAFETY: SIGKILL to negative PID kills the child's dedicated process group on timeout.
                unsafe {
                    kill(-pid, 9);
                }
            }
            return true;
        }
        false
    });
    let status = child.wait();
    let out = ro.join().unwrap_or_default();
    let err = re.map(|h| h.join().unwrap_or_default()).unwrap_or_default();
    let _ = tx.send(());
    let timed_out = killer.join().unwrap_or(false);
    if let Some(f) = feed {
        let _ = f.join();
    }
    if pid > 0 {
        LIVE_GROUPS
            .lock()
            .expect("LIVE_GROUPS lock poisoned")
            .retain(|&p| p != pid);
    }
    let code = match status {
        _ if timed_out => 124,
        Ok(s) => s.code().unwrap_or_else(|| -s.signal().unwrap_or(0)),
        Err(_) => -1,
    };
    Done {
        code,
        out,
        err,
        flag: u8::from(timed_out),
    }
}

/// Handle a `jobs` IPC request: `WORKERS MERGE ENV (TIMEOUT CWD HAS_INPUT INPUT CMD)...`.
#[must_use]
pub fn handle_jobs(f: &[&[u8]]) -> Vec<u8> {
    if f.len() < 3 || !(f.len() - 3).is_multiple_of(5) {
        return b"bad request".to_vec();
    }
    let s = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    let workers: usize = s(f[0]).parse().unwrap_or(4).max(1);
    let merge = f[1] != b"0";
    let env: Vec<(&OsStr, &OsStr)> = f[2]
        .split(|&c| c == 0)
        .filter_map(|kv| {
            let i = kv.iter().position(|&c| c == b'=')?;
            Some((OsStr::from_bytes(&kv[..i]), OsStr::from_bytes(&kv[i + 1..])))
        })
        .collect();
    let list: Vec<Job> = f[3..]
        .chunks(5)
        .map(|x| Job {
            timeout: s(x[0]).trim().parse().unwrap_or(300.0),
            cwd: Some(s(x[1])).filter(|c| !c.is_empty()),
            input: (x[2] == b"1").then(|| x[3].to_vec()),
            cmd: s(x[4]),
        })
        .collect();
    let done: Mutex<Vec<Option<Done>>> = Mutex::new((0..list.len()).map(|_| None).collect());
    let next = AtomicUsize::new(0);
    thread::scope(|sc| {
        for _ in 0..workers.min(list.len()) {
            sc.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::SeqCst);
                    let Some(j) = list.get(i) else { break };
                    let r = run_job(j, merge, &env);
                    done.lock().expect("done lock poisoned")[i] = Some(r);
                }
            });
        }
    });
    let mut o = Vec::new();
    for r in done
        .into_inner()
        .expect("done lock poisoned")
        .into_iter()
        .flatten()
    {
        o.extend_from_slice(
            format!("{} {} {} {}\n", r.code, r.out.len(), r.err.len(), r.flag).as_bytes(),
        );
        o.extend_from_slice(&r.out);
        o.extend_from_slice(&r.err);
    }
    o
}
