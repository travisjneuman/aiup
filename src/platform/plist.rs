//! Zero-dependency macOS XML and binary (`bplist00`) `Info.plist` reader.
//!
//! Compiles on all operating systems so cross-platform tooling can inspect
//! macOS app bundle metadata without shelling out to `plutil` or `defaults`.

use std::fs::File;
use std::io::{Error, ErrorKind, Read};
use std::path::Path;

use crate::error::Result;

const MAX_PLIST_BYTES: usize = 4 * 1024 * 1024;
const BPLIST_HEADER: &[u8; 8] = b"bplist00";
const BPLIST_TRAILER_LEN: usize = 32;

/// Metadata extracted from a macOS `.app` bundle's `Info.plist`.
#[derive(Debug, Clone, Default)]
pub struct AppBundleInfo {
    pub short_version: Option<String>,
    pub bundle_version: Option<String>,
    pub bundle_id: Option<String>,
    pub display_name: Option<String>,
    pub name: Option<String>,
}

impl AppBundleInfo {
    /// Returns `short_version` if non-empty, otherwise `bundle_version` if non-empty.
    pub fn best_version(&self) -> Option<&str> {
        self.short_version
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.bundle_version
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
    }

    fn set_field(&mut self, key: &str, value: String) {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return;
        }
        let owned = trimmed.to_string();
        match key {
            "CFBundleShortVersionString" => self.short_version = Some(owned),
            "CFBundleVersion" => self.bundle_version = Some(owned),
            "CFBundleIdentifier" => self.bundle_id = Some(owned),
            "CFBundleDisplayName" => self.display_name = Some(owned),
            "CFBundleName" => self.name = Some(owned),
            _ => {}
        }
    }
}

/// Reads `AppBundleInfo` from either a `.app` bundle directory (`<app>/Contents/Info.plist`)
/// or a direct `Info.plist` file path. Reads are capped at 4 MiB.
pub fn read_app_info(app_or_plist: &Path) -> Result<AppBundleInfo> {
    let plist_path = if app_or_plist.is_dir() {
        app_or_plist.join("Contents").join("Info.plist")
    } else {
        app_or_plist.to_path_buf()
    };

    let file = File::open(&plist_path)?;
    let mut bytes = Vec::new();
    file.take((MAX_PLIST_BYTES as u64) + 1)
        .read_to_end(&mut bytes)?;

    if bytes.len() > MAX_PLIST_BYTES {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!(
                "plist exceeds {} byte limit: {}",
                MAX_PLIST_BYTES,
                plist_path.display()
            ),
        )
        .into());
    }

    parse_plist_bytes(&bytes)
}

/// Parses raw XML or binary (`bplist00`) plist bytes into [`AppBundleInfo`].
pub fn parse_plist_bytes(bytes: &[u8]) -> Result<AppBundleInfo> {
    if bytes.starts_with(BPLIST_HEADER) {
        parse_bplist00(bytes)
    } else {
        Ok(parse_xml_plist(bytes))
    }
}

// ---------------------------------------------------------------------------
// Binary plist (`bplist00`) parser
// ---------------------------------------------------------------------------

struct Bplist<'a> {
    data: &'a [u8],
    offset_int_size: usize,
    object_ref_size: usize,
    num_objects: u64,
    top_object: u64,
    offset_table_offset: usize,
}

