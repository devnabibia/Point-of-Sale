//! Money is always stored as integer minor units (cents) to avoid float errors.

/// Parse "12", "12.5" or "12.50" into cents. Rejects negatives and >2 decimals.
pub fn parse(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (whole, frac) = match s.split_once('.') {
        Some((w, f)) => (w, f),
        None => (s, ""),
    };
    if frac.len() > 2 || (whole.is_empty() && frac.is_empty()) {
        return None;
    }
    if !whole.chars().all(|c| c.is_ascii_digit()) || !frac.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let w: i64 = if whole.is_empty() { 0 } else { whole.parse().ok()? };
    let f: i64 = format!("{:0<2}", frac).parse().ok()?;
    w.checked_mul(100)?.checked_add(f)
}

/// Format cents as "1,234.50".
pub fn fmt(cents: i64) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    let abs = cents.abs();
    let whole = (abs / 100).to_string();
    let mut grouped = String::new();
    for (i, ch) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    format!("{sign}{grouped}.{:02}", abs % 100)
}

/// Parse a percentage like "10" or "12.5" into basis points (1000 / 1250).
pub fn parse_percent_bps(s: &str) -> Option<i64> {
    parse(s) // "12.5" -> 1250 hundredths-of-a-percent == 1250 bps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses() {
        assert_eq!(parse("12"), Some(1200));
        assert_eq!(parse("12.5"), Some(1250));
        assert_eq!(parse("12.05"), Some(1205));
        assert_eq!(parse(".99"), Some(99));
        assert_eq!(parse("1.234"), None);
        assert_eq!(parse("-3"), None);
        assert_eq!(parse("abc"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn formats() {
        assert_eq!(fmt(0), "0.00");
        assert_eq!(fmt(5), "0.05");
        assert_eq!(fmt(123456), "1,234.56");
        assert_eq!(fmt(100000000), "1,000,000.00");
        assert_eq!(fmt(-250), "-2.50");
    }

    #[test]
    fn percent() {
        assert_eq!(parse_percent_bps("10"), Some(1000));
        assert_eq!(parse_percent_bps("12.5"), Some(1250));
    }
}
