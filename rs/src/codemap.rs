//! Directory walker and symbol outline generator (`codemap()`).

use std::fs;
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::state::abspath;
use crate::text::{splitlines, uni_lines};

/// Directories skipped by `walk`, `files`, `grep`, and `codemap`.
pub const SKIP_DIRS: [&str; 10] = [
    ".git",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    "dist",
    "build",
    ".next",
    "target",
    ".cache",
];

#[repr(C)]
struct Tm {
    sec: i32,
    min: i32,
    hour: i32,
    mday: i32,
    mon: i32,
    year: i32,
    wday: i32,
    yday: i32,
    isdst: i32,
    gmtoff: i64,
    zone: *const u8,
}

unsafe extern "C" {
    fn localtime_r(t: *const i64, out: *mut Tm) -> *mut Tm;
}

/// Walk `dir` in sorted `os.walk` order (files sorted, then subdirs sorted; skips `SKIP_DIRS` and `.cm*`).
pub fn walk(dir: &Path, rel: &str, f: &mut dyn FnMut(&Path, &str)) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let (mut dirs, mut files) = (Vec::new(), Vec::new());
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let ft = e.file_type().ok();
        let link = ft.as_ref().is_some_and(|t| t.is_symlink());
        let is_dir = if link {
            fs::metadata(e.path()).is_ok_and(|m| m.is_dir())
        } else {
            ft.is_some_and(|t| t.is_dir())
        };
        if !is_dir {
            files.push(name);
        } else if !link && !SKIP_DIRS.contains(&name.as_str()) && !name.starts_with(".cm") {
            dirs.push(name);
        }
    }
    files.sort();
    dirs.sort();
    let join = |n: &str| {
        if rel.is_empty() {
            n.to_string()
        } else {
            format!("{rel}/{n}")
        }
    };
    for n in &files {
        f(&dir.join(n), &join(n));
    }
    for n in &dirs {
        walk(&dir.join(n), &join(n), f);
    }
}

fn kw<'a>(s: &'a str, k: &str) -> Option<&'a str> {
    let r = s.strip_prefix(k)?;
    let t = r.trim_start();
    (t.len() < r.len()).then_some(t)
}

fn ident(s: &str) -> Option<&str> {
    if !s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        return None;
    }
    let n = s
        .char_indices()
        .find(|&(_, c)| !(c.is_alphanumeric() || c == '_'))
        .map_or(s.len(), |(i, _)| i);
    Some(&s[..n])
}

/// Extract a top-level definition name for non-Python files.
#[must_use]
pub fn def_name(line: &str) -> Option<&str> {
    let mut s = line.trim_start();
    if let Some(r) = kw(s, "export") {
        s = r;
    }
    if let Some(r) = s.strip_prefix("pub") {
        let paren = r
            .strip_prefix('(')
            .and_then(|x| x.find(')').map(|i| &x[i + 1..]))
            .and_then(|x| kw(x, ""));
        if let Some(t) = paren.or_else(|| kw(r, "")) {
            s = t;
        }
    }
    if let Some(r) = kw(s, "async") {
        s = r;
    }
    [
        "def", "fn", "function", "class", "struct", "enum", "impl", "trait",
    ]
    .iter()
    .find_map(|k| kw(s, k).and_then(ident))
}

fn py_def(t: &str) -> Option<(bool, &str)> {
    if let Some(r) = kw(t, "class") {
        return ident(r).map(|n| (true, n));
    }
    kw(t, "def")
        .or_else(|| kw(t, "async").and_then(|r| kw(r, "def")))
        .and_then(ident)
        .map(|n| (false, n))
}

fn indent_of(line: &str) -> usize {
    let mut col = 0;
    for c in line.chars() {
        match c {
            ' ' => col += 1,
            '\t' => col = (col / 8 + 1) * 8,
            '\x0c' => col = 0,
            _ => break,
        }
    }
    col
}

