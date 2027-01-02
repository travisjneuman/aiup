//! Version parsing, comparison, and cross-channel upstream normalization.
//!
//! Parity port of `runtime/aiup/versions.py` and `macos/aiup`:
//! - Generic version ordering with single-letter post-release patch suffixes
//!   (`3.8 < 3.8a < 3.8b < 3.9`, `1.1.1 < 1.1.1k`, `3.8a_1`) while keeping
//!   `3.8a1`, `3.8-a`, `3.8alpha`, and `3.8rc1` as pre-releases (`< 3.8`).
//! - Native package manager comparators: libalpm (`pacman`/`aur`),
//!   Debian policy (`dpkg`/`apt`), and RPM (`rpm`/`dnf`/`zypper`).
//! - Cross-channel upstream normalization and semver-like extraction.

use std::cmp::Ordering;
use std::sync::OnceLock;

use regex_lite::Regex;

const LETTER_PATCH_MARKER: &str = "+patch";
const RELEASE_RANK: u8 = 4;
const UNKNOWN_TAG_RANK: u8 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
enum TagPart<'a> {
    Num(&'a str),
    Str(&'a str),
    Letter(char),
}

#[derive(Debug, Clone)]
struct VersionKey<'a> {
    main: &'a str,
    pre: Option<Vec<TagPart<'a>>>,
    tail: Option<&'a str>,
    build: Option<&'a str>,
}

