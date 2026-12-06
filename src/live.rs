//! Live execution adapter. Construction/authentication and every network method are
//! deliberately absent from offline tests. No credential derivation, approvals,
//! transfers, merge, split, redeem, or automatic submission retries exist here.
//!
//! Reconciliation uses confirmed taker fills plus before/after cash and token
//! balances. It REQUIRES a dedicated wallet with exactly one in-flight operation,
//! no manual trades, transfers, deposits, withdrawals, rebates or other balance
//! changes while pending. A violated assumption cannot be inferred away: stop and
//! reconcile independently. Balance evidence must be persisted before submission.

use crate::config::Credentials;
use crate::model::{Fill, OrderIntent, hash};
use alloy::signers::local::PrivateKeySigner;
use anyhow::{Result, anyhow, bail, ensure};
use polymarket_client_sdk_v2::auth::{
    Credentials as ApiCredentials, Normal, Signer, Uuid, state::Authenticated,
};
use polymarket_client_sdk_v2::clob::types::request::{
    BalanceAllowanceRequest, OrdersRequest, TradesRequest,
};
use polymarket_client_sdk_v2::clob::types::response::{BalanceAllowanceResponse, TradeResponse};
use polymarket_client_sdk_v2::clob::types::{
    AssetType, OrderStatusType, OrderType, Side, SignatureType, SignedOrder, TradeStatusType,
    TraderSide,
};
use polymarket_client_sdk_v2::clob::{Client, Config as ClientConfig};
use polymarket_client_sdk_v2::types::{Address, B256, U256};
use polymarket_client_sdk_v2::{POLYGON, contract_config};
use rust_decimal::Decimal as D;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::PathBuf,
    str::FromStr,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const TIMEOUT: Duration = Duration::from_secs(20);
const UNIT: D = D::from_parts(1_000_000, 0, 0, false, 0);
type AuthClient = Client<Authenticated<Normal>>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ReconcileEvidence {
    pub intent_id: String,
    pub intent_fingerprint: String,
    pub identity: String,
    pub cash_before: D,
    pub token_before: D,
    pub captured_at: i64,
}

/// Contains a signature: intentionally not Debug, Clone or Serialize. Persist only
/// fingerprint and evidence. Root must persist the pending intent before submit.
pub struct PreparedOrder {
    pub fingerprint: String,
    pub evidence: ReconcileEvidence,
    signed: SignedOrder,
    intent: OrderIntent,
}

#[derive(Debug)]
pub struct Submission {
    pub order_id: String,
    pub trade_ids: Vec<String>,
    pub rejected: bool,
}

pub struct LiveExecutor {
    client: AuthClient,
    signer: PrivateKeySigner,
    funder: Address,
    identity: String,
    stop_file: PathBuf,
    evidence: Mutex<BTreeMap<String, ReconcileEvidence>>,
}

/// Sanitizes ALL upstream errors. Never include SDK error chains, URLs, headers,
/// credential contents or exchange response bodies in a returned error.
async fn bounded<T, E>(
    stage: &'static str,
    future: impl Future<Output = std::result::Result<T, E>>,
) -> Result<T> {
    match tokio::time::timeout(TIMEOUT, future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) => Err(anyhow!("live {stage} failed; upstream details suppressed")),
        Err(_) => Err(anyhow!("live {stage} timed out; execution may be unknown")),
    }
}

fn now() -> Result<i64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| anyhow!("system clock invalid"))?
        .as_secs()
        .try_into()?)
}
fn side(value: &str) -> Result<Side> {
    match value {
        "BUY" => Ok(Side::Buy),
        "SELL" => Ok(Side::Sell),
        _ => bail!("unsupported order side"),
    }
}
fn token(value: &str) -> Result<U256> {
    U256::from_str(value).map_err(|_| anyhow!("invalid token identity"))
}
fn condition(value: &str) -> Result<B256> {
    B256::from_str(value).map_err(|_| anyhow!("invalid condition identity"))
}
fn intent_fingerprint(intent: &OrderIntent) -> Result<String> {
    Ok(hash(&serde_json::to_string(intent)?))
}
fn unit_amount(value: D) -> Result<D> {
    ensure!(
        value >= D::ZERO && value.fract() == D::ZERO,
        "invalid raw balance units"
    );
    Ok(value / UNIT)
}

