use bilberry_copybot::{
    config::Config,
    engine::{Plan, apply_fill, fee_reserve, plan, simulate, source_buy_skip_reason},
    model::*,
};
use rust_decimal::Decimal as D;
use std::{collections::BTreeMap, path::PathBuf};
fn d(s: &str) -> D {
    s.parse().unwrap()
}
const NOW: i64 = 1_789_780_000;
const WALLET: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"; // synthetic test wallet, not a real account
fn config() -> Config {
    Config {
        source_wallet: WALLET.into(),
        sizing: "ratio".into(),
        copy_ratio: d("0.5"),
        source_buy_cash_threshold: D::ZERO,
        fixed_buy_cash: d("10"),
        paper_cash: d("100"),
        max_order_cash: d("25"),
        max_event_cost: d("40"),
        max_total_cost: d("80"),
        max_daily_buy_cash: d("100"),
        max_daily_loss: d("10"),
        max_price_slippage: d("0.05"),
        max_relative_slippage: d("0.1"),
        max_signal_age_secs: 30,
        max_book_age_secs: 10,
        max_feed_age_secs: 5,
        poll_seconds: 2,
        overlap_seconds: 60,
        max_pages: 10,
        state_dir: PathBuf::from("test-state"),
        credentials_file: PathBuf::from("missing.toml"),
        stop_file: PathBuf::from("STOP"),
    }
}
fn state(c: &Config) -> State {
    State::new(
        Mode::DryRun,
        WALLET.into(),
        c.fingerprint(),
        d("100"),
        NOW - 1,
    )
}
fn activity() -> Activity {
    Activity {
        id: "a1".into(),
        timestamp: NOW - 1,
        wallet: WALLET.into(),
        event_slug: "toronto-high-sep18".into(),
        condition_id: "condition20".into(),
        token_id: "token20yes".into(),
        kind: "TRADE".into(),
        side: "BUY".into(),
        outcome: "Yes".into(),
        size: d("20"),
        price: d("0.5"),
        cash: d("10"),
        transaction_hash: "0xsource".into(),
        raw: serde_json::json!({}),
    }
}
fn market() -> Market {
    Market {
        condition_id: "condition20".into(),
        event_slug: "toronto-high-sep18".into(),
        token_id: "token20yes".into(),
        outcome: "Yes".into(),
        accepting_orders: true,
        closed: false,
        neg_risk: false,
        tick_size: d("0.01"),
        min_order_size: d("1"),
        fee_rate: d("0.05"),
        fee_exponent: 1,
    }
}
fn book() -> Book {
    Book {
        timestamp_ms: NOW * 1000,
        received_at: NOW,
        bids: vec![Level {
            price: d("0.49"),
            size: d("100"),
        }],
        asks: vec![Level {
            price: d("0.51"),
            size: d("100"),
        }],
    }
}
fn order(p: Plan) -> OrderIntent {
    match p {
        Plan::Order(i) => i,
        x => panic!("expected order: {x:?}"),
    }
}
fn is_skip(p: Plan) -> bool {
    matches!(p, Plan::Skip(_))
}
fn p(q: &str, cost: &str, source: &str, event: &str, condition: &str) -> Position {
    Position {
        event_slug: event.into(),
        condition_id: condition.into(),
        quantity: d(q),
        cost: d(cost),
        source_units: d(source),
    }
}

#[test]
fn source_buy_cash_must_be_strictly_above_two_hundred() {
    let mut c = config();
    c.copy_ratio = d("0.01");
    c.source_buy_cash_threshold = d("200");
    let s = state(&c);
    for cash in ["199.99", "200", "200.000001"] {
        let mut a = activity();
        a.cash = d(cash);
        a.size = a.cash / a.price;
        let decision = plan(&a, &c, &s, &market(), &book(), NOW).unwrap();
        if cash == "200.000001" {
            assert!(source_buy_skip_reason(&a, &c).is_none());
            assert_eq!(order(decision).quantity, d("4"));
        } else {
            let Plan::Skip(reason) = decision else {
                panic!("buy of {cash} must be filtered");
            };
            assert_eq!(reason, "source_buy_cash_not_above_threshold");
            assert_eq!(source_buy_skip_reason(&a, &c), Some(reason.as_str()));
        }
    }
}

