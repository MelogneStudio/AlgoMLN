use crate::{
    ast::*,
    diagnostics::{Diagnostic, FrontendError},
};
pub fn validate(s: &Strategy) -> Result<(), FrontendError> {
    let mut d = Vec::new();
    if matches!(&s.trade_in, TradeIn::Symbols(xs) if xs.is_empty()) {
        d.push(diag(
            "VAL_EMPTY_SYMBOLS",
            "TRADE_IN must specify at least one symbol",
        ));
    }
    if s.rules.is_empty() {
        d.push(diag("VAL_EMPTY", "strategy must contain at least one rule"));
    }
    for (name, v) in [
        ("STOP_LOSS", s.stop_loss.as_ref()),
        ("TAKE_PROFIT", s.take_profit.as_ref()),
        ("MAX_DAILY_LOSS", s.risk.max_daily_loss.as_ref()),
    ] {
        if v.is_some_and(|x| !percent_valid(x)) {
            let value = v.unwrap();
            d.push(Diagnostic {
                code: "VAL_PERCENT",
                message: format!("{name} must be in (0, 100]"),
                span: Some(value.span),
            });
        }
    }
    if s.risk.max_orders == Some(0) || s.risk.max_positions == Some(0) {
        d.push(diag(
            "VAL_RISK_INTEGER",
            "risk integer limits must be positive",
        ));
    }
    let mut ids = std::collections::HashSet::new();
    let mut seen_indicators = std::collections::HashSet::new();
    let mut total_lookback = 0usize;
    let mut budget_reported = false;
    for r in &s.rules {
        if !ids.insert(&r.id) {
            d.push(Diagnostic {
                code: "VAL_DUPLICATE_RULE_ID",
                message: format!("duplicate rule id {}", r.id),
                span: Some(r.span),
            });
        }
        if let Some(amount) = match &r.action {
            Action::Buy(x) | Action::Sell(x) => Some(x),
            Action::SellAll => None,
        } {
            match amount {
                TradeAmount::Quantity(q) if *q == 0 => d.push(Diagnostic {
                    code: "VAL_AMOUNT",
                    message: "quantity must be positive".into(),
                    span: Some(r.action_span),
                }),
                TradeAmount::Worth(x) if !x.cmp_integer("0").is_some_and(|v| v.is_gt()) => {
                    d.push(Diagnostic {
                        code: "VAL_AMOUNT",
                        message: "amount must be positive".into(),
                        span: Some(r.action_span),
                    })
                }
                TradeAmount::BuyCapitalPercentage(x) | TradeAmount::SellPositionPercentage(x)
                    if !percent_valid(x) =>
                {
                    d.push(Diagnostic {
                        code: "VAL_PERCENT",
                        message: "action percentage must be in (0, 100]".into(),
                        span: Some(r.action_span),
                    })
                }
                _ => {}
            }
        }
        condition(
            &r.condition,
            r.condition_span,
            &mut d,
            &mut seen_indicators,
            &mut total_lookback,
            &mut budget_reported,
        );
    }
    if d.is_empty() {
        Ok(())
    } else {
        Err(FrontendError::Validation(d))
    }
}
fn diag(code: &'static str, message: impl Into<String>) -> Diagnostic {
    Diagnostic {
        code,
        message: message.into(),
        span: None,
    }
}
fn percent_valid(x: &Decimal) -> bool {
    x.cmp_integer("0").is_some_and(|v| v.is_gt())
        && x.cmp_integer("100").is_some_and(|v| v.is_le())
}
fn condition(
    root: &Condition,
    span: crate::source::Span,
    d: &mut Vec<Diagnostic>,
    seen_indicators: &mut std::collections::HashSet<crate::indicators::IndicatorSpec>,
    total_lookback: &mut usize,
    budget_reported: &mut bool,
) {
    let mut stack = vec![(root, 0usize)];
    let mut depth_reported = false;
    while let Some((c, depth)) = stack.pop() {
        if depth > MAX_CONDITION_DEPTH {
            if !depth_reported {
                depth_reported = true;
                d.push(Diagnostic {
                    code: "VAL_CONDITION_DEPTH",
                    message: "condition nesting exceeds maximum depth of 128".into(),
                    span: Some(span),
                });
            }
            continue;
        }
        match c {
            Condition::And(a, b) | Condition::Or(a, b) => {
                stack.push((b, depth + 1));
                stack.push((a, depth + 1));
            }
            Condition::Not(a) => stack.push((a, depth + 1)),
            Condition::InPosition => d.push(Diagnostic {
                code: "VAL_UNSUPPORTED_PREDICATE",
                message: "in_position() is parsed but not yet supported by the engine".into(),
                span: Some(span),
            }),
            Condition::Cross { left, right, .. } => {
                let a = matches!(left, NumericExpr::Indicator(_));
                let b = matches!(right, NumericExpr::Indicator(_));
                if (!a && !matches!(left, NumericExpr::Price(_)))
                    || (!b && !matches!(right, NumericExpr::Price(_)))
                    || (!a && !b)
                {
                    d.push(Diagnostic {
                        code: "VAL_CROSS_TYPES",
                        message:
                            "crossovers require at least one indicator and otherwise price fields"
                                .into(),
                        span: Some(span),
                    });
                }
                validate_expr(left, span, d, seen_indicators, total_lookback, budget_reported);
                validate_expr(right, span, d, seen_indicators, total_lookback, budget_reported);
            }
            Condition::Compare { left, right, .. } => {
                validate_expr(left, span, d, seen_indicators, total_lookback, budget_reported);
                validate_expr(right, span, d, seen_indicators, total_lookback, budget_reported);
            }
            Condition::Between { start, end } => {
                d.push(Diagnostic {
                    code: "VAL_UNSUPPORTED_PREDICATE",
                    message: "between() is parsed but not yet supported by the engine".into(),
                    span: Some(span),
                });
                if start.hour > 23 || end.hour > 23 || start.minute > 59 || end.minute > 59 {
                    d.push(Diagnostic {
                        code: "VAL_TIME",
                        message: "time must be within 00:00..23:59".into(),
                        span: Some(span),
                    });
                } else if (start.hour, start.minute) > (end.hour, end.minute) {
                    d.push(Diagnostic {
                        code: "VAL_TIME_ORDER",
                        message: "start time must not follow end time".into(),
                        span: Some(span),
                    });
                }
            }
        }
    }
}
pub use crate::indicators::spec::MAX_INDICATOR_LOOKBACK;
pub const MAX_DISTINCT_INDICATORS: usize = 256;
pub const MAX_TOTAL_INDICATOR_LOOKBACK: usize = 1_000_000;