fn cmp_uint_str(a: &str, b: &str) -> Ordering {
    let a = a.trim_start_matches('0');
    let b = b.trim_start_matches('0');
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

fn cmp_ascii_ci(a: &str, b: &str) -> Ordering {
    a.bytes()
        .map(|byte| byte.to_ascii_lowercase())
        .cmp(b.bytes().map(|byte| byte.to_ascii_lowercase()))
}

fn cmp_dotted_slices(a: &str, b: &str) -> Ordering {
    let mut ia = a.split('.');
    let mut ib = b.split('.');
    loop {
        match (ia.next(), ib.next()) {
            (Some(sa), Some(sb)) => {
                let ord = cmp_uint_str(sa, sb);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(sa), None) => {
                let ord = cmp_uint_str(sa, "0");
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (None, Some(sb)) => {
                let ord = cmp_uint_str("0", sb);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (None, None) => return Ordering::Equal,
        }
    }
}

fn pad_cmp(left: &[&str], right: &[&str]) -> Ordering {
    let width = left.len().max(right.len());
    for i in 0..width {
        let a = left.get(i).copied().unwrap_or("0");
        let b = right.get(i).copied().unwrap_or("0");
        let ord = cmp_uint_str(a, b);
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

fn tag_rank(pre: Option<&[TagPart<'_>]>) -> u8 {
    let Some(parts) = pre else {
        return RELEASE_RANK;
    };
    if let Some(TagPart::Str(first)) = parts.first() {
        if first.eq_ignore_ascii_case("dev") {
            0
        } else if first.eq_ignore_ascii_case("a") || first.eq_ignore_ascii_case("alpha") {
            1
        } else if first.eq_ignore_ascii_case("b") || first.eq_ignore_ascii_case("beta") {
            2
        } else if first.eq_ignore_ascii_case("c")
            || first.eq_ignore_ascii_case("rc")
            || first.eq_ignore_ascii_case("pre")
            || first.eq_ignore_ascii_case("preview")
        {
            3
        } else if first.eq_ignore_ascii_case("post")
            || first.eq_ignore_ascii_case("rev")
            || *first == LETTER_PATCH_MARKER
        {
            5
        } else {
            UNKNOWN_TAG_RANK
        }
    } else {
        UNKNOWN_TAG_RANK
    }
}

fn tag_cmp(pa: &[TagPart<'_>], pb: &[TagPart<'_>]) -> Ordering {
    for (x, y) in pa.iter().zip(pb.iter()) {
        let ord = match (x, y) {
            (TagPart::Num(a), TagPart::Num(b)) => cmp_uint_str(a, b),
            (TagPart::Str(a), TagPart::Str(b)) => cmp_ascii_ci(a, b),
            (TagPart::Letter(a), TagPart::Letter(b)) => a.cmp(b),
            (TagPart::Letter(a), TagPart::Str(b)) => {
                let mut buf = [0u8; 4];
                cmp_ascii_ci(a.encode_utf8(&mut buf), b)
            }
            (TagPart::Str(a), TagPart::Letter(b)) => {
                let mut buf = [0u8; 4];
                cmp_ascii_ci(a, b.encode_utf8(&mut buf))
            }
            (TagPart::Num(_), TagPart::Str(_) | TagPart::Letter(_)) => Ordering::Less,
            (TagPart::Str(_) | TagPart::Letter(_), TagPart::Num(_)) => Ordering::Greater,
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    pa.len().cmp(&pb.len())
}

fn strip_leading_v(text: &str) -> &str {
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'v' | b'V') && bytes[1].is_ascii_digit() {
        &text[1..]
    } else {
        text
    }
}

/// Finds the byte range of the first dotted-number run (`\d+(?:\.\d+)*`).
fn find_first_dotted_numbers(s: &str) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    let mut start = 0;
    while start < bytes.len() && !bytes[start].is_ascii_digit() {
        start += 1;
    }
    if start >= bytes.len() {
        return None;
    }
    let mut end = start;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    while end + 1 < bytes.len() && bytes[end] == b'.' && bytes[end + 1].is_ascii_digit() {
        end += 1;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
    }
    Some((start, end))
}

fn is_dotted_numbers_full(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    s.split('.')
        .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()))
}

/// Matches `_LETTER_PATCH`: single ASCII letter at the start of `rest` that is a
/// post-release patch suffix (e.g. `3.8a`, `1.1.1k`, `3.8a_1`, `3.8a-1`) and not a
/// pre-release tag (`3.8a1`, `3.8alpha`, `3.8rc1`, `3.8-a`).
fn match_letter_patch(rest: &str) -> Option<char> {
    let bytes = rest.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphabetic() {
        return None;
    }
    let letter = (bytes[0] as char).to_ascii_lowercase();
    let after = &bytes[1..];
    if after.is_empty() {
        return Some(letter);
    }
    let next = after[0];
    let is_tag_continuation =
        next.is_ascii_alphanumeric() || matches!(next, b'.' | b'_' | b'~' | b'-');
    if !is_tag_continuation {
        return Some(letter);
    }
    if matches!(next, b'-' | b'_') {
        let mut idx = 1;
        while idx < after.len() && after[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx > 1 && (idx == after.len() || !after[idx].is_ascii_alphanumeric()) {
            return Some(letter);
        }
    }
    None
}

/// Matches `_TAG`: optional `[-._~]` followed by `[A-Za-z][0-9A-Za-z._-]*` at start of `rest`.
fn match_tag(rest: &str) -> Option<&str> {
    let bytes = rest.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut start = 0;
    if matches!(bytes[0], b'-' | b'.' | b'_' | b'~') {
        start = 1;
    }
    if start >= bytes.len() || !bytes[start].is_ascii_alphabetic() {
        return None;
    }
    let mut end = start + 1;
    while end < bytes.len()
        && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'.' | b'_' | b'-'))
    {
        end += 1;
    }
    Some(&rest[start..end])
}

fn split_tag_parts(tag: &str) -> Vec<TagPart<'_>> {
    let bytes = tag.as_bytes();
    let mut parts = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            parts.push(TagPart::Num(&tag[start..i]));
        } else if bytes[i].is_ascii_alphabetic() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            parts.push(TagPart::Str(&tag[start..i]));
        } else {
            i += 1;
        }
    }
    parts
}

/// Matches `_REVISION`: `[-_](\d+)` at start of `s`.
fn match_revision(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.len() < 2 || !matches!(bytes[0], b'-' | b'_') || !bytes[1].is_ascii_digit() {
        return None;
    }
    let mut end = 2;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    Some(&s[1..end])
}

fn extract_all_numbers(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            out.push(&s[start..i]);
        } else {
            i += 1;
        }
    }
    out
}

