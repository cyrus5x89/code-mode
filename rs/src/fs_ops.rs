//! Native Rust implementations of `read`, `write`, `edit`, `files`, `grep`, and `note`.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use regex::RegexBuilder;

use crate::codemap::walk;
use crate::state::expand_user;
use crate::text::{fnmatch, splitlines};

/// Maximum characters kept per output line in `grep()`, matching `cm.py`.
const GREP_LINE_MAX_CHARS: usize = 240;

/// Number of leading bytes inspected for NUL to detect binary files (like `grep -I`).
const BINARY_PROBE_BYTES: usize = 8192;

/// Options for [`grep_files`].
#[derive(Debug, Clone)]
pub struct GrepOptions<'a> {
    pub pattern: &'a str,
    pub paths: &'a [String],
    pub ignore_case: bool,
    pub fixed: bool,
    pub glob: Option<&'a str>,
    pub ctx: usize,
    pub limit: usize,
}

/// Errors returned by native file/edit/grep helpers.
#[derive(Debug)]
pub enum FsOpError {
    Io(io::Error),
    Value(String),
    Runtime(String),
}

impl std::fmt::Display for FsOpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Value(msg) | Self::Runtime(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for FsOpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Value(_) | Self::Runtime(_) => None,
        }
    }
}

impl From<io::Error> for FsOpError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Read a file or 1-based inclusive line range `a..=b`, optionally prefixing line numbers.
///
/// # Errors
/// Returns [`FsOpError::Io`] if the file cannot be read.
pub fn read_lines(
    path: &str,
    start: Option<usize>,
    end: Option<usize>,
    numbered: bool,
) -> Result<String, FsOpError> {
    let raw = fs::read(expand_user(path))?;
    let text = String::from_utf8_lossy(&raw);
    let lines = splitlines(&text);
    let a = start.unwrap_or(1).max(1);
    let b = end.unwrap_or(lines.len()).min(lines.len());
    if a > b || lines.is_empty() {
        return Ok(String::new());
    }
    let sel = &lines[a - 1..b];
    if !numbered {
        return Ok(sel.join("\n"));
    }
    let width = b.to_string().len();
    let mut out = String::with_capacity(sel.len() * 48);
    for (idx, line) in sel.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let line_no = a + idx;
        out.push_str(&format!("{line_no:>width$}| {line}"));
    }
    Ok(out)
}

