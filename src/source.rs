use serde::{Deserialize, Serialize};

/// UTF-8 byte offsets plus one-based line and Unicode-scalar column positions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub line: u32,
    pub column: u32,
}

/// A decimal's lexical spelling and exact finite base-10 value. The value is
/// kept as a normalized coefficient and scale, never converted through f64.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DecimalValue {
    pub negative: bool,
    pub coefficient: String,
    pub scale: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NumericLiteral {
    pub spelling: String,
    pub value: DecimalValue,
    pub span: Span,
}

impl NumericLiteral {
    pub fn parse(spelling: String, span: Span) -> Option<Self> {
        let (negative, raw) = if let Some(s) = spelling.strip_prefix('-') {
            (true, s)
        } else {
            (false, spelling.strip_prefix('+').unwrap_or(&spelling))
        };
        let mut it = raw.split('.');
        let whole = it.next()?;
        let fraction = it.next().unwrap_or("");
        if it.next().is_some()
            || whole.is_empty()
            || (raw.contains('.') && fraction.is_empty())
            || !whole.bytes().all(|b| b.is_ascii_digit())
            || !fraction.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let digits = format!("{whole}{fraction}");
        let mut coefficient = digits.trim_start_matches('0').to_owned();
        let mut scale = fraction.len() as u32;
        while scale > 0 && coefficient.ends_with('0') {
            coefficient.pop();
            scale -= 1;
        }
        let coefficient = if coefficient.is_empty() {
            "0".to_owned()
        } else {
            coefficient.to_owned()
        };
        let negative = negative && coefficient.chars().any(|c| c != '0');
        let scale = if coefficient == "0" { 0 } else { scale };
        Some(Self {
            spelling,
            value: DecimalValue {
                negative,
                coefficient,
                scale,
            },
            span,
        })
    }
    pub fn cmp_integer(&self, integer: &str) -> Option<std::cmp::Ordering> {
        let rhs = Self::parse(integer.to_owned(), Span::default())?;
        Some(self.compare_value(&rhs))
    }
    pub fn compare_value(&self, other: &Self) -> std::cmp::Ordering {
        fn canonical_parts(v: &DecimalValue) -> (bool, i128, &[u8]) {
            let bytes = v.coefficient.as_bytes();
            let start = bytes.iter().position(|&b| b != b'0').unwrap_or(bytes.len());
            let sig = &bytes[start..];
            if sig.is_empty() {
                return (false, 0, &[]);
            }
            let end = sig
                .iter()
                .rposition(|&b| b != b'0')
                .map_or(0, |idx| idx + 1);
            let exp = (sig.len() as i128) - (v.scale as i128) - 1;
            (v.negative, exp, &sig[..end])
        }
        let (a_neg, a_exp, a_mant) = canonical_parts(&self.value);
        let (b_neg, b_exp, b_mant) = canonical_parts(&other.value);
        match (a_mant.is_empty(), b_mant.is_empty()) {
            (true, true) => return std::cmp::Ordering::Equal,
            (true, false) => {
                return if b_neg {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Less
                };
            }
            (false, true) => {
                return if a_neg {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                };
            }
            (false, false) => {}
        }
        if a_neg != b_neg {
            return if a_neg {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            };
        }
        let ord = a_exp.cmp(&b_exp).then_with(|| a_mant.cmp(b_mant));
        if a_neg {
            ord.reverse()
        } else {
            ord
        }
    }
    pub fn is_integer(&self) -> bool {
        self.value.scale == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compare_value_handles_extreme_scale_delta_and_unnormalized_zeros() {
        let tiny = NumericLiteral {
            spelling: "1e-max".into(),
            value: DecimalValue {
                negative: false,
                coefficient: "000100".into(),
                scale: u32::MAX,
            },
            span: Span::default(),
        };
        let zero_unnorm = NumericLiteral {
            spelling: "00".into(),
            value: DecimalValue {
                negative: true,
                coefficient: "000".into(),
                scale: 10,
            },
            span: Span::default(),
        };
        let one = NumericLiteral::parse("1".into(), Span::default()).unwrap();
        assert_eq!(tiny.compare_value(&zero_unnorm), std::cmp::Ordering::Greater);
        assert_eq!(zero_unnorm.compare_value(&tiny), std::cmp::Ordering::Less);
        assert_eq!(tiny.compare_value(&one), std::cmp::Ordering::Less);
        assert_eq!(zero_unnorm.cmp_integer("0"), Some(std::cmp::Ordering::Equal));
        let neg_tiny = NumericLiteral {
            spelling: "-1e-max".into(),
            value: DecimalValue {
                negative: true,
                coefficient: "1".into(),
                scale: u32::MAX,
            },
            span: Span::default(),
        };
        assert_eq!(neg_tiny.compare_value(&zero_unnorm), std::cmp::Ordering::Less);
        assert_eq!(zero_unnorm.compare_value(&neg_tiny), std::cmp::Ordering::Greater);
        assert!(NumericLiteral::parse("1.".into(), Span::default()).is_none());
        assert!(NumericLiteral::parse("-12.".into(), Span::default()).is_none());
        let unnorm_one = NumericLiteral {
            spelling: "001.00".into(),
            value: DecimalValue {
                negative: false,
                coefficient: "00100".into(),
                scale: 2,
            },
            span: Span::default(),
        };
        assert_eq!(unnorm_one.compare_value(&one), std::cmp::Ordering::Equal);
    }
}

impl Span {
    pub const fn new(start: usize, end: usize, line: u32, column: u32) -> Self {
        Self {
            start,
            end,
            line,
            column,
        }
    }
}
