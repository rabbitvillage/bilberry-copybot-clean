use bilberry_copybot::{
    model::{Mode, Record, State},
    public::parse_activity_pages,
    source::{recover_dry_source, verify_snapshot},
    store::validate,
};
use rust_decimal::Decimal as D;
use serde_json::{Value, json};
const NOW: i64 = 1_700_000_000;
const WALLET: &str = "0x1111111111111111111111111111111111111111";
fn row(outcome: &str) -> Value {
    json!({"proxy_wallet":WALLET,"timestamp":NOW-11,"condition_id":format!("0x{}","2".repeat(64)),"transaction_hash":format!("0x{}","3".repeat(64)),"type":"REDEEM","token_id":"","side":"","outcome":outcome,"size":42.8,"price":0.0,"usdc_size":42.8})
}
fn parse(rows: Vec<Value>) -> Vec<bilberry_copybot::model::Activity> {
    parse_activity_pages(
        &[json!({"data":rows,"pagination":{"has_more":false,"next_cursor":null}})],
        WALLET,
        NOW - 300,
        NOW + 60,
    )
    .unwrap()
}
fn ledger(rows: Vec<Value>) -> State {
    let mut s = State::new(
        Mode::DryRun,
        WALLET.into(),
        "unchanged".into(),
        D::from(1000),
        NOW - 400,
    );
    s.watermark = NOW;
    for a in parse(rows) {
        s.records.insert(
            a.id.clone(),
            Record {
                source: a,
                status: "observed".into(),
                reason: "record_only".into(),
                intent: None,
                fill: None,
                order_id: None,
                trade_ids: vec![],
                signed_request_fingerprint: None,
                live_evidence: None,
                realized: D::ZERO,
                observed_at: NOW,
            },
        );
    }
    s
}
#[test]
fn redeem_label_enrichment_preserves_records_and_deduplicates_after_restart() {
    let mut s = ledger(vec![row("")]);
    let before = serde_json::to_value(&s.records).unwrap();
    let incoming = parse(vec![row("No")]);
    assert_ne!(incoming[0].id, *s.records.keys().next().unwrap());
    let verified = verify_snapshot(&s, incoming.clone(), NOW - 300, NOW + 3, NOW + 3).unwrap();
    assert_eq!(verified.annotations.len(), 1);
    assert!(s.records.contains_key(&verified.rows[0].id));
    s.source_annotations.extend(verified.annotations);
    validate(&s).unwrap();
    let restarted: State = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
    let repeated = verify_snapshot(&restarted, incoming, NOW - 299, NOW + 6, NOW + 6).unwrap();
    assert!(repeated.annotations.is_empty());
    assert_eq!(before, serde_json::to_value(&restarted.records).unwrap());
    assert_eq!(restarted.cash, D::from(1000));
    assert!(restarted.positions.is_empty());
}
#[test]
fn multiplicity_is_preserved_and_a_missing_duplicate_still_blocks() {
    let s = ledger(vec![row(""), row("")]);
    let both = verify_snapshot(
        &s,
        parse(vec![row("No"), row("No")]),
        NOW - 300,
        NOW + 3,
        NOW + 3,
    )
    .unwrap();
    assert_eq!(both.annotations.len(), 2);
    assert_ne!(both.rows[0].id, both.rows[1].id);
    assert!(both.rows.iter().all(|r| s.records.contains_key(&r.id)));
    assert!(verify_snapshot(&s, parse(vec![row("No")]), NOW - 300, NOW + 3, NOW + 3).is_err());
}
#[test]
fn exact_matches_are_reserved_before_metadata_replacements() {
    let s = ledger(vec![row(""), row("No")]);
    let both = verify_snapshot(
        &s,
        parse(vec![row("No"), row("No")]),
        NOW - 300,
        NOW + 3,
        NOW + 3,
    )
    .unwrap();
    assert_eq!(both.annotations.len(), 1);
    assert!(both.rows.iter().all(|r| s.records.contains_key(&r.id)));
    assert!(verify_snapshot(&s, parse(vec![row("No")]), NOW - 300, NOW + 3, NOW + 3).is_err());
}
#[test]
fn economic_changes_or_missing_rows_block_without_changing_state() {
    let s = ledger(vec![row("")]);
    let before = serde_json::to_value(&s).unwrap();
    for (field, value) in [
        ("size", json!(43)),
        ("usdc_size", json!(43)),
        ("price", json!(0.1)),
        ("timestamp", json!(NOW - 10)),
        ("condition_id", json!(format!("0x{}", "4".repeat(64)))),
        ("transaction_hash", json!(format!("0x{}", "4".repeat(64)))),
        ("token_id", json!("123")),
        ("type", json!("MERGE")),
        ("side", json!("SELL")),
    ] {
        let mut changed = row("No");
        changed[field] = value;
        assert!(
            verify_snapshot(&s, parse(vec![changed]), NOW - 300, NOW + 3, NOW + 3).is_err(),
            "{field}"
        );
    }
    assert!(verify_snapshot(&s, vec![], NOW - 300, NOW + 3, NOW + 3).is_err());
    assert_eq!(before, serde_json::to_value(&s).unwrap());
}
#[test]
fn trade_outcome_changes_are_never_treated_as_record_only_enrichment() {
    let mut trade = row("Yes");
    trade["type"] = json!("TRADE");
    trade["side"] = json!("BUY");
    trade["token_id"] = json!("123");
    trade["price"] = json!(0.5);
    trade["event_slug"] = json!("test-weather");
    trade["outcome_index"] = json!(0);
    let mut s = ledger(vec![trade.clone()]);
    s.records.values_mut().next().unwrap().status = "skipped".into();
    trade["outcome"] = json!("No");
    trade["outcome_index"] = json!(1);
    assert!(verify_snapshot(&s, parse(vec![trade]), NOW - 300, NOW + 3, NOW + 3).is_err());
}
#[test]
fn recovery_preserves_ledger_cash_and_watermark_without_consuming_new_rows() {
    let mut s = ledger(vec![row("")]);
    s.halted = Some("source_history_changed".into());
    let before = serde_json::to_value(&s).unwrap();
    let mut fresh = row("Yes");
    fresh["timestamp"] = json!(NOW + 1);
    let recovered = recover_dry_source(&s, parse(vec![row("No"), fresh]), 300, NOW + 3).unwrap();
    assert!(recovered.halted.is_none());
    assert_eq!(recovered.source_annotations.len(), 1);
    let mut comparable = recovered;
    comparable.halted = s.halted.clone();
    comparable.source_annotations.clear();
    assert_eq!(before, serde_json::to_value(comparable).unwrap());
    assert_eq!(before, serde_json::to_value(&s).unwrap());
}
#[test]
fn recovery_refuses_live_other_halts_changed_economics_or_incomplete_windows() {
    let mut s = ledger(vec![row("")]);
    s.halted = Some("source_history_changed".into());
    assert!(recover_dry_source(&s, vec![], 300, NOW + 3).is_err());
    assert!(recover_dry_source(&s, parse(vec![row("No")]), 300, NOW - 1).is_err());
    let mut changed = row("No");
    changed["usdc_size"] = json!(100);
    assert!(recover_dry_source(&s, parse(vec![changed]), 300, NOW + 3).is_err());
    s.mode = Mode::Live;
    assert!(recover_dry_source(&s, parse(vec![row("No")]), 300, NOW + 3).is_err());
    s.mode = Mode::DryRun;
    s.halted = Some("execution_submission_unknown".into());
    assert!(recover_dry_source(&s, parse(vec![row("No")]), 300, NOW + 3).is_err());
}
#[test]
fn partial_reconciliation_and_forged_economic_annotations_are_not_saved() {
    let mut second = row("");
    second["timestamp"] = json!(NOW - 10);
    let mut s = ledger(vec![row(""), second]);
    let before = serde_json::to_value(&s).unwrap();
    assert!(verify_snapshot(&s, parse(vec![row("No")]), NOW - 300, NOW + 3, NOW + 3).is_err());
    assert_eq!(before, serde_json::to_value(&s).unwrap());
    let one = ledger(vec![row("")]);
    let mut verified =
        verify_snapshot(&one, parse(vec![row("No")]), NOW - 300, NOW + 3, NOW + 3).unwrap();
    verified.annotations[0].replacement.cash = D::from(500);
    s.source_annotations = verified.annotations;
    assert!(validate(&s).is_err());
}
#[test]
fn old_ledgers_without_annotations_remain_readable() {
    let mut value = serde_json::to_value(ledger(vec![row("")])).unwrap();
    value.as_object_mut().unwrap().remove("source_annotations");
    let old: State = serde_json::from_value(value).unwrap();
    assert!(old.source_annotations.is_empty());
    validate(&old).unwrap();
}
