//! Unauthenticated, read-only adapters. All production hosts are fixed here.
//! Missing or contradictory source fields fail closed; no order method exists.
use crate::{
    config::address,
    model::{Activity, Book, Level, Market, dec},
    read_policy::{ReadError, ReadPacing, retry_after, unix_now},
};
use anyhow::{Context, Result, bail, ensure};
use polymarket_client_sdk_v2::types::{DateTime, U256};
use reqwest::{Client, redirect::Policy};
use rust_decimal::Decimal as D;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const DATA: &str = "https://data-api.polymarket.com";
const GAMMA: &str = "https://gamma-api.polymarket.com";
const CLOB: &str = "https://clob.polymarket.com";
const MAX_BODY: usize = 8 * 1024 * 1024;

pub struct PublicClient {
    http: Client,
    pacing: Mutex<ReadPacing>,
    freshness_state: Mutex<Option<Vec<String>>>,
}
struct Received {
    value: Value,
    at: i64,
    elapsed_ms: u64,
}
impl PublicClient {
    pub fn new() -> Result<Self> {
        Ok(Self {
            http: Client::builder()
                .https_only(true)
                .redirect(Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(15))
                .user_agent("bilberry-copybot/0.1 public-data")
                .build()?,
            pacing: Mutex::new(ReadPacing::default()),
            freshness_state: Mutex::new(None),
        })
    }
    fn failure(
        &self,
        endpoint: &'static str,
        host: &'static str,
        started: Instant,
        kind: &'static str,
        status: Option<u16>,
        server_wait: Option<Duration>,
    ) -> anyhow::Error {
        let mut error = ReadError::new(endpoint, kind, json!({}));
        error.http_status = status;
        error.request_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        if status.is_some_and(|s| s == 429 || s >= 500) || matches!(kind, "timeout" | "transport") {
            let jitter = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos() as u64;
            let (attempt, delay) = self.pacing.lock().expect("pacing lock").failed(
                endpoint,
                host,
                Instant::now(),
                server_wait,
                jitter,
            );
            error.retry_after_ms = Some(delay.as_millis().min(u64::MAX as u128) as u64);
            error.consecutive_failures = attempt;
        }
        error.into()
    }
    async fn get(
        &self,
        endpoint: &'static str,
        host: &'static str,
        url: &str,
        query: &[(&str, String)],
    ) -> Result<Received> {
        if let Some(wait) = self
            .pacing
            .lock()
            .expect("pacing lock")
            .remaining(host, Instant::now())
        {
            let mut e = ReadError::new(endpoint, "cooldown", json!({"network_request_sent":false}));
            e.retry_after_ms = Some(wait.as_millis().min(u64::MAX as u128) as u64);
            return Err(e.into());
        }
        let started = Instant::now();
        let mut response = self.http.get(url).query(query).send().await.map_err(|e| {
            self.failure(
                endpoint,
                host,
                started,
                if e.is_timeout() {
                    "timeout"
                } else {
                    "transport"
                },
                None,
                None,
            )
        })?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let wait = retry_after(
                response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()),
                unix_now(),
            );
            return Err(self.failure(
                endpoint,
                host,
                started,
                if status == 429 {
                    "rate_limit"
                } else {
                    "http_error"
                },
                Some(status),
                wait,
            ));
        }
        if let Some(n) = response.content_length() {
            ensure!(
                n <= MAX_BODY as u64,
                ReadError::new(endpoint, "oversized_response", json!({"bytes":n}))
            );
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| {
            self.failure(
                endpoint,
                host,
                started,
                if e.is_timeout() {
                    "timeout"
                } else {
                    "transport"
                },
                None,
                None,
            )
        })? {
            ensure!(
                body.len().saturating_add(chunk.len()) <= MAX_BODY,
                ReadError::new(endpoint, "oversized_response", json!({"limit":MAX_BODY}))
            );
            body.extend_from_slice(&chunk);
        }
        let at = unix_now();
        let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let value = serde_json::from_slice(&body).map_err(|_| {
            ReadError::new(endpoint, "invalid_json", json!({"bytes":body.len()}))
                .with_timing(at, elapsed_ms)
        })?;
        let failures = self.pacing.lock().expect("pacing lock").succeeded(endpoint);
        if failures > 0 {
            eprintln!(
                "{}",
                json!({"event":"public_read_recovered","endpoint":endpoint,"received_at":at,"request_ms":elapsed_ms,"previous_failures":failures})
            );
        }
        Ok(Received {
            value,
            at,
            elapsed_ms,
        })
    }
    pub async fn activity(
        &self,
        wallet: &str,
        start: i64,
        end: i64,
        max_pages: usize,
    ) -> Result<Vec<Activity>> {
        ensure!(
            address(wallet) && start > 0 && end >= start && (1..=1000).contains(&max_pages),
            "invalid activity query"
        );
        let mut pages = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = BTreeSet::new();
        for _ in 0..max_pages {
            // Feed cursors do not bind these filters. Repeat ALL of them on every page.
            let mut query = vec![
                ("user", wallet.to_owned()),
                ("start", start.to_string()),
                ("end", end.to_string()),
                ("sort_by", "TIMESTAMP".into()),
                ("sort_direction", "ASC".into()),
                ("limit", "1000".into()),
                ("exclude_deposits_withdrawals", "false".into()),
            ];
            if let Some(c) = &cursor {
                query.push(("cursor", c.clone()));
            }
            let response = self
                .get("activity", DATA, &format!("{DATA}/v2/activity"), &query)
                .await?;
            let page = response.value;
            cursor = next_cursor(&page).with_context(|| {
                ReadError::new(
                    "activity",
                    "invalid_pagination",
                    json!({"page":pages.len()}),
                )
                .with_timing(response.at, response.elapsed_ms)
            })?;
            pages.push(page);
            match &cursor {
                None => return parse_activity_pages(&pages, wallet, start, end)
                    .with_context(|| ReadError::new("activity", "invalid_activity_batch", json!({"window_start":start,"window_end":end,"pages":pages.len(),"received_at":response.at,"request_ms":response.elapsed_ms})).with_timing(response.at, response.elapsed_ms)),
                Some(c) => ensure!(seen.insert(c.clone()), "activity cursor loop"),
            }
        }
        bail!("activity page limit reached before terminal page; partial batch discarded")
    }
    pub async fn freshness(&self, max_age_secs: i64) -> Result<FreshnessReport> {
        let response = self
            .get("freshness", DATA, &format!("{DATA}/v2/status"), &[])
            .await?;
        let parsed = parse_freshness(&response.value, max_age_secs, response.at);
        let mut previous = self.freshness_state.lock().expect("freshness state lock");
        if let Ok(report) = &parsed {
            let non_gating = report.non_gating_unhealthy(max_age_secs);
            if previous.as_ref() != Some(&non_gating) {
                eprintln!(
                    "{}",
                    json!({"event":"freshness_gate_state","received_at":response.at,"request_ms":response.elapsed_ms,"execution_gate":"open","non_gating_unhealthy":non_gating,"snapshot":freshness_details(&response.value)})
                );
                *previous = Some(non_gating);
            }
        } else {
            *previous = Some(vec!["activity_validation_failed".into()]);
        }
        parsed.with_context(|| ReadError::new("freshness", "freshness_rejected", json!({"received_at":response.at,"request_ms":response.elapsed_ms,"snapshot":freshness_details(&response.value)})).with_timing(response.at, response.elapsed_ms))
    }
    pub async fn market_and_book(&self, source: &Activity) -> Result<(Market, Book)> {
        validate_trade(source)?;
        ensure!(
            !source.event_slug.is_empty()
                && source
                    .event_slug
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "invalid event slug"
        );
        let event = self
            .get(
                "event",
                GAMMA,
                &format!("{GAMMA}/events/slug/{}", source.event_slug),
                &[],
            )
            .await?;
        let book_url = format!("{CLOB}/book");
        let info_url = format!("{CLOB}/clob-markets/{}", source.condition_id);
        let book_query = [("token_id", source.token_id.clone())];
        let (book, info) = tokio::try_join!(
            self.get("book", CLOB, &book_url, &book_query),
            self.get("market_info", CLOB, &info_url, &[])
        )?;
        let (market, mut parsed_book) = parse_market_and_book(source, &event.value, &book.value, &info.value, unix_now())
            .with_context(|| ReadError::new("market_and_book", "invalid_market_data", json!({"source_id":source.id,"book_received_at":book.at,"book_request_ms":book.elapsed_ms,"info_received_at":info.at})))?;
        parsed_book.received_at = book.at;
        Ok((market, parsed_book))
    }
    pub async fn ensure_region(&self) -> Result<()> {
        let response = self
            .get(
                "region",
                "https://polymarket.com",
                "https://polymarket.com/api/geoblock",
                &[],
            )
            .await?;
        parse_region(&response.value)
    }
}

fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .with_context(|| format!("missing {key}"))
}
fn boolean(v: &Value, key: &str) -> Result<bool> {
    v.get(key)
        .and_then(Value::as_bool)
        .with_context(|| format!("missing boolean {key}"))
}
fn integer(v: &Value, key: &str) -> Result<i64> {
    v.get(key)
        .and_then(Value::as_i64)
        .with_context(|| format!("missing integer {key}"))
}
fn decimal(v: &Value, key: &str) -> Result<D> {
    dec(v
        .get(key)
        .with_context(|| format!("missing decimal {key}"))?)
}
fn hex_id(value: &str, digits: usize) -> bool {
    value.len() == digits + 2
        && value.starts_with("0x")
        && value[2..].bytes().all(|b| b.is_ascii_hexdigit())
}
fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}
fn next_cursor(page: &Value) -> Result<Option<String>> {
    let rows = page
        .get("data")
        .and_then(Value::as_array)
        .context("missing activity data array")?;
    ensure!(rows.len() <= 1000, "oversized activity page");
    let p = page.get("pagination").context("missing pagination")?;
    let more = boolean(p, "has_more")?;
    let c = p.get("next_cursor").context("missing next cursor")?;
    let cursor = if c.is_null() {
        None
    } else {
        Some(
            c.as_str()
                .filter(|s| !s.is_empty())
                .context("invalid next cursor")?
                .to_owned(),
        )
    };
    ensure!(more == cursor.is_some(), "inconsistent activity pagination");
    ensure!(!more || !rows.is_empty(), "empty nonterminal activity page");
    Ok(cursor)
}
fn validate_trade(a: &Activity) -> Result<()> {
    ensure!(
        a.kind == "TRADE"
            && address(&a.wallet)
            && hex_id(&a.condition_id, 64)
            && hex_id(&a.transaction_hash, 64),
        "invalid trade identity"
    );
    ensure!(
        a.token_id.bytes().all(|b| b.is_ascii_digit()) && U256::from_str(&a.token_id).is_ok(),
        "invalid token identifier"
    );
    ensure!(
        ["BUY", "SELL"].contains(&a.side.as_str())
            && a.size > D::ZERO
            && a.price > D::ZERO
            && a.price < D::ONE,
        "invalid trade side or amount"
    );
    ensure!(
        matches!(
            a.raw.get("outcome_index").and_then(Value::as_i64),
            Some(0 | 1)
        ),
        "unidentified or unsupported outcome index"
    );
    ensure!(
        a.raw
            .get("is_combo")
            .is_none_or(|v| v == &Value::Bool(false)),
        "combo trade unsupported"
    );
    Ok(())
}