fn parse_bplist00(data: &[u8]) -> Result<AppBundleInfo> {
    if data.len() < BPLIST_HEADER.len() + BPLIST_TRAILER_LEN {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "binary plist truncated before trailer",
        )
        .into());
    }

    let trailer_start = data.len() - BPLIST_TRAILER_LEN;
    let trailer = &data[trailer_start..];

    let offset_int_size = trailer[6] as usize;
    let object_ref_size = trailer[7] as usize;
    if !(1..=8).contains(&offset_int_size) || !(1..=8).contains(&object_ref_size) {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "binary plist has invalid offset or ref integer size",
        )
        .into());
    }

    let num_objects = read_be_u64_exact(&trailer[8..16]);
    let top_object = read_be_u64_exact(&trailer[16..24]);
    let offset_table_offset_u64 = read_be_u64_exact(&trailer[24..32]);

    if num_objects == 0 || top_object >= num_objects {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "binary plist has invalid top object index",
        )
        .into());
    }

    let offset_table_offset = usize::try_from(offset_table_offset_u64).map_err(|_| {
        Error::new(
            ErrorKind::InvalidData,
            "binary plist offset table offset overflow",
        )
    })?;

    let table_bytes = num_objects
        .checked_mul(offset_int_size as u64)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidData,
                "binary plist offset table size overflow",
            )
        })?;

    if offset_table_offset < BPLIST_HEADER.len()
        || offset_table_offset
            .checked_add(table_bytes)
            .is_none_or(|end| end > trailer_start)
    {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "binary plist offset table out of bounds",
        )
        .into());
    }

    let parser = Bplist {
        data,
        offset_int_size,
        object_ref_size,
        num_objects,
        top_object,
        offset_table_offset,
    };

    let mut info = AppBundleInfo::default();
    let Some(top_off) = parser.object_offset(parser.top_object) else {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "binary plist top object offset out of bounds",
        )
        .into());
    };

    let marker = *parser.data.get(top_off).ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidData,
            "binary plist top object marker missing",
        )
    })?;

    // Top-level object must be a dict (0xD_).
    if (marker & 0xF0) != 0xD0 {
        return Ok(info);
    }

    let Some((count, refs_start)) = parser.read_length(top_off + 1, marker & 0x0F) else {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "binary plist dict length malformed",
        )
        .into());
    };

    let Some(keys_bytes) = count.checked_mul(parser.object_ref_size) else {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "binary plist dict key table overflow",
        )
        .into());
    };
    let Some(vals_start) = refs_start.checked_add(keys_bytes) else {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "binary plist dict value offset overflow",
        )
        .into());
    };
    let Some(vals_end) = vals_start.checked_add(keys_bytes) else {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "binary plist dict bounds overflow",
        )
        .into());
    };
    if vals_end > parser.offset_table_offset {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "binary plist dict entries exceed data section",
        )
        .into());
    }

    for i in 0..count {
        let key_ref_pos = refs_start + i * parser.object_ref_size;
        let val_ref_pos = vals_start + i * parser.object_ref_size;
        let Some(key_ref) = read_be_uint(parser.data, key_ref_pos, parser.object_ref_size) else {
            continue;
        };
        let Some(val_ref) = read_be_uint(parser.data, val_ref_pos, parser.object_ref_size) else {
            continue;
        };
        let Some(key_off) = parser.object_offset(key_ref) else {
            continue;
        };
        let Some(key) = parser.read_string_or_scalar(key_off) else {
            continue;
        };
        if !matches!(
            key.as_str(),
            "CFBundleShortVersionString"
                | "CFBundleVersion"
                | "CFBundleIdentifier"
                | "CFBundleDisplayName"
                | "CFBundleName"
        ) {
            continue;
        }
        let Some(val_off) = parser.object_offset(val_ref) else {
            continue;
        };
        if let Some(val) = parser.read_string_or_scalar(val_off) {
            info.set_field(&key, val);
        }
    }

    Ok(info)
}

impl<'a> Bplist<'a> {
    fn object_offset(&self, obj_idx: u64) -> Option<usize> {
        if obj_idx >= self.num_objects {
            return None;
        }
        let idx_usize = usize::try_from(obj_idx).ok()?;
        let entry_pos = self
            .offset_table_offset
            .checked_add(idx_usize.checked_mul(self.offset_int_size)?)?;
        let raw_off = read_be_uint(self.data, entry_pos, self.offset_int_size)?;
        let off = usize::try_from(raw_off).ok()?;
        if off < BPLIST_HEADER.len() || off >= self.offset_table_offset {
            return None;
        }
        Some(off)
    }