#[test]
fn entry_threshold_is_per_cash_fill_even_when_market_is_already_held() {
    let mut c = config();
    c.source_buy_cash_threshold = d("200");
    let mut a = activity();
    a.size = d("1500");
    a.price = d("0.1");
    a.cash = d("150");
    let mut s = state(&c);
    s.positions.insert(
        a.token_id.clone(),
        p("10", "5", "500", &a.event_slug, &a.condition_id),
    );
    for id in ["small-buy-1", "small-buy-2"] {
        a.id = id.into();
        assert!(matches!(
            plan(&a, &c, &s, &market(), &book(), NOW).unwrap(),
            Plan::Skip(reason) if reason == "source_buy_cash_not_above_threshold"
        ));
    }
    assert_eq!(s.positions[&a.token_id].quantity, d("10"));
    for kind in ["MERGE", "SPLIT", "REDEEM"] {
        a.kind = kind.into();
        assert!(source_buy_skip_reason(&a, &c).is_none());
        assert!(matches!(
            plan(&a, &c, &s, &market(), &book(), NOW).unwrap(),
            Plan::RecordOnly(_)
        ));
    }
}

#[test]
fn small_source_sells_reduce_and_close_the_copied_position() {
    let mut c = config();
    c.copy_ratio = d("0.01");
    c.source_buy_cash_threshold = d("200");
    let mut a = activity();
    a.size = d("600");
    a.cash = d("300");
    let mut s = state(&c);
    let buy = order(plan(&a, &c, &s, &market(), &book(), NOW).unwrap());
    apply_fill(&mut s, &buy, &simulate(&buy, &book()).unwrap(), NOW).unwrap();
    assert_eq!(s.positions[&a.token_id].quantity, d("6"));
    // Entry budget and loss limits must not prevent these exits either.
    s.daily_spend.insert(utc_day(NOW), c.max_daily_buy_cash);
    s.daily_realized.insert(utc_day(NOW), -c.max_daily_loss);
    a.side = "SELL".into();
    for (id, source_cash, source_size, remaining) in [
        ("small-exit", "100", "200", "4"),
        ("final-exit", "200", "400", "0"),
    ] {
        a.id = id.into();
        a.cash = d(source_cash);
        a.size = d(source_size);
        assert!(source_buy_skip_reason(&a, &c).is_none());
        let sell = order(plan(&a, &c, &s, &market(), &book(), NOW).unwrap());
        assert_eq!(sell.quantity, a.size * c.copy_ratio);
        let fill = simulate(&sell, &book()).unwrap();
        assert!(fill.simulation);
        apply_fill(&mut s, &sell, &fill, NOW).unwrap();
        assert_eq!(s.positions[&a.token_id].quantity, d(remaining));
    }
    assert_eq!(s.positions[&a.token_id].cost, D::ZERO);
    assert_eq!(s.positions[&a.token_id].source_units, D::ZERO);
}

#[test]
fn all_temperature_bins_share_event_and_pending_cash_limits() {
    let c = config();
    let a = activity();
    let mut s = state(&c);
    s.positions.insert(
        "different-bin".into(),
        p("50", "39", "100", &a.event_slug, "condition17"),
    );
    let i = order(plan(&a, &c, &s, &market(), &book(), NOW).unwrap());
    assert!(i.max_cash <= d("1"));
    assert!(i.quantity < d("2"));
    s.reserved_cash = d("1");
    assert!(is_skip(plan(&a, &c, &s, &market(), &book(), NOW).unwrap()));
    s.positions.get_mut("different-bin").unwrap().event_slug = "unrelated-event".into();
    assert!(matches!(
        plan(&a, &c, &s, &market(), &book(), NOW).unwrap(),
        Plan::Order(_)
    ));
}

