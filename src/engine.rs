//! Pure decision and accounting logic. This module never performs network or wallet operations.
use crate::{
    config::Config,
    model::{Activity, Book, Fill, Market, Mode, OrderIntent, Position, State, hash, utc_day},
};
use anyhow::{Result, bail, ensure};
use rust_decimal::{Decimal as D, RoundingStrategy};

#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)] // One owned plan at a time; no long-lived enum collection.
pub enum Plan {
    Skip(String),
    RecordOnly(String),
    Order(OrderIntent),
}
fn add(a: D, b: D) -> Result<D> {
    a.checked_add(b)
        .ok_or_else(|| anyhow::anyhow!("decimal addition overflow"))
}
fn sub(a: D, b: D) -> Result<D> {
    a.checked_sub(b)
        .ok_or_else(|| anyhow::anyhow!("decimal subtraction overflow"))
}
fn mul(a: D, b: D) -> Result<D> {
    a.checked_mul(b)
        .ok_or_else(|| anyhow::anyhow!("decimal multiplication overflow"))
}
fn div(a: D, b: D) -> Result<D> {
    a.checked_div(b)
        .ok_or_else(|| anyhow::anyhow!("decimal division overflow or zero divisor"))
}
fn pow(mut base: D, mut exponent: u32) -> Result<D> {
    let mut value = D::ONE;
    while exponent > 0 {
        if exponent & 1 == 1 {
            value = mul(value, base)?
        }
        exponent >>= 1;
        if exponent > 0 {
            base = mul(base, base)?
        }
    }
    Ok(value)
}
fn down_quantity(q: D) -> D {
    q.round_dp_with_strategy(2, RoundingStrategy::ToZero)
}
fn floor_tick(p: D, tick: D) -> Result<D> {
    mul(div(p, tick)?.floor(), tick)
}
fn ceil_tick(p: D, tick: D) -> Result<D> {
    mul(div(p, tick)?.ceil(), tick)
}
fn skip(reason: &str) -> Result<Plan> {
    Ok(Plan::Skip(reason.into()))
}
fn fee_per_unit(p: D, rate: D, exponent: u32) -> Result<D> {
    mul(rate, pow(mul(p, sub(D::ONE, p)?)?, exponent)?)
}
// The global maximum keeps every budget safe even when a better execution price has a higher fee.
fn max_fee_per_unit(rate: D, exponent: u32) -> Result<D> {
    mul(rate, pow(D::new(25, 2), exponent)?)
}
fn ceil_cash(v: D) -> D {
    v.round_dp_with_strategy(5, RoundingStrategy::ToPositiveInfinity)
}
/// Conservative reservation, NOT an estimate of fees actually paid.
/// Assumes each raw match fee below 0.00001 is zero; every other match is
/// rounded to five decimals. Even rounding every eligible match upward adds
/// less than one 0.00001 quantum, at most doubling that match's raw fee.
/// Thus twice the global curve maximum bounds arbitrary match fragmentation.
/// If the venue changes that threshold or precision, this bound must be revised.
pub fn fee_reserve(quantity: D, rate: D, exponent: u32) -> Result<D> {
    ensure!(quantity >= D::ZERO, "negative fee-reservation quantity");
    validate_fee(rate, exponent)?;
    Ok(ceil_cash(mul(
        mul(quantity, max_fee_per_unit(rate, exponent)?)?,
        D::TWO,
    )?))
}
fn validate_fee(rate: D, exponent: u32) -> Result<()> {
    ensure!(
        rate >= D::ZERO && rate <= D::ONE && exponent <= 16,
        "invalid fee schedule"
    );
    Ok(())
}
fn validate_tick(tick: D) -> Result<()> {
    ensure!(
        tick > D::ZERO && tick < D::ONE && div(D::ONE, tick)?.fract() == D::ZERO,
        "invalid tick size"
    );
    Ok(())
}
fn validate_positions(s: &State) -> Result<()> {
    ensure!(
        s.cash >= D::ZERO && s.reserved_cash >= D::ZERO && s.reserved_cash <= s.cash,
        "invalid cash or cash reservation"
    );
    for p in s.positions.values() {
        ensure!(
            p.quantity >= D::ZERO && p.cost >= D::ZERO && p.source_units >= D::ZERO,
            "negative strategy position"
        );
        ensure!(
            p.quantity != D::ZERO || (p.cost == D::ZERO && p.source_units == D::ZERO),
            "empty strategy position has remaining accounting basis"
        );
    }
    Ok(())
}
fn validate_book(b: &Book, tick: D) -> Result<()> {
    for l in b.asks.iter().chain(b.bids.iter()) {
        ensure!(
            l.price > D::ZERO && l.price < D::ONE && l.size > D::ZERO,
            "invalid order book level"
        );
        ensure!(
            l.price.checked_rem(tick) == Some(D::ZERO),
            "order book price is off tick"
        );
    }
    if let (Some(bid), Some(ask)) = (
        b.bids.iter().map(|l| l.price).max(),
        b.asks.iter().map(|l| l.price).min(),
    ) {
        ensure!(bid < ask, "crossed or locked order book");
    }
    Ok(())
}