    fn read_length(&self, pos: usize, low_nibble: u8) -> Option<(usize, usize)> {
        if low_nibble < 0x0F {
            return Some((low_nibble as usize, pos));
        }
        if pos >= self.offset_table_offset {
            return None;
        }
        let int_marker = self.data[pos];
        if (int_marker & 0xF0) != 0x10 {
            return None;
        }
        let pow = int_marker & 0x0F;
        if pow > 3 {
            // Length integer larger than 8 bytes is unsupported/malformed.
            return None;
        }
        let int_bytes = 1usize << pow;
        let start = pos.checked_add(1)?;
        let end = start.checked_add(int_bytes)?;
        if end > self.offset_table_offset {
            return None;
        }
        let raw = read_be_uint(self.data, start, int_bytes)?;
        let len = usize::try_from(raw).ok()?;
        Some((len, end))
    }

    fn read_string_or_scalar(&self, obj_off: usize) -> Option<String> {
        if obj_off >= self.offset_table_offset {
            return None;
        }
        let marker = self.data[obj_off];
        let kind = marker & 0xF0;
        let low = marker & 0x0F;

        match kind {
            // ASCII string (0x5_)
            0x50 => {
                let (len, start) = self.read_length(obj_off + 1, low)?;
                let end = start.checked_add(len)?;
                if end > self.offset_table_offset {
                    return None;
                }
                Some(String::from_utf8_lossy(&self.data[start..end]).into_owned())
            }
            // UTF-16BE string (0x6_)
            0x60 => {
                let (char_count, start) = self.read_length(obj_off + 1, low)?;
                let byte_len = char_count.checked_mul(2)?;
                let end = start.checked_add(byte_len)?;
                if end > self.offset_table_offset {
                    return None;
                }
                let mut units = Vec::with_capacity(char_count);
                let slice = &self.data[start..end];
                for pair in slice.chunks_exact(2) {
                    units.push(u16::from_be_bytes([pair[0], pair[1]]));
                }
                Some(String::from_utf16_lossy(&units))
            }
            // Integer fallback (0x1_) for occasional numeric CFBundleVersion entries
            0x10 => {
                if low > 3 {
                    return None;
                }
                let int_bytes = 1usize << low;
                let start = obj_off.checked_add(1)?;
                let end = start.checked_add(int_bytes)?;
                if end > self.offset_table_offset {
                    return None;
                }
                let raw = read_be_uint(self.data, start, int_bytes)?;
                if int_bytes == 8 {
                    Some((raw as i64).to_string())
                } else {
                    Some(raw.to_string())
                }
            }
            _ => None,
        }
    }
}

fn read_be_u64_exact(slice: &[u8]) -> u64 {
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&slice[..8]);
    u64::from_be_bytes(buf)
}

fn read_be_uint(data: &[u8], start: usize, len: usize) -> Option<u64> {
    if len == 0 || len > 8 {
        return None;
    }
    let end = start.checked_add(len)?;
    let slice = data.get(start..end)?;
    let mut val = 0u64;
    for &b in slice {
        val = (val << 8) | (b as u64);
    }
    Some(val)
}

// ---------------------------------------------------------------------------
// XML plist parser
// ---------------------------------------------------------------------------

