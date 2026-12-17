//! Zero-dependency civil date, timestamp, run ID, and randomness utilities.

use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub fn is_leap_year(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

pub fn days_in_month(y: i32, m: u8) -> u8 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant civil-from-days algorithm (days since 1970-01-01).
pub fn days_to_ymd(days: i64) -> (i32, u8, u8) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year as i32, m as u8, d as u8)
}

/// Howard Hinnant days-from-civil algorithm (days since 1970-01-01).
pub fn ymd_to_days(y: i32, m: u8, d: u8) -> i64 {
    let y = i64::from(y) - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 {
        i64::from(m) - 3
    } else {
        i64::from(m) + 9
    };
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Strict `YYYY-MM-DD` parser that validates calendar month and leap-year days.
pub fn parse_ymd(s: &str) -> Option<(i32, u8, u8)> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y = parse_ascii_u32(&b[0..4])? as i32;
    let m = parse_ascii_u32(&b[5..7])? as u8;
    let d = parse_ascii_u32(&b[8..10])? as u8;
    let max_d = days_in_month(y, m);
    if max_d == 0 || d == 0 || d > max_d {
        return None;
    }
    Some((y, m, d))
}

pub fn today_utc_ymd() -> String {
    let days = (unix_secs() / 86_400) as i64;
    let (y, m, d) = days_to_ymd(days);
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(unix)]
pub fn today_local_ymd() -> String {
    let Ok(t) = libc::time_t::try_from(unix_secs()) else {
        return today_utc_ymd();
    };
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    // SAFETY: `localtime_r` reads `t` and initializes `tm` when returning non-null.
    let ptr = unsafe { libc::localtime_r(&t, tm.as_mut_ptr()) };
    if ptr.is_null() {
        return today_utc_ymd();
    }
    let tm = unsafe { tm.assume_init() };
    let Some(year) = tm.tm_year.checked_add(1900).filter(|&y| (0..=9999).contains(&y)) else {
        return today_utc_ymd();
    };
    let Ok(month) = u8::try_from(tm.tm_mon + 1) else {
        return today_utc_ymd();
    };
    let Ok(day) = u8::try_from(tm.tm_mday) else {
        return today_utc_ymd();
    };
    let max_d = days_in_month(year, month);
    if max_d == 0 || day == 0 || day > max_d {
        return today_utc_ymd();
    }
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(windows)]
pub fn today_local_ymd() -> String {
    #[repr(C)]
    #[derive(Default)]
    struct SystemTimeWin {
        w_year: u16,
        w_month: u16,
        w_day_of_week: u16,
        w_day: u16,
        w_hour: u16,
        w_minute: u16,
        w_second: u16,
        w_milliseconds: u16,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLocalTime(lp_system_time: *mut SystemTimeWin);
    }

    let mut st = SystemTimeWin::default();
    // SAFETY: `GetLocalTime` populates `st` with the local Win32 `SYSTEMTIME`.
    unsafe {
        GetLocalTime(&mut st);
    }
    let year = i32::from(st.w_year);
    let month = u8::try_from(st.w_month).unwrap_or(0);
    let day = u8::try_from(st.w_day).unwrap_or(0);
    let max_d = days_in_month(year, month);
    if !(0..=9999).contains(&year) || max_d == 0 || day == 0 || day > max_d {
        return today_utc_ymd();
    }
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(not(any(unix, windows)))]
pub fn today_local_ymd() -> String {
    today_utc_ymd()
}

pub fn format_iso_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    let (y, m, d) = days_to_ymd(days);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

pub fn iso_utc_now() -> String {
    format_iso_utc(unix_secs())
}

pub fn run_stamp_utc() -> String {
    let secs = unix_secs();
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    let (y, m, d) = days_to_ymd(days);
    format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}")
}

/// Parses `update-YYYYMMDD-HHMMSS.<rand>` or `YYYYMMDD-HHMMSS` into UTC Unix seconds.
pub fn parse_run_id_epoch(run_id: &str) -> Option<u64> {
    let trimmed = run_id.trim();
    let stamp = if let Some(rest) = trimmed.strip_prefix("update-") {
        if let Some((head, suffix)) = rest.split_once('.') {
            if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return None;
            }
            head
        } else {
            rest
        }
    } else {
        trimmed
    };

    let b = stamp.as_bytes();
    if b.len() != 15 || b[8] != b'-' {
        return None;
    }
    let y = parse_ascii_u32(&b[0..4])? as i32;
    let mo = parse_ascii_u32(&b[4..6])? as u8;
    let d = parse_ascii_u32(&b[6..8])? as u8;
    let hh = parse_ascii_u32(&b[9..11])?;
    let mi = parse_ascii_u32(&b[11..13])?;
    let ss = parse_ascii_u32(&b[13..15])?;

    let max_d = days_in_month(y, mo);
    if max_d == 0 || d == 0 || d > max_d || hh > 23 || mi > 59 || ss > 59 {
        return None;
    }
    let days = ymd_to_days(y, mo, d);
    if days < 0 {
        return None;
    }
    Some((days as u64) * 86_400 + u64::from(hh) * 3600 + u64::from(mi) * 60 + u64::from(ss))
}

pub fn new_uuid_v4() -> String {
    let mut buf = [0u8; 16];
    fill_random_bytes(&mut buf);
    buf[6] = (buf[6] & 0x0f) | 0x40;
    buf[8] = (buf[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        buf[0],
        buf[1],
        buf[2],
        buf[3],
        buf[4],
        buf[5],
        buf[6],
        buf[7],
        buf[8],
        buf[9],
        buf[10],
        buf[11],
        buf[12],
        buf[13],
        buf[14],
        buf[15]
    )
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    fill_random_bytes(&mut buf);
    let mut out = String::with_capacity(bytes * 2);
    for byte in buf {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn fill_random_bytes(buf: &mut [u8]) {
    if buf.is_empty() {
        return;
    }
    if getrandom::getrandom(buf).is_ok() {
        return;
    }
    // Fallback PRNG only if OS entropy fails; avoids panicking.
    let mut state = unix_ms() ^ (u64::from(std::process::id()) << 32) ^ 0x9e37_79b9_7f4a_7c15;
    for chunk in buf.chunks_mut(8) {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        let bytes = z.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
}

fn parse_ascii_u32(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() {
        return None;
    }
    let mut acc: u32 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
    }
    Some(acc)
}