/// Compare each source fill's reported cash, never accumulated market spend.
/// Exits and lifecycle observations are deliberately exempt from this entry gate.
pub fn source_buy_skip_reason(a: &Activity, c: &Config) -> Option<&'static str> {
    (a.kind == "TRADE" && a.side == "BUY" && a.cash <= c.source_buy_cash_threshold)
        .then_some("source_buy_cash_not_above_threshold")
}

/// Build a bounded FOK intent. Lifecycle and account operations are recorded only.
pub fn plan(a: &Activity, c: &Config, s: &State, m: &Market, b: &Book, now: i64) -> Result<Plan> {
    c.validate()?;
    ensure!(
        a.wallet.eq_ignore_ascii_case(&c.source_wallet)
            && s.source_wallet.eq_ignore_ascii_case(&c.source_wallet),
        "source wallet mismatch"
    );
    if a.kind != "TRADE" {
        return Ok(Plan::RecordOnly(format!(
            "{} is observed only; no wallet operation or position mutation",
            a.kind
        )));
    }
    if s.halted.is_some() {
        return skip("strategy is halted");
    }
    if s.records.contains_key(&a.id) {
        return skip("source activity already recorded");
    }
    if a.timestamp > now {
        return skip("source activity is from the future");
    }
    if now
        .checked_sub(a.timestamp)
        .is_none_or(|age| age > c.max_signal_age_secs)
    {
        return skip("source activity is stale");
    }
    if a.timestamp < s.started_at {
        return skip("source activity predates strategy start");
    }
    ensure!(
        a.size > D::ZERO && a.price > D::ZERO && a.price <= D::ONE && a.cash >= D::ZERO,
        "invalid source trade values"
    );
    ensure!(
        ["BUY", "SELL"].contains(&a.side.as_str()),
        "unsupported trade side"
    );
    ensure!(
        !a.id.is_empty()
            && !a.event_slug.is_empty()
            && !a.condition_id.is_empty()
            && !a.token_id.is_empty()
            && !a.outcome.is_empty(),
        "incomplete source market identity"
    );
    if let Some(reason) = source_buy_skip_reason(a, c) {
        return skip(reason);
    }
    ensure!(
        m.event_slug == a.event_slug
            && m.condition_id == a.condition_id
            && m.token_id == a.token_id
            && m.outcome == a.outcome,
        "market identity or outcome mismatch"
    );
    if let Some(p) = s.positions.get(&a.token_id) {
        ensure!(
            p.event_slug == a.event_slug && p.condition_id == a.condition_id,
            "existing strategy position market identity mismatch before order planning"
        );
    }
    if m.closed || !m.accepting_orders {
        return skip("market is closed or not accepting orders");
    }
    validate_tick(m.tick_size)?;
    validate_fee(m.fee_rate, m.fee_exponent)?;
    ensure!(m.min_order_size > D::ZERO, "invalid minimum order quantity");
    let now_ms = now
        .checked_mul(1000)
        .ok_or_else(|| anyhow::anyhow!("time overflow"))?;
    let max_book_ms = c
        .max_book_age_secs
        .checked_mul(1000)
        .ok_or_else(|| anyhow::anyhow!("book age overflow"))?;
    // `now` has second precision; millisecond timestamps in that same second are not future data.
    let current_second_end = now_ms
        .checked_add(999)
        .ok_or_else(|| anyhow::anyhow!("time overflow"))?;
    if b.timestamp_ms <= 0
        || b.timestamp_ms > current_second_end
        || now_ms
            .checked_sub(b.timestamp_ms)
            .is_none_or(|age| age > max_book_ms)
    {
        return skip("order book timestamp is stale, future, or missing");
    }
    if b.received_at > now
        || now
            .checked_sub(b.received_at)
            .is_none_or(|age| age > c.max_feed_age_secs)
    {
        return skip("order book receipt is stale or future");
    }
    validate_book(b, m.tick_size)?;
    validate_positions(s)?;
    let day = utc_day(now);
    let realized = s.daily_realized.get(&day).copied().unwrap_or(D::ZERO);
    if a.side == "BUY" && realized <= -c.max_daily_loss {
        return skip("daily realized loss limit reached");
    }
    let relative = mul(a.price, c.max_relative_slippage)?;
    let slip = c.max_price_slippage.min(relative);
    let limit = if a.side == "BUY" {
        floor_tick(
            add(a.price, slip)?.min(sub(D::ONE, m.tick_size)?),
            m.tick_size,
        )?
    } else {
        ceil_tick(sub(a.price, slip)?.max(m.tick_size), m.tick_size)?
    };
    if limit < m.tick_size || limit > sub(D::ONE, m.tick_size)? {
        return skip("no valid price satisfies tick and slippage limits");
    }
    let (quantity, max_cash) = if a.side == "BUY" {
        let mut event_cost = D::ZERO;
        let mut total_cost = D::ZERO;
        for p in s.positions.values() {
            total_cost = add(total_cost, p.cost)?;
            if p.event_slug == a.event_slug {
                event_cost = add(event_cost, p.cost)?
            }
        }
        let spent = s.daily_spend.get(&day).copied().unwrap_or(D::ZERO);
        ensure!(spent >= D::ZERO, "negative daily spending");
        // Pending reservations are charged conservatively against every relevant buying limit.
        let mut budget = c
            .max_order_cash
            .min(sub(c.max_event_cost, add(event_cost, s.reserved_cash)?)?)
            .min(sub(c.max_total_cost, add(total_cost, s.reserved_cash)?)?)
            .min(sub(c.max_daily_buy_cash, add(spent, s.reserved_cash)?)?)
            .min(sub(s.cash, s.reserved_cash)?);
        if c.sizing == "fixed" {
            budget = budget.min(c.fixed_buy_cash)
        }
        if budget <= D::ZERO {
            return skip("buy budget exhausted by cash, event, total, or daily limit");
        }
        let per_unit = add(
            limit,
            mul(D::TWO, max_fee_per_unit(m.fee_rate, m.fee_exponent)?)?,
        )?;
        let affordable = div(budget, per_unit)?;
        let target = if c.sizing == "ratio" {
            mul(a.size, c.copy_ratio)?.min(affordable)
        } else {
            affordable
        };
        let mut q = down_quantity(target);
        let mut cap = add(mul(q, limit)?, fee_reserve(q, m.fee_rate, m.fee_exponent)?)?;
        if cap > budget {
            // A fee's atomic-unit rounding must never push the reservation over its cash budget.
            let safe_budget = sub(budget, D::new(1, 5))?.max(D::ZERO);
            q = down_quantity(q.min(div(safe_budget, per_unit)?));
            cap = add(mul(q, limit)?, fee_reserve(q, m.fee_rate, m.fee_exponent)?)?;
        }
        ensure!(cap <= budget, "rounded fee reservation exceeds budget");
        (q, cap)
    } else {
        let Some(p) = s.positions.get(&a.token_id) else {
            return skip("no strategy-owned position to sell");
        };
        ensure!(
            p.event_slug == a.event_slug && p.condition_id == a.condition_id,
            "strategy position market identity mismatch"
        );
        if p.quantity <= D::ZERO {
            return skip("no strategy-owned position to sell");
        }
        let target = if c.sizing == "ratio" {
            mul(a.size, c.copy_ratio)?
        } else {
            if p.source_units <= D::ZERO {
                return skip("no tracked source-buy units for proportional sell");
            }
            mul(p.quantity, div(a.size, p.source_units)?.min(D::ONE))?
        };
        // Every binary share pays at most one unit, so this also bounds favorable live price changes.
        let q = down_quantity(target.min(p.quantity).min(c.max_order_cash));
        (q, c.max_order_cash)
    };
    if quantity <= D::ZERO || quantity < m.min_order_size {
        return skip("quantity below market minimum after downward rounding; never upsized");
    }
    let expires_at = a
        .timestamp
        .checked_add(c.max_signal_age_secs)
        .ok_or_else(|| anyhow::anyhow!("signal expiry overflow"))?
        .min(
            b.timestamp_ms
                .div_euclid(1000)
                .checked_add(c.max_book_age_secs)
                .ok_or_else(|| anyhow::anyhow!("book expiry overflow"))?,
        )
        .min(
            b.received_at
                .checked_add(c.max_feed_age_secs)
                .ok_or_else(|| anyhow::anyhow!("receipt expiry overflow"))?,
        );
    if expires_at <= now {
        return skip("source or book freshness window has no execution time remaining");
    }
    let i = OrderIntent {
        id: hash(&format!("{}:{}:{}", a.id, s.started_at, c.fingerprint())),
        source_id: a.id.clone(),
        event_slug: a.event_slug.clone(),
        condition_id: a.condition_id.clone(),
        token_id: a.token_id.clone(),
        side: a.side.clone(),
        quantity,
        limit_price: limit,
        max_cash,
        fee_rate: m.fee_rate,
        fee_exponent: m.fee_exponent,
        tick_size: m.tick_size,
        neg_risk: m.neg_risk,
        source_size: a.size,
        created_at: now,
        expires_at,
    };
    match simulate(&i, b) {
        Ok(_) => Ok(Plan::Order(i)),
        Err(e) => Ok(Plan::Skip(format!("FOK liquidity or execution guard: {e}"))),
    }
}

