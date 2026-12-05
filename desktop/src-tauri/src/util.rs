//! Helpers that must behave like the Python server so existing data and clients keep working.

use chrono::{DateTime, FixedOffset, Local, NaiveDateTime, SecondsFormat, TimeZone, Utc};

pub type Ts = DateTime<FixedOffset>;

/// Parse an ISO 8601 timestamp. Naive values are read as local time, as Python's `astimezone()` does.
pub fn parse_timestamp(value: &str) -> Option<Ts> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Some(parsed);
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(value, format) {
            return Local
                .from_local_datetime(&naive)
                .earliest()
                .map(|local| local.fixed_offset());
        }
    }
    None
}

/// Same text as Python's `datetime.now(timezone.utc).isoformat()`.
pub fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false)
}

pub fn utc_iso(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Micros, false)
}

/// Full Unicode case folding, as used by Python's str.casefold().
pub fn casefold(value: &str) -> String {
    caseless::default_case_fold_str(value)
}

/// Matches `json.dumps(list_of_strings, separators=(",", ":"))` with Python's default `ensure_ascii=True`.
/// Idempotency keys are stored in this form, so the bytes must stay identical.
pub fn python_json_list(items: &[&str]) -> String {
    let mut out = String::from("[");
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push('"');
        for ch in item.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{8}' => out.push_str("\\b"),
                '\u{c}' => out.push_str("\\f"),
                ' '..='~' => out.push(ch),
                _ => {
                    let mut units = [0u16; 2];
                    for unit in ch.encode_utf16(&mut units) {
                        out.push_str(&format!("\\u{:04x}", unit));
                    }
                }
            }
        }
        out.push('"');
    }
    out.push(']');
    out
}

/// Python's `urllib.parse.quote(value, safe="")`.
pub fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

/// Makes a string safe as a Windows file or folder name (same rules as the Python `clean_name`).
pub fn clean_name(name: &str, max_length: usize) -> String {
    let replaced: String = name
        .chars()
        .map(|ch| {
            if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
                || (ch as u32) < 0x20
                || ch as u32 == 0x7f
            {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let truncated: String = replaced.trim().chars().take(max_length).collect();
    let mut safe = truncated.trim_end_matches([' ', '.']).to_string();
    let stem = safe.split('.').next().unwrap_or("").trim_end();
    let upper = stem.to_uppercase();
    let reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|prefix| {
            upper.strip_prefix(prefix).is_some_and(|digit| {
                matches!(digit, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
            })
        });
    if reserved {
        safe.insert(0, '_');
    }
    if safe.is_empty() { "_".to_string() } else { safe }
}

/// Random URL-safe token with `bytes` bytes of entropy (Python's `secrets.token_urlsafe`).
pub fn token_urlsafe(bytes: usize) -> String {
    use base64::Engine;
    let mut buffer = vec![0u8; bytes];
    getrandom::fill(&mut buffer).expect("operating system random source");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buffer)
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Python's `html.escape` (quote=True).
pub fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

/// Percent-decodes a query component. `+` becomes a space, as in `parse_qs`.
pub fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => out.push(b' '),
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(byte) => {
                        out.push(byte);
                        index += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            byte => out.push(byte),
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Parses `a=1&b=2` into pairs, keeping blank values, as `parse_qs(keep_blank_values=True)` does.
pub fn parse_query(text: &str) -> Vec<(String, String)> {
    text.split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            (percent_decode(key), percent_decode(value))
        })
        .collect()
}

pub fn first<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_json_list_escapes_like_python() {
        assert_eq!(python_json_list(&["a", "b"]), r#"["a","b"]"#);
        assert_eq!(python_json_list(&["\u{e9}", "\u{1F600}"]), r#"["\u00e9","\ud83d\ude00"]"#);
        assert_eq!(python_json_list(&["x\"\\\n\u{7f}"]), r#"["x\"\\\n\u007f"]"#);
    }

    #[test]
    fn clean_name_matches_python_rules() {
        assert_eq!(clean_name("a<b>:c", 120), "a_b__c");
        assert_eq!(clean_name("  name. ", 120), "name");
        assert_eq!(clean_name("CON", 120), "_CON");
        assert_eq!(clean_name("com1.txt", 120), "_com1.txt");
        assert_eq!(clean_name("...", 120), "_");
        assert_eq!(clean_name("abcdef", 3), "abc");
    }

    #[test]
    fn percent_encode_keeps_unreserved_only() {
        assert_eq!(percent_encode("a b-é.mp4"), "a%20b-%C3%A9.mp4");
    }

    #[test]
    fn timestamps_parse_with_and_without_offsets() {
        assert!(parse_timestamp("2026-12-04T10:00:00.123456+00:00").is_some());
        assert!(parse_timestamp("2026-12-04T10:00:00").is_some());
        assert!(parse_timestamp("not a time").is_none());
    }

    #[test]
    fn query_parsing_keeps_blank_values() {
        let pairs = parse_query("offset=&limit=10&addedAfter=2026-01-01T00%3A00%3A00%2B00%3A00");
        assert_eq!(first(&pairs, "offset"), Some(""));
        assert_eq!(first(&pairs, "limit"), Some("10"));
        assert_eq!(first(&pairs, "addedAfter"), Some("2026-01-01T00:00:00+00:00"));
    }
}
