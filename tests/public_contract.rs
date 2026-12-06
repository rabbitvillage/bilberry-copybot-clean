use bilberry_copybot::{
    model::Activity,
    public::{parse_activity_pages, parse_freshness, parse_market_and_book, parse_region},
};
use serde_json::{Value, json};

const WALLET: &str = "0x1111111111111111111111111111111111111111";
const CONDITION: &str = "0x2222222222222222222222222222222222222222222222222222222222222222";
const TX: &str = "0x3333333333333333333333333333333333333333333333333333333333333333";
const NOW: i64 = 1_700_000_000;
fn trade() -> Value {
    json!({"type":"TRADE","proxy_wallet":WALLET,"timestamp":NOW,"condition_id":CONDITION,"token_id":"12345","side":"BUY","outcome":"No","outcome_index":1,"size":"10.500001","price":"0.4","usdc_size":"4.2","transaction_hash":TX,"event_slug":"weather-city-day"})
}
fn page(rows: Vec<Value>, cursor: Option<&str>) -> Value {
    json!({"data":rows,"pagination":{"has_more":cursor.is_some(),"next_cursor":cursor,"limit":1000,"offset":0}})
}
fn market_fixture() -> (Activity, Value, Value, Value) {
    let a = Activity::parse(trade()).unwrap();
    let event = json!({"slug":"weather-city-day","active":true,"closed":false,"negRisk":true,"markets":[{"conditionId":CONDITION,"active":true,"closed":false,"archived":false,"acceptingOrders":true,"enableOrderBook":true,"clobTokenIds":"[\"67890\",\"12345\"]","outcomes":"[\"Yes\",\"No\"]","orderPriceMinTickSize":0.01,"orderMinSize":5,"negRisk":true}]});
    let book = json!({"market":CONDITION,"asset_id":"12345","timestamp":(NOW*1000).to_string(),"tick_size":"0.01","min_order_size":"5","neg_risk":true,"bids":[{"price":"0.37","size":"5"},{"price":"0.39","size":"8"}],"asks":[{"price":"0.44","size":"10"},{"price":"0.42","size":"12"}]});
    let info = json!({"c":CONDITION,"t":[{"t":"67890","o":"Yes"},{"t":"12345","o":"No"}],"mts":0.01,"mos":5,"nr":true,"fd":{"r":0.05,"e":1,"to":true}});
    (a, event, book, info)
}
fn freshness() -> Value {
    json!({"data":{"computed_at":"2023-11-14T22:13:20Z","age_seconds":0,"serving":{"lag_seconds":2,"worst":"activity_feed","mechanisms":[{"name":"activity_feed","age_seconds":2},{"name":"custody_balances","age_seconds":1},{"name":"pnl","age_seconds":1}]},"ingestion":{"chain_id":137,"network":"polygon","cursors":3,"min_synced_block":100,"max_synced_block":101,"lagging":[{"source":"ctf_event","block":100,"behind_max":1}],"most_lagged":{"source":"ctf_event","block":100,"behind_max":1}}}})
}