/// Walk all executable levels. Cash already includes fees (buy debit / sell credit).
pub fn simulate(i: &OrderIntent, b: &Book) -> Result<Fill> {
    validate_tick(i.tick_size)?;
    validate_fee(i.fee_rate, i.fee_exponent)?;
    validate_book(b, i.tick_size)?;
    ensure!(
        ["BUY", "SELL"].contains(&i.side.as_str()) && i.quantity > D::ZERO && i.max_cash > D::ZERO,
        "invalid order intent"
    );
    ensure!(
        i.limit_price >= i.tick_size
            && i.limit_price <= sub(D::ONE, i.tick_size)?
            && i.limit_price.checked_rem(i.tick_size) == Some(D::ZERO),
        "invalid order limit"
    );
    let mut levels = if i.side == "BUY" {
        b.asks.clone()
    } else {
        b.bids.clone()
    };
    if i.side == "BUY" {
        levels.sort_by_key(|l| l.price)
    } else {
        levels.sort_by(|a, b| b.price.cmp(&a.price))
    }
    let mut remaining = i.quantity;
    let mut gross = D::ZERO;
    let mut fee = D::ZERO;
    for l in levels {
        if (i.side == "BUY" && l.price > i.limit_price)
            || (i.side == "SELL" && l.price < i.limit_price)
        {
            break;
        }
        let taken = remaining.min(l.size);
        gross = add(gross, mul(taken, l.price)?)?;
        fee = add(
            fee,
            mul(taken, fee_per_unit(l.price, i.fee_rate, i.fee_exponent)?)?,
        )?;
        remaining = sub(remaining, taken)?;
        if remaining == D::ZERO {
            break;
        }
    }
    ensure!(
        remaining == D::ZERO,
        "insufficient executable depth for full quantity"
    );
    // Paper fee is an ESTIMATE from aggregated visible depth, not an actual charge.
    // Raw fees below the published 0.00001 threshold are zero. Otherwise this
    // estimate rounds upward at five decimals. Hidden maker-match fragmentation
    // may charge differently; fee_reserve protects cash without treating 2x as a fee.
    fee = if fee < D::new(1, 5) {
        D::ZERO
    } else {
        ceil_cash(fee)
    };
    let cash = if i.side == "BUY" {
        add(gross, fee)?
    } else {
        sub(gross, fee)?
    };
    ensure!(
        cash > D::ZERO && cash <= i.max_cash,
        "execution violates fee-inclusive cash cap or has nonpositive proceeds"
    );
    Ok(Fill {
        order_id: format!("dry-{}", i.id),
        quantity: i.quantity,
        cash,
        fee,
        confirmed: true,
        simulation: true,
    })
}

