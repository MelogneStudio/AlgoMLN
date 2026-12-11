use chrono::{DateTime, Utc};
use chrono_tz::Asia::Kolkata;

/// Format an integer or floating-point rupee amount using Indian digit grouping
/// (last 3 digits, then groups of 2: `12,34,567`), with `₹` and an optional `+`/`-` sign.
pub fn format_inr(amount: f64, signed: bool) -> String {
    if !amount.is_finite() {
        return "₹0".to_string();
    }
    let rounded = amount.round();
    if rounded == 0.0 {
        return "₹0".to_string();
    }
    let is_neg = rounded < 0.0;
    let abs_val = rounded.abs() as u128;
    let grouped = group_indian_digits(abs_val);
    if is_neg {
        format!("-₹{grouped}")
    } else if signed {
        format!("+₹{grouped}")
    } else {
        format!("₹{grouped}")
    }
}

/// Format a price with Indian digit grouping and 2 decimal places (e.g. `₹1,215.60`).
pub fn format_price_inr(price: f64) -> String {
    if !price.is_finite() {
        return "₹0.00".to_string();
    }
    let is_neg = price < 0.0;
    let total_paise = (price.abs() * 100.0).round() as u128;
    let rupees = total_paise / 100;
    let paise = total_paise % 100;
    let grouped = group_indian_digits(rupees);
    if is_neg {
        format!("-₹{grouped}.{paise:02}")
    } else {
        format!("₹{grouped}.{paise:02}")
    }
}

/// Format a Unix epoch timestamp (seconds) in IST (`YYYY-MM-DD HH:MM:SS IST`).
pub fn format_timestamp_ist(ts: i64) -> String {
    DateTime::<Utc>::from_timestamp(ts, 0)
        .map(|dt| dt.with_timezone(&Kolkata).format("%Y-%m-%d %H:%M:%S IST").to_string())
        .unwrap_or_else(|| ts.to_string())
}

fn group_indian_digits(n: u128) -> String {
    let s = n.to_string();
    let len = s.len();
    if len <= 3 {
        return s;
    }
    let (prefix, last3) = s.split_at(len - 3);
    let mut out = String::with_capacity(len + len / 2);
    let mut rem = prefix.len() % 2;
    if rem == 0 {
        rem = 2;
    }
    out.push_str(&prefix[..rem]);
    let mut i = rem;
    while i < prefix.len() {
        out.push(',');
        out.push_str(&prefix[i..i + 2]);
        i += 2;
    }
    out.push(',');
    out.push_str(last3);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_inr_zero_and_negative_zero() {
        assert_eq!(format_inr(0.0, true), "₹0");
        assert_eq!(format_inr(0.0, false), "₹0");
        assert_eq!(format_inr(-0.0, true), "₹0");
        assert_eq!(format_inr(-0.2, true), "₹0");
    }

    #[test]
    fn test_format_inr_small_and_thousands() {
        assert_eq!(format_inr(45.0, true), "+₹45");
        assert_eq!(format_inr(45.0, false), "₹45");
        assert_eq!(format_inr(2345.0, true), "+₹2,345");
        assert_eq!(format_inr(-1234.0, true), "-₹1,234");
        assert_eq!(format_inr(-1234.0, false), "-₹1,234");
        assert_eq!(format_inr(99999.0, false), "₹99,999");
    }

    #[test]
    fn test_format_inr_lakhs_and_crores() {
        assert_eq!(format_inr(100_000.0, false), "₹1,00,000");
        assert_eq!(format_inr(1_234_567.0, true), "+₹12,34,567");
        assert_eq!(format_inr(-1_234_567.0, true), "-₹12,34,567");
        assert_eq!(format_inr(10_000_000.0, false), "₹1,00,00,000");
        assert_eq!(format_inr(12_345_678.0, true), "+₹1,23,45,678");
    }
}