#[test]
fn full_depth_is_required_and_both_slippage_limits_apply() {
    let c = config();
    let s = state(&c);
    let a = activity();
    let m = market();
    let mut b = book();
    b.asks = vec![
        Level {
            price: d("0.51"),
            size: d("3"),
        },
        Level {
            price: d("0.54"),
            size: d("7"),
        },
    ];
    let i = order(plan(&a, &c, &s, &m, &b, NOW).unwrap());
    let f = simulate(&i, &b).unwrap();
    assert_eq!(f.quantity, d("10"));
    assert_eq!(f.fee, d("0.12443"));
    assert_eq!(f.cash, d("5.43443"));
    b.asks[1].price = d("0.56");
    assert!(is_skip(plan(&a, &c, &s, &m, &b, NOW).unwrap()));
    let mut cheap = a;
    cheap.price = d("0.1");
    b.asks = vec![Level {
        price: d("0.12"),
        size: d("100"),
    }];
    b.bids.clear();
    assert!(is_skip(plan(&cheap, &c, &s, &m, &b, NOW).unwrap()));
}

#[test]
fn minimum_order_is_never_upsized_and_quantity_rounds_down() {
    let c = config();
    let s = state(&c);
    let mut a = activity();
    let mut m = market();
    a.size = d("1.99");
    m.min_order_size = d("1");
    assert!(is_skip(plan(&a, &c, &s, &m, &book(), NOW).unwrap()));
    a.size = d("2.019");
    let i = order(plan(&a, &c, &s, &m, &book(), NOW).unwrap());
    assert_eq!(i.quantity, d("1"));
}

#[test]
fn source_and_market_identity_time_halt_and_loss_gates_fail_closed() {
    let c = config();
    let s = state(&c);
    let a = activity();
    let m = market();
    let b = book();
    let mut altered = a.clone();
    altered.timestamp = NOW + 1;
    assert!(is_skip(plan(&altered, &c, &s, &m, &b, NOW).unwrap()));
    altered.timestamp = NOW - 31;
    assert!(is_skip(plan(&altered, &c, &s, &m, &b, NOW).unwrap()));
    altered = a.clone();
    altered.wallet = "0x0000000000000000000000000000000000000000".into();
    assert!(plan(&altered, &c, &s, &m, &b, NOW).is_err());
    let mut bad = m.clone();
    bad.outcome = "No".into();
    assert!(plan(&a, &c, &s, &bad, &b, NOW).is_err());
    bad = m.clone();
    bad.closed = true;
    assert!(is_skip(plan(&a, &c, &s, &bad, &b, NOW).unwrap()));
    let mut stale = b.clone();
    stale.timestamp_ms -= 11_000;
    assert!(is_skip(plan(&a, &c, &s, &m, &stale, NOW).unwrap()));
    stale = b.clone();
    stale.received_at = NOW - 6;
    assert!(is_skip(plan(&a, &c, &s, &m, &stale, NOW).unwrap()));
    let mut stop = s.clone();
    stop.halted = Some("operator".into());
    assert!(is_skip(plan(&a, &c, &stop, &m, &b, NOW).unwrap()));
    stop = s;
    stop.daily_realized.insert(utc_day(NOW), d("-10"));
    assert!(is_skip(plan(&a, &c, &stop, &m, &b, NOW).unwrap()));
}

#[test]
fn sell_uses_only_local_inventory_and_fixed_mode_tracks_successful_source_buys() {
    let mut c = config();
    let mut s = state(&c);
    let mut a = activity();
    a.side = "SELL".into();
    assert!(is_skip(plan(&a, &c, &s, &market(), &book(), NOW).unwrap()));
    s.positions.insert(
        a.token_id.clone(),
        p("3", "1.5", "20", &a.event_slug, &a.condition_id),
    );
    let i = order(plan(&a, &c, &s, &market(), &book(), NOW).unwrap());
    assert_eq!(i.quantity, d("3"));
    c.sizing = "fixed".into();
    a.size = d("5");
    let mut m = market();
    m.min_order_size = d("0.1");
    let i = order(plan(&a, &c, &s, &m, &book(), NOW).unwrap());
    assert_eq!(i.quantity, d("0.75"));
    let f = simulate(&i, &book()).unwrap();
    apply_fill(&mut s, &i, &f, NOW).unwrap();
    assert_eq!(s.positions[&a.token_id].quantity, d("2.25"));
    assert_eq!(s.positions[&a.token_id].source_units, d("15"));
}

