//! `cm`: Rust runtime for the code-mode runner (`skills/code-mode/scripts/cm.py`).

mod codemap;
mod daemon;
mod fs_ops;
mod jobs;
mod state;
mod text;

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Instant;

use crate::daemon::run_step;
use crate::state::{cap_n, cmd_out, cmd_vars, expire, last_step, mtime, state_dir, stop_daemon};
use crate::text::cap;

fn main() -> ExitCode {
    let raw: Vec<OsString> = std::env::args_os().skip(1).collect();
    let args: Vec<String> = raw
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    ExitCode::from(front(&raw, &args))
}

fn front(raw: &[OsString], a: &[String]) -> u8 {
    let exe = std::env::current_exe()
        .and_then(fs::canonicalize)
        .unwrap_or_default();
    let krate = exe
        .ancestors()
        .skip(1)
        .take(4)
        .find(|d| d.join("Cargo.toml").is_file() && d.join("src/main.rs").is_file())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    let cm_py = krate
        .parent()
        .unwrap_or(&krate)
        .join("skills/code-mode/scripts/cm.py");
    let ours = match a.first().map(String::as_str) {
        None | Some("run" | "-" | "reset" | "vars" | "out") => true,
        Some("-f") => a.len() > 1,
        _ => false,
    };
    let is_fresh = fresh(&krate);
    if !is_fresh {
        build_in_background(&krate, &cm_py);
    }
    if !is_fresh || !ours {
        let e = Command::new("python3").arg(&cm_py).args(raw).exec();
        println!("cm: python3 {} did not start: {e}", cm_py.display());
        return 1;
    }
    let d = state_dir();
    match a.first().map(String::as_str) {
        Some("reset") => {
            stop_daemon(&d);
            let _ = fs::remove_dir_all(&d);
            println!("cm: state cleared");
            0
        }
        Some("vars") => cmd_vars(&d),
        Some("out") => cmd_out(&d, &a[1..]),
        Some("-f") => match fs::read(&a[1]) {
            Ok(src) => step(&d, src, &cm_py),
            Err(e) => {
                println!("cm: cannot read {}: {e}", a[1]);
                1
            }
        },
        _ => {
            let mut src = Vec::new();
            let _ = io::stdin().read_to_end(&mut src);
            step(&d, src, &cm_py)
        }
    }
}

fn fresh(krate: &Path) -> bool {
    if !krate.join("Cargo.toml").is_file() {
        return true;
    }
    let Some(built) = mtime(&krate.join("bin/cm.built")) else {
        return false;
    };
    let mut srcs = vec![krate.join("Cargo.toml"), krate.join("Cargo.lock")];
    if let Ok(rd) = fs::read_dir(krate.join("src")) {
        srcs.extend(rd.flatten().map(|e| e.path()));
    }
    srcs.iter().filter_map(|p| mtime(p)).all(|t| t <= built)
}

fn build_in_background(krate: &Path, cm_py: &Path) {
    let log = krate.join("bin/background-build.log");
    if mtime(&log)
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|e| e.as_secs() < 600)
    {
        return;
    }
    let _ = fs::create_dir_all(krate.join("bin"));
    let Ok(f) = File::create(&log) else { return };
    let Ok(f2) = f.try_clone() else { return };
    let _ = Command::new("python3")
        .arg(cm_py)
        .arg("--build")
        .stdin(Stdio::null())
        .stdout(f)
        .stderr(f2)
        .process_group(0)
        .spawn();
}

