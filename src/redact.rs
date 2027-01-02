//! Secret scrubbing and terminal text sanitization.

use std::borrow::Cow;
use std::sync::OnceLock;

use regex_lite::{Captures, Regex};

pub const MASK: &str = "***";

const HINTS: &[&str] = &[
    "authorization",
    "ghp_",
    "gho_",
    "ghs_",
    "ghu_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "xox",
    "npm_",
    "akia",
    "aiza",
    "sk-",
    "api_key",
    "api-key",
    "apikey",
    "token",
    "password",
    "passwd",
    "secret",
];

fn url_userinfo_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"\b([A-Za-z][A-Za-z0-9+.-]{0,31}://)[^\s/?#"'<>]+@"#)
            .expect("valid url userinfo regex")
    })
}

fn authorization_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)\b(authorization["']?\s*[:=]\s*)(?:"([^"\r\n]*)"|'([^'\r\n]*)'|(\S[^\r\n]*))"#,
        )
        .expect("valid authorization regex")
    })
}

fn kv_secret_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)\b((?:[A-Za-z0-9_-]*[_-])?(?:api[_-]?key|access[_-]?token|auth[_-]?token|token|password|passwd|secret)["']?\s*[:=]\s*)(?:"([^"\r\n]+)"|'([^'\r\n]+)'|([^\s"'&,;})\r\n]+))"#,
        )
        .expect("valid key-value secret regex")
    })
}

fn token_candidate_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|glpat-[A-Za-z0-9_-]{20,}|xox[baprs]-[A-Za-z0-9-]{10,}|npm_[A-Za-z0-9]{36}|AKIA[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{30,}|sk-[A-Za-z0-9_-]{20,}",
        )
        .expect("valid token candidate regex")
    })
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_sk_preceding_blocked(b: u8) -> bool {
    is_ident_byte(b) || matches!(b, b'.' | b'/' | b'-')
}

fn redact_tokens(input: Cow<'_, str>) -> String {
    let re = token_candidate_re();
    let bytes = input.as_bytes();
    let mut out = String::new();
    let mut last = 0usize;

    for m in re.find_iter(&input) {
        let start = m.start();
        let end = m.end();
        let text = m.as_str();

        let should_mask = if text.starts_with("sk-") {
            let prev_ok = start == 0 || !is_sk_preceding_blocked(bytes[start - 1]);
            let has_digit = text.as_bytes().iter().any(u8::is_ascii_digit);
            prev_ok && has_digit
        } else if text.starts_with("npm_") || text.starts_with("AKIA") {
            let prev_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
            let next_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
            prev_ok && next_ok
        } else if text.starts_with("AIza") {
            let prev_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
            let next_ok = end == bytes.len()
                || !(bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'));
            prev_ok && next_ok
        } else {
            start == 0 || !is_ident_byte(bytes[start - 1])
        };

        if should_mask {
            if last == 0 {
                out.reserve(input.len());
            }
            out.push_str(&input[last..start]);
            out.push_str(MASK);
            last = end;
        }
    }

    if last == 0 {
        return input.into_owned();
    }
    out.push_str(&input[last..]);
    out
}

fn contains_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    let Some(&first) = needle_lower.first() else {
        return true;
    };
    let len = needle_lower.len();
    if haystack.len() < len {
        return false;
    }
    let last = haystack.len() - len;
    let first_upper = first.to_ascii_uppercase();
    for i in 0..=last {
        let b = haystack[i];
        if (b == first || b == first_upper)
            && haystack[i..i + len].eq_ignore_ascii_case(needle_lower)
        {
            return true;
        }
    }
    false
}

fn has_secret_hint(input: &str) -> bool {
    let bytes = input.as_bytes();
    if bytes.contains(&b'@') && input.contains("://") {
        return true;
    }
    HINTS
        .iter()
        .any(|hint| contains_ascii_ci(bytes, hint.as_bytes()))
}