/// Extract Python top-level functions, classes, and class methods with `start-end` line ranges.
#[must_use]
pub fn py_outline(src: &str) -> Vec<String> {
    struct LogicalLine<'a> {
        first: usize,
        last: usize,
        ind: usize,
        text: &'a str,
    }
    let lines = uni_lines(src);
    let mut logical: Vec<LogicalLine<'_>> = Vec::new();
    let mut depth = 0i32;
    let mut string: Option<(u8, bool)> = None;
    let mut cur: Option<(usize, usize, &str)> = None;
    for (i, line) in lines.iter().enumerate() {
        if cur.is_none() {
            let t = line.trim_start_matches([' ', '\t', '\x0c']);
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            cur = Some((i + 1, indent_of(line), t));
        }
        let b = line.as_bytes();
        let (mut j, mut cont) = (0, false);
        while j < b.len() {
            let c = b[j];
            if let Some((q, triple)) = string {
                if c == b'\\' {
                    j += 2;
                    continue;
                }
                if c == q {
                    if !triple {
                        string = None;
                    } else if b[j..].starts_with(&[q, q, q]) {
                        string = None;
                        j += 3;
                        continue;
                    }
                }
                j += 1;
                continue;
            }
            match c {
                b'#' => break,
                b'\'' | b'"' => {
                    if b[j..].starts_with(&[c, c, c]) {
                        string = Some((c, true));
                        j += 3;
                        continue;
                    }
                    string = Some((c, false));
                }
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth -= 1,
                b'\\' if j + 1 == b.len() => cont = true,
                _ => {}
            }
            j += 1;
        }
        if matches!(string, Some((_, false))) && !line.ends_with('\\') {
            string = None;
        }
        if string.is_none() && depth <= 0 && !cont {
            if let Some((first, ind, text)) = cur.take() {
                logical.push(LogicalLine {
                    first,
                    last: i + 1,
                    ind,
                    text,
                });
            }
            depth = 0;
        }
    }
    if let Some((first, ind, text)) = cur {
        logical.push(LogicalLine {
            first,
            last: lines.len(),
            ind,
            text,
        });
    }
    let end = |k: usize| {
        let mut j = k + 1;
        while j < logical.len() && logical[j].ind > logical[k].ind {
            j += 1;
        }
        j
    };
    let mut items = Vec::new();
    for k in 0..logical.len() {
        if logical[k].ind != 0 {
            continue;
        }
        let Some((is_class, name)) = py_def(logical[k].text) else {
            continue;
        };
        let stop = end(k);
        items.push(format!(
            "{name} {}-{}",
            logical[k].first,
            logical[stop - 1].last
        ));
        if is_class && stop > k + 1 {
            let body = logical[k + 1].ind;
            for m in k + 1..stop {
                if logical[m].ind == body
                    && let Some((false, meth)) = py_def(logical[m].text)
                {
                    items.push(format!(
                        "{name}.{meth} {}-{}",
                        logical[m].first,
                        logical[end(m) - 1].last
                    ));
                }
            }
        }
    }
    items
}

fn local_time() -> String {
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
    let mut tm = Tm {
        sec: 0,
        min: 0,
        hour: 0,
        mday: 0,
        mon: 0,
        year: 0,
        wday: 0,
        yday: 0,
        isdst: 0,
        gmtoff: 0,
        zone: std::ptr::null(),
    };
    // SAFETY: `t` and `tm` are valid stack-allocated values passed to POSIX `localtime_r`.
    unsafe {
        localtime_r(&t, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.year + 1900,
        tm.mon + 1,
        tm.mday,
        tm.hour,
        tm.min
    )
}

/// Write a code map of `root` into `out` and return the count of mapped files.
///
/// # Errors
/// Returns an `io::Error` if creating parent directories or writing `out` fails.
pub fn build_codemap(root: &Path, out: &Path, per: usize, exts: &[String]) -> io::Result<usize> {
    let mut rows = Vec::new();
    walk(root, "", &mut |p, rel| {
        if !exts.iter().any(|e| rel.ends_with(e.as_str())) {
            return;
        }
        let Ok(raw) = fs::read(p) else { return };
        let src = String::from_utf8_lossy(&raw);
        let defs: Vec<String> = if rel.ends_with(".py") {
            py_outline(&src)
        } else {
            splitlines(&src)
                .iter()
                .enumerate()
                .filter_map(|(k, l)| def_name(l).map(|n| format!("{n} {}", k + 1)))
                .collect()
        };
        let more = if defs.len() > per {
            format!(" (+{})", defs.len() - per)
        } else {
            String::new()
        };
        let shown = defs
            .iter()
            .take(per)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        rows.push(format!(
            "- {rel} ({} lines): {shown}{more}",
            uni_lines(&src).len()
        ));
    });
    let text = format!(
        "# Code map of {} ({})\n\nfile (lines): def first-last\n\n{}\n",
        abspath(root).display(),
        local_time(),
        rows.join("\n")
    );
    if let Some(dir) = out.parent().filter(|x| !x.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    fs::write(out, text)?;
    Ok(rows.len())
}