/// Keeps identical economic rows as separate occurrences. A whole timestamp is
/// queried inclusively, making the occurrence suffix stable across overlap windows.
pub fn parse_activity_pages(
    pages: &[Value],
    wallet: &str,
    start: i64,
    end: i64,
) -> Result<Vec<Activity>> {
    ensure!(
        address(wallet) && start > 0 && end >= start && !pages.is_empty(),
        "invalid activity batch"
    );
    let mut result = Vec::new();
    let mut occurrence: BTreeMap<String, usize> = BTreeMap::new();
    let mut cursors = BTreeSet::new();
    let mut previous = start;
    for (index, page) in pages.iter().enumerate() {
        let next = next_cursor(page)?;
        ensure!(
            next.is_some() == (index + 1 < pages.len()),
            "incomplete or overrun activity batch"
        );
        if let Some(c) = next {
            ensure!(cursors.insert(c), "activity cursor loop");
        }
        for (row_index, row) in page["data"]
            .as_array()
            .context("missing activity array")?
            .iter()
            .enumerate()
        {
            let context = || {
                let missing: Vec<_> = [
                    "type",
                    "timestamp",
                    "proxy_wallet",
                    "event_slug",
                    "condition_id",
                    "token_id",
                    "side",
                    "outcome",
                    "outcome_index",
                    "size",
                    "price",
                    "usdc_size",
                    "transaction_hash",
                ]
                .into_iter()
                .filter(|key| row[*key].is_null() || row[*key].as_str().is_some_and(str::is_empty))
                .collect();
                let invalid_numbers: Vec<_> = ["size", "price", "usdc_size"]
                    .into_iter()
                    .filter(|key| dec(&row[*key]).is_err())
                    .collect();
                json!({"page":index,"row":row_index,"fingerprint":crate::model::hash(&row.to_string()),"missing_or_empty_fields":missing,"invalid_decimal_fields":invalid_numbers}).to_string()
            };
            let mut a = Activity::parse(row.clone()).with_context(context)?;
            ensure!(same(&a.wallet, wallet), "foreign wallet in source feed");
            ensure!(
                a.timestamp >= start && a.timestamp <= end && a.timestamp >= previous,
                "activity outside window or ASC order violated"
            );
            previous = a.timestamp;
            if a.kind == "TRADE" {
                validate_trade(&a).with_context(context)?;
            }
            ensure!(!a.kind.is_empty(), "missing activity type");
            let n = occurrence.entry(a.id.clone()).or_default();
            a.id = format!("{}:{}", a.id, *n);
            *n += 1;
            result.push(a);
        }
    }
    Ok(result)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FreshnessReport {
    pub received_at: i64,
    pub computed_at: i64,
    pub reported_snapshot_age: i64,
    pub mechanisms: BTreeMap<String, Option<i64>>,
}
impl FreshnessReport {
    pub fn non_gating_unhealthy(&self, max_age: i64) -> Vec<String> {
        let age = self
            .reported_snapshot_age
            .max(self.received_at.saturating_sub(self.computed_at));
        ["custody_balances", "pnl"]
            .into_iter()
            .filter(|name| {
                self.mechanisms
                    .get(*name)
                    .copied()
                    .flatten()
                    .is_none_or(|n| n < 0 || n.checked_add(age).is_none_or(|total| total > max_age))
            })
            .map(str::to_owned)
            .collect()
    }
    pub fn check_at(&self, max_age: i64, now: i64) -> Result<()> {
        ensure!(max_age > 0 && now > 0, "invalid freshness limit");
        ensure!(
            self.received_at <= now
                && self.computed_at <= now.saturating_add(5)
                && self.reported_snapshot_age >= 0,
            "freshness snapshot future dated or invalid"
        );
        // Re-evaluate after subsequent reads; an initially fresh snapshot can age out.
        let age = self
            .reported_snapshot_age
            .saturating_add(now.saturating_sub(self.received_at))
            .max(now.saturating_sub(self.computed_at).max(0));
        ensure!(age <= max_age, "freshness snapshot too old");
        let feed_age = self
            .mechanisms
            .get("activity_feed")
            .copied()
            .flatten()
            .context("activity_feed freshness unavailable")?;
        ensure!(
            feed_age >= 0 && age.checked_add(feed_age).is_some_and(|n| n <= max_age),
            "activity_feed projection too old"
        );
        Ok(())
    }
}
/// Bounded, non-account status fields for diagnosis; never retain arbitrary bodies.
pub fn freshness_details(value: &Value) -> Value {
    let d = &value["data"];
    let mechanisms: Vec<_> = d["serving"]["mechanisms"].as_array().into_iter().flatten().take(16)
        .filter_map(|m| {
            let name = m["name"].as_str()?;
            ["activity_feed", "custody_balances", "pnl"].contains(&name).then(||
                json!({"name":name,"age_seconds":m["age_seconds"].as_i64(),"blocks_behind":m["blocks_behind"].as_i64()}))
        }).collect();
    json!({"computed_at":d["computed_at"].as_str().filter(|s|s.len()<=40),
        "age_seconds":d["age_seconds"].as_i64(),"aggregate_lag_seconds":d["serving"]["lag_seconds"].as_i64(),
        "mechanisms":mechanisms,"min_synced_block":d["ingestion"]["min_synced_block"].as_i64(),
        "max_synced_block":d["ingestion"]["max_synced_block"].as_i64()})
}
pub fn parse_freshness(value: &Value, max_age: i64, now: i64) -> Result<FreshnessReport> {
    ensure!(max_age > 0 && now > 0, "invalid freshness limit");
    let d = value.get("data").context("missing freshness data")?;
    let computed = DateTime::parse_from_rfc3339(string(d, "computed_at")?)
        .context("invalid computed_at")?
        .timestamp();
    let age = integer(d, "age_seconds")?;
    let serving = d.get("serving").context("missing serving freshness")?;
    let mechanisms = serving
        .get("mechanisms")
        .and_then(Value::as_array)
        .context("missing serving mechanisms")?;
    let mut ages = BTreeMap::new();
    for m in mechanisms {
        let name = string(m, "name")?;
        if !["activity_feed", "custody_balances", "pnl"].contains(&name) {
            continue;
        }
        ensure!(
            ages.insert(name.to_owned(), m["age_seconds"].as_i64())
                .is_none(),
            "duplicate freshness mechanism"
        );
    }
    let ingestion = d.get("ingestion").context("missing ingestion freshness")?;
    ensure!(
        integer(ingestion, "chain_id")? == 137 && integer(ingestion, "cursors")? > 0,
        "wrong chain or missing ingestion cursors"
    );
    string(ingestion, "network")?;
    let lo = integer(ingestion, "min_synced_block")?;
    let hi = integer(ingestion, "max_synced_block")?;
    ensure!(lo > 0 && hi >= lo, "invalid ingestion block range");
    let cursors = ingestion
        .get("lagging")
        .and_then(Value::as_array)
        .context("missing ingestion cursor details")?;
    ensure!(!cursors.is_empty(), "empty ingestion cursor details");
    for cursor in cursors.iter().chain(std::iter::once(
        ingestion
            .get("most_lagged")
            .context("missing most lagged cursor")?,
    )) {
        string(cursor, "source")?;
        let block = integer(cursor, "block")?;
        let behind = integer(cursor, "behind_max")?;
        ensure!(
            block >= lo && block <= hi && behind == hi - block,
            "inconsistent ingestion cursor"
        );
    }
    let report = FreshnessReport {
        received_at: now,
        computed_at: computed,
        reported_snapshot_age: age,
        mechanisms: ages,
    };
    report.check_at(max_age, now)?;
    Ok(report)
}

fn strings(value: &Value) -> Result<Vec<String>> {
    let decoded;
    let value = if let Some(s) = value.as_str() {
        decoded = serde_json::from_str::<Value>(s).context("invalid encoded Gamma array")?;
        &decoded
    } else {
        value
    };
    value
        .as_array()
        .context("missing Gamma array")?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .context("non-string Gamma array item")
        })
        .collect()
}
fn levels(value: &Value, tick: D, reverse: bool) -> Result<Vec<Level>> {
    let mut merged: BTreeMap<D, D> = BTreeMap::new();
    for level in value.as_array().context("missing order book levels")? {
        let p = decimal(level, "price")?;
        let s = decimal(level, "size")?;
        ensure!(
            p > D::ZERO && p < D::ONE && s > D::ZERO && p % tick == D::ZERO,
            "invalid order book level"
        );
        let n = merged.entry(p).or_default();
        *n = n.checked_add(s).context("order book size overflow")?;
    }
    let mut rows: Vec<_> = merged
        .into_iter()
        .map(|(price, size)| Level { price, size })
        .collect();
    if reverse {
        rows.reverse();
    }
    Ok(rows)
}