fn parse_xml_plist(bytes: &[u8]) -> AppBundleInfo {
    let text = String::from_utf8_lossy(bytes);
    let mut info = AppBundleInfo::default();
    let mut pos = 0usize;
    let mut dict_depth = 0usize;
    let mut array_depth = 0usize;
    let mut pending_key: Option<String> = None;

    while let Some(rel_lt) = text[pos..].find('<') {
        let lt = pos + rel_lt;
        let rest = &text[lt..];

        // Skip comments <!-- ... -->
        if rest.starts_with("<!--") {
            if let Some(end) = rest.find("-->") {
                pos = lt + end + 3;
                continue;
            } else {
                break;
            }
        }
        // Skip CDATA <![CDATA[ ... ]]>
        if rest.starts_with("<![CDATA[") {
            if let Some(end) = rest.find("]]>") {
                pos = lt + end + 3;
                continue;
            } else {
                break;
            }
        }
        // Skip processing instructions <? ... ?>
        if rest.starts_with("<?") {
            if let Some(end) = rest.find("?>") {
                pos = lt + end + 2;
                continue;
            } else {
                break;
            }
        }
        // Skip declarations <!DOCTYPE ...>
        if rest.starts_with("<!") {
            if let Some(end) = rest.find('>') {
                pos = lt + end + 1;
                continue;
            } else {
                break;
            }
        }

        let Some(rel_gt) = rest.find('>') else {
            break;
        };
        let tag_raw = &rest[1..rel_gt];
        let after_tag = lt + rel_gt + 1;
        let trimmed = tag_raw.trim();

        let is_closing = trimmed.starts_with('/');
        let is_self_closing = !is_closing && trimmed.ends_with('/');
        let name_slice = trimmed
            .trim_start_matches('/')
            .trim_end_matches('/')
            .split_whitespace()
            .next()
            .unwrap_or("");

        match (is_closing, is_self_closing, name_slice) {
            (false, false, "dict") => {
                if dict_depth == 1 && array_depth == 0 {
                    pending_key = None;
                }
                dict_depth += 1;
                pos = after_tag;
            }
            (false, true, "dict") => {
                if dict_depth == 1 && array_depth == 0 {
                    pending_key = None;
                }
                pos = after_tag;
            }
            (true, _, "dict") => {
                dict_depth = dict_depth.saturating_sub(1);
                if dict_depth == 0 {
                    pending_key = None;
                }
                pos = after_tag;
            }
            (false, false, "array") => {
                if dict_depth == 1 && array_depth == 0 {
                    pending_key = None;
                }
                array_depth += 1;
                pos = after_tag;
            }
            (false, true, "array") => {
                if dict_depth == 1 && array_depth == 0 {
                    pending_key = None;
                }
                pos = after_tag;
            }
            (true, _, "array") => {
                array_depth = array_depth.saturating_sub(1);
                pos = after_tag;
            }
            (false, false, "key") if dict_depth == 1 && array_depth == 0 => {
                if let Some(end_rel) = text[after_tag..].find("</key>") {
                    let raw_key = &text[after_tag..after_tag + end_rel];
                    pending_key = Some(unescape_xml(raw_key.trim()));
                    pos = after_tag + end_rel + "</key>".len();
                } else {
                    pos = after_tag;
                }
            }
            (false, false, "string" | "integer" | "real")
                if dict_depth == 1 && array_depth == 0 =>
            {
                let close_tag = format!("</{}>", name_slice);
                if let Some(end_rel) = text[after_tag..].find(&close_tag) {
                    if let Some(key) = pending_key.take() {
                        let raw_val = &text[after_tag..after_tag + end_rel];
                        info.set_field(&key, unescape_xml(raw_val));
                    }
                    pos = after_tag + end_rel + close_tag.len();
                } else {
                    pending_key = None;
                    pos = after_tag;
                }
            }
            (false, true, "string" | "true" | "false" | "data" | "date" | "integer" | "real")
                if dict_depth == 1 && array_depth == 0 =>
            {
                pending_key = None;
                pos = after_tag;
            }
            (false, false, "data" | "date" | "true" | "false")
                if dict_depth == 1 && array_depth == 0 =>
            {
                let close_tag = format!("</{}>", name_slice);
                pending_key = None;
                if let Some(end_rel) = text[after_tag..].find(&close_tag) {
                    pos = after_tag + end_rel + close_tag.len();
                } else {
                    pos = after_tag;
                }
            }
            _ => {
                pos = after_tag;
            }
        }
    }

    info
}

fn unescape_xml(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        if let Some(semi) = after_amp.find(';') {
            let entity = &after_amp[..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after_amp[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}