#[test]
fn overlapping_windows_preserve_multiple_identical_fills_without_double_counting() {
    let row = trade();
    let first = vec![
        page(vec![row.clone()], Some("page-two")),
        page(vec![row.clone()], None),
    ];
    let second = vec![page(vec![row.clone(), row], None)];
    let a = parse_activity_pages(&first, WALLET, NOW - 5, NOW + 1).unwrap();
    let b = parse_activity_pages(&second, WALLET, NOW, NOW + 2).unwrap();
    assert_eq!(a.len(), 2);
    assert_ne!(a[0].id, a[1].id);
    assert_eq!(
        a.iter().map(|r| &r.id).collect::<Vec<_>>(),
        b.iter().map(|r| &r.id).collect::<Vec<_>>()
    );
}
#[test]
fn incomplete_or_contradictory_pagination_never_yields_partial_data() {
    assert!(parse_activity_pages(&[page(vec![trade()], Some("more"))], WALLET, NOW, NOW).is_err());
    let mut p = page(vec![trade()], None);
    p["pagination"]["has_more"] = json!(true);
    assert!(parse_activity_pages(&[p], WALLET, NOW, NOW).is_err());
    let repeated = vec![
        page(vec![trade()], Some("same")),
        page(vec![trade()], Some("same")),
        page(vec![trade()], None),
    ];
    assert!(parse_activity_pages(&repeated, WALLET, NOW, NOW).is_err());
}
#[test]
fn foreign_wallet_reordered_time_and_unidentified_outcome_are_rejected() {
    let mut foreign = trade();
    foreign["proxy_wallet"] = json!("0x9999999999999999999999999999999999999999");
    assert!(parse_activity_pages(&[page(vec![foreign], None)], WALLET, NOW, NOW).is_err());
    let mut old = trade();
    old["timestamp"] = json!(NOW - 1);
    assert!(parse_activity_pages(&[page(vec![trade(), old], None)], WALLET, NOW - 2, NOW).is_err());
    let mut unknown = trade();
    unknown["outcome_index"] = json!(999);
    assert!(parse_activity_pages(&[page(vec![unknown], None)], WALLET, NOW, NOW).is_err());
    let mut combo = trade();
    combo["is_combo"] = json!(true);
    assert!(parse_activity_pages(&[page(vec![combo], None)], WALLET, NOW, NOW).is_err());
}
#[test]
fn book_is_matched_to_its_event_and_sorted_for_executable_depth() {
    let (a, e, b, i) = market_fixture();
    let (market, book) = parse_market_and_book(&a, &e, &b, &i, NOW).unwrap();
    assert_eq!(market.fee_rate.to_string(), "0.05");
    assert_eq!(book.bids[0].price.to_string(), "0.39");
    assert_eq!(book.asks[0].price.to_string(), "0.42");
    assert_eq!(market.event_slug, a.event_slug);
}
#[test]
fn token_side_mismatch_closed_market_and_stale_parameters_are_rejected() {
    let (a, mut e, b, i) = market_fixture();
    e["markets"][0]["outcomes"] = json!("[\"No\",\"Yes\"]");
    assert!(parse_market_and_book(&a, &e, &b, &i, NOW).is_err());
    let (a, mut e, b, i) = market_fixture();
    e["markets"][0]["acceptingOrders"] = json!(false);
    assert!(parse_market_and_book(&a, &e, &b, &i, NOW).is_err());
    let (a, e, mut b, i) = market_fixture();
    b["tick_size"] = json!("0.001");
    assert!(parse_market_and_book(&a, &e, &b, &i, NOW).is_err());
    let (a, e, mut b, i) = market_fixture();
    b["asset_id"] = json!("67890");
    assert!(parse_market_and_book(&a, &e, &b, &i, NOW).is_err());
}
#[test]
fn fees_must_be_explicit_and_book_cannot_be_crossed_or_future_dated() {
    let (a, e, b, mut i) = market_fixture();
    i["fd"].as_object_mut().unwrap().remove("r");
    assert!(parse_market_and_book(&a, &e, &b, &i, NOW).is_err());
    let (a, e, mut b, i) = market_fixture();
    b["bids"][0]["price"] = json!("0.50");
    assert!(parse_market_and_book(&a, &e, &b, &i, NOW).is_err());
    let (a, e, mut b, i) = market_fixture();
    b["timestamp"] = json!((NOW + 100) * 1000);
    assert!(parse_market_and_book(&a, &e, &b, &i, NOW).is_err());
}
#[test]
fn freshness_requires_both_serving_and_ingestion_not_just_recent_block() {
    assert!(parse_freshness(&freshness(), 30, NOW).is_ok());
    let mut f = freshness();
    f["data"]["serving"]["mechanisms"][0]["age_seconds"] = Value::Null;
    assert!(parse_freshness(&f, 30, NOW).is_err());
    let mut f = freshness();
    f["data"]["serving"]["mechanisms"][0]["age_seconds"] = json!(31);
    assert!(parse_freshness(&f, 30, NOW).is_err());
    assert!(parse_freshness(&freshness(), 30, NOW + 60).is_err());
    let mut f = freshness();
    f["data"]["ingestion"]["chain_id"] = json!(80002);
    assert!(parse_freshness(&f, 30, NOW).is_err());
    let mut f = freshness();
    f["data"]["ingestion"]["most_lagged"] = Value::Null;
    assert!(parse_freshness(&f, 30, NOW).is_err());
}
#[test]
fn us_close_only_cannot_open_even_when_simple_geoblock_flag_is_false() {
    assert!(parse_region(&json!({"blocked":false,"country":"US","region":"NY"})).is_err());
    assert!(parse_region(&json!({"blocked":false,"country":"CA","region":"ON"})).is_err());
    assert!(parse_region(&json!({"blocked":false,"country":"CA","region":"MB"})).is_ok());
    assert!(parse_region(&json!({"blocked":false,"country":"JP","region":"13"})).is_ok());
    assert!(parse_region(&json!({"blocked":false,"country":"ZZ"})).is_err());
    assert!(parse_region(&json!({"blocked":false,"country":"JP","close_only":true})).is_err());
    assert!(parse_region(&json!({"country":"JP"})).is_err());
}

