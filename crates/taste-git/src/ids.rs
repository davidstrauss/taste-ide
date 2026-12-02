//! The names the IDE mints and the timestamps it writes: a random slug
//! wherever a name must not be a counter, and UTC stamps in the one shape
//! every record here uses. Issues were their first user; environments and
//! VMs draw from the same well.

use anyhow::{Context, Result};

/// `len` characters of `[a-z0-9]`, drawn from the OS's randomness by
/// rejection sampling so every character is equally likely.
///
/// The draw behind issue ids, and behind every other name the IDE mints
/// that must not be a counter — a VM's, for one (David, 2026-09-20: "I
/// don't want to deal with a counter"). A counter is a promise about
/// ordering and reuse that nothing here keeps; a random slug promises only
/// distinctness, which is all a name needs.
pub fn random_slug(len: usize) -> Result<String> {
    const ALPHABET: &[u8; 36] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut slug = String::with_capacity(len);
    let mut bytes = [0u8; 16];
    while slug.len() < len {
        getrandom::fill(&mut bytes).context("drawing a random slug")?;
        for byte in bytes {
            // 252 = 7 × 36: the largest multiple of the alphabet that fits
            // in a byte, so `% 36` below is unbiased.
            if byte < 252 && slug.len() < len {
                slug.push(ALPHABET[usize::from(byte % 36)] as char);
            }
        }
    }
    Ok(slug)
}

/// `2026-08-31T09:12:04Z`. Written rather than pulled in: a date crate for
/// six lines of civil-calendar arithmetic is a dependency the Flatpak
/// manifest would have to carry forever.
pub fn format_utc(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let rem = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// The inverse, tolerant of a missing time part.
pub fn parse_utc(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, time) = match text.split_once('T') {
        Some((date, time)) => (date, time.trim_end_matches('Z')),
        None => (text, "00:00:00"),
    };
    let mut date = date.split('-');
    let year: i64 = date.next()?.parse().ok()?;
    let month: u32 = date.next()?.parse().ok()?;
    let day: u32 = date.next()?.parse().ok()?;
    let mut time = time.split(':');
    let hour: i64 = time.next()?.parse().ok()?;
    let minute: i64 = time.next().unwrap_or("0").parse().ok()?;
    let second: i64 = time.next().unwrap_or("0").parse().ok()?;
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second)
}

/// Howard Hinnant's `days_from_civil`: days since 1970-01-01.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let month = month as i64;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Its inverse.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_stamps_round_trip() {
        for seconds in [0_i64, 1_756_638_724, 951_782_400, 4_102_444_800] {
            let text = format_utc(seconds);
            assert_eq!(parse_utc(&text), Some(seconds), "{text}");
        }
        assert_eq!(format_utc(1_756_638_724), "2025-08-31T11:12:04Z");
    }

    #[test]
    fn a_slug_is_the_length_asked_for_in_the_alphabet() {
        let slug = random_slug(6).unwrap();
        assert_eq!(slug.len(), 6);
        assert!(slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()));
    }
}