fn is_hex_commit(s: &str) -> bool {
    s.len() >= 7 && s.len() <= 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Matches Tailscale's commit-stamped release metadata suffix (`-t<hex>` or
/// `-t<hex>-g<hex>`), which identifies a release's build commits rather than
/// a pre-release tag.
fn is_tailscale_commit_suffix(rest: &str) -> bool {
    let Some(after_t) = rest
        .strip_prefix("-t")
        .or_else(|| rest.strip_prefix("-T"))
    else {
        return false;
    };
    if let Some(idx) = after_t.find("-g").or_else(|| after_t.find("-G")) {
        let t_hash = &after_t[..idx];
        let g_hash = &after_t[idx + 2..];
        is_hex_commit(t_hash) && is_hex_commit(g_hash)
    } else {
        is_hex_commit(after_t)
    }
}

fn strip_tailscale_commit_tag(text: &str) -> &str {
    let Some((start, end)) = find_first_dotted_numbers(text) else {
        return text;
    };
    if start != 0 && !(start == 1 && matches!(text.as_bytes()[0], b'v' | b'V')) {
        return text;
    }
    if is_tailscale_commit_suffix(&text[end..]) {
        &text[..end]
    } else {
        text
    }
}

fn simple_dotted_version(value: &str) -> Option<&str> {
    let text = strip_leading_v(value.trim());
    is_dotted_numbers_full(text).then_some(text)
}

fn parse_version_key(value: &str) -> Option<VersionKey<'_>> {
    let text = strip_leading_v(value.trim());
    let (main_text, suffix) = match text.split_once(',') {
        Some((head, tail)) => (head, Some(tail)),
        None => (text, None),
    };
    let (start, end) = find_first_dotted_numbers(main_text)?;
    let main = &main_text[start..end];
    let rest_full = &main_text[end..];
    let rest = match rest_full.split_once('+') {
        Some((head, _)) => head,
        None => rest_full,
    };
    let rest = if is_tailscale_commit_suffix(rest) {
        ""
    } else {
        rest
    };

    let (pre, tail) = if let Some(letter) = match_letter_patch(rest) {
        let rev = match_revision(&rest[1..]);
        (
            Some(vec![
                TagPart::Str(LETTER_PATCH_MARKER),
                TagPart::Letter(letter),
            ]),
            rev,
        )
    } else if let Some(tag) = match_tag(rest) {
        (Some(split_tag_parts(tag)), None)
    } else {
        (None, match_revision(rest))
    };

    let build = suffix.filter(|s| is_dotted_numbers_full(s));

    Some(VersionKey {
        main,
        pre,
        tail,
        build,
    })
}

/// Generic version comparison matching macOS and Python `aiup` behavior.
pub fn version_cmp(a: &str, b: &str) -> Ordering {
    if let (Some(ta), Some(tb)) = (simple_dotted_version(a), simple_dotted_version(b)) {
        return cmp_dotted_slices(ta, tb);
    }

    let (Some(ka), Some(kb)) = (parse_version_key(a), parse_version_key(b)) else {
        let na = extract_all_numbers(a);
        let nb = extract_all_numbers(b);
        return pad_cmp(&na, &nb);
    };

    let ord = cmp_dotted_slices(ka.main, kb.main);
    if ord != Ordering::Equal {
        return ord;
    }

    let ra = tag_rank(ka.pre.as_deref());
    let rb = tag_rank(kb.pre.as_deref());
    if ra != rb {
        return ra.cmp(&rb);
    }

    if let (Some(pa), Some(pb)) = (ka.pre.as_deref(), kb.pre.as_deref()) {
        let ord = tag_cmp(pa, pb);
        if ord != Ordering::Equal {
            return ord;
        }
    }

    let ord = cmp_uint_str(ka.tail.unwrap_or("0"), kb.tail.unwrap_or("0"));
    if ord != Ordering::Equal {
        return ord;
    }

    if let (Some(ba), Some(bb)) = (ka.build, kb.build) {
        return cmp_dotted_slices(ba, bb);
    }

    Ordering::Equal
}

/// Returns `true` when `a` is newer than `b` in generic version order.
/// A different cask build of the same version (`,hash` suffix on both) counts as newer.
pub fn version_is_greater(a: &str, b: &str) -> bool {
    match version_cmp(a, b) {
        Ordering::Greater => true,
        Ordering::Equal => a.contains(',') && b.contains(',') && a != b,
        Ordering::Less => false,
    }
}

// ----- epoch:version-release (pacman / alpm, rpm) -----------------------------------------

fn split_evr(text: &str) -> (&str, &str, Option<&str>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let (epoch, rest) = if i < bytes.len() && bytes[i] == b':' {
        let ep = if i == 0 { "0" } else { &text[..i] };
        (ep, &text[i + 1..])
    } else {
        ("0", text)
    };
    match rest.rsplit_once('-') {
        Some((ver, rel)) => (epoch, ver, Some(rel)),
        None => (epoch, rest, None),
    }
}