pub fn parse_market_and_book(
    a: &Activity,
    event: &Value,
    book: &Value,
    info: &Value,
    now: i64,
) -> Result<(Market, Book)> {
    validate_trade(a)?;
    ensure!(
        now > 0
            && string(event, "slug")? == a.event_slug
            && boolean(event, "active")?
            && !boolean(event, "closed")?,
        "event identity or tradability mismatch"
    );
    let contracts = event
        .get("markets")
        .and_then(Value::as_array)
        .context("event markets unavailable")?;
    let matches: Vec<_> = contracts
        .iter()
        .filter(|m| {
            m.get("conditionId")
                .and_then(Value::as_str)
                .is_some_and(|c| same(c, &a.condition_id))
        })
        .collect();
    ensure!(
        matches.len() == 1,
        "condition must appear exactly once in event"
    );
    let g = matches[0];
    ensure!(
        boolean(g, "active")?
            && !boolean(g, "closed")?
            && !boolean(g, "archived")?
            && boolean(g, "acceptingOrders")?
            && boolean(g, "enableOrderBook")?,
        "market not accepting orders"
    );
    let tokens = strings(&g["clobTokenIds"])?;
    let outcomes = strings(&g["outcomes"])?;
    ensure!(
        tokens.len() == 2 && outcomes.len() == 2 && tokens[0] != tokens[1],
        "nonbinary or ambiguous token mapping"
    );
    let outcome_index = a.raw["outcome_index"]
        .as_u64()
        .context("missing outcome index")? as usize;
    ensure!(
        tokens[outcome_index] == a.token_id && same(&outcomes[outcome_index], &a.outcome),
        "Gamma token/outcome identity mismatch"
    );
    let tick = decimal(g, "orderPriceMinTickSize")?;
    let min = decimal(g, "orderMinSize")?;
    ensure!(
        [D::new(1, 1), D::new(1, 2), D::new(1, 3), D::new(1, 4)].contains(&tick) && min > D::ZERO,
        "unsupported tick or minimum size"
    );
    let neg = boolean(g, "negRisk")?;
    ensure!(
        boolean(event, "negRisk")? == neg,
        "event negative-risk mismatch"
    );
    ensure!(
        same(string(book, "market")?, &a.condition_id) && string(book, "asset_id")? == a.token_id,
        "order book identity mismatch"
    );
    ensure!(
        decimal(book, "tick_size")? == tick
            && decimal(book, "min_order_size")? == min
            && boolean(book, "neg_risk")? == neg,
        "order book market parameters disagree"
    );
    ensure!(
        same(string(info, "c")?, &a.condition_id)
            && decimal(info, "mts")? == tick
            && decimal(info, "mos")? == min
            && boolean(info, "nr")? == neg,
        "CLOB market parameters disagree"
    );
    let info_tokens = info
        .get("t")
        .and_then(Value::as_array)
        .context("missing CLOB tokens")?;
    ensure!(info_tokens.len() == 2, "invalid CLOB token mapping");
    for (token, outcome) in tokens.iter().zip(&outcomes) {
        let mapped = info_tokens
            .iter()
            .filter(|t| {
                t.get("t").and_then(Value::as_str) == Some(token.as_str())
                    && t.get("o")
                        .and_then(Value::as_str)
                        .is_some_and(|o| same(o, outcome))
            })
            .count();
        ensure!(mapped == 1, "CLOB token/outcome mapping disagrees");
    }
    let fd = info.get("fd").context("missing fee details")?;
    let rate = decimal(fd, "r")?;
    let exponent = u32::try_from(integer(fd, "e")?).context("invalid fee exponent")?;
    ensure!(
        rate >= D::ZERO && rate <= D::ONE && exponent <= 8 && (rate == D::ZERO || exponent > 0),
        "unsupported fee curve"
    );
    ensure!(
        boolean(fd, "to")?,
        "non-taker-only fee schedule unsupported"
    );
    let ts = book.get("timestamp").context("missing book timestamp")?;
    let timestamp_ms = if let Some(s) = ts.as_str() {
        s.parse::<i64>().context("invalid book timestamp")?
    } else {
        ts.as_i64().context("invalid book timestamp")?
    };
    ensure!(
        timestamp_ms > 0 && timestamp_ms <= now.checked_mul(1000).context("clock overflow")? + 5000,
        "future or invalid book timestamp"
    );
    let bids = levels(&book["bids"], tick, true)?;
    let asks = levels(&book["asks"], tick, false)?;
    if let (Some(b), Some(s)) = (bids.first(), asks.first()) {
        ensure!(b.price < s.price, "crossed order book");
    }
    Ok((
        Market {
            condition_id: a.condition_id.clone(),
            event_slug: a.event_slug.clone(),
            token_id: a.token_id.clone(),
            outcome: a.outcome.clone(),
            accepting_orders: true,
            closed: false,
            neg_risk: neg,
            tick_size: tick,
            min_order_size: min,
            fee_rate: rate,
            fee_exponent: exponent,
        },
        Book {
            timestamp_ms,
            received_at: now,
            bids,
            asks,
        },
    ))
}

