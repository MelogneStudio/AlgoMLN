use crate::{
    ast::*,
    diagnostics::{Diagnostic, FrontendError},
};
pub fn validate(s: &Strategy) -> Result<(), FrontendError> {
    let mut d = Vec::new();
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
                TradeAmount::Worth(x)
                | TradeAmount::BuyCapitalPercentage(x)
                | TradeAmount::SellPositionPercentage(x)
                    if !x.cmp_integer("0").is_some_and(|v| v.is_gt())
                        || (matches!(
                            amount,
                            TradeAmount::BuyCapitalPercentage(_)
                                | TradeAmount::SellPositionPercentage(_)
                        ) && !x.cmp_integer("100").is_some_and(|v| v.is_le())) =>
                {
                    d.push(Diagnostic {
                        code: "VAL_AMOUNT",
                        message: "amount and percentage must be positive".into(),
                        span: Some(r.action_span),
                    })
                }
                _ => {}
            }
        }
        if let Some(value) = match &r.action {
            Action::Buy(TradeAmount::BuyCapitalPercentage(x))
            | Action::Sell(TradeAmount::SellPositionPercentage(x)) => Some(x),
            _ => None,
        } {
            if !percent_valid(value) {
                d.push(Diagnostic {
                    code: "VAL_PERCENT",
                    message: "action percentage must be in (0, 100]".into(),
                    span: Some(r.action_span),
                });
            }
        }
        condition(&r.condition, r.condition_span, &mut d);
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
    let hundred = crate::source::NumericLiteral::parse("100".into(), x.span).unwrap();
    x.value.coefficient != "0" && !x.value.negative && x.compare_value(&hundred).is_le()
}
fn condition(root: &Condition, span: crate::source::Span, d: &mut Vec<Diagnostic>) {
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
                    d.push(diag(
                        "VAL_CROSS_TYPES",
                        "crossovers require at least one indicator and otherwise price fields",
                    ));
                }
                validate_expr(left, d);
                validate_expr(right, d);
            }
            Condition::Compare { left, right, .. } => {
                validate_expr(left, d);
                validate_expr(right, d);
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
pub const MAX_INDICATOR_LOOKBACK: u32 = 100_000;

fn validate_expr(e: &NumericExpr, d: &mut Vec<Diagnostic>) {
    if let NumericExpr::Indicator(i) = e {
        if i.period == 0 {
            d.push(diag(
                "VAL_INDICATOR_PERIOD",
                "indicator period must be positive",
            ));
        } else if i.period > MAX_INDICATOR_LOOKBACK {
            d.push(diag(
                "VAL_INDICATOR_PERIOD_TOO_LARGE",
                "indicator period exceeds maximum lookback of 100,000",
            ));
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
                d.push(diag(
                    "VAL_BB_MULTIPLIER",
                    "Bollinger multiplier must be positive",
                ));
            }
        } else if i.multiplier.is_some() {
            d.push(diag(
                "VAL_INDICATOR_ARITY",
                "this indicator takes exactly one argument",
            ));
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
}