#[test]
fn lifecycle_even_zero_payout_redemption_is_record_only_and_never_changes_positions() {
    let c = config();
    let mut a = activity();
    let mut s = state(&c);
    s.positions.insert(
        a.token_id.clone(),
        p("5", "2", "10", &a.event_slug, &a.condition_id),
    );
    let before = serde_json::to_string(&s).unwrap();
    a.cash = D::ZERO;
    a.size = D::ZERO;
    a.price = D::ZERO;
    for kind in ["REDEEM", "MERGE", "SPLIT"] {
        a.kind = kind.into();
        assert!(matches!(
            plan(&a, &c, &s, &market(), &book(), NOW).unwrap(),
            Plan::RecordOnly(_)
        ));
    }
    assert_eq!(serde_json::to_string(&s).unwrap(), before);
}

#[test]
fn unconfirmed_and_cross_mode_fills_cannot_mutate_accounting() {
    let c = config();
    let mut s = state(&c);
    let i = order(plan(&activity(), &c, &s, &market(), &book(), NOW).unwrap());
    let f = simulate(&i, &book()).unwrap();
    let before = serde_json::to_string(&s).unwrap();
    let mut bad = f.clone();
    bad.confirmed = false;
    assert!(apply_fill(&mut s, &i, &bad, NOW).is_err());
    assert_eq!(serde_json::to_string(&s).unwrap(), before);
    bad = f.clone();
    bad.simulation = false;
    assert!(apply_fill(&mut s, &i, &bad, NOW).is_err());
    assert_eq!(serde_json::to_string(&s).unwrap(), before);
    s.mode = Mode::Live;
    assert!(apply_fill(&mut s, &i, &f, NOW).is_err());
}

#[test]
fn repeated_buys_and_partial_sells_preserve_cost_without_double_fees() {
    let c = config();
    let mut s = state(&c);
    let mut a = activity();
    let mut m = market();
    m.fee_rate = D::ZERO;
    let mut b = book();
    b.asks[0].price = d("0.5");
    let i = order(plan(&a, &c, &s, &m, &b, NOW).unwrap());
    let f = simulate(&i, &b).unwrap();
    assert_eq!(apply_fill(&mut s, &i, &f, NOW).unwrap(), D::ZERO);
    a.id = "second-buy".into();
    a.price = d("0.6");
    b.asks[0].price = d("0.6");
    let i = order(plan(&a, &c, &s, &m, &b, NOW).unwrap());
    let f = simulate(&i, &b).unwrap();
    apply_fill(&mut s, &i, &f, NOW).unwrap();
    assert_eq!(s.positions[&a.token_id].quantity, d("20"));
    assert_eq!(s.positions[&a.token_id].cost, d("11"));
    assert_eq!(s.cash, d("89"));
    a.id = "sell-1".into();
    a.side = "SELL".into();
    a.price = d("0.7");
    a.size = d("10");
    b.bids[0].price = d("0.7");
    b.asks[0].price = d("0.72");
    let i = order(plan(&a, &c, &s, &m, &b, NOW).unwrap());
    let f = simulate(&i, &b).unwrap();
    assert_eq!(apply_fill(&mut s, &i, &f, NOW).unwrap(), d("0.75"));
    assert_eq!(s.positions[&a.token_id].cost, d("8.25"));
    assert_eq!(s.positions[&a.token_id].source_units, d("30"));
    a.id = "sell-2".into();
    a.size = d("100");
    let i = order(plan(&a, &c, &s, &m, &b, NOW).unwrap());
    let f = simulate(&i, &b).unwrap();
    assert_eq!(apply_fill(&mut s, &i, &f, NOW).unwrap(), d("2.25"));
    assert_eq!(s.positions[&a.token_id].quantity, D::ZERO);
    assert_eq!(s.positions[&a.token_id].cost, D::ZERO);
    assert_eq!(s.positions[&a.token_id].source_units, D::ZERO);
    assert_eq!(s.cash, d("103"));
    assert_eq!(s.daily_realized[&utc_day(NOW)], d("3"));
}

