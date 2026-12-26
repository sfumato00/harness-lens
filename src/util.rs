//! Small helpers: lengths, timestamps, hashing.

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Character length of a string. A scrubbed placeholder `<len:N>` counts as N, so lengths
/// computed on fixtures match the original transcripts.
pub fn char_len(s: &str) -> i64 {
    if let Some(rest) = s.strip_prefix("<len:") {
        if let Some(num) = rest.strip_suffix('>') {
            if let Ok(n) = num.parse::<i64>() {
                return n;
            }
        }
    }
    s.chars().count() as i64
}

/// Sum of `char_len` over every string leaf of a JSON value (object keys excluded).
pub fn json_chars(v: &Value) -> i64 {
    match v {
        Value::String(s) => char_len(s),
        Value::Array(a) => a.iter().map(json_chars).sum(),
        Value::Object(o) => o.values().map(json_chars).sum(),
        _ => 0,
    }
}

/// Parse an RFC 3339 UTC timestamp like `2026-10-04T16:46:52.166Z` into epoch milliseconds.
pub fn parse_ts_ms(ts: &str) -> Option<i64> {
    let b = ts.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| ts.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, s) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut ms = 0i64;
    let mut rest = &ts[19..];
    if let Some(frac) = rest.strip_prefix('.') {
        let digits: String = frac.chars().take_while(|c| c.is_ascii_digit()).collect();
        rest = &frac[digits.len()..];
        let mut f = digits.chars().take(3).collect::<String>();
        while f.len() < 3 {
            f.push('0');
        }
        ms = f.parse().ok()?;
    }
    let offset_min = match rest {
        "" | "Z" | "z" => 0,
        o if o.len() == 6 && (o.starts_with('+') || o.starts_with('-')) => {
            let sign = if o.starts_with('-') { -1 } else { 1 };
            sign * (o[1..3].parse::<i64>().ok()? * 60 + o[4..6].parse::<i64>().ok()?)
        }
        _ => return None,
    };
    let days = days_from_civil(y, mo, d);
    Some(((days * 86_400 + h * 3600 + mi * 60 + s - offset_min * 60) * 1000) + ms)
}

/// Format epoch milliseconds as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn format_ts_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let milli = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{milli:03}Z",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

// Howard Hinnant's civil-date algorithms.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Canonical JSON: serde_json's default map is ordered by key, so serialization is stable.
pub fn canonical_json(v: &Value) -> String {
    serde_json::to_string(v).expect("serializable")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn len_placeholder_counts_original_length() {
        assert_eq!(char_len("<len:42>"), 42);
        assert_eq!(char_len("abc"), 3);
        assert_eq!(char_len("<len:x>"), 7);
    }

    #[test]
    fn timestamps_round_trip() {
        let ms = parse_ts_ms("2026-10-04T16:46:52.166Z").unwrap();
        assert_eq!(format_ts_ms(ms), "2026-10-04T16:46:52.166Z");
        assert_eq!(parse_ts_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_ts_ms("2026-10-04T18:46:52.166+02:00"),
            parse_ts_ms("2026-10-04T16:46:52.166Z")
        );
        assert_eq!(parse_ts_ms("garbage"), None);
    }
}
