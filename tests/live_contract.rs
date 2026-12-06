//! Pure financial/intent contract tests; no credentials, executor construction,
//! network, signing or live requests are used.
use bilberry_copybot::live::{
    ReconcileEvidence, allowance_at_least, confirmed_trade_cash, expected_fee_range,
    reconcile_balance_delta, validate_intent,
};
use bilberry_copybot::model::OrderIntent;
use rust_decimal::Decimal as D;
fn d(s: &str) -> D {
    s.parse().unwrap()
}
fn intent(side: &str) -> OrderIntent {
    OrderIntent {
        id: "synthetic-intent".into(),
        source_id: "source".into(),
        event_slug: "synthetic-event".into(),
        condition_id: format!("0x{}", "1".repeat(64)),
        token_id: "123".into(),
        side: side.into(),
        quantity: d("10"),
        limit_price: d("0.50"),
        max_cash: d("5.30"),
        fee_rate: d("0.05"),
        fee_exponent: 1,
        tick_size: d("0.01"),
        neg_risk: false,
        source_size: d("100"),
        created_at: 100,
        expires_at: 200,
    }
}
fn evidence() -> ReconcileEvidence {
    ReconcileEvidence {
        intent_id: "synthetic-intent".into(),
        intent_fingerprint: "synthetic".into(),
        identity: "synthetic-account-digest".into(),
        cash_before: d("100"),
        token_before: d("20"),
        captured_at: 100,
    }
}
#[test]
fn buy_fee_is_measured_from_cash_not_deducted_twice() {
    let fill = reconcile_balance_delta(
        &intent("BUY"),
        "order",
        &evidence(),
        d("94.875"),
        d("30"),
        d("10"),
        d("5"),
        expected_fee_range(&intent("BUY"), &[(d("10"), d("0.5"))]).unwrap(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(fill.cash, d("5.125"));
    assert_eq!(fill.fee, d("0.125"));
    assert_eq!(fill.quantity, d("10"));
    assert!(fill.confirmed && !fill.simulation);
}
#[test]
fn sell_fee_is_measured_from_net_cash_credit() {
    let fill = reconcile_balance_delta(
        &intent("SELL"),
        "order",
        &evidence(),
        d("104.875"),
        d("10"),
        d("10"),
        d("5"),
        expected_fee_range(&intent("BUY"), &[(d("10"), d("0.5"))]).unwrap(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(fill.cash, d("4.875"));
    assert_eq!(fill.fee, d("0.125"));
}
#[test]
fn unchanged_or_half_updated_balances_remain_pending() {
    let i = intent("BUY");
    let e = evidence();
    assert!(
        reconcile_balance_delta(
            &i,
            "order",
            &e,
            d("100"),
            d("20"),
            d("10"),
            d("5"),
            expected_fee_range(&intent("BUY"), &[(d("10"), d("0.5"))]).unwrap()
        )
        .unwrap()
        .is_none()
    );
    assert!(
        reconcile_balance_delta(
            &i,
            "order",
            &e,
            d("94.875"),
            d("20"),
            d("10"),
            d("5"),
            expected_fee_range(&intent("BUY"), &[(d("10"), d("0.5"))]).unwrap()
        )
        .unwrap()
        .is_none()
    );
    assert!(
        reconcile_balance_delta(
            &i,
            "order",
            &e,
            d("100"),
            d("30"),
            d("10"),
            d("5"),
            expected_fee_range(&intent("BUY"), &[(d("10"), d("0.5"))]).unwrap()
        )
        .unwrap()
        .is_none()
    );
}
#[test]
fn quantity_fee_drift_and_cash_overrun_fail_closed() {
    let i = intent("BUY");
    let e = evidence();
    assert!(
        reconcile_balance_delta(
            &i,
            "order",
            &e,
            d("94.875"),
            d("29.9"),
            d("10"),
            d("5"),
            expected_fee_range(&intent("BUY"), &[(d("10"), d("0.5"))]).unwrap()
        )
        .is_err()
    );
    assert!(
        reconcile_balance_delta(
            &i,
            "order",
            &e,
            d("95.1"),
            d("30"),
            d("10"),
            d("5"),
            expected_fee_range(&intent("BUY"), &[(d("10"), d("0.5"))]).unwrap()
        )
        .is_err()
    );
    assert!(
        reconcile_balance_delta(
            &i,
            "order",
            &e,
            d("94"),
            d("30"),
            d("10"),
            d("5"),
            expected_fee_range(&intent("BUY"), &[(d("10"), d("0.5"))]).unwrap()
        )
        .is_err()
    );
    assert!(
        reconcile_balance_delta(
            &i,
            "order",
            &e,
            d("94.875"),
            d("30"),
            d("9"),
            d("5"),
            expected_fee_range(&intent("BUY"), &[(d("10"), d("0.5"))]).unwrap()
        )
        .is_err()
    );
}
#[test]
fn expiry_future_time_tick_and_size_are_enforced() {
    let mut i = intent("BUY");
    assert!(validate_intent(&i, 150).is_ok());
    assert!(validate_intent(&i, 200).is_err());
    assert!(validate_intent(&i, 99).is_err());
    i.limit_price = d("0.501");
    assert!(validate_intent(&i, 150).is_err());
    i = intent("BUY");
    i.quantity = d("10.001");
    assert!(validate_intent(&i, 150).is_err());
    i = intent("BUY");
    i.max_cash = d("4.99");
    assert!(validate_intent(&i, 150).is_err());
}
#[test]
fn nontrading_actions_never_become_orders() {
    for side in ["MERGE", "SPLIT", "REDEEM", "BUY ", ""] {
        assert!(validate_intent(&intent(side), 150).is_err());
    }
}
#[test]
fn full_uint256_allowances_do_not_overflow_decimal() {
    let max = "115792089237316195423570985008687907853269984665640564039457584007913129639935";
    assert!(allowance_at_least(max, d("5.2")).unwrap());
    assert!(allowance_at_least("5200000", d("5.2")).unwrap());
    assert!(!allowance_at_least("5199999", d("5.2")).unwrap());
    assert!(allowance_at_least("bad", d("5.2")).is_err());
    assert!(allowance_at_least(max, d("0.0000001")).unwrap());
    assert!(!allowance_at_least("5200000", d("5.2000001")).unwrap());
    assert!(allowance_at_least("5200001", d("5.2000001")).unwrap());
    assert!(allowance_at_least(max, D::MAX).is_err());
}
#[test]
fn baseline_roundtrip_preserves_exact_decimal_amounts() {
    let mut e = evidence();
    e.cash_before = d("123.123456");
    e.token_before = d("7.000001");
    let json = serde_json::to_value(&e).unwrap();
    assert_eq!(json["cash_before"], "123.123456");
    assert_eq!(
        serde_json::from_value::<ReconcileEvidence>(json).unwrap(),
        e
    );
}

fn trade(status: &str) -> polymarket_client_sdk_v2::clob::types::response::TradeResponse {
    serde_json::from_value(serde_json::json!({
        "id":"synthetic-trade", "taker_order_id":"order", "market":format!("0x{}","1".repeat(64)),
        "asset_id":"123", "side":"BUY", "size":"10", "fee_rate_bps":"0", "price":"0.5",
        "status":status, "match_time":"150", "last_update":"151", "outcome":"Yes", "bucket_index":0,
        "owner":"00000000-0000-4000-8000-000000000001", "maker_address":format!("0x{}","2".repeat(40)),
        "maker_orders":[], "transaction_hash":format!("0x{}","3".repeat(64)), "trader_side":"TAKER"
    })).unwrap()
}
#[test]
fn matched_and_mined_are_never_confirmed_fills() {
    let owner = "00000000-0000-4000-8000-000000000001".parse().unwrap();
    for status in ["MATCHED", "MINED", "RETRYING"] {
        assert!(
            confirmed_trade_cash(&intent("BUY"), "order", owner, &trade(status))
                .unwrap()
                .is_none()
        );
    }
    assert!(confirmed_trade_cash(&intent("BUY"), "order", owner, &trade("FAILED")).is_err());
    let mut t = trade("CONFIRMED");
    assert_eq!(
        confirmed_trade_cash(&intent("BUY"), "order", owner, &t).unwrap(),
        Some((d("10"), d("5")))
    );
    t.transaction_hash = polymarket_client_sdk_v2::types::B256::ZERO;
    assert!(
        confirmed_trade_cash(&intent("BUY"), "order", owner, &t)
            .unwrap()
            .is_none()
    );
}
#[test]
fn foreign_order_wallet_side_and_slippage_fail_confirmation() {
    let owner = "00000000-0000-4000-8000-000000000001".parse().unwrap();
    let mut t = trade("CONFIRMED");
    assert!(confirmed_trade_cash(&intent("BUY"), "another-order", owner, &t).is_err());
    assert!(confirmed_trade_cash(&intent("SELL"), "order", owner, &t).is_err());
    t.owner = "00000000-0000-4000-8000-000000000002".parse().unwrap();
    assert!(confirmed_trade_cash(&intent("BUY"), "order", owner, &t).is_err());
    t = trade("CONFIRMED");
    t.price = d("0.51");
    assert!(confirmed_trade_cash(&intent("BUY"), "order", owner, &t).is_err());
}

#[test]
fn rebate_cannot_disguise_itself_as_a_smaller_but_positive_fee() {
    let i = intent("BUY");
    let expected = expected_fee_range(&i, &[(d("10"), d("0.5"))]).unwrap();
    // True debit is 5.125. A simultaneous 0.025 rebate leaves a 5.100 debit.
    // The apparent fee 0.100 is positive and below the old global maximum,
    // but does not agree with the independently confirmed execution curve.
    assert!(
        reconcile_balance_delta(
            &i,
            "order",
            &evidence(),
            d("94.9"),
            d("30"),
            d("10"),
            d("5"),
            expected
        )
        .is_err()
    );
    let i = intent("SELL");
    // True credit 4.875 plus rebate 0.025 likewise must not book as lower fees.
    assert!(
        reconcile_balance_delta(
            &i,
            "order",
            &evidence(),
            d("104.9"),
            d("10"),
            d("10"),
            d("5"),
            expected
        )
        .is_err()
    );
}

#[test]
fn fee_envelope_uses_each_execution_price_not_average_fill_price() {
    let i = intent("BUY");
    let range = expected_fee_range(&i, &[(d("5"), d("0.3")), (d("5"), d("0.7"))]).unwrap();
    assert_eq!(range.minimum, d("0.10498"));
    assert_eq!(range.maximum, d("0.10502"));
    // Weighted average price is 0.5; its fee 0.125 would be incorrect here.
    assert!(
        reconcile_balance_delta(
            &i,
            "order",
            &evidence(),
            d("94.895"),
            d("30"),
            d("10"),
            d("5"),
            range
        )
        .is_ok()
    );
    assert!(
        reconcile_balance_delta(
            &i,
            "order",
            &evidence(),
            d("94.875"),
            d("30"),
            d("10"),
            d("5"),
            range
        )
        .is_err()
    );
}

#[test]
fn fee_rounding_tolerance_is_bounded_and_zero_fee_has_none() {
    let mut i = intent("BUY");
    let range = expected_fee_range(&i, &[(d("10"), d("0.3"))]).unwrap();
    assert_eq!(range.minimum, d("0.10499"));
    assert_eq!(range.maximum, d("0.10501"));
    assert!(
        reconcile_balance_delta(
            &i,
            "order",
            &evidence(),
            d("96.895001"),
            d("30"),
            d("10"),
            d("3"),
            range
        )
        .is_ok()
    );
    assert!(
        reconcile_balance_delta(
            &i,
            "order",
            &evidence(),
            d("96.895011"),
            d("30"),
            d("10"),
            d("3"),
            range
        )
        .is_err()
    );
    i.fee_rate = D::ZERO;
    let range = expected_fee_range(&i, &[(d("10"), d("0.3"))]).unwrap();
    assert_eq!(range.minimum, D::ZERO);
    assert_eq!(range.maximum, D::ZERO);
    assert!(expected_fee_range(&i, &[(d("9"), d("0.3"))]).is_err());
    assert!(expected_fee_range(&i, &[]).is_err());
}