fn scan_segment(chars: &[char], start: usize, digits: bool) -> usize {
    let mut end = start;
    while end < chars.len() {
        let ok = if digits {
            chars[end].is_ascii_digit()
        } else {
            chars[end].is_ascii_alphabetic()
        };
        if !ok {
            break;
        }
        end += 1;
    }
    end
}

fn cmp_char_segment(one: &[char], two: &[char], digits: bool) -> Ordering {
    if digits {
        let s1 = one
            .iter()
            .position(|&c| c != '0')
            .map_or(&one[one.len()..], |idx| &one[idx..]);
        let s2 = two
            .iter()
            .position(|&c| c != '0')
            .map_or(&two[two.len()..], |idx| &two[idx..]);
        return s1.len().cmp(&s2.len()).then_with(|| s1.cmp(s2));
    }
    one.cmp(two)
}

fn scan_byte_segment(bytes: &[u8], start: usize, digits: bool) -> usize {
    let mut end = start;
    while end < bytes.len() {
        let ok = if digits {
            bytes[end].is_ascii_digit()
        } else {
            bytes[end].is_ascii_alphabetic()
        };
        if !ok {
            break;
        }
        end += 1;
    }
    end
}

fn cmp_byte_segment(one: &[u8], two: &[u8], digits: bool) -> Ordering {
    if digits {
        let s1 = one
            .iter()
            .position(|&b| b != b'0')
            .map_or(&one[one.len()..], |idx| &one[idx..]);
        let s2 = two
            .iter()
            .position(|&b| b != b'0')
            .map_or(&two[two.len()..], |idx| &two[idx..]);
        return s1.len().cmp(&s2.len()).then_with(|| s1.cmp(s2));
    }
    one.cmp(two)
}