#[test]
fn snapshot_age_adds_to_projection_lag() {
    let mut f = freshness();
    f["data"]["age_seconds"] = json!(20);
    f["data"]["serving"]["lag_seconds"] = json!(20);
    f["data"]["serving"]["mechanisms"][0]["age_seconds"] = json!(20);
    assert!(parse_freshness(&f, 30, NOW + 20).is_err());
}

#[test]
fn response_receipt_clock_accepts_new_snapshots_but_not_expired_ones() {
    let mut f = freshness();
    f["data"]["computed_at"] = json!("2023-11-14T22:13:26Z");
    assert!(parse_freshness(&f, 30, NOW).is_err());
    let report = parse_freshness(&f, 30, NOW + 8).unwrap();
    assert_eq!(report.received_at, NOW + 8);
    assert!(report.check_at(30, NOW + 35).is_err());
    assert!(parse_freshness(&f, 30, NOW + 40).is_err());
}

#[test]
fn unrelated_projection_lag_is_diagnostic_while_activity_and_ingestion_still_gate() {
    let mut f = freshness();
    f["data"]["serving"]["lag_seconds"] = Value::Null;
    f["data"]["serving"]["mechanisms"][1]["age_seconds"] = Value::Null;
    f["data"]["serving"]["mechanisms"][2]["age_seconds"] = json!(9999);
    let report = parse_freshness(&f, 30, NOW).unwrap();
    assert_eq!(
        report.non_gating_unhealthy(30),
        vec!["custody_balances", "pnl"]
    );
    f["data"]["serving"]["mechanisms"][0]["age_seconds"] = json!(-1);
    assert!(parse_freshness(&f, 30, NOW).is_err());
    f["data"]["serving"]["mechanisms"][0]["age_seconds"] = json!(2);
    f["data"]["ingestion"]["lagging"][0]["behind_max"] = json!(0);
    assert!(parse_freshness(&f, 30, NOW).is_err());
}

#[test]
fn rejected_activity_diagnostics_identify_fields_without_echoing_source_values() {
    let mut row = trade();
    row.as_object_mut().unwrap().remove("event_slug");
    row["price"] = json!("sensitive-invalid-number");
    let error = parse_activity_pages(&[page(vec![row], None)], WALLET, NOW, NOW).unwrap_err();
    let diagnostic = format!("{error:#}");
    assert!(diagnostic.contains("event_slug"));
    assert!(diagnostic.contains("invalid_decimal_fields"));
    assert!(diagnostic.contains("price"));
    assert!(!diagnostic.contains(WALLET));
    assert!(!diagnostic.contains("sensitive-invalid-number"));
}
