/// Convert a rupee-denominated market value to integer paise using ties-to-even.
///
/// Routes through the same integer half-even path as `decimal_scaled` so that a
/// price carried as `f64` (candle close, config cash) rounds identically to the
/// decimal literals from the DSL. The `f64` is rendered to a fixed 9-fraction-digit
/// decimal string (enough to capture sub-paise without the `value * 100.0`
/// representation drift that made the old float path tie unstably), then rounded to
/// paise in `i128`.
pub fn rupees_to_paise(value: f64) -> i64 {
    if !value.is_finite() {
        return 0;
    }
    let scaled = decimal_scaled(&format!("{value:.9}"), 100)
        .unwrap_or_else(|| (value * 100.0).clamp(i64::MIN as f64, i64::MAX as f64) as i128);
    scaled.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

pub fn paise_to_rupees(value: i64) -> f64 {
    value as f64 / 100.0
}

pub(crate) fn round_half_even_ratio(numerator: i128, denominator: i128) -> i128 {
    let quotient = numerator / denominator;
    let remainder = numerator % denominator;
    let twice = remainder.abs() * 2;
    if twice > denominator.abs() || (twice == denominator.abs() && quotient % 2 != 0) {
        quotient + numerator.signum() * denominator.signum()
    } else {
        quotient
    }
}

pub(crate) fn decimal_scaled(value: &str, scale: i128) -> Option<i128> {
    let negative = value.starts_with('-');
    let unsigned = value.trim_start_matches(['-', '+']);
    let mut parts = unsigned.split('.');
    let whole: i128 = parts.next()?.parse().ok()?;
    let fraction = parts.next().unwrap_or("");
    if fraction.len() > 9 || !fraction.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let denominator = 10i128.checked_pow(fraction.len() as u32)?;
    let fractional = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<i128>().ok()?
    };
    let scaled = whole
        .checked_mul(scale)?
        .checked_add(round_half_even_ratio(
            fractional.checked_mul(scale)?,
            denominator,
        ))?;
    Some(if negative { -scaled } else { scaled })
}

#[cfg(test)]
pub(crate) fn decimal_rupees_to_paise(value: &str) -> Option<i64> {
    i64::try_from(decimal_scaled(value, 100)?).ok()
}

/// Multiply a non-negative ASCII decimal digit string by `m`, returning
/// normalized base-10 digits (no leading zeros; `"0"` for zero).
fn dec_mul_u128(digits: &str, m: u128) -> String {
    if m == 0 || digits.bytes().all(|b| b == b'0') {
        return "0".to_owned();
    }
    let mut rev: Vec<u8> = digits.bytes().rev().map(|b| b - b'0').collect();
    let mut carry: u128 = 0;
    for d in &mut rev {
        let v = (*d as u128) * m + carry;
        *d = (v % 10) as u8;
        carry = v / 10;
    }
    while carry > 0 {
        rev.push((carry % 10) as u8);
        carry /= 10;
    }
    while rev.len() > 1 && *rev.last().unwrap() == 0 {
        rev.pop();
    }
    rev.into_iter().rev().map(|d| (b'0' + d) as char).collect()
}

fn dec_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let a = a.trim_start_matches('0');
    let b = b.trim_start_matches('0');
    let a = if a.is_empty() { "0" } else { a };
    let b = if b.is_empty() { "0" } else { b };
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// Compare non-negative `lhs` against `rhs * pct / 100` using exact base-10
/// arithmetic so arbitrarily precise or sub-basis-point percentages never
/// truncate or round to zero.
pub(crate) fn cmp_percent_of(
    lhs: u128,
    rhs: u128,
    pct: &crate::source::DecimalValue,
) -> std::cmp::Ordering {
    let pct_digits = if pct.negative {
        "0"
    } else {
        pct.coefficient.as_str()
    };
    let mut lhs_digits = dec_mul_u128("100", lhs);
    if lhs_digits != "0" && pct.scale > 0 {
        lhs_digits.extend(std::iter::repeat('0').take(pct.scale as usize));
    }
    let rhs_digits = dec_mul_u128(pct_digits, rhs);
    dec_cmp(&lhs_digits, &rhs_digits)
}

/// Compute `floor(lhs * d * 10^extra_scale / divisor)` using exact base-10
/// arithmetic, saturating at `u64::MAX`. Requires `divisor > 0` and
/// `divisor <= u128::MAX / 10 - 1` (always holds for paise quantities).
pub(crate) fn floor_mul_decimal_div(
    lhs: u128,
    d: &crate::source::DecimalValue,
    extra_scale: u32,
    divisor: u128,
) -> u64 {
    if divisor == 0 || d.negative || lhs == 0 || d.coefficient == "0" {
        return 0;
    }
    let mut prod = dec_mul_u128(&d.coefficient, lhs);
    if extra_scale >= d.scale {
        let shift = (extra_scale - d.scale) as usize;
        if prod != "0" && shift > 0 {
            prod.extend(std::iter::repeat('0').take(shift));
        }
    } else {
        let drop = (d.scale - extra_scale) as usize;
        if drop >= prod.len() {
            return 0;
        }
        prod.truncate(prod.len() - drop);
    }
    let mut rem: u128 = 0;
    let mut q: u64 = 0;
    let mut overflow = false;
    for b in prod.bytes() {
        rem = rem * 10 + (b - b'0') as u128;
        let digit = (rem / divisor) as u64;
        rem %= divisor;
        if overflow {
            continue;
        }
        match q.checked_mul(10).and_then(|v| v.checked_add(digit)) {
            Some(next) => q = next,
            None => {
                q = u64::MAX;
                overflow = true;
            }
        }
    }
    q
}