fn step(d: &Path, src: Vec<u8>, cm_py: &Path) -> u8 {
    if String::from_utf8_lossy(&src).trim().is_empty() {
        println!("cm: empty script (pass it on stdin: cm <<'PY' ... PY)");
        return 2;
    }
    let lock = match File::create(d.join("lock")) {
        Ok(f) => f,
        Err(e) => {
            println!("cm: cannot open the lock in {}: {e}", d.display());
            return 1;
        }
    };
    let _ = lock.lock();
    expire(d);
    let n = last_step(d) + 1;
    let t0 = Instant::now();
    let (mut text, status) = run_step(d, src, cm_py);
    let secs = t0.elapsed().as_secs_f64();
    let err = match status {
        Ok(0) => false,
        Ok(1) => true,
        Ok(c) => {
            text.push_str(&format!("\n[cm: python3 ended with exit code {c}]\n"));
            true
        }
        Err(m) => {
            text.push_str(&format!("\n[cm: {m}]\n"));
            true
        }
    };
    let _ = fs::create_dir_all(d.join("out"));
    let _ = fs::write(d.join("out").join(format!("{n}.txt")), &text);
    let _ = fs::write(d.join("step"), n.to_string());
    let mut names: Vec<String> = fs::read_to_string(d.join("vars.txt"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            l.split('\t')
                .next()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .collect();
    names.sort();
    let mut kept = names
        .iter()
        .take(12)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > 12 {
        kept.push_str(&format!(" (+{})", names.len() - 12));
    }
    let mut o = String::new();
    if !text.trim().is_empty() {
        o.push_str(&cap(text.trim_end_matches('\n'), cap_n()));
        o.push('\n');
    }
    o.push_str(&format!(
        "[cm #{n} {}{secs:.1}s | {} chars{}]\n",
        if err { "ERROR " } else { "" },
        text.chars().count(),
        if kept.is_empty() {
            String::new()
        } else {
            format!(" | kept: {kept}")
        }
    ));
    let _ = io::stdout().write_all(o.as_bytes());
    drop(lock);
    u8::from(err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codemap::{def_name, py_outline};
    use crate::fs_ops::{GrepOptions, edit_text, grep_files, list_files, read_lines, write_text};
    use crate::state::sha1_hex;
    use crate::text::{decode_netstrings, encode_netstrings, fnmatch, py_slice, splitlines};

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cm-unit-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).expect("create temp dir");
        d
    }

    #[test]
    fn cap_keeps_head_60_tail_35() {
        assert_eq!(cap("short", 10), "short");
        let s = "A".repeat(120);
        let c = cap(&s, 40);
        assert!(c.starts_with(&"A".repeat(24)), "got: {c}");
        assert!(c.ends_with(&"A".repeat(14)), "got: {c}");
        assert!(c.contains("82 chars cut"), "got: {c}");
    }

    #[test]
    fn splitlines_handles_crlf_and_unicode_breaks() {
        assert_eq!(splitlines("a\r\nb\nc\rd"), vec!["a", "b", "c", "d"]);
        assert_eq!(splitlines("x\u{2028}y\n"), vec!["x", "y"]);
    }

    #[test]
    fn py_slice_matches_python_bounds() {
        assert_eq!(py_slice(10, 0, Some(3)), (0, 3));
        assert_eq!(py_slice(10, -2, None), (8, 10));
        assert_eq!(py_slice(10, 8, Some(3)), (8, 8));
    }

    #[test]
    fn netstrings_roundtrip() {
        let parts: Vec<&[u8]> = vec![b"grep", b"", b"a:b:c"];
        let enc = encode_netstrings(&parts);
        let dec = decode_netstrings(&enc).expect("valid netstrings");
        assert_eq!(dec, parts);
    }

    #[test]
    fn fnmatch_globs_match_python() {
        assert!(fnmatch("app.py", "*.py"));
        assert!(!fnmatch("app.pyc", "*.py"));
        assert!(fnmatch("svc_05.py", "svc_[0-9]?.py"));
        assert!(fnmatch("a.txt", "[!b].txt"));
        assert!(!fnmatch("b.txt", "[!b].txt"));
    }

    #[test]
    fn sha1_matches_standard_vector() {
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[test]
    fn read_write_edit_preserves_crlf_and_checks_count() {
        let d = tmp_dir("rwe");
        let f = d.join("sample.txt");
        let p = f.to_string_lossy().into_owned();
        assert_eq!(
            write_text(&p, "one\r\ntwo\r\nthree\r\n").expect("write"),
            17
        );
        assert_eq!(
            read_lines(&p, Some(2), Some(3), true).expect("read"),
            "2| two\n3| three"
        );
        assert_eq!(edit_text(&p, "two", "TWO", 1).expect("edit"), 1);
        assert_eq!(fs::read(&f).expect("raw"), b"one\r\nTWO\r\nthree\r\n");
        let err = edit_text(&p, "missing", "x", 1).expect_err("must fail on 0 matches");
        assert!(err.to_string().contains("0 matches"), "err={err}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn files_and_grep_skip_ignored_dirs_and_support_ctx_fixed_ci() {
        let d = tmp_dir("fg");
        fs::create_dir_all(d.join("src")).expect("mkdir src");
        fs::create_dir_all(d.join("node_modules")).expect("mkdir nm");
        fs::write(d.join("src/x.py"), "foo = 1\na+b = 2\n").expect("write x.py");
        fs::write(d.join("node_modules/skip.py"), "foo = 99\n").expect("write skip.py");
        fs::write(d.join("c.txt"), "before\nTARGET\nafter\n").expect("write c.txt");
        fs::write(d.join("bin.dat"), b"foo\0bar").expect("write bin.dat");

        let root_s = d.to_string_lossy().into_owned();
        let found = list_files("*.py", &root_s, 100);
        assert_eq!(found, vec![format!("{root_s}/src/x.py")]);

        let g_ci = grep_files(&GrepOptions {
            pattern: "Foo",
            paths: std::slice::from_ref(&root_s),
            ignore_case: true,
            fixed: false,
            glob: Some("*.py"),
            ctx: 0,
            limit: 50,
        })
        .expect("grep ci");
        assert_eq!(g_ci, vec![format!("{root_s}/src/x.py:1:foo = 1")]);

        let g_fixed = grep_files(&GrepOptions {
            pattern: "a+b",
            paths: std::slice::from_ref(&root_s),
            ignore_case: false,
            fixed: true,
            glob: None,
            ctx: 0,
            limit: 50,
        })
        .expect("grep fixed");
        assert_eq!(g_fixed, vec![format!("{root_s}/src/x.py:2:a+b = 2")]);

        let c_txt = d.join("c.txt").to_string_lossy().into_owned();
        let g_ctx = grep_files(&GrepOptions {
            pattern: "TARGET",
            paths: std::slice::from_ref(&c_txt),
            ignore_case: false,
            fixed: false,
            glob: None,
            ctx: 1,
            limit: 50,
        })
        .expect("grep ctx");
        assert_eq!(
            g_ctx,
            vec![
                format!("{c_txt}-1-before"),
                format!("{c_txt}:2:TARGET"),
                format!("{c_txt}-3-after"),
            ]
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn outline_and_def_name_cover_py_and_rust() {
        let py =
            "def alpha():\n    return 1\n\nclass Box:\n    def open(self):\n        return 2\n";
        assert_eq!(py_outline(py), vec!["alpha 1-2", "Box 4-6", "Box.open 5-6"]);
        assert_eq!(
            def_name("pub(crate) async fn run_step() {"),
            Some("run_step")
        );
    }
}