fn alpm_segment_cmp_ascii(ab: &[u8], bb: &[u8]) -> Ordering {
    let mut i = 0;
    let mut j = 0;

    while i < ab.len() && j < bb.len() {
        let start_i = i;
        let start_j = j;
        while i < ab.len() && !ab[i].is_ascii_alphanumeric() {
            i += 1;
        }
        while j < bb.len() && !bb[j].is_ascii_alphanumeric() {
            j += 1;
        }
        if i >= ab.len() || j >= bb.len() {
            break;
        }
        let sep_a = i - start_i;
        let sep_b = j - start_j;
        if sep_a != sep_b {
            return sep_a.cmp(&sep_b);
        }
        let digits = ab[i].is_ascii_digit();
        let end_i = scan_byte_segment(ab, i, digits);
        let end_j = scan_byte_segment(bb, j, digits);
        if end_j == j {
            return if digits {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }
        let ord = cmp_byte_segment(&ab[i..end_i], &bb[j..end_j], digits);
        if ord != Ordering::Equal {
            return ord;
        }
        i = end_i;
        j = end_j;
    }

    if i >= ab.len() && j >= bb.len() {
        return Ordering::Equal;
    }
    let rest_a = ab.get(i).copied();
    let rest_b = bb.get(j).copied();
    let a_is_alpha = rest_a.is_some_and(|b| b.is_ascii_alphabetic());
    let b_is_alpha = rest_b.is_some_and(|b| b.is_ascii_alphabetic());
    if (rest_a.is_none() && !b_is_alpha) || a_is_alpha {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

fn alpm_segment_cmp(a: &str, b: &str) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    if a.is_ascii() && b.is_ascii() {
        return alpm_segment_cmp_ascii(a.as_bytes(), b.as_bytes());
    }
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let mut i = 0;
    let mut j = 0;

    while i < ac.len() && j < bc.len() {
        let start_i = i;
        let start_j = j;
        while i < ac.len() && !ac[i].is_ascii_alphanumeric() {
            i += 1;
        }
        while j < bc.len() && !bc[j].is_ascii_alphanumeric() {
            j += 1;
        }
        if i >= ac.len() || j >= bc.len() {
            break;
        }
        let sep_a = i - start_i;
        let sep_b = j - start_j;
        if sep_a != sep_b {
            return sep_a.cmp(&sep_b);
        }
        let digits = ac[i].is_ascii_digit();
        let end_i = scan_segment(&ac, i, digits);
        let end_j = scan_segment(&bc, j, digits);
        if end_j == j {
            return if digits {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }
        let ord = cmp_char_segment(&ac[i..end_i], &bc[j..end_j], digits);
        if ord != Ordering::Equal {
            return ord;
        }
        i = end_i;
        j = end_j;
    }

    if i >= ac.len() && j >= bc.len() {
        return Ordering::Equal;
    }
    let rest_a = ac.get(i).copied();
    let rest_b = bc.get(j).copied();
    let a_is_alpha = rest_a.is_some_and(|c| c.is_ascii_alphabetic());
    let b_is_alpha = rest_b.is_some_and(|c| c.is_ascii_alphabetic());
    if (rest_a.is_none() && !b_is_alpha) || a_is_alpha {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

/// Exact Arch Linux / libalpm `epoch:version-release` comparison.
pub fn alpm_vercmp(a: &str, b: &str) -> Ordering {
    let a = a.trim();
    let b = b.trim();
    if a == b {
        return Ordering::Equal;
    }
    let (ea, va, ra) = split_evr(a);
    let (eb, vb, rb) = split_evr(b);
    let ord = alpm_segment_cmp(ea, eb);
    if ord != Ordering::Equal {
        return ord;
    }
    let ord = alpm_segment_cmp(va, vb);
    if ord != Ordering::Equal {
        return ord;
    }
    if let (Some(ra), Some(rb)) = (ra, rb) {
        return alpm_segment_cmp(ra, rb);
    }
    Ordering::Equal
}

fn rpm_segment_cmp_ascii(ab: &[u8], bb: &[u8]) -> Ordering {
    let mut i = 0;
    let mut j = 0;

    while i < ab.len() || j < bb.len() {
        while i < ab.len() && !ab[i].is_ascii_alphanumeric() && ab[i] != b'~' && ab[i] != b'^' {
            i += 1;
        }
        while j < bb.len() && !bb[j].is_ascii_alphanumeric() && bb[j] != b'~' && bb[j] != b'^' {
            j += 1;
        }
        let ca = ab.get(i).copied();
        let cb = bb.get(j).copied();
        if ca == Some(b'~') || cb == Some(b'~') {
            if ca != Some(b'~') {
                return Ordering::Greater;
            }
            if cb != Some(b'~') {
                return Ordering::Less;
            }
            i += 1;
            j += 1;
            continue;
        }
        if ca == Some(b'^') || cb == Some(b'^') {
            if ca.is_none() {
                return Ordering::Less;
            }
            if cb.is_none() {
                return Ordering::Greater;
            }
            if ca != Some(b'^') {
                return Ordering::Greater;
            }
            if cb != Some(b'^') {
                return Ordering::Less;
            }
            i += 1;
            j += 1;
            continue;
        }
        let (Some(ca), Some(_)) = (ca, cb) else {
            break;
        };
        let digits = ca.is_ascii_digit();
        let end_i = scan_byte_segment(ab, i, digits);
        let end_j = scan_byte_segment(bb, j, digits);
        if end_j == j {
            return if digits {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }
        let ord = cmp_byte_segment(&ab[i..end_i], &bb[j..end_j], digits);
        if ord != Ordering::Equal {
            return ord;
        }
        i = end_i;
        j = end_j;
    }

    if i >= ab.len() && j >= bb.len() {
        Ordering::Equal
    } else if i >= ab.len() {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

fn rpm_segment_cmp(a: &str, b: &str) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    if a.is_ascii() && b.is_ascii() {
        return rpm_segment_cmp_ascii(a.as_bytes(), b.as_bytes());
    }
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let mut i = 0;
    let mut j = 0;

    while i < ac.len() || j < bc.len() {
        while i < ac.len() && !ac[i].is_ascii_alphanumeric() && ac[i] != '~' && ac[i] != '^' {
            i += 1;
        }
        while j < bc.len() && !bc[j].is_ascii_alphanumeric() && bc[j] != '~' && bc[j] != '^' {
            j += 1;
        }
        let ca = ac.get(i).copied();
        let cb = bc.get(j).copied();
        if ca == Some('~') || cb == Some('~') {
            if ca != Some('~') {
                return Ordering::Greater;
            }
            if cb != Some('~') {
                return Ordering::Less;
            }
            i += 1;
            j += 1;
            continue;
        }
        if ca == Some('^') || cb == Some('^') {
            if ca.is_none() {
                return Ordering::Less;
            }
            if cb.is_none() {
                return Ordering::Greater;
            }
            if ca != Some('^') {
                return Ordering::Greater;
            }
            if cb != Some('^') {
                return Ordering::Less;
            }
            i += 1;
            j += 1;
            continue;
        }
        let (Some(ca), Some(_)) = (ca, cb) else {
            break;
        };
        let digits = ca.is_ascii_digit();
        let end_i = scan_segment(&ac, i, digits);
        let end_j = scan_segment(&bc, j, digits);
        if end_j == j {
            return if digits {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }
        let ord = cmp_char_segment(&ac[i..end_i], &bc[j..end_j], digits);
        if ord != Ordering::Equal {
            return ord;
        }
        i = end_i;
        j = end_j;
    }

    if i >= ac.len() && j >= bc.len() {
        Ordering::Equal
    } else if i >= ac.len() {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

/// Exact RPM `epoch:version-release` comparison supporting `~` and `^`.
pub fn rpm_vercmp(a: &str, b: &str) -> Ordering {
    let a = a.trim();
    let b = b.trim();
    if a == b {
        return Ordering::Equal;
    }
    let (ea, va, ra) = split_evr(a);
    let (eb, vb, rb) = split_evr(b);
    let ord = rpm_segment_cmp(ea, eb);
    if ord != Ordering::Equal {
        return ord;
    }
    let ord = rpm_segment_cmp(va, vb);
    if ord != Ordering::Equal {
        return ord;
    }
    if let (Some(ra), Some(rb)) = (ra, rb) {
        return rpm_segment_cmp(ra, rb);
    }
    Ordering::Equal
}

// ----- dpkg (Debian policy 5.6.12) --------------------------------------------------------

fn dpkg_split(text: &str) -> (&str, &str, &str) {
    let (epoch, rest) = match text.split_once(':') {
        Some((head, tail))
            if !head.is_empty() && head.bytes().all(|b| b.is_ascii_digit()) =>
        {
            (head, tail)
        }
        _ => ("0", text),
    };
    match rest.rsplit_once('-') {
        Some((upstream, rev)) => (epoch, upstream, rev),
        None => (epoch, rest, ""),
    }
}

fn dpkg_char_order(c: Option<char>) -> i32 {
    match c {
        None => 0,
        Some(ch) if ch.is_ascii_digit() => 0,
        Some(ch) if ch.is_ascii_alphabetic() => ch as i32,
        Some('~') => -1,
        Some(ch) => (ch as i32) + 256,
    }
}

fn dpkg_byte_order(b: Option<u8>) -> i32 {
    match b {
        None => 0,
        Some(ch) if ch.is_ascii_digit() => 0,
        Some(ch) if ch.is_ascii_alphabetic() => ch as i32,
        Some(b'~') => -1,
        Some(ch) => (ch as i32) + 256,
    }
}

fn dpkg_part_cmp_ascii(ab: &[u8], bb: &[u8]) -> Ordering {
    let mut i = 0;
    let mut j = 0;

    while i < ab.len() || j < bb.len() {
        while (i < ab.len() && !ab[i].is_ascii_digit())
            || (j < bb.len() && !bb[j].is_ascii_digit())
        {
            let ao = dpkg_byte_order(ab.get(i).copied());
            let bo = dpkg_byte_order(bb.get(j).copied());
            if ao != bo {
                return ao.cmp(&bo);
            }
            i += 1;
            j += 1;
        }
        while i < ab.len() && ab[i] == b'0' {
            i += 1;
        }
        while j < bb.len() && bb[j] == b'0' {
            j += 1;
        }
        let mut first_diff = Ordering::Equal;
        while i < ab.len()
            && ab[i].is_ascii_digit()
            && j < bb.len()
            && bb[j].is_ascii_digit()
        {
            if first_diff == Ordering::Equal {
                first_diff = ab[i].cmp(&bb[j]);
            }
            i += 1;
            j += 1;
        }
        if i < ab.len() && ab[i].is_ascii_digit() {
            return Ordering::Greater;
        }
        if j < bb.len() && bb[j].is_ascii_digit() {
            return Ordering::Less;
        }
        if first_diff != Ordering::Equal {
            return first_diff;
        }
    }

    Ordering::Equal
}

fn dpkg_part_cmp(a: &str, b: &str) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    if a.is_ascii() && b.is_ascii() {
        return dpkg_part_cmp_ascii(a.as_bytes(), b.as_bytes());
    }
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let mut i = 0;
    let mut j = 0;

    while i < ac.len() || j < bc.len() {
        while (i < ac.len() && !ac[i].is_ascii_digit())
            || (j < bc.len() && !bc[j].is_ascii_digit())
        {
            let ao = dpkg_char_order(ac.get(i).copied());
            let bo = dpkg_char_order(bc.get(j).copied());
            if ao != bo {
                return ao.cmp(&bo);
            }
            i += 1;
            j += 1;
        }
        while i < ac.len() && ac[i] == '0' {
            i += 1;
        }
        while j < bc.len() && bc[j] == '0' {
            j += 1;
        }
        let mut first_diff = Ordering::Equal;
        while i < ac.len()
            && ac[i].is_ascii_digit()
            && j < bc.len()
            && bc[j].is_ascii_digit()
        {
            if first_diff == Ordering::Equal {
                first_diff = ac[i].cmp(&bc[j]);
            }
            i += 1;
            j += 1;
        }
        if i < ac.len() && ac[i].is_ascii_digit() {
            return Ordering::Greater;
        }
        if j < bc.len() && bc[j].is_ascii_digit() {
            return Ordering::Less;
        }
        if first_diff != Ordering::Equal {
            return first_diff;
        }
    }

    Ordering::Equal
}

/// Exact Debian / dpkg `epoch:upstream-revision` comparison with `~` sorting before empty.
pub fn dpkg_vercmp(a: &str, b: &str) -> Ordering {
    let a = a.trim();
    let b = b.trim();
    if a == b {
        return Ordering::Equal;
    }
    let (ea, ua, ra) = dpkg_split(a);
    let (eb, ub, rb) = dpkg_split(b);
    cmp_uint_str(ea, eb)
        .then_with(|| dpkg_part_cmp(ua, ub))
        .then_with(|| dpkg_part_cmp(ra, rb))
}

/// Dispatches comparison to the channel's native version comparator.
pub fn channel_vercmp(channel: &str, a: &str, b: &str) -> Ordering {
    let left = a.trim();
    let right = b.trim();
    if left.is_empty() || right.is_empty() {
        return version_cmp(a, b);
    }
    match channel.trim().to_ascii_lowercase().as_str() {
        "pacman" | "aur" => alpm_vercmp(left, right),
        "apt" | "dpkg" => dpkg_vercmp(left, right),
        "dnf" | "zypper" | "rpm" => rpm_vercmp(left, right),
        _ => version_cmp(left, right),
    }
}

// ----- Cross-channel upstream normalization -----------------------------------------------

fn strip_epoch(text: &str) -> &str {
    if let Some(idx) = text.find(':') {
        if idx > 0 && text[..idx].bytes().all(|b| b.is_ascii_digit()) {
            return &text[idx + 1..];
        }
    }
    text
}

fn is_iso_date_version(text: &str) -> bool {
    let s = text
        .strip_prefix('v')
        .or_else(|| text.strip_prefix('V'))
        .unwrap_or(text);
    let b = s.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

fn strip_distro_release(text: &str) -> &str {
    if let Some(idx) = text.rfind('-') {
        if idx > 0 {
            let tail = &text[idx + 1..];
            let bytes = tail.as_bytes();
            if !bytes.is_empty()
                && bytes[0].is_ascii_digit()
                && bytes
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'~' | b'^'))
            {
                return &text[..idx];
            }
        }
    }
    text
}

fn strip_brew_revision(text: &str) -> &str {
    if let Some(idx) = text.rfind('_') {
        if idx > 0 {
            let tail = &text[idx + 1..];
            if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
                return &text[..idx];
            }
        }
    }
    text
}

fn starts_with_prerelease_tag(s: &str) -> bool {
    let b = s.as_bytes();
    const PREFIXES: &[&[u8]] = &[b"preview", b"alpha", b"beta", b"dev", b"pre", b"rc"];
    for prefix in PREFIXES {
        if b.len() >= prefix.len() && b[..prefix.len()].eq_ignore_ascii_case(prefix) {
            return true;
        }
    }
    b.len() >= 2
        && matches!(b[0].to_ascii_lowercase(), b'a' | b'b' | b'c')
        && b[1].is_ascii_digit()
}

fn strip_distro_tilde(text: &str) -> &str {
    let mut search_from = 0;
    while let Some(rel_idx) = text[search_from..].find('~') {
        let idx = search_from + rel_idx;
        if idx > 0 && !starts_with_prerelease_tag(&text[idx + 1..]) {
            return &text[..idx];
        }
        search_from = idx + 1;
    }
    text
}

fn split_head_if_nonempty(text: &str, sep: char) -> &str {
    if let Some((head, _)) = text.split_once(sep) {
        if !head.is_empty() {
            return head;
        }
    }
    text
}

/// Normalizes a channel-specific version string down to its upstream version for
/// cross-channel comparison.
pub fn upstream_version(value: &str, channel: &str) -> String {
    let mut text = value.trim();
    if text.is_empty() {
        return String::new();
    }
    let ch = channel.trim().to_ascii_lowercase();
    let is_distro_scheme = matches!(
        ch.as_str(),
        "" | "pacman" | "aur" | "apt" | "dpkg" | "dnf" | "zypper" | "rpm"
    );

    if is_distro_scheme {
        text = strip_epoch(text);
        if !is_iso_date_version(text) {
            text = strip_distro_release(text);
        }
        text = split_head_if_nonempty(text, '+');
        text = split_head_if_nonempty(text, '^');
        text = strip_distro_tilde(text);
    } else if ch == "brew" {
        text = split_head_if_nonempty(text, ',');
        text = strip_brew_revision(text);
    } else {
        text = split_head_if_nonempty(text, '+');
    }

    text = strip_tailscale_commit_tag(text);
    text.trim().to_string()
}

/// Compares two versions across channels using normalized upstream versions.
pub fn cross_channel_upstream_cmp(
    a: &str,
    b: &str,
    a_channel: &str,
    b_channel: &str,
) -> Ordering {
    let ua = upstream_version(a, a_channel);
    let ub = upstream_version(b, b_channel);
    version_cmp(&ua, &ub)
}

/// Returns `true` when `a` is newer than `b` in generic upstream order across channels.
pub fn cross_channel_upstream_is_greater(
    a: &str,
    b: &str,
    a_channel: &str,
    b_channel: &str,
) -> bool {
    let ua = upstream_version(a, a_channel);
    let ub = upstream_version(b, b_channel);
    if ua.is_empty() || ub.is_empty() {
        return false;
    }
    version_cmp(&ua, &ub) == Ordering::Greater
}

/// Compares a macOS app bundle version against a Homebrew cask version.
/// Returns `"newer"`, `"same"`, `"older"`, or `"unknown"`.
pub fn bundle_relation(short: &str, build: &str, cask: &str) -> &'static str {
    let cask = cask.trim();
    let short = short.trim();
    let build = build.trim();
    let bundle = if !short.is_empty() { short } else { build };
    let (main, suffix) = match cask.split_once(',') {
        Some((m, s)) => (m, Some(s)),
        None => (cask, None),
    };
    if bundle.is_empty()
        || matches!(main, "" | "-" | "latest")
        || parse_version_key(bundle).is_none()
        || parse_version_key(main).is_none()
    {
        return "unknown";
    }
    let mut ord = version_cmp(bundle, main);
    if ord == Ordering::Equal {
        if let Some(suf) = suffix {
            if !suf.is_empty()
                && !build.is_empty()
                && build != bundle
                && is_dotted_numbers_full(suf)
                && is_dotted_numbers_full(build)
            {
                ord = version_cmp(build, suf);
            }
        }
    }
    match ord {
        Ordering::Greater => "newer",
        Ordering::Less => "older",
        Ordering::Equal => "same",
    }
}

fn semver_like_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?:[vV])?(\d+\.\d+(?:\.\d+)*(?:[A-Za-z][0-9A-Za-z.-]*|[-_~][0-9A-Za-z][0-9A-Za-z.-]*)?(?:\+[0-9A-Za-z.-]+)?)",
        )
        .expect("valid semver-like regex")
    })
}

/// Extracts the first semver-like version token from free-form command output,
/// stripping any leading `v`/`V` and trailing punctuation.
pub fn extract_semver_like(text: &str) -> Option<String> {
    let caps = semver_like_re().captures(text)?;
    let raw = caps.get(1)?.as_str();
    let cleaned = raw.trim_end_matches(['.', '-', '_', '~', '+']);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_string())
    }
}
