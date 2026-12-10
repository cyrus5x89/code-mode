//! Per-working-directory state folder management, TTL expiration, `vars`, and `out`.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use crate::text::{DEFAULT_CAP_CHARS, cap, py_slice, splitlines};

/// Default state TTL in hours when `CM_TTL` is unset.
const DEFAULT_TTL_HOURS: f64 = 6.0;

unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

/// Resolve file modification time, returning `None` if unavailable.
#[must_use]
pub fn mtime(p: &Path) -> Option<SystemTime> {
    fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// Read configured output character cap from `CM_CAP` (default `6000`).
#[must_use]
pub fn cap_n() -> usize {
    std::env::var("CM_CAP")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(DEFAULT_CAP_CHARS)
}

/// Resolve and create the state directory for the current session or working directory.
#[must_use]
pub fn state_dir() -> PathBuf {
    let key = match std::env::var_os("CM_SESSION").filter(|s| !s.is_empty()) {
        Some(s) => s.to_string_lossy().into_owned(),
        None => {
            let cwd = std::env::current_dir().unwrap_or_default();
            sha1_hex(cwd.as_os_str().as_bytes())[..12].to_string()
        }
    };
    let base = match std::env::var_os("CM_DIR").filter(|s| !s.is_empty()) {
        Some(b) => abspath(Path::new(&b)),
        None => tempdir().join("code-mode"),
    };
    let d = base.join(&key);
    if fs::create_dir_all(d.join("out")).is_ok() {
        return d;
    }
    let fallback = abspath(&Path::new(".cm").join(&key));
    let _ = fs::create_dir_all(fallback.join("out"));
    fallback
}

/// Mirror Python's `tempfile.gettempdir()` search order so `cm` and `cm.py` pick the same state root.
#[must_use]
pub fn tempdir() -> PathBuf {
    let env = ["TMPDIR", "TEMP", "TMP"]
        .iter()
        .filter_map(|k| std::env::var_os(k).filter(|v| !v.is_empty()))
        .map(PathBuf::from);
    let fixed = ["/tmp", "/var/tmp", "/usr/tmp"].iter().map(PathBuf::from);
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    for dir in env.chain(fixed).chain([cwd.clone()]) {
        let dir = abspath(&dir);
        let probe = dir.join(format!(".cm-probe-{}", std::process::id()));
        if OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
            .is_ok()
        {
            let _ = fs::remove_file(&probe);
            return dir;
        }
    }
    cwd
}

/// Normalize a path like Python's `os.path.abspath` (folding `.` and `..` without touching symlinks).
#[must_use]
pub fn abspath(p: &Path) -> PathBuf {
    let p = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Expand a leading `~` or `~/` using `HOME`.
#[must_use]
pub fn expand_user(p: &str) -> PathBuf {
    if p == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = p.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(p)
}

/// Compute lowercase hexadecimal SHA-1 digest (matches Python `hashlib.sha1().hexdigest()`).
#[must_use]
pub fn sha1_hex(data: &[u8]) -> String {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut m = data.to_vec();
    m.push(0x80);
    while m.len() % 64 != 56 {
        m.push(0);
    }
    m.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for chunk in m.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

/// Stop any warm worker daemon recorded for state folder `d` and remove its socket/pid files.
pub fn stop_daemon(d: &Path) {
    let pid_path = d.join("daemon.pid");
    if let Ok(raw) = fs::read_to_string(&pid_path)
        && let Ok(pid) = raw.trim().parse::<i32>()
        && pid > 0
    {
        // SAFETY: SIGTERM to our own child worker daemon PID recorded in the per-session state folder.
        unsafe {
            kill(pid, 15);
        }
    }
    let _ = fs::remove_file(&pid_path);
    let _ = fs::remove_file(d.join("worker.sock"));
}

/// Drop kept state, saved outputs, and warm daemon when older than `CM_TTL` hours.
pub fn expire(d: &Path) {
    let ttl = std::env::var("CM_TTL")
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .unwrap_or(DEFAULT_TTL_HOURS)
        * 3600.0;
    let newest = ["step", "state.pkl"]
        .iter()
        .filter_map(|f| mtime(&d.join(f)))
        .max();
    if newest
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|e| e.as_secs_f64() > ttl)
    {
        stop_daemon(d);
        if let Ok(rd) = fs::read_dir(d.join("out")) {
            for e in rd.flatten() {
                if e.path().extension().is_some_and(|x| x == "txt") {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
        for f in ["state.pkl", "vars.txt", "step"] {
            let _ = fs::remove_file(d.join(f));
        }
    }
}

/// Read the last executed step number (falling back to highest `out/N.txt`).
#[must_use]
pub fn last_step(d: &Path) -> u64 {
    if let Ok(s) = fs::read_to_string(d.join("step")) {
        return s.trim().parse().unwrap_or(0);
    }
    fs::read_dir(d.join("out"))
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().to_str()?.strip_suffix(".txt")?.parse().ok())
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0)
}

/// Execute `cm vars`.
#[must_use]
pub fn cmd_vars(d: &Path) -> u8 {
    expire(d);
    let rows = fs::read_to_string(d.join("vars.txt")).unwrap_or_default();
    let mut o = String::new();
    let mut k = 0usize;
    for line in rows.lines().filter(|l| !l.is_empty()) {
        let mut it = line.splitn(3, '\t');
        let (name, ty, size) = (
            it.next().unwrap_or(""),
            it.next().unwrap_or(""),
            it.next().unwrap_or(""),
        );
        o.push_str(&format!("{name}: {ty} {size}\n"));
        k += 1;
    }
    o.push_str(&format!("[{k} kept after step {}]\n", last_step(d)));
    let _ = io::stdout().write_all(o.as_bytes());
    0
}

/// Execute `cm out [N] [a:b]`.
#[must_use]
pub fn cmd_out(d: &Path, rest: &[String]) -> u8 {
    expire(d);
    let mut rest = rest;
    let n = match rest.first() {
        Some(s) if !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()) => {
            rest = &rest[1..];
            s.parse().unwrap_or(u64::MAX)
        }
        _ => last_step(d),
    };
    let Ok(raw) = fs::read(d.join("out").join(format!("{n}.txt"))) else {
        println!("cm: no output for step {n}");
        return 1;
    };
    let text = String::from_utf8_lossy(&raw);
    let lines = splitlines(&text);
    let o = match rest.first().filter(|s| s.contains(':')) {
        Some(r) => {
            let (a, b) = r.split_once(':').unwrap_or((r, ""));
            let num = |x: &str| {
                if x.is_empty() {
                    Ok(None)
                } else {
                    x.trim().parse::<i64>().map(Some)
                }
            };
            let (Ok(a), Ok(b)) = (num(a), num(b)) else {
                println!("cm: bad range {r} (want a:b, e.g. 1:40)");
                return 2;
            };
            let (s, e) = py_slice(lines.len(), a.filter(|&x| x != 0).unwrap_or(1) - 1, b);
            lines[s..e].join("\n")
        }
        None => cap(&lines.join("\n"), cap_n()),
    };
    let _ = io::stdout().write_all((o + "\n").as_bytes());
    0
}