impl LiveExecutor {
    pub async fn new(credentials: Credentials, stop_file: PathBuf) -> Result<Self> {
        ensure!(
            [
                &credentials.private_key,
                &credentials.api_key,
                &credentials.api_secret,
                &credentials.api_passphrase,
                &credentials.funder,
                &credentials.expected_signer
            ]
            .iter()
            .all(|s| !s.trim().is_empty()),
            "complete explicit credentials required; derivation disabled"
        );
        let signer = PrivateKeySigner::from_str(credentials.private_key.trim())
            .map_err(|_| anyhow!("invalid private key format; contents suppressed"))?
            .with_chain_id(Some(POLYGON));
        let expected = Address::from_str(credentials.expected_signer.trim())
            .map_err(|_| anyhow!("invalid expected signer"))?;
        ensure!(signer.address() == expected, "signer identity mismatch");
        let funder = Address::from_str(credentials.funder.trim())
            .map_err(|_| anyhow!("invalid funder identity"))?;
        let signature_type = match credentials.signature_type {
            Some(0) => {
                ensure!(funder == expected, "EOA funder must equal signer");
                SignatureType::Eoa
            }
            Some(1) => SignatureType::Proxy,
            Some(2) => SignatureType::GnosisSafe,
            Some(3) => SignatureType::Poly1271,
            _ => bail!("explicit supported signature type required"),
        };
        let key = Uuid::parse_str(credentials.api_key.trim())
            .map_err(|_| anyhow!("invalid API key format; contents suppressed"))?;
        let api = ApiCredentials::new(
            key,
            credentials.api_secret.trim().to_owned(),
            credentials.api_passphrase.trim().to_owned(),
        );
        let client = Client::new("https://clob.polymarket.com", ClientConfig::default())
            .map_err(|_| anyhow!("cannot construct live client"))?;
        let mut builder = client
            .authentication_builder(&signer)
            .signature_type(signature_type)
            .credentials(api);
        if signature_type != SignatureType::Eoa {
            builder = builder.funder(funder);
        }
        let client = bounded("authentication", builder.authenticate()).await?;
        // This stable identifier is a digest, never a key or raw wallet address.
        let identity = hash(&format!(
            "{POLYGON}:{expected}:{funder}:{}",
            signature_type as u8
        ));
        Ok(Self {
            client,
            signer,
            funder,
            identity,
            stop_file,
            evidence: Mutex::new(BTreeMap::new()),
        })
    }

    pub fn identity(&self) -> String {
        self.identity.clone()
    }

    pub fn restore_evidence(&self, evidence: ReconcileEvidence) -> Result<()> {
        ensure!(
            evidence.identity == self.identity
                && !evidence.intent_id.is_empty()
                && evidence.cash_before >= D::ZERO
                && evidence.token_before >= D::ZERO,
            "invalid persisted reconciliation evidence"
        );
        let mut pending = self
            .evidence
            .lock()
            .map_err(|_| anyhow!("reconciliation state lock poisoned"))?;
        ensure!(
            pending.is_empty() || pending.get(&evidence.intent_id) == Some(&evidence),
            "multiple or conflicting pending operations require manual reconciliation"
        );
        pending.insert(evidence.intent_id.clone(), evidence);
        Ok(())
    }

    /// For an explicitly rejected/no-submission attempt only. Never call after a
    /// timeout, transport error or uncertain result.
    pub fn forget_rejected(&self, intent_id: &str) -> Result<()> {
        self.evidence
            .lock()
            .map_err(|_| anyhow!("reconciliation state lock poisoned"))?
            .remove(intent_id);
        Ok(())
    }