#[test]
fn fees_are_in_buy_cost_once_and_in_sell_net_proceeds_once() {
    let c = config();
    let mut s = state(&c);
    let mut a = activity();
    let m = market();
    let mut b = book();
    let i = order(plan(&a, &c, &s, &m, &b, NOW).unwrap());
    let f = simulate(&i, &b).unwrap();
    apply_fill(&mut s, &i, &f, NOW).unwrap();
    assert_eq!(s.positions[&a.token_id].cost, f.cash);
    assert_eq!(s.cash, d("100") - f.cash);
    let buy_cash = f.cash;
    a.side = "SELL".into();
    a.id = "sell-fees".into();
    b.bids[0].price = d("0.51");
    b.asks[0].price = d("0.52");
    let i = order(plan(&a, &c, &s, &m, &b, NOW).unwrap());
    let f = simulate(&i, &b).unwrap();
    let realized = apply_fill(&mut s, &i, &f, NOW).unwrap();
    assert_eq!(realized, f.cash - buy_cash);
    assert_eq!(realized, d("-0.2499"));
    assert_eq!(s.cash, d("100") + realized);
}

#[test]
fn fixed_buy_includes_fees_and_respects_reserved_cash_and_daily_budget() {
    let mut c = config();
    c.sizing = "fixed".into();
    c.fixed_buy_cash = d("5");
    let mut s = state(&c);
    let a = activity();
    let i = order(plan(&a, &c, &s, &market(), &book(), NOW).unwrap());
    assert!(i.max_cash <= d("5"));
    assert!(simulate(&i, &book()).unwrap().cash <= d("5"));
    s.daily_spend = BTreeMap::from([(utc_day(NOW), d("99"))]);
    s.reserved_cash = d("1");
    assert!(is_skip(plan(&a, &c, &s, &market(), &book(), NOW).unwrap()));
}

#[test]
fn hostile_fill_values_and_unreleased_cash_reservations_are_atomic_errors() {
    let c = config();
    let mut s = state(&c);
    let i = order(plan(&activity(), &c, &s, &market(), &book(), NOW).unwrap());
    let f = simulate(&i, &book()).unwrap();
    for which in 0..4 {
        let before = serde_json::to_string(&s).unwrap();
        let mut bad = f.clone();
        match which {
            0 => bad.quantity = i.quantity + d("0.01"),
            1 => bad.cash = i.max_cash + d("0.01"),
            2 => bad.fee = d("1"),
            _ => bad.cash = d("5.62496"),
        }
        assert!(apply_fill(&mut s, &i, &bad, NOW).is_err());
        assert_eq!(serde_json::to_string(&s).unwrap(), before);
    }
    s.reserved_cash = d("98");
    let before = serde_json::to_string(&s).unwrap();
    assert!(apply_fill(&mut s, &i, &f, NOW).is_err());
    assert_eq!(serde_json::to_string(&s).unwrap(), before);
    s.reserved_cash = D::ZERO;
    assert!(apply_fill(&mut s, &i, &f, i.expires_at + 30).is_ok());
}

#[test]
fn intent_expiry_is_bounded_by_original_signal_and_book_windows() {
    let c = config();
    let s = state(&c);
    let mut a = activity();
    let mut b = book();
    a.timestamp = NOW - 29;
    let mut old = s.clone();
    old.started_at = NOW - 100;
    let i = order(plan(&a, &c, &old, &market(), &b, NOW).unwrap());
    assert_eq!(i.expires_at, NOW + 1);
    a.timestamp = NOW;
    b.received_at = NOW - 4;
    let i = order(plan(&a, &c, &s, &market(), &b, NOW).unwrap());
    assert_eq!(i.expires_at, NOW + 1);
    b.timestamp_ms = NOW * 1000 + 999;
    assert!(matches!(
        plan(&a, &c, &s, &market(), &b, NOW).unwrap(),
        Plan::Order(_)
    ));
    b.timestamp_ms = NOW * 1000 + 1000;
    assert!(is_skip(plan(&a, &c, &s, &market(), &b, NOW).unwrap()));
}