/// Apply confirmed fills atomically. Caller releases this intent's reservation first.
/// Other reservations remain protected. Lifecycle observations never call this method.
pub fn apply_fill(s: &mut State, i: &OrderIntent, f: &Fill, now: i64) -> Result<D> {
    validate_positions(s)?;
    validate_fee(i.fee_rate, i.fee_exponent)?;
    validate_tick(i.tick_size)?;
    ensure!(
        !i.id.is_empty()
            && !i.source_id.is_empty()
            && !i.event_slug.is_empty()
            && !i.condition_id.is_empty()
            && !i.token_id.is_empty(),
        "incomplete fill intent identity"
    );
    ensure!(
        i.limit_price >= i.tick_size
            && i.limit_price <= sub(D::ONE, i.tick_size)?
            && i.limit_price.checked_rem(i.tick_size) == Some(D::ZERO),
        "invalid fill intent price"
    );
    ensure!(
        f.confirmed,
        "unconfirmed execution cannot change accounting"
    );
    ensure!(
        f.simulation == (s.mode == Mode::DryRun),
        "simulation and live accounting cannot mix"
    );
    ensure!(
        !f.order_id.is_empty()
            && f.quantity > D::ZERO
            && f.quantity <= i.quantity
            && f.cash > D::ZERO
            && f.cash <= i.max_cash
            && f.fee >= D::ZERO,
        "invalid fill amount, quantity, or cash cap"
    );
    ensure!(
        i.source_size > D::ZERO && i.quantity > D::ZERO && now >= i.created_at,
        "invalid fill source size or time"
    );
    ensure!(
        f.fee <= fee_reserve(f.quantity, i.fee_rate, i.fee_exponent)?,
        "fill fee exceeds bounded schedule"
    );
    let day = utc_day(now);
    let mut next = s.clone();
    let realized;
    if i.side == "BUY" {
        let gross = sub(f.cash, f.fee)?;
        ensure!(
            gross > D::ZERO && gross <= mul(f.quantity, i.limit_price)?,
            "buy fill violates limit price or fee accounting"
        );
        ensure!(
            f.cash <= sub(s.cash, s.reserved_cash)?,
            "buy fill exceeds unreserved strategy cash"
        );
        let p = next
            .positions
            .entry(i.token_id.clone())
            .or_insert_with(|| Position {
                event_slug: i.event_slug.clone(),
                condition_id: i.condition_id.clone(),
                quantity: D::ZERO,
                cost: D::ZERO,
                source_units: D::ZERO,
            });
        ensure!(
            p.event_slug == i.event_slug && p.condition_id == i.condition_id,
            "fill market differs from strategy position"
        );
        p.quantity = add(p.quantity, f.quantity)?;
        p.cost = add(p.cost, f.cash)?;
        p.source_units = add(
            p.source_units,
            mul(i.source_size, div(f.quantity, i.quantity)?)?,
        )?;
        next.cash = sub(next.cash, f.cash)?;
        let spent = next.daily_spend.entry(day.clone()).or_insert(D::ZERO);
        *spent = add(*spent, f.cash)?;
        realized = D::ZERO;
    } else if i.side == "SELL" {
        let gross = add(f.cash, f.fee)?;
        ensure!(
            gross >= mul(f.quantity, i.limit_price)? && gross <= f.quantity,
            "sell fill violates limit price or binary payout bound"
        );
        let p = next
            .positions
            .get_mut(&i.token_id)
            .ok_or_else(|| anyhow::anyhow!("sell has no strategy-owned position"))?;
        ensure!(
            p.event_slug == i.event_slug
                && p.condition_id == i.condition_id
                && f.quantity <= p.quantity,
            "sell exceeds strategy position or mismatches market"
        );
        let sold_fraction = div(f.quantity, p.quantity)?;
        let basis = if f.quantity == p.quantity {
            p.cost
        } else {
            mul(p.cost, sold_fraction)?
        };
        let source_used = if f.quantity == p.quantity {
            p.source_units
        } else {
            mul(p.source_units, sold_fraction)?
        };
        p.quantity = sub(p.quantity, f.quantity)?;
        p.cost = sub(p.cost, basis)?;
        p.source_units = sub(p.source_units, source_used)?;
        realized = sub(f.cash, basis)?;
        next.cash = add(next.cash, f.cash)?;
    } else {
        bail!("unsupported fill side")
    }
    let daily = next.daily_realized.entry(day).or_insert(D::ZERO);
    *daily = add(*daily, realized)?;
    validate_positions(&next)?;
    *s = next;
    Ok(realized)
}