fn validate_expr(
    e: &NumericExpr,
    span: crate::source::Span,
    d: &mut Vec<Diagnostic>,
    seen_indicators: &mut std::collections::HashSet<crate::indicators::IndicatorSpec>,
    total_lookback: &mut usize,
    budget_reported: &mut bool,
) {
    if let NumericExpr::Indicator(i) = e {
        let mut valid = true;
        if i.period == 0 {
            valid = false;
            d.push(Diagnostic {
                code: "VAL_INDICATOR_PERIOD",
                message: "indicator period must be positive".into(),
                span: Some(span),
            });
        } else if i.kind != IndicatorKind::Vwap && i.period > MAX_INDICATOR_LOOKBACK {
            valid = false;
            d.push(Diagnostic {
                code: "VAL_INDICATOR_PERIOD_TOO_LARGE",
                message: "indicator period exceeds maximum lookback of 100,000".into(),
                span: Some(span),
            });
        }
        if matches!(
            i.kind,
            IndicatorKind::BbUpper | IndicatorKind::BbLower | IndicatorKind::BbMid
        ) {
            if !i
                .multiplier
                .as_ref()
                .is_some_and(|m| m.cmp_integer("0").is_some_and(|v| v.is_gt()))
            {
                valid = false;
                d.push(Diagnostic {
                    code: "VAL_BB_MULTIPLIER",
                    message: "Bollinger multiplier must be positive".into(),
                    span: Some(i.multiplier.as_ref().map_or(span, |m| m.span)),
                });
            }
        } else if i.multiplier.is_some() {
            valid = false;
            d.push(Diagnostic {
                code: "VAL_INDICATOR_ARITY",
                message: "this indicator takes exactly one argument".into(),
                span: Some(i.multiplier.as_ref().map_or(span, |m| m.span)),
            });
        }
        if valid {
            if let Ok(spec) = crate::indicators::IndicatorSpec::from_call(i) {
                if seen_indicators.insert(spec) {
                    *total_lookback = total_lookback.saturating_add(spec.period as usize);
                    if !*budget_reported
                        && (seen_indicators.len() > MAX_DISTINCT_INDICATORS
                            || *total_lookback > MAX_TOTAL_INDICATOR_LOOKBACK)
                    {
                        *budget_reported = true;
                        d.push(Diagnostic {
                            code: "VAL_TOO_MANY_INDICATORS",
                            message: "strategy exceeds maximum distinct indicator count or total lookback budget".into(),
                            span: Some(span),
                        });
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lexer::lex, parser::parse};
    #[test]
    fn percentage_bounds_are_exact() {
        for x in ["0", "-0.1", "100.01"] {
            let s = parse(
                &lex(&format!(
                    "TRADE_IN ABC\nSTOP_LOSS {x}%\nWHEN close > 1\nBUY 1\n"
                ))
                .unwrap(),
            )
            .unwrap();
            assert!(validate(&s).is_err(), "{x}");
        }
        let s =
            parse(&lex("TRADE_IN ABC\nSTOP_LOSS 100%\nWHEN close > 1\nBUY 1\n").unwrap()).unwrap();
        assert!(validate(&s).is_ok());
    }
    #[test]
    fn action_zero_and_crossover_literal_are_rejected() {
        for src in [
            "TRADE_IN ABC\nWHEN close > 1\nBUY 0\n",
            "TRADE_IN ABC\nWHEN CROSS_ABOVE(ema(3), 1)\nBUY 1\n",
        ] {
            let s = parse(&lex(src).unwrap()).unwrap();
            assert!(validate(&s).is_err());
        }
    }
    #[test]
    fn unsupported_predicates_fail_compile_with_spans() {
        for predicate in ["in_position()", "between(09:30, 15:30)"] {
            let error =
                crate::compile(&format!("TRADE_IN ABC\nWHEN {predicate}\nBUY 1\n")).unwrap_err();
            assert_eq!(error.code(), "VAL_UNSUPPORTED_PREDICATE");
            assert!(error.span().is_some());
        }
    }
    #[test]
    fn extreme_exact_percentages_do_not_round_through_float() {
        for x in [
            "0.00000000000000000000000000000001",
            "100.0000000000000000000000000001",
        ] {
            let literal =
                crate::source::NumericLiteral::parse(x.to_string(), crate::source::Span::default())
                    .unwrap();
            assert_eq!(percent_valid(&literal), x.starts_with("0."), "{x}");
        }
    }
    #[test]
    fn indicator_lookback_exceeding_max_is_rejected() {
        let err = crate::compile("TRADE_IN ABC\nWHEN sma(100001) > 10\nBUY 1\n").unwrap_err();
        assert_eq!(err.code(), "VAL_INDICATOR_PERIOD_TOO_LARGE");
    }

    #[test]
    fn deep_condition_tree_returns_validation_error_without_overflow() {
        let leaf = || Condition::Compare {
            left: NumericExpr::Price(PriceField::Close),
            op: CompareOp::Gt,
            right: NumericExpr::Literal(
                crate::source::NumericLiteral::parse("1".into(), crate::source::Span::default())
                    .unwrap(),
            ),
        };
        let mut cond = leaf();
        for _ in 0..20_000 {
            cond = Condition::And(Box::new(cond), Box::new(leaf()));
        }
        let mut strategy = parse(&lex("TRADE_IN ABC\nWHEN close > 1\nBUY 1\n").unwrap()).unwrap();
        strategy.rules[0].condition = cond;
        let err = validate(&strategy).unwrap_err();
        assert_eq!(err.code(), "VAL_CONDITION_DEPTH");
        match err {
            FrontendError::Validation(ds) => assert_eq!(ds.len(), 1),
            _ => panic!("expected validation error"),
        }
    }

    #[test]
    fn invalid_action_percentages_emit_only_val_percent() {
        for src in [
            "TRADE_IN ABC\nWHEN close > 1\nBUY 150%\n",
            "TRADE_IN ABC\nWHEN close > 1\nBUY 0%\n",
            "TRADE_IN ABC\nWHEN close > 1\nSELL 150%\n",
            "TRADE_IN ABC\nWHEN close > 1\nSELL 0%\n",
        ] {
            let err = crate::compile(src).unwrap_err();
            assert_eq!(err.code(), "VAL_PERCENT", "{src}");
            match err {
                FrontendError::Validation(ds) => {
                    assert_eq!(ds.len(), 1, "{src}: {ds:?}");
                }
                _ => panic!("expected validation error for {src}"),
            }
        }
    }

    #[test]
    fn too_many_distinct_indicators_or_lookback_budget_is_rejected() {
        let clauses: Vec<String> = (1..=11)
            .map(|i| format!("sma({}) > 1", 100_000 - i))
            .collect();
        let src = format!("TRADE_IN ABC\nWHEN {}\nBUY 1\n", clauses.join(" AND "));
        let err = crate::compile(&src).unwrap_err();
        assert_eq!(err.code(), "VAL_TOO_MANY_INDICATORS");

        let mut rules = String::from("TRADE_IN ABC\n");
        for i in 1..=(MAX_DISTINCT_INDICATORS + 1) {
            rules.push_str(&format!("WHEN sma({i}) > 1\nBUY 1\n"));
        }
        let err = crate::compile(&rules).unwrap_err();
        assert_eq!(err.code(), "VAL_TOO_MANY_INDICATORS");
    }

    #[test]
    fn empty_trade_in_symbols_and_diagnostic_spans_and_vwap_lookback() {
        let mut s = parse(&lex("TRADE_IN ABC\nWHEN close > 1\nBUY 1\n").unwrap()).unwrap();
        s.trade_in = TradeIn::Symbols(vec![]);
        let err = validate(&s).unwrap_err();
        assert_eq!(err.code(), "VAL_EMPTY_SYMBOLS");

        let err = crate::compile("TRADE_IN ABC\nWHEN CROSS_ABOVE(ema(3), 1)\nBUY 1\n").unwrap_err();
        assert_eq!(err.code(), "VAL_CROSS_TYPES");
        assert!(err.span().is_some());

        let err = crate::compile("TRADE_IN ABC\nWHEN sma(100001) > 10\nBUY 1\n").unwrap_err();
        assert_eq!(err.code(), "VAL_INDICATOR_PERIOD_TOO_LARGE");
        assert!(err.span().is_some());

        assert!(crate::compile("TRADE_IN ABC\nWHEN vwap(100001) > 10\nBUY 1\n").is_ok());
    }
}