/// Country policy is deliberately more restrictive than a bare `blocked=false`:
/// close-only jurisdictions cannot open copied positions. No proxy fallback.
pub fn parse_region(v: &Value) -> Result<()> {
    ensure!(!boolean(v, "blocked")?, "requesting location is blocked");
    let country = string(v, "country")?;
    let known = "AD AE AF AG AI AL AM AO AQ AR AS AT AU AW AX AZ BA BB BD BE BF BG BH BI BJ BL BM BN BO BQ BR BS BT BV BW BY BZ CA CC CD CF CG CH CI CK CL CM CN CO CR CU CV CW CX CY CZ DE DJ DK DM DO DZ EC EE EG EH ER ES ET FI FJ FK FM FO FR GA GB GD GE GF GG GH GI GL GM GN GP GQ GR GS GT GU GW GY HK HM HN HR HT HU ID IE IL IM IN IO IQ IR IS IT JE JM JO JP KE KG KH KI KM KN KP KR KW KY KZ LA LB LC LI LK LR LS LT LU LV LY MA MC MD ME MF MG MH MK ML MM MN MO MP MQ MR MS MT MU MV MW MX MY MZ NA NC NE NF NG NI NL NO NP NR NU NZ OM PA PE PF PG PH PK PL PM PN PR PS PT PW PY QA RE RO RS RU RW SA SB SC SD SE SG SH SI SJ SK SL SM SN SO SR SS ST SV SX SY SZ TC TD TF TG TH TJ TK TL TM TN TO TR TT TV TW TZ UA UG UM US UY UZ VA VC VE VG VI VN VU WF WS YE YT ZA ZM ZW";
    ensure!(
        known.split_whitespace().any(|c| c == country),
        "unknown geographic country result"
    );
    let restricted = [
        "IR", "SY", "CU", "KP", "AU", "BY", "BE", "BI", "BR", "CF", "CD", "ET", "FR", "DE", "IQ",
        "IT", "LB", "LY", "MM", "NZ", "NI", "PL", "RU", "SG", "SO", "SK", "SS", "SD", "TW", "TH",
        "GB", "US", "UM", "VE", "YE", "ZW",
    ];
    ensure!(
        !restricted.contains(&country),
        "location permits no new orders under current policy"
    );
    for k in ["close_only", "closeOnly"] {
        if let Some(x) = v.get(k) {
            ensure!(
                x.as_bool() == Some(false),
                "close-only or unknown geographic status"
            );
        }
    }
    if country == "CA" {
        let region = string(v, "region")?
            .strip_prefix("CA-")
            .unwrap_or(string(v, "region")?);
        ensure!(
            ["MB", "NB", "NL", "NS", "NT", "NU", "PE", "SK", "YT"].contains(&region),
            "Canadian region restricted or unknown"
        );
    }
    if country == "UA" {
        let region = string(v, "region")?
            .strip_prefix("UA-")
            .unwrap_or(string(v, "region")?);
        ensure!(
            [
                "05", "07", "12", "18", "21", "23", "26", "30", "32", "35", "40", "46", "48", "51",
                "53", "56", "59", "61", "63", "65", "68", "71", "74", "77"
            ]
            .contains(&region),
            "Ukrainian region restricted or unknown"
        );
    }
    Ok(())
}