    fn check_stop(&self) -> Result<()> {
        crate::control::check(&self.stop_file)?;
        match std::fs::symlink_metadata(&self.stop_file) {
            Ok(_) => bail!("stop file present; no live submission"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => bail!("cannot verify stop file; no live submission"),
        }
    }

    async fn balance(&self, token_id: Option<U256>) -> Result<BalanceAllowanceResponse> {
        let req = if let Some(id) = token_id {
            BalanceAllowanceRequest::builder()
                .asset_type(AssetType::Conditional)
                .token_id(id)
                .build()
        } else {
            BalanceAllowanceRequest::builder()
                .asset_type(AssetType::Collateral)
                .build()
        };
        bounded(
            "balance refresh",
            self.client.update_balance_allowance(req.clone()),
        )
        .await?;
        bounded("balance read", self.client.balance_allowance(req)).await
    }

    pub async fn cash_balance(&self) -> Result<D> {
        unit_amount(self.balance(None).await?.balance)
    }

    async fn verify_fee_schedule(&self, intent: &OrderIntent) -> Result<()> {
        let info = bounded(
            "fee schedule",
            self.client.clob_market_info(&intent.condition_id),
        )
        .await?;
        let token_id = token(&intent.token_id)?;
        ensure!(
            info.condition_id == condition(&intent.condition_id)?
                && info
                    .tokens
                    .iter()
                    .flatten()
                    .filter(|t| t.token_id == token_id)
                    .count()
                    == 1,
            "fee market identity mismatch"
        );
        let fees = info
            .fee_details
            .ok_or_else(|| anyhow!("explicit V2 fee schedule missing"))?;
        ensure!(
            fees.taker_only
                && fees.rate == intent.fee_rate
                && fees.exponent == intent.fee_exponent
                && info.min_tick_size.as_decimal() == intent.tick_size
                && info.neg_risk == intent.neg_risk
                && info.min_order_size <= intent.quantity,
            "fee or market settings changed; replan required"
        );
        Ok(())
    }

    pub async fn prepare(&self, intent: &OrderIntent) -> Result<PreparedOrder> {
        self.check_stop()?;
        validate_intent(intent, now()?)?;
        ensure!(
            self.evidence
                .lock()
                .map_err(|_| anyhow!("reconciliation state lock poisoned"))?
                .is_empty(),
            "previous operation remains pending"
        );
        let token_id = token(&intent.token_id)?;
        let condition_id = condition(&intent.condition_id)?;
        let side = side(&intent.side)?;
        self.client.invalidate_internal_caches();
        let market = bounded("market identity", self.client.market(&intent.condition_id)).await?;
        ensure!(
            market.condition_id == Some(condition_id)
                && market
                    .tokens
                    .iter()
                    .filter(|t| t.token_id == token_id)
                    .count()
                    == 1,
            "market/token identity mismatch"
        );
        ensure!(
            market.enable_order_book
                && market.active
                && market.accepting_orders
                && !market.closed
                && !market.archived,
            "market not accepting orders"
        );
        ensure!(
            intent.quantity >= market.minimum_order_size,
            "quantity below market minimum"
        );
        self.verify_fee_schedule(intent).await?;
        let tick = bounded("tick size", self.client.tick_size(token_id))
            .await?
            .minimum_tick_size
            .as_decimal();
        let neg_risk = bounded("market contract", self.client.neg_risk(token_id))
            .await?
            .neg_risk;
        ensure!(
            tick == intent.tick_size
                && tick == market.minimum_tick_size
                && neg_risk == intent.neg_risk
                && neg_risk == market.neg_risk,
            "market settings changed; replan required"
        );
        let open = bounded(
            "open orders",
            self.client.orders(&OrdersRequest::default(), None),
        )
        .await?;
        ensure!(
            open.data.is_empty(),
            "dedicated wallet has open orders; no new order"
        );
        let cash = self.balance(None).await?;
        let shares = self.balance(Some(token_id)).await?;
        let cash_before = unit_amount(cash.balance)?;
        let token_before = unit_amount(shares.balance)?;
        let exchange = contract_config(POLYGON, neg_risk)
            .and_then(|c| c.exchange_v2)
            .ok_or_else(|| anyhow!("missing V2 exchange contract"))?;
        let (allowances, required) = if side == Side::Buy {
            ensure!(
                cash_before >= intent.max_cash,
                "insufficient available collateral"
            );
            (&cash.allowances, intent.max_cash)
        } else {
            ensure!(
                token_before >= intent.quantity,
                "insufficient verified token balance"
            );
            (&shares.allowances, intent.quantity)
        };
        let allowance = allowances
            .get(&exchange)
            .ok_or_else(|| anyhow!("expected exchange allowance missing"))?;
        ensure!(
            allowance_at_least(allowance, required)?,
            "insufficient exchange allowance; no approval sent"
        );
        // defer_exec avoids the SDK's extra 30-second post-submit trade polling:
        // capture the order ID promptly, persist it, then reconcile independently.
        let signable = bounded(
            "order build",
            self.client
                .limit_order()
                .token_id(token_id)
                .side(side)
                .size(intent.quantity.normalize())
                .price(intent.limit_price.normalize())
                .order_type(OrderType::FOK)
                .defer_exec(true)
                .build(),
        )
        .await?;
        ensure!(
            signable.payload.version() == 2,
            "only V2 order protocol supported"
        );
        let signed = bounded("order signing", self.client.sign(&self.signer, signable)).await?;
        // Fingerprint is a LOCAL integrity key, not an exchange order ID.
        let order = signed.order();
        let fingerprint = hash(&format!(
            "{}:{}:{}:{}:{}:{}:{}",
            intent.id,
            order.salt,
            order.tokenId,
            order.makerAmount,
            order.takerAmount,
            order.side,
            order.timestamp
        ));
        let evidence = ReconcileEvidence {
            intent_id: intent.id.clone(),
            intent_fingerprint: intent_fingerprint(intent)?,
            identity: self.identity.clone(),
            cash_before,
            token_before,
            captured_at: now()?,
        };
        self.restore_evidence(evidence.clone())?;
        Ok(PreparedOrder {
            fingerprint,
            evidence,
            signed,
            intent: intent.clone(),
        })
    }

    pub async fn submit(&self, prepared: PreparedOrder) -> Result<Submission> {
        validate_intent(&prepared.intent, now()?)?;
        self.check_stop()?;
        let geo = bounded("geographic eligibility", self.client.check_geoblock()).await?;
        crate::public::parse_region(
            &serde_json::json!({"blocked":geo.blocked,"country":geo.country,"region":geo.region}),
        )
        .map_err(|_| {
            anyhow!("geographic restriction or close-only mode prevents live submission")
        })?;
        let public = crate::public::PublicClient::new()
            .map_err(|_| anyhow!("cannot build public eligibility client"))?;
        bounded("close-only eligibility", public.ensure_region()).await?;
        self.verify_fee_schedule(&prepared.intent).await?;
        // Do not await anything between this stop check and the actual submit.
        self.check_stop()?;
        validate_intent(&prepared.intent, now()?)?;
        let response = bounded("order submission", self.client.post_order(prepared.signed)).await?;
        let zero = response.making_amount == D::ZERO
            && response.taking_amount == D::ZERO
            && response.trade_ids.is_empty();
        let rejected = zero
            && matches!(
                response.status,
                OrderStatusType::Canceled | OrderStatusType::Unmatched
            );
        if rejected {
            self.forget_rejected(&prepared.intent.id)?;
        }
        ensure!(
            rejected || !response.order_id.is_empty(),
            "submission response missing order identity; result unknown"
        );
        Ok(Submission {
            order_id: response.order_id,
            trade_ids: response.trade_ids,
            rejected,
        })
    }

    pub async fn reconcile(
        &self,
        intent: &OrderIntent,
        order_id: &str,
        submitted_trade_ids: &[String],
    ) -> Result<Option<Fill>> {
        ensure!(
            !order_id.is_empty(),
            "missing order ID; manual reconciliation required, never resubmit"
        );
        let evidence = self
            .evidence
            .lock()
            .map_err(|_| anyhow!("reconciliation state lock poisoned"))?
            .get(&intent.id)
            .cloned()
            .ok_or_else(|| {
                anyhow!("missing persisted pre-submit balances; manual reconciliation required")
            })?;
        ensure!(
            evidence.intent_fingerprint == intent_fingerprint(intent)?,
            "pending intent differs from persisted evidence"
        );
        let order = bounded("order reconciliation", self.client.order(order_id)).await?;
        ensure!(
            order.id == order_id
                && order.asset_id == token(&intent.token_id)?
                && order.market == condition(&intent.condition_id)?
                && order.side == side(&intent.side)?
                && order.maker_address == self.funder
                && order.owner == self.client.credentials().key(),
            "reconciled order identity mismatch"
        );
        ensure!(
            order.order_type == OrderType::FOK
                && order.original_size == intent.quantity
                && order.price == intent.limit_price,
            "reconciled order terms mismatch"
        );
        if order.status != OrderStatusType::Matched {
            return Ok(None);
        }
        ensure!(
            order.size_matched == intent.quantity,
            "FOK quantity mismatch; manual reconciliation required"
        );
        let ids: BTreeSet<String> = order.associate_trades.into_iter().collect();
        ensure!(
            submitted_trade_ids.iter().all(|id| ids.contains(id)),
            "submission/order trade identities disagree"
        );
        if ids.is_empty() {
            return Ok(None);
        }
        let mut actual_quantity = D::ZERO;
        let mut gross_cash = D::ZERO;
        let mut confirmed_prices = Vec::new();
        for id in &ids {
            let req = TradesRequest::builder().id(id.clone()).build();
            let page = bounded("trade reconciliation", self.client.trades(&req, None)).await?;
            ensure!(
                page.data.len() == 1 && page.data[0].id == *id,
                "trade lookup incomplete or ambiguous"
            );
            let trade = &page.data[0];
            let Some((quantity, cash)) =
                confirmed_trade_cash(intent, order_id, self.client.credentials().key(), trade)?
            else {
                return Ok(None);
            };
            actual_quantity = actual_quantity
                .checked_add(quantity)
                .ok_or_else(|| anyhow!("trade quantity overflow"))?;
            gross_cash = gross_cash
                .checked_add(cash)
                .ok_or_else(|| anyhow!("trade cash overflow"))?;
            confirmed_prices.push((quantity, trade.price));
        }
        ensure!(
            actual_quantity == intent.quantity,
            "confirmed trade quantity does not match terminal order"
        );
        let cash_after = self.cash_balance().await?;
        let token_after = unit_amount(self.balance(Some(order.asset_id)).await?.balance)?;
        let fill = reconcile_balance_delta(
            intent,
            order_id,
            &evidence,
            cash_after,
            token_after,
            actual_quantity,
            gross_cash,
            expected_fee_range(intent, &confirmed_prices)?,
        )?;
        if fill.is_some() {
            self.forget_rejected(&intent.id)?;
        }
        Ok(fill)
    }
}

/// Validate one authenticated taker trade, independently of network transport.
pub fn confirmed_trade_cash(
    intent: &OrderIntent,
    order_id: &str,
    owner: Uuid,
    trade: &TradeResponse,
) -> Result<Option<(D, D)>> {
    ensure!(
        trade.taker_order_id == order_id
            && trade.trader_side == TraderSide::Taker
            && trade.asset_id == token(&intent.token_id)?
            && trade.market == condition(&intent.condition_id)?
            && trade.side == side(&intent.side)?
            && trade.owner == owner,
        "confirmed trade identity mismatch"
    );
    ensure!(
        trade.status != TradeStatusType::Failed,
        "trade settlement failed; manual reconciliation required"
    );
    if trade.status != TradeStatusType::Confirmed || trade.transaction_hash == B256::ZERO {
        return Ok(None);
    }
    ensure!(
        trade.size > D::ZERO && trade.price > D::ZERO && trade.price < D::ONE,
        "invalid confirmed trade amounts"
    );
    ensure!(
        (intent.side == "BUY" && trade.price <= intent.limit_price)
            || (intent.side == "SELL" && trade.price >= intent.limit_price),
        "confirmed execution violates price bound"
    );
    let cash = trade
        .size
        .checked_mul(trade.price)
        .ok_or_else(|| anyhow!("trade cash overflow"))?;
    Ok(Some((trade.size, cash)))
}

/// Pure validation also used by offline contract tests.
pub fn validate_intent(intent: &OrderIntent, timestamp: i64) -> Result<()> {
    ensure!(
        !intent.id.is_empty() && !intent.event_slug.is_empty(),
        "intent identity missing"
    );
    token(&intent.token_id)?;
    condition(&intent.condition_id)?;
    side(&intent.side)?;
    ensure!(
        intent.created_at <= timestamp
            && timestamp < intent.expires_at
            && intent.expires_at > intent.created_at,
        "intent expired or future dated"
    );
    ensure!(
        intent.tick_size > D::ZERO
            && intent.limit_price >= intent.tick_size
            && intent.limit_price <= D::ONE - intent.tick_size
            && intent.limit_price % intent.tick_size == D::ZERO,
        "invalid tick aligned price"
    );
    ensure!(
        intent.quantity > D::ZERO && intent.quantity.normalize().scale() <= 2,
        "quantity must use at most two decimal places"
    );
    ensure!(intent.max_cash > D::ZERO, "positive cash bound required");
    let fee_bound =
        crate::engine::fee_reserve(intent.quantity, intent.fee_rate, intent.fee_exponent)?;
    if intent.side == "BUY" {
        let maximum = intent
            .quantity
            .checked_mul(intent.limit_price)
            .and_then(|gross| gross.checked_add(fee_bound))
            .ok_or_else(|| anyhow!("cash bound overflow"))?;
        ensure!(
            intent.max_cash >= maximum,
            "cash reservation below fee-inclusive limit notional"
        );
    }
    Ok(())
}

fn max_fee_per_share(rate: D, exponent: u32) -> Result<D> {
    ensure!(
        rate >= D::ZERO && rate <= D::ONE && exponent <= 8 && (rate == D::ZERO || exponent > 0),
        "unsupported fee schedule"
    );
    let quarter = D::from_parts(25, 0, 0, false, 2);
    let mut curve = D::ONE;
    for _ in 0..exponent {
        curve = curve
            .checked_mul(quarter)
            .ok_or_else(|| anyhow!("fee bound overflow"))?;
    }
    rate.checked_mul(curve)
        .ok_or_else(|| anyhow!("fee bound overflow"))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FeeRange {
    pub minimum: D,
    pub maximum: D,
}

/// This is a consistency envelope, NOT an observed fee. Actual accounting still
/// uses wallet cash deltas. Public fee precision documentation, checked 2026-09-19:
/// https://docs.polymarket.com/trading/fees (five decimal places, minimum 0.00001).
/// Permit at most one documented fee quantum of rounding uncertainty per trade.
/// Tiny concurrent flows inside that envelope remain indistinguishable, so a
/// dedicated wallet and absence of external balance activity are still required.
pub fn expected_fee_range(intent: &OrderIntent, fills: &[(D, D)]) -> Result<FeeRange> {
    max_fee_per_share(intent.fee_rate, intent.fee_exponent)?;
    ensure!(!fills.is_empty(), "confirmed fee evidence missing");
    let quantum = D::from_parts(1, 0, 0, false, 5);
    let mut minimum = D::ZERO;
    let mut maximum = D::ZERO;
    let mut total_quantity = D::ZERO;
    for &(quantity, price) in fills {
        ensure!(
            quantity > D::ZERO && price > D::ZERO && price < D::ONE,
            "invalid confirmed fee evidence"
        );
        let base = price
            .checked_mul(D::ONE - price)
            .ok_or_else(|| anyhow!("fee curve overflow"))?;
        let mut curve = D::ONE;
        for _ in 0..intent.fee_exponent {
            curve = curve
                .checked_mul(base)
                .ok_or_else(|| anyhow!("fee curve overflow"))?;
        }
        let expected = quantity
            .checked_mul(intent.fee_rate)
            .and_then(|v| v.checked_mul(curve))
            .ok_or_else(|| anyhow!("fee curve overflow"))?;
        // A declared zero-fee market has no rounding uncertainty to forgive.
        let tolerance = if intent.fee_rate == D::ZERO {
            D::ZERO
        } else {
            quantum
        };
        minimum = minimum
            .checked_add((expected - tolerance).max(D::ZERO))
            .ok_or_else(|| anyhow!("fee range overflow"))?;
        maximum = maximum
            .checked_add(
                expected
                    .checked_add(tolerance)
                    .ok_or_else(|| anyhow!("fee range overflow"))?,
            )
            .ok_or_else(|| anyhow!("fee range overflow"))?;
        total_quantity = total_quantity
            .checked_add(quantity)
            .ok_or_else(|| anyhow!("fee quantity overflow"))?;
    }
    ensure!(
        total_quantity == intent.quantity,
        "fee evidence does not cover terminal quantity"
    );
    Ok(FeeRange { minimum, maximum })
}

/// Compare potentially uint256-sized allowances without Decimal overflow.
pub fn allowance_at_least(raw: &str, required: D) -> Result<bool> {
    let raw_required = required
        .checked_mul(UNIT)
        .ok_or_else(|| anyhow!("allowance amount overflow"))?;
    ensure!(required >= D::ZERO, "negative allowance amount");
    let allowed = U256::from_str(raw).map_err(|_| anyhow!("invalid allowance units"))?;
    let minimum = U256::from_str(&raw_required.ceil().normalize().to_string())
        .map_err(|_| anyhow!("invalid required allowance"))?;
    Ok(allowed >= minimum)
}

/// Cash is inclusive: BUY is actual debit, SELL is actual credit. Fee is a
/// decomposition of that amount and MUST NOT be added/deducted again.
/// Does not infer settlement from timestamps, status=matched or estimated fees.
#[allow(clippy::too_many_arguments)] // Explicit independent evidence inputs aid accounting audits.
pub fn reconcile_balance_delta(
    intent: &OrderIntent,
    order_id: &str,
    before: &ReconcileEvidence,
    cash_after: D,
    token_after: D,
    gross_quantity: D,
    gross_cash: D,
    expected_fee: FeeRange,
) -> Result<Option<Fill>> {
    ensure!(
        cash_after >= D::ZERO
            && token_after >= D::ZERO
            && gross_quantity == intent.quantity
            && gross_cash > D::ZERO,
        "invalid reconciliation amounts"
    );
    ensure!(
        expected_fee.minimum >= D::ZERO && expected_fee.maximum >= expected_fee.minimum,
        "invalid expected fee range"
    );
    let (quantity, cash, fee) = match intent.side.as_str() {
        "BUY" => {
            let cash = before.cash_before - cash_after;
            (token_after - before.token_before, cash, cash - gross_cash)
        }
        "SELL" => {
            let cash = cash_after - before.cash_before;
            (before.token_before - token_after, cash, gross_cash - cash)
        }
        _ => bail!("unsupported reconciliation side"),
    };
    if quantity == D::ZERO && cash == D::ZERO {
        return Ok(None);
    }
    // A stale half-updated snapshot must stay pending. Recheck later; it does not
    // release reservations or generate a second order.
    if quantity == D::ZERO || cash == D::ZERO {
        return Ok(None);
    }
    ensure!(
        quantity == gross_quantity,
        "token balance mismatch; shares fees or concurrent activity require manual reconciliation"
    );
    ensure!(
        cash > D::ZERO && fee >= D::ZERO,
        "cash delta inconsistent with confirmed fills"
    );
    if intent.side == "BUY" {
        ensure!(
            cash <= intent.max_cash,
            "actual cash debit exceeded reserved maximum"
        );
    }
    let fee_bound =
        crate::engine::fee_reserve(gross_quantity, intent.fee_rate, intent.fee_exponent)?;
    ensure!(
        fee <= fee_bound,
        "observed fee exceeds verified schedule bound; concurrent activity or changed fees require reconciliation"
    );
    ensure!(
        fee >= expected_fee.minimum && fee <= expected_fee.maximum,
        "observed fee differs from confirmed trade fee curve; external cash movement or changed fees require manual reconciliation"
    );
    Ok(Some(Fill {
        order_id: order_id.to_string(),
        quantity,
        cash,
        fee,
        confirmed: true,
        simulation: false,
    }))
}