/// Replaces URL credentials, Authorization headers, key-value secrets, and common
/// API/provider tokens with `***`.
pub fn redact_secrets(input: &str) -> String {
    if !has_secret_hint(input) {
        return input.to_string();
    }

    let step1 = if input.as_bytes().contains(&b'@') && input.contains("://") {
        url_userinfo_re().replace_all(input, "${1}***@")
    } else {
        Cow::Borrowed(input)
    };
    let step2 = if contains_ascii_ci(step1.as_bytes(), b"authorization") {
        authorization_re().replace_all(&step1, |caps: &Captures<'_>| {
            let prefix = caps.get(1).map_or("", |m| m.as_str());
            if caps.get(2).is_some() {
                format!("{prefix}\"{MASK}\"")
            } else if caps.get(3).is_some() {
                format!("{prefix}'{MASK}'")
            } else {
                format!("{prefix}{MASK}")
            }
        })
    } else {
        Cow::Borrowed(step1.as_ref())
    };
    let step3 = kv_secret_re().replace_all(&step2, |caps: &Captures<'_>| {
        let prefix = caps.get(1).map_or("", |m| m.as_str());
        if caps.get(2).is_some() {
            format!("{prefix}\"{MASK}\"")
        } else if caps.get(3).is_some() {
            format!("{prefix}'{MASK}'")
        } else {
            format!("{prefix}{MASK}")
        }
    });
    redact_tokens(step3)
}

fn is_forbidden_bidi_or_bom(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

fn needs_terminal_sanitization(input: &str) -> bool {
    if input.is_ascii() {
        return input
            .bytes()
            .any(|b| (b < 0x20 && b != b'\n' && b != b'\t') || b == 0x7F);
    }
    input.chars().any(|ch| {
        if ch == '\n' || ch == '\t' {
            return false;
        }
        let code = ch as u32;
        code <= 0x1F || code == 0x7F || (0x80..=0x9F).contains(&code) || is_forbidden_bidi_or_bom(ch)
    })
}

/// Strips ANSI CSI/OSC/DCS/APC/SOS/PM escape sequences, C0/C1 controls (keeping `\n` and `\t`),
/// and Unicode bidi/override/BOM characters.
pub fn sanitize_terminal_text(input: &str) -> String {
    if !needs_terminal_sanitization(input) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    consume_csi(&mut chars);
                }
                Some(']') => {
                    chars.next();
                    consume_string_terminated(&mut chars, true);
                }
                Some('P' | '_' | 'X' | '^') => {
                    chars.next();
                    consume_string_terminated(&mut chars, true);
                }
                Some('(' | ')' | '*' | '+' | '-' | '.' | '/') => {
                    chars.next();
                    if let Some(next) = chars.peek().copied() {
                        if next.is_ascii() {
                            chars.next();
                        }
                    }
                }
                Some(next) if (' '..='~').contains(&next) => {
                    chars.next();
                }
                _ => {}
            }
            continue;
        }

        // 8-bit C1 escape introducers.
        match ch {
            '\u{009B}' => {
                consume_csi(&mut chars);
                continue;
            }
            '\u{009D}' | '\u{0090}' | '\u{009F}' | '\u{0098}' | '\u{009E}' => {
                consume_string_terminated(&mut chars, true);
                continue;
            }
            _ => {}
        }

        if ch == '\n' || ch == '\t' {
            out.push(ch);
            continue;
        }

        let code = ch as u32;
        if code <= 0x1F || code == 0x7F || (0x80..=0x9F).contains(&code) {
            continue;
        }
        if is_forbidden_bidi_or_bom(ch) {
            continue;
        }

        out.push(ch);
    }

    out
}

fn consume_csi<I: Iterator<Item = char>>(chars: &mut std::iter::Peekable<I>) {
    while let Some(c) = chars.peek().copied() {
        let code = c as u32;
        if (0x20..=0x3F).contains(&code) {
            chars.next();
        } else if (0x40..=0x7E).contains(&code) {
            chars.next();
            break;
        } else {
            break;
        }
    }
}

fn consume_string_terminated<I: Iterator<Item = char>>(
    chars: &mut std::iter::Peekable<I>,
    allow_bel: bool,
) {
    while let Some(c) = chars.peek().copied() {
        if c == '\n' {
            break;
        }
        chars.next();
        if (allow_bel && c == '\x07') || c == '\u{009C}' {
            break;
        }
        if c == '\x1b' && chars.peek().copied() == Some('\\') {
            chars.next();
            break;
        }
    }
}

/// Sanitizes terminal escape/control sequences first, then redacts secrets.
pub fn sanitize_and_redact(input: &str) -> String {
    if !needs_terminal_sanitization(input) {
        return redact_secrets(input);
    }
    let clean = sanitize_terminal_text(input);
    redact_secrets(&clean)
}

/// Truncates `input` to at most `max_bytes` without splitting a UTF-8 code point.
pub fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}