#[cfg(test)]
mod read_tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };

    #[tokio::test]
    async fn http_rate_limit_suppresses_following_host_request_and_redacts_query_and_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://{}/private-query-marker",
            listener.local_addr().unwrap()
        );
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = [0; 4096];
            assert!(stream.read(&mut request).unwrap() > 0);
            stream.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 180\r\nContent-Length: 19\r\nConnection: close\r\n\r\nprivate-body-marker").unwrap();
            listener
        });
        let api = PublicClient {
            http: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
            pacing: Mutex::new(ReadPacing::default()),
            freshness_state: Mutex::new(None),
        };
        let error = api
            .get(
                "activity",
                "local-test",
                &url,
                &[("user", "private-wallet-marker".into())],
            )
            .await
            .err()
            .unwrap();
        let details = error.downcast_ref::<ReadError>().unwrap();
        assert_eq!(details.kind, "rate_limit");
        assert_eq!(details.http_status, Some(429));
        assert_eq!(details.retry_after_ms, Some(180_000));
        assert_eq!(details.consecutive_failures, 1);
        let printed = format!("{error:#}");
        for forbidden in [
            "private-query-marker",
            "private-wallet-marker",
            "private-body-marker",
            "127.0.0.1",
        ] {
            assert!(!printed.contains(forbidden));
        }
        let second = api
            .get("freshness", "local-test", &url, &[])
            .await
            .err()
            .unwrap();
        assert_eq!(second.downcast_ref::<ReadError>().unwrap().kind, "cooldown");
        let listener = server.join().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().err().unwrap().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}
