//! Text slicing, truncation, Python-compatible line splitting, glob matching, and netstring framing.

/// Default stdout character cap per step when `CM_CAP` is unset.
pub const DEFAULT_CAP_CHARS: usize = 6000;

/// Truncate `s` to at most `n` Unicode scalar values, keeping head 60% and tail 35%.
#[must_use]
pub fn cap(s: &str, n: usize) -> String {
    let len = s.chars().count();
    if len <= n {
        return s.to_string();
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "matches cm.py int(n * 0.6) and int(n * 0.35) for realistic cap sizes"
    )]
    let (h, t) = ((n as f64 * 0.6) as usize, (n as f64 * 0.35) as usize);
    let at = |k: usize| s.char_indices().nth(k).map_or(s.len(), |(i, _)| i);
    format!(
        "{}\n... [{} chars cut; slice the full text: cm out [step] a:b] ...\n{}",
        &s[..at(h)],
        len - h - t,
        &s[at(len - t)..]
    )
}

/// Split lines matching Python's `str.splitlines()` boundary rules.
#[must_use]
pub fn splitlines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut it = s.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        if matches!(
            c,
            '\n' | '\r'
                | '\x0b'
                | '\x0c'
                | '\x1c'
                | '\x1d'
                | '\x1e'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        ) {
            out.push(&s[start..i]);
            start = i + c.len_utf8();
            if c == '\r' && it.peek().is_some_and(|&(_, n)| n == '\n') {
                it.next();
                start += 1;
            }
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// Split lines using Python universal newline rules (`\r\n`, `\r`, `\n`).
#[must_use]
pub fn uni_lines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let (mut start, mut i) = (0, 0);
    while i < b.len() {
        if b[i] == b'\n' || b[i] == b'\r' {
            out.push(&s[start..i]);
            i += if b[i] == b'\r' && b.get(i + 1) == Some(&b'\n') {
                2
            } else {
                1
            };
            start = i;
        } else {
            i += 1;
        }
    }
    if start < b.len() {
        out.push(&s[start..]);
    }
    out
}

/// Normalize Python slice bounds `lines[a:b]` for a sequence of length `n`.
#[must_use]
pub fn py_slice(n: usize, a: i64, b: Option<i64>) -> (usize, usize) {
    let norm = |x: i64| -> usize {
        if x < 0 {
            let shifted = x.saturating_add(i64::try_from(n).unwrap_or(i64::MAX));
            usize::try_from(shifted.max(0)).unwrap_or(0)
        } else {
            usize::try_from(x).unwrap_or(usize::MAX).min(n)
        }
    };
    let (s, e) = (norm(a), b.map_or(n, norm));
    (s, e.max(s))
}

/// Decode a sequence of `<len>:<bytes>` netstring items (without trailing commas).
#[must_use]
pub fn decode_netstrings(b: &[u8]) -> Option<Vec<&[u8]>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = i + b[i..].iter().position(|&x| x == b':')?;
        let n: usize = std::str::from_utf8(&b[i..c]).ok()?.parse().ok()?;
        let s = c + 1;
        out.push(b.get(s..s.checked_add(n)?)?);
        i = s + n;
    }
    Some(out)
}

/// Encode slices into `<len>:<bytes>` netstring format.
#[must_use]
pub fn encode_netstrings(parts: &[&[u8]]) -> Vec<u8> {
    let total: usize = parts.iter().map(|p| p.len() + 12).sum();
    let mut buf = Vec::with_capacity(total);
    for p in parts {
        buf.extend_from_slice(p.len().to_string().as_bytes());
        buf.push(b':');
        buf.extend_from_slice(p);
    }
    buf
}

/// Match `name` against a Python `fnmatch`-style shell glob (`*`, `?`, `[seq]`, `[!seq]`).
#[must_use]
pub fn fnmatch(name: &str, pattern: &str) -> bool {
    let n: Vec<char> = name.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    fnmatch_chars(&n, &p)
}

fn fnmatch_chars(name: &[char], pat: &[char]) -> bool {
    let (mut ni, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ni = 0usize;

    while ni < name.len() {
        if pi < pat.len() {
            match pat[pi] {
                '*' => {
                    star_pi = Some(pi);
                    pi += 1;
                    star_ni = ni;
                    continue;
                }
                '?' => {
                    pi += 1;
                    ni += 1;
                    continue;
                }
                '[' => {
                    if let Some((matched, next_pi)) = match_bracket(name[ni], &pat[pi + 1..]) {
                        if matched {
                            pi = pi + 1 + next_pi;
                            ni += 1;
                            continue;
                        }
                    } else if name[ni] == '[' {
                        pi += 1;
                        ni += 1;
                        continue;
                    }
                }
                c if c == name[ni] => {
                    pi += 1;
                    ni += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_pi {
            star_ni += 1;
            ni = star_ni;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

fn match_bracket(ch: char, rest: &[char]) -> Option<(bool, usize)> {
    let mut i = 0;
    let negate = rest.first() == Some(&'!');
    if negate {
        i += 1;
    }
    if rest.get(i) == Some(&']') {
        i += 1;
    }
    let close = rest[i..].iter().position(|&c| c == ']')? + i;
    let body = &rest[usize::from(negate)..close];
    let mut matched = false;
    let mut j = 0;
    while j < body.len() {
        if j + 2 < body.len() && body[j + 1] == '-' {
            let (lo, hi) = (body[j], body[j + 2]);
            if lo <= ch && ch <= hi {
                matched = true;
            }
            j += 3;
        } else {
            if body[j] == ch {
                matched = true;
            }
            j += 1;
        }
    }
    Some((if negate { !matched } else { matched }, close + 1))
}
