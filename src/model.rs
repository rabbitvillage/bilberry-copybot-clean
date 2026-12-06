use anyhow::{Context, Result, bail};
use rust_decimal::Decimal as D;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    DryRun,
    Live,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Activity {
    pub id: String,
    pub timestamp: i64,
    pub wallet: String,
    pub event_slug: String,
    pub condition_id: String,
    pub token_id: String,
    pub kind: String,
    pub side: String,
    pub outcome: String,
    pub size: D,
    pub price: D,
    pub cash: D,
    pub transaction_hash: String,
    pub raw: Value,
}
pub fn dec(v: &Value) -> Result<D> {
    v.as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| v.to_string())
        .parse()
        .context("invalid decimal field")
}
pub fn hash(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))
}
impl Activity {
    /// Lifecycle outcome labels can be enriched after the on-chain event arrives.
    /// Only these record-only actions may match without their display label.
    pub fn same_lifecycle_economics(&self, other: &Self) -> bool {
        matches!(self.kind.as_str(), "MERGE" | "SPLIT" | "REDEEM")
            && self.kind == other.kind
            && self.wallet == other.wallet
            && self.timestamp == other.timestamp
            && !self.transaction_hash.is_empty()
            && self.transaction_hash == other.transaction_hash
            && !self.condition_id.is_empty()
            && self.condition_id == other.condition_id
            && self.token_id == other.token_id
            && self.side == other.side
            && self.size == other.size
            && self.price == other.price
            && self.cash == other.cash
    }

    pub fn parse(v: Value) -> Result<Self> {
        let string = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let kind = string("type");
        let timestamp = v["timestamp"]
            .as_i64()
            .context("missing activity timestamp")?;
        let size = dec(&v["size"])?;
        let price = dec(&v["price"])?;
        let cash = dec(&v["usdc_size"])?;
        if size < D::ZERO || price < D::ZERO || price > D::ONE || cash < D::ZERO {
            bail!("invalid activity amount")
        }
        let fingerprint = serde_json::json!([
            string("proxy_wallet").to_lowercase(),
            timestamp,
            string("condition_id"),
            kind,
            string("token_id"),
            string("side"),
            string("outcome"),
            size.normalize().to_string(),
            price.normalize().to_string(),
            cash.normalize().to_string(),
            string("transaction_hash")
        ]);
        let a = Self {
            id: hash(&fingerprint.to_string()),
            timestamp,
            wallet: string("proxy_wallet").to_lowercase(),
            event_slug: string("event_slug"),
            condition_id: string("condition_id"),
            token_id: string("token_id"),
            kind,
            side: string("side"),
            outcome: string("outcome"),
            size,
            price,
            cash,
            transaction_hash: string("transaction_hash"),
            raw: v,
        };
        if a.kind == "TRADE"
            && (a.event_slug.is_empty()
                || a.condition_id.is_empty()
                || a.token_id.is_empty()
                || a.transaction_hash.is_empty()
                || !["BUY", "SELL"].contains(&a.side.as_str())
                || a.size <= D::ZERO
                || a.price <= D::ZERO)
        {
            bail!("incomplete trade identity")
        }
        Ok(a)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Level {
    pub price: D,
    pub size: D,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Market {
    pub condition_id: String,
    pub event_slug: String,
    pub token_id: String,
    pub outcome: String,
    pub accepting_orders: bool,
    pub closed: bool,
    pub neg_risk: bool,
    pub tick_size: D,
    pub min_order_size: D,
    pub fee_rate: D,
    pub fee_exponent: u32,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Book {
    pub timestamp_ms: i64,
    pub received_at: i64,
    pub bids: Vec<Level>,
    pub asks: Vec<Level>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OrderIntent {
    pub id: String,
    pub source_id: String,
    pub event_slug: String,
    pub condition_id: String,
    pub token_id: String,
    pub side: String,
    pub quantity: D,
    pub limit_price: D,
    pub max_cash: D,
    pub fee_rate: D,
    pub fee_exponent: u32,
    pub tick_size: D,
    pub neg_risk: bool,
    pub source_size: D,
    pub created_at: i64,
    pub expires_at: i64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Fill {
    pub order_id: String,
    pub quantity: D,
    pub cash: D,
    pub fee: D,
    pub confirmed: bool,
    pub simulation: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Position {
    pub event_slug: String,
    pub condition_id: String,
    pub quantity: D,
    pub cost: D,
    pub source_units: D,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    pub source: Activity,
    pub status: String,
    pub reason: String,
    pub intent: Option<OrderIntent>,
    pub fill: Option<Fill>,
    pub order_id: Option<String>,
    pub trade_ids: Vec<String>,
    pub signed_request_fingerprint: Option<String>,
    pub live_evidence: Option<Value>,
    pub realized: D,
    pub observed_at: i64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SourceAnnotation {
    pub source_id: String,
    pub observed_at: i64,
    pub replacement: Activity,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueuedSource {
    pub source: Activity,
    pub observed_at: i64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct State {
    pub version: u32,
    pub mode: Mode,
    pub source_wallet: String,
    pub config_fingerprint: String,
    pub follower_identity: Option<String>,
    pub started_at: i64,
    pub watermark: i64,
    pub cash: D,
    pub initial_cash: D,
    pub reserved_cash: D,
    pub halted: Option<String>,
    pub positions: BTreeMap<String, Position>,
    pub records: BTreeMap<String, Record>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_annotations: Vec<SourceAnnotation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_queue: Vec<QueuedSource>,
    pub daily_spend: BTreeMap<String, D>,
    pub daily_realized: BTreeMap<String, D>,
}
impl State {
    pub fn new(mode: Mode, wallet: String, fingerprint: String, cash: D, now: i64) -> Self {
        Self {
            version: 1,
            mode,
            source_wallet: wallet,
            config_fingerprint: fingerprint,
            follower_identity: None,
            started_at: now,
            watermark: now,
            cash,
            initial_cash: cash,
            reserved_cash: D::ZERO,
            halted: None,
            positions: BTreeMap::new(),
            records: BTreeMap::new(),
            source_annotations: vec![],
            source_queue: vec![],
            daily_spend: BTreeMap::new(),
            daily_realized: BTreeMap::new(),
        }
    }
}
pub fn utc_day(ts: i64) -> String {
    (ts.div_euclid(86400)).to_string()
}