#[test]
fn daily_loss_blocks_new_risk_but_still_permits_reducing_owned_positions() {
    let c = config();
    let mut s = state(&c);
    let mut a = activity();
    s.daily_realized.insert(utc_day(NOW), d("-10"));
    s.positions.insert(
        a.token_id.clone(),
        p("10", "6", "20", &a.event_slug, &a.condition_id),
    );
    assert!(is_skip(plan(&a, &c, &s, &market(), &book(), NOW).unwrap()));
    a.side = "SELL".into();
    assert!(matches!(
        plan(&a, &c, &s, &market(), &book(), NOW).unwrap(),
        Plan::Order(_)
    ));
    s.halted = Some("unknown exchange status".into());
    assert!(is_skip(plan(&a, &c, &s, &market(), &book(), NOW).unwrap()));
}

#[test]
fn fee_atomic_rounding_is_reserved_without_exceeding_any_cash_cap() {
    let mut c = config();
    c.max_price_slippage = D::ZERO;
    c.max_relative_slippage = D::ZERO;
    let mut s = state(&c);
    let mut a = activity();
    a.size = d("0.02");
    let mut m = market();
    m.min_order_size = d("0.01");
    m.fee_rate = d("0.00005");
    let mut b = book();
    b.asks[0].price = d("0.5");
    let i = order(plan(&a, &c, &s, &m, &b, NOW).unwrap());
    assert_eq!(i.max_cash, d("0.00501"));
    let f = simulate(&i, &b).unwrap();
    assert_eq!(f.fee, D::ZERO);
    assert_eq!(f.cash, d("0.005"));
    apply_fill(&mut s, &i, &f, NOW).unwrap();
    c.max_order_cash = d("0.0050005");
    assert!(is_skip(plan(&a, &c, &state(&c), &m, &b, NOW).unwrap()));
}

#[test]
fn fragmented_fee_rounding_is_bounded_without_misreporting_reserve_as_fee() {
    // At 0.5 with rate 0.05, 100 tiny fills each have raw fee 0.00001002.
    // Their individually rounded 0.00002 fees plus a final 0.00984 share fill
    // total 0.00213, greater than a single aggregate rounded fee of 0.00113.
    let mut c = config();
    c.max_price_slippage = D::ZERO;
    c.max_relative_slippage = D::ZERO;
    let mut s = state(&c);
    let mut a = activity();
    a.size = d("0.18");
    let mut m = market();
    m.min_order_size = d("0.01");
    let mut b = book();
    b.asks[0].price = d("0.5");
    let i = order(plan(&a, &c, &s, &m, &b, NOW).unwrap());
    assert_eq!(i.quantity, d("0.09"));
    let predicted = simulate(&i, &b).unwrap();
    assert_eq!(predicted.fee, d("0.00113"));
    let actual_fragmented_fee = d("0.00213");
    let reserve = fee_reserve(i.quantity, m.fee_rate, m.fee_exponent).unwrap();
    assert_eq!(reserve, d("0.00225"));
    assert!(actual_fragmented_fee > predicted.fee);
    assert!(actual_fragmented_fee <= reserve);
    let mut confirmed = predicted;
    confirmed.fee = actual_fragmented_fee;
    confirmed.cash = d("0.045") + actual_fragmented_fee;
    apply_fill(&mut s, &i, &confirmed, NOW).unwrap();
    assert_eq!(s.positions[&a.token_id].cost, confirmed.cash);
    assert_eq!(
        fee_reserve(D::ZERO, m.fee_rate, m.fee_exponent).unwrap(),
        D::ZERO
    );
    assert!(fee_reserve(d("-0.1"), m.fee_rate, m.fee_exponent).is_err());
}

#[test]
fn existing_token_identity_is_checked_before_a_buy_can_be_submitted() {
    let c = config();
    let a = activity();
    let mut s = state(&c);
    s.positions.insert(
        a.token_id.clone(),
        p("5", "2", "10", "renamed-event", &a.condition_id),
    );
    assert!(plan(&a, &c, &s, &market(), &book(), NOW).is_err());
    s.positions.get_mut(&a.token_id).unwrap().event_slug = a.event_slug.clone();
    s.positions.get_mut(&a.token_id).unwrap().condition_id = "other-condition".into();
    assert!(plan(&a, &c, &s, &market(), &book(), NOW).is_err());
}