/// Write `text` verbatim (creating parent directories) and return its Unicode scalar count.
///
/// # Errors
/// Returns [`FsOpError::Io`] if parent creation or writing fails.
pub fn write_text(path: &str, text: &str) -> Result<usize, FsOpError> {
    let p = expand_user(path);
    if let Some(dir) = p.parent().filter(|x| !x.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    fs::write(&p, text.as_bytes())?;
    Ok(text.chars().count())
}

/// Exact-string replace verifying exact match count (`count == 0` requires at least 1 match).
///
/// # Errors
/// Returns [`FsOpError::Value`] if the match count does not satisfy `count`, or [`FsOpError::Io`] on I/O failure.
pub fn edit_text(path: &str, old: &str, new: &str, count: usize) -> Result<usize, FsOpError> {
    let p = expand_user(path);
    let s = fs::read_to_string(&p)?;
    let matches = if old.is_empty() {
        s.chars().count() + 1
    } else {
        s.matches(old).count()
    };
    if matches == 0 || (count > 0 && matches != count) {
        let wanted = if count == 0 {
            "at least 1".to_string()
        } else {
            count.to_string()
        };
        return Err(FsOpError::Value(format!(
            "edit {path}: {matches} matches for the anchor, wanted {wanted}"
        )));
    }
    let updated = s.replace(old, new);
    if let Some(dir) = p.parent().filter(|x| !x.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    fs::write(&p, updated.as_bytes())?;
    Ok(matches)
}

/// List files under `root` matching `pattern` (skipping `SKIP_DIRS` and `.cm*`), capped at `limit`.
#[must_use]
pub fn list_files(pattern: &str, root: &str, limit: usize) -> Vec<String> {
    let root_path = Path::new(root);
    let match_rel = pattern.contains('/');
    let root_trimmed = root.trim_end_matches('/');
    let mut out = Vec::new();
    walk(root_path, "", &mut |_, rel| {
        if out.len() >= limit {
            return;
        }
        let target = if match_rel {
            rel
        } else {
            rel.rsplit('/').next().unwrap_or(rel)
        };
        if fnmatch(target, pattern) {
            if root == "." {
                out.push(rel.to_string());
            } else if root_trimmed.is_empty() {
                out.push(format!("/{rel}"));
            } else {
                out.push(format!("{root_trimmed}/{rel}"));
            }
        }
    });
    out
}

fn is_binary(raw: &[u8]) -> bool {
    raw[..raw.len().min(BINARY_PROBE_BYTES)].contains(&0)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => s[..byte_idx].to_string(),
        None => s.to_string(),
    }
}

fn search_one_file(
    file_path: &Path,
    display_path: &str,
    re: &regex::Regex,
    ctx: usize,
    out: &mut Vec<String>,
    had_group: &mut bool,
) -> Result<(), String> {
    let raw = fs::read(file_path).map_err(|e| format!("{display_path}: {e}"))?;
    if is_binary(&raw) {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&raw);
    let lines = splitlines(&text);
    if ctx == 0 {
        for (idx, line) in lines.iter().enumerate() {
            if re.is_match(line) {
                let formatted = format!("{display_path}:{}:{line}", idx + 1);
                out.push(truncate_chars(&formatted, GREP_LINE_MAX_CHARS));
            }
        }
        return Ok(());
    }

    let mut matched = BTreeSet::new();
    for (idx, line) in lines.iter().enumerate() {
        if re.is_match(line) {
            matched.insert(idx);
        }
    }
    if matched.is_empty() {
        return Ok(());
    }

    let last_idx = lines.len().saturating_sub(1);
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for &m in &matched {
        let lo = m.saturating_sub(ctx);
        let hi = (m + ctx).min(last_idx);
        if let Some(prev) = ranges.last_mut()
            && lo <= prev.1 + 1
        {
            prev.1 = prev.1.max(hi);
        } else {
            ranges.push((lo, hi));
        }
    }
    for (lo, hi) in ranges {
        if *had_group {
            out.push("--".to_string());
        }
        *had_group = true;
        for (idx, line) in lines.iter().enumerate().take(hi + 1).skip(lo) {
            let sep = if matched.contains(&idx) { ':' } else { '-' };
            let formatted = format!("{display_path}{sep}{}{sep}{line}", idx + 1);
            out.push(truncate_chars(&formatted, GREP_LINE_MAX_CHARS));
        }
    }
    Ok(())
}

/// Native Rust equivalent of `cm.py grep()` without spawning `bash` or external `grep`.
///
/// # Errors
/// Returns [`FsOpError::Runtime`] on invalid regex or when no matches exist and a path failed to open.
pub fn grep_files(opts: &GrepOptions<'_>) -> Result<Vec<String>, FsOpError> {
    let pat = if opts.fixed {
        regex::escape(opts.pattern)
    } else {
        opts.pattern.to_string()
    };
    let re = RegexBuilder::new(&pat)
        .case_insensitive(opts.ignore_case)
        .build()
        .map_err(|e| FsOpError::Runtime(format!("grep regex error: {e}")))?;

    let default_paths = [String::from(".")];
    let targets: &[String] = if opts.paths.is_empty() {
        &default_paths
    } else {
        opts.paths
    };

    let mut out = Vec::new();
    let mut first_err: Option<String> = None;
    let mut had_group = false;

    for raw_target in targets {
        let target_path = Path::new(raw_target);
        match fs::metadata(target_path) {
            Ok(meta) if meta.is_file() => {
                if let Some(g) = opts.glob {
                    let base = target_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(raw_target.as_str());
                    if !fnmatch(base, g) {
                        continue;
                    }
                }
                if let Err(e) = search_one_file(
                    target_path,
                    raw_target,
                    &re,
                    opts.ctx,
                    &mut out,
                    &mut had_group,
                ) && first_err.is_none()
                {
                    first_err = Some(e);
                }
            }
            Ok(meta) if meta.is_dir() => {
                let prefix = raw_target.trim_end_matches('/');
                walk(target_path, "", &mut |full, rel| {
                    if let Some(g) = opts.glob {
                        let base = rel.rsplit('/').next().unwrap_or(rel);
                        if !fnmatch(base, g) {
                            return;
                        }
                    }
                    let disp = if prefix.is_empty() {
                        format!("/{rel}")
                    } else {
                        format!("{prefix}/{rel}")
                    };
                    if let Err(e) =
                        search_one_file(full, &disp, &re, opts.ctx, &mut out, &mut had_group)
                        && first_err.is_none()
                    {
                        first_err = Some(e);
                    }
                });
            }
            Ok(_) => {}
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(format!("grep: {raw_target}: {e}"));
                }
            }
        }
    }

    if out.is_empty()
        && let Some(err) = first_err
    {
        return Err(FsOpError::Runtime(err));
    }
    if out.len() > opts.limit {
        let extra = out.len() - opts.limit;
        out.truncate(opts.limit);
        out.push(format!(
            "... {extra} more matches (raise limit= or narrow the pattern)"
        ));
    }
    Ok(out)
}

/// Append whitespace-folded fact bullet lines to `path`.
///
/// # Errors
/// Returns an `io::Error` if creating parent directories or appending fails.
pub fn append_notes(p: &Path, facts: &[String]) -> io::Result<()> {
    if let Some(dir) = p.parent().filter(|x| !x.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    let text: String = facts
        .iter()
        .map(|f| format!("- {}\n", f.split_whitespace().collect::<Vec<_>>().join(" ")))
        .collect();
    OpenOptions::new()
        .append(true)
        .create(true)
        .open(p)?
        .write_all(text.as_bytes())
}
