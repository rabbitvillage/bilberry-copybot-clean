use anyhow::{Context, Result, bail};
use bilberry_copybot::{
    config::{Config, Credentials},
    engine::{self, Plan},
    live::{LiveExecutor, ReconcileEvidence},
    model::*,
    public::{FreshnessReport, PublicClient},
    read_policy::log_error,
    source::{recover_dry_source, verify_snapshot},
    store::{Store, pending},
};
use rust_decimal::Decimal as D;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before epoch")
        .as_secs() as i64
}
#[derive(Debug)]
struct PublicReadStopped(anyhow::Error);
impl std::fmt::Display for PublicReadStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "public data unavailable: {}", self.0)
    }
}
impl std::error::Error for PublicReadStopped {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

// Production uses the fixed-host reader; tests use deterministic no-network sources.
trait PublicData {
    async fn activity(
        &self,
        wallet: &str,
        start: i64,
        end: i64,
        max_pages: usize,
    ) -> Result<Vec<Activity>>;
    async fn freshness(&self, max_age: i64) -> Result<FreshnessReport>;
    async fn market_and_book(&self, source: &Activity) -> Result<(Market, Book)>;
    async fn ensure_region(&self) -> Result<()>;
}
impl PublicData for PublicClient {
    async fn activity(
        &self,
        wallet: &str,
        start: i64,
        end: i64,
        max_pages: usize,
    ) -> Result<Vec<Activity>> {
        PublicClient::activity(self, wallet, start, end, max_pages).await
    }
    async fn freshness(&self, max_age: i64) -> Result<FreshnessReport> {
        PublicClient::freshness(self, max_age).await
    }
    async fn market_and_book(&self, source: &Activity) -> Result<(Market, Book)> {
        PublicClient::market_and_book(self, source).await
    }
    async fn ensure_region(&self) -> Result<()> {
        PublicClient::ensure_region(self).await
    }
}
struct Args {
    command: String,
    config: PathBuf,
    dry: bool,
    accept_config: bool,
    output: Option<PathBuf>,
}
fn args() -> Result<Args> {
    let mut a = Args {
        command: "check".into(),
        config: "config.toml".into(),
        dry: false,
        accept_config: false,
        output: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(x) = it.next() {
        match x.as_str() {
            "check" | "once" | "run" | "status" | "export" | "reconcile" | "recover-source"
            | "demo" => a.command = x,
            "--config" => a.config = it.next().context("--config needs a path")?.into(),
            "--dry-run" => a.dry = true,
            "--accept-config-change" => a.accept_config = true,
            "--output" => a.output = Some(it.next().context("--output needs a path")?.into()),
            "--help" | "-h" => {
                println!(
                    "recover-source『強制乾跑下重新核對完整來源；一致才解除來源停止，不補單』"
                );
                println!(
                    "跟單機器人\ncheck『檢查配置，不認證或下單』\nonce『處理一次完整來源批次』\nrun『持續執行，按中斷鍵停止』\nstatus『顯示帳冊狀態』\nexport『匯出事件樹』\nreconcile『只查詢既有未知訂單，不新增訂單』\ndemo『離線合成資料展示，必須加強制乾跑參數』\n--dry-run『強制乾跑，忽略所有憑證』\n--config PATH『配置路徑』\n--output PATH『匯出路徑』\n--accept-config-change『無待確認訂單時接受新參數，保留持倉』"
                );
                std::process::exit(0)
            }
            _ => bail!("unknown argument"),
        }
    }
    Ok(a)
}
fn summary(s: &State) -> Value {
    json!({"模式":s.mode,"來源開始時間":s.started_at,"完整擷取至":s.watermark,"帳冊現金":s.cash,"待確認預留款":s.reserved_cash,"仍有持倉代幣數":s.positions.values().filter(|p|p.quantity>D::ZERO).count(),"來源活動數":s.records.len()+s.source_queue.len(),"等待公開資料查核數":s.source_queue.len(),"模擬成交數":s.records.values().filter(|r|r.status=="simulated").count(),"確認實際成交數":s.records.values().filter(|r|r.status=="filled").count(),"只記錄或跳過數":s.records.values().filter(|r|matches!(r.status.as_str(),"observed"|"skipped"|"rejected")).count(),"待確認數":s.records.values().filter(|r|pending(&r.status)).count(),"停止原因":s.halted})
}
fn record(a: Activity, status: &str, reason: &str, t: i64) -> Record {
    Record {
        source: a,
        status: status.into(),
        reason: reason.into(),
        intent: None,
        fill: None,
        order_id: None,
        trade_ids: vec![],
        signed_request_fingerprint: None,
        live_evidence: None,
        realized: D::ZERO,
        observed_at: t,
    }
}
fn fill_commit(s: &mut State, store: &Store, id: &str, fill: Fill) -> Result<()> {
    let mut next = s.clone();
    let intent = next
        .records
        .get(id)
        .and_then(|r| r.intent.clone())
        .context("missing pending intent")?;
    if !pending(&next.records[id].status) {
        bail!("refusing duplicate fill booking")
    }
    if intent.side == "BUY" {
        next.reserved_cash -= intent.max_cash;
    }
    let realized = engine::apply_fill(&mut next, &intent, &fill, now())?;
    let r = next.records.get_mut(id).unwrap();
    r.status = if fill.simulation {
        "simulated"
    } else {
        "filled"
    }
    .into();
    r.fill = Some(fill);
    r.realized = realized;
    r.reason = "confirmed_execution".into();
    store.save(&next)?;
    *s = next;
    Ok(())
}
fn reject(s: &mut State, store: &Store, id: &str, reason: &str) -> Result<()> {
    let r = s.records.get_mut(id).context("missing record")?;
    if let Some(i) = &r.intent
        && i.side == "BUY"
        && pending(&r.status)
    {
        s.reserved_cash -= i.max_cash;
    }
    r.status = "rejected".into();
    r.reason = reason.into();
    store.save(s)
}
fn halt(s: &mut State, store: &Store, id: Option<&str>, reason: &str) -> Result<()> {
    s.halted = Some(reason.into());
    if let Some(id) = id {
        let r = s.records.get_mut(id).context("missing pending record")?;
        r.status = "unknown".into();
        r.reason = reason.into();
    }
    store.save(s)
}
async fn reconcile_all(s: &mut State, store: &Store, live: &mut LiveExecutor) -> Result<()> {
    let ids: Vec<_> = s
        .records
        .iter()
        .filter(|(_, r)| pending(&r.status))
        .map(|(id, _)| id.clone())
        .collect();
    for id in ids {
        let r = s.records[&id].clone();
        let Some(order_id) = r.order_id else { continue };
        let evidence: ReconcileEvidence =
            serde_json::from_value(r.live_evidence.context("pending live evidence absent")?)?;
        live.restore_evidence(evidence)?;
        if let Some(f) = live
            .reconcile(
                r.intent.as_ref().context("pending intent absent")?,
                &order_id,
                &r.trade_ids,
            )
            .await?
        {
            fill_commit(s, store, &id, f)?;
        }
    }
    if !s.records.values().any(|r| pending(&r.status))
        && s.halted
            .as_deref()
            .is_some_and(|r| r.starts_with("execution_") || r == "restart_with_pending_order")
    {
        s.halted = None;
        store.save(s)?;
    }
    Ok(())
}
fn source_skip(a: &Activity, s: &State, c: &Config, current: i64) -> Option<&'static str> {
    if a.timestamp < s.started_at {
        return Some("before_activation_no_historical_copy");
    }
    if current
        .checked_sub(a.timestamp)
        .is_none_or(|age| age > c.max_signal_age_secs || age < -2)
    {
        return Some("stale_or_future_source_timestamp");
    }
    engine::source_buy_skip_reason(a, c)
}
fn finish_source(s: &mut State, r: Record) {
    s.source_queue.retain(|q| q.source.id != r.source.id);
    s.records.insert(r.source.id.clone(), r);
}
fn expire_sources(s: &mut State, store: &Store, c: &Config, current: i64) -> Result<()> {
    let expired: Vec<_> = s
        .source_queue
        .iter()
        .filter(|q| {
            current
                .checked_sub(q.source.timestamp)
                .is_none_or(|age| age > c.max_signal_age_secs || age < -2)
        })
        .cloned()
        .collect();
    for q in &expired {
        finish_source(
            s,
            record(
                q.source.clone(),
                "skipped",
                "source_expired_while_waiting_for_public_data",
                q.observed_at,
            ),
        );
    }
    if !expired.is_empty() {
        store.save(s)?;
    }
    Ok(())
}
async fn one(
    s: &mut State,
    store: &Store,
    c: &Config,
    api: &impl PublicData,
    live: &mut Option<LiveExecutor>,
) -> Result<()> {
    if s.halted.is_some() {
        bail!("account halted; inspect status and reconcile before new orders")
    }
    bilberry_copybot::control::check(&c.stop_file)?;
    expire_sources(s, store, c, now())?;
    let end = now();
    let start = (s.watermark - c.overlap_seconds).max(0);
    let rows = api
        .activity(&c.source_wallet, start, end, c.max_pages)
        .await
        .map_err(PublicReadStopped)?;
    let verified = match verify_snapshot(s, rows, start, end, now()) {
        Ok(verified) => verified,
        Err(e) => {
            halt(s, store, None, "source_history_changed")?;
            return Err(e);
        }
    };
    if !verified.annotations.is_empty() {
        eprintln!(
            "來源描述補齊 {} 筆，原交易紀錄保留。",
            verified.annotations.len()
        );
        s.source_annotations.extend(verified.annotations);
    }
    // Intake is persisted before any freshness or market validation. This is
    // a source-only queue: no order intent and no cash is reserved here.
    for a in verified.rows {
        bilberry_copybot::control::check(&c.stop_file)?;
        if s.records.contains_key(&a.id) || s.source_queue.iter().any(|q| q.source.id == a.id) {
            continue;
        }
        let id = a.id.clone();
        let seen = now();
        if a.kind != "TRADE" {
            s.records.insert(
                id,
                record(
                    a,
                    "observed",
                    "source_lifecycle_or_account_flow_only_no_own_position_change",
                    seen,
                ),
            );
            continue;
        }
        if let Some(reason) = source_skip(&a, s, c, seen) {
            s.records.insert(id, record(a, "skipped", reason, seen));
            continue;
        }
        s.source_queue.push(QueuedSource {
            source: a,
            observed_at: seen,
        });
    }
    // Stable sort keeps the feed's within-second order, including buy then sell.
    s.source_queue.sort_by_key(|q| q.source.timestamp);
    s.watermark = end;
    store.save(s)?;
    let freshness = api
        .freshness(c.max_feed_age_secs)
        .await
        .map_err(PublicReadStopped)?;
    let mut waiting_tokens = BTreeSet::new();
    for queued in s.source_queue.clone() {
        bilberry_copybot::control::check(&c.stop_file)?;
        let a = queued.source;
        let id = a.id.clone();
        let seen = queued.observed_at;
        if let Some(reason) = source_skip(&a, s, c, now()) {
            finish_source(s, record(a, "skipped", reason, seen));
            store.save(s)?;
            continue;
        }
        // A later sell must never overtake a buy still awaiting its market read.
        if waiting_tokens.contains(&a.token_id) {
            continue;
        }
        let (market, book) = match api.market_and_book(&a).await {
            Ok(x) => x,
            Err(e) => {
                waiting_tokens.insert(a.token_id.clone());
                log_error(
                    "market_read_waiting",
                    &e,
                    json!({"source_id":id,"source_timestamp":a.timestamp,"observed_at":seen,"signal_age_seconds":now().saturating_sub(a.timestamp)}),
                );
                continue;
            }
        };
        freshness
            .check_at(c.max_feed_age_secs, now())
            .with_context(|| {
                bilberry_copybot::read_policy::ReadError::new(
                    "freshness",
                    "freshness_aged_during_reads",
                    json!({"snapshot":freshness}),
                )
            })
            .map_err(PublicReadStopped)?;
        let decision = engine::plan(&a, c, s, &market, &book, now())?;
        match decision {
            Plan::Skip(reason) => {
                finish_source(s, record(a, "skipped", &reason, seen));
                store.save(s)?;
            }
            Plan::RecordOnly(reason) => {
                finish_source(s, record(a, "observed", &reason, seen));
                store.save(s)?;
            }
            Plan::Order(intent) => {
                bilberry_copybot::control::check(&c.stop_file)?;
                let mut r = record(a, "prepared", "intent_saved_before_execution", seen);
                r.intent = Some(intent.clone());
                if intent.side == "BUY" {
                    s.reserved_cash += intent.max_cash;
                }
                finish_source(s, r);
                store.save(s)?;
                if now() >= intent.expires_at {
                    reject(s, store, &id, "intent_expired_before_execution")?;
                    continue;
                }
                if s.mode == Mode::DryRun {
                    match engine::simulate(&intent, &book) {
                        Ok(f) => fill_commit(s, store, &id, f)?,
                        Err(_) => reject(s, store, &id, "paper_fill_not_executable")?,
                    }
                } else {
                    // No submission exists yet: a failed preflight is safely rejected.
                    if api.ensure_region().await.is_err() {
                        reject(s, store, &id, "region_restricted_or_unverified")?;
                        bail!("region check failed")
                    }
                    if api.freshness(c.max_feed_age_secs).await.is_err() {
                        reject(s, store, &id, "source_freshness_failed_before_submission")?;
                        bail!("source no longer fresh")
                    }
                    let exec = live.as_mut().context("live executor missing")?;
                    let prepared = match exec.prepare(&intent).await {
                        Ok(p) => p,
                        Err(_) => {
                            reject(s, store, &id, "live_preparation_failed_no_submission")?;
                            continue;
                        }
                    };
                    let r = s.records.get_mut(&id).unwrap();
                    r.signed_request_fingerprint = Some(prepared.fingerprint.clone());
                    r.live_evidence = Some(serde_json::to_value(&prepared.evidence)?);
                    r.status = "submitting".into();
                    store.save(s)?;
                    let submission = match exec.submit(prepared).await {
                        Ok(r) => r,
                        Err(_) => {
                            halt(s, store, Some(&id), "execution_submission_unknown")?;
                            bail!("submission unknown; reserved funds retained, no resend")
                        }
                    };
                    if submission.rejected {
                        reject(s, store, &id, "exchange_explicitly_rejected")?;
                        continue;
                    }
                    let r = s.records.get_mut(&id).unwrap();
                    r.order_id = Some(submission.order_id.clone());
                    r.trade_ids = submission.trade_ids.clone();
                    r.status = "submitted".into();
                    store.save(s)?;
                    match exec
                        .reconcile(&intent, &submission.order_id, &submission.trade_ids)
                        .await
                    {
                        Ok(Some(f)) => {
                            if fill_commit(s, store, &id, f).is_err() {
                                halt(s, store, Some(&id), "execution_accounting_unverified")?;
                                bail!("confirmed response cannot be booked safely")
                            }
                        }
                        Ok(None) => {
                            s.halted = Some("execution_confirmation_pending".into());
                            s.records.get_mut(&id).unwrap().reason =
                                "waiting_for_confirmed_fills".into();
                            store.save(s)?;
                            break;
                        }
                        Err(_) => {
                            halt(s, store, Some(&id), "execution_reconciliation_unknown")?;
                            break;
                        }
                    }
                }
            }
        }
    }
    expire_sources(s, store, c, now())?;
    println!("{}", serde_json::to_string(&summary(s))?);
    Ok(())
}
fn export(s: &State, path: PathBuf) -> Result<()> {
    let mut events: BTreeMap<&str, BTreeMap<&str, Vec<&Record>>> = BTreeMap::new();
    let mut account = vec![];
    for r in s.records.values() {
        if r.source.event_slug.is_empty() {
            account.push(r)
        } else {
            events
                .entry(&r.source.event_slug)
                .or_default()
                .entry(&r.source.condition_id)
                .or_default()
                .push(r)
        }
    }
    let events:Vec<_>=events.into_iter().map(|(event,conditions)|json!({"event_slug":event,"counted_source_trade_units":1,"conditions":conditions.into_iter().map(|(condition,mut records)|{records.sort_by_key(|r|r.source.timestamp);json!({"condition_id":condition,"annotations":records})}).collect::<Vec<_>>()})).collect();
    std::fs::write(
        path,
        serde_json::to_vec_pretty(
            &json!({"summary":summary(s),"events":events,"positions":s.positions,"account_flows":account,"source_annotations":s.source_annotations,"source_queue":s.source_queue,"warning":"simulation is not actual execution; lifecycle source records do not close our positions"}),
        )?,
    )?;
    Ok(())
}
fn demo(original: &Config) -> Result<()> {
    let fixture: Value = serde_json::from_str(include_str!("../fixtures/demo.json"))?;
    let mut c = original.clone();
    c.copy_ratio = D::ONE;
    // This offline lifecycle example uses small synthetic fills, not the running strategy.
    c.source_buy_cash_threshold = D::ZERO;
    c.sizing = "ratio".into();
    c.paper_cash = D::from(100);
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = c.state_dir.join(format!("demo-{stamp}"));
    let store = Store::open(&dir, &Mode::DryRun)?;
    let time = now();
    let base = time - 10;
    let mut s = State::new(
        Mode::DryRun,
        c.source_wallet.clone(),
        c.fingerprint(),
        c.paper_cash,
        base,
    );
    for x in fixture["activities"]
        .as_array()
        .context("demo activities missing")?
    {
        let offset = x["offset"].as_i64().unwrap();
        let size = dec(&x["size"])?;
        let price = dec(&x["price"])?;
        let raw = json!({"proxy_wallet":c.source_wallet,"timestamp":base+offset,"event_slug":"demo-toronto-high-temperature","condition_id":format!("0x{:0>64}",x["condition"].as_str().unwrap()),"token_id":x["token"],"type":x["type"],"side":x["side"],"outcome":x["outcome"],"outcome_index":if x["outcome"]=="No"{1}else{0},"size":size.to_string(),"price":price.to_string(),"usdc_size":(size*price).to_string(),"transaction_hash":format!("0x{offset:064x}"),"notice":fixture["notice"]});
        let a = Activity::parse(raw)?;
        let id = a.id.clone();
        if a.kind != "TRADE" {
            s.records.insert(
                id,
                record(a, "observed", "demo_lifecycle_record_only", time),
            );
            store.save(&s)?;
            continue;
        }
        let market = Market {
            condition_id: a.condition_id.clone(),
            event_slug: a.event_slug.clone(),
            token_id: a.token_id.clone(),
            outcome: a.outcome.clone(),
            accepting_orders: true,
            closed: false,
            neg_risk: false,
            tick_size: D::new(1, 2),
            min_order_size: D::ONE,
            fee_rate: D::new(5, 2),
            fee_exponent: 1,
        };
        let book = Book {
            timestamp_ms: time * 1000,
            received_at: time,
            bids: vec![Level {
                price: D::new(40, 2),
                size: D::from(1000),
            }],
            asks: vec![Level {
                price: D::new(41, 2),
                size: D::from(1000),
            }],
        };
        match engine::plan(&a, &c, &s, &market, &book, time)? {
            Plan::Order(intent) => {
                let mut r = record(a, "prepared", "synthetic_demo_intent", time);
                r.intent = Some(intent.clone());
                if intent.side == "BUY" {
                    s.reserved_cash += intent.max_cash;
                }
                s.records.insert(id.clone(), r);
                store.save(&s)?;
                fill_commit(&mut s, &store, &id, engine::simulate(&intent, &book)?)?;
            }
            Plan::Skip(reason) | Plan::RecordOnly(reason) => {
                s.records.insert(id, record(a, "skipped", &reason, time));
                store.save(&s)?;
            }
        }
    }
    let reloaded = store.load()?.context("demo persisted ledger missing")?;
    let before = serde_json::to_value(&s)?;
    let after = serde_json::to_value(&reloaded)?;
    if before != after {
        bail!("demo restart data mismatch")
    }
    let output = dir.join("events.json");
    export(&s, output.clone())?;
    println!(
        "{}",
        json!({"說明":fixture["notice"],"演示比例":"僅合成演示使用100%，正式乾跑配置未修改","重啟回讀一致":true,"事件樹":output,"摘要":summary(&s)})
    );
    Ok(())
}
#[tokio::main]
async fn main() -> Result<()> {
    let a = args()?;
    if a.command == "recover-source" && !a.dry {
        bail!("recover-source requires --dry-run and never reads credentials")
    }
    let c = Config::load(&a.config)?;
    if a.command == "demo" {
        if !a.dry {
            bail!("demo requires --dry-run and never reads credentials")
        };
        return demo(&c);
    }
    let (mode, creds) = Credentials::load(&c.credentials_file, a.dry)?;
    if a.command == "check" {
        println!(
            "{}",
            json!({"模式":mode,"強制乾跑":a.dry,"憑證內容":"不顯示，不自動衍生","金額方式":c.sizing,"比例":c.copy_ratio,"來源單筆買入門檻":c.source_buy_cash_threshold,"門檻比較":"嚴格大於；賣出不受此門檻限制","單事件成本上限":c.max_event_cost,"驗證":"僅本機配置；未認證、未下單","生命週期":"合併、拆分、贖回只記錄"})
        );
        return Ok(());
    }
    if ["status", "export"].contains(&a.command.as_str()) {
        let s = Store::snapshot(&c.state_dir, &mode)?
            .context("no ledger yet; run once --dry-run first")?;
        if a.command == "status" {
            println!("{}", serde_json::to_string_pretty(&summary(&s))?)
        } else {
            export(
                &s,
                a.output.unwrap_or_else(|| c.state_dir.join("events.json")),
            )?;
        }
        return Ok(());
    }
    let store = Store::open(&c.state_dir, &mode)?;
    let existing = store.load()?;
    bilberry_copybot::control::install()?;
    let api = PublicClient::new()?;
    if a.command == "recover-source" {
        let s = existing.context("source recovery requires an existing ledger")?;
        if s.config_fingerprint != c.fingerprint()
            || s.source_wallet != c.source_wallet.to_lowercase()
        {
            bail!("source recovery requires unchanged configuration and source account")
        }
        bilberry_copybot::control::check(&c.stop_file)?;
        let end = now();
        api.freshness(c.max_feed_age_secs).await?;
        let rows = api
            .activity(
                &c.source_wallet,
                (s.watermark - c.overlap_seconds).max(1),
                end,
                c.max_pages,
            )
            .await?;
        let next = recover_dry_source(&s, rows, c.overlap_seconds, end)?;
        store.save(&next)?;
        println!(
            "{}",
            json!({"來源核對":"完整通過；已解除來源停止，未推進時間或補單", "補註數":next.source_annotations.len(), "摘要":summary(&next)})
        );
        return Ok(());
    }
    let mut live = if mode == Mode::Live {
        if a.command != "reconcile" {
            api.ensure_region().await?;
        }
        Some(
            LiveExecutor::new(
                creds.context("missing complete credentials")?,
                c.stop_file.clone(),
            )
            .await?,
        )
    } else {
        None
    };
    let initial = if let Some(l) = live.as_ref() {
        l.cash_balance().await?
    } else {
        c.paper_cash
    };
    let mut s = existing.unwrap_or_else(|| {
        State::new(
            mode.clone(),
            c.source_wallet.to_lowercase(),
            c.fingerprint(),
            initial,
            now(),
        )
    });
    if s.mode != mode || s.source_wallet != c.source_wallet.to_lowercase() {
        bail!("account identity or execution mode mismatch")
    }
    if s.config_fingerprint != c.fingerprint() {
        if !a.accept_config || s.records.values().any(|r| pending(&r.status)) {
            bail!(
                "configuration changed; inspect and use --accept-config-change only without pending orders"
            )
        };
        s.config_fingerprint = c.fingerprint();
    }
    if let Some(l) = live.as_ref() {
        let identity = l.identity();
        if s.follower_identity.as_ref().is_some_and(|i| i != &identity) {
            bail!("different live wallet cannot reuse this ledger")
        };
        s.follower_identity = Some(identity);
    }
    if s.halted.is_none() && s.records.values().any(|r| pending(&r.status)) {
        s.halted = Some("restart_with_pending_order".into());
    }
    store.save(&s)?;
    if a.command == "reconcile" {
        if let Some(l) = live.as_mut() {
            reconcile_all(&mut s, &store, l).await?;
        } else {
            bail!("dry-run has no external fills to reconcile; pending ledger requires inspection")
        }
        println!("{}", serde_json::to_string_pretty(&summary(&s))?);
        return Ok(());
    }
    if a.command == "once" {
        return one(&mut s, &store, &c, &api, &mut live).await;
    }
    loop {
        if bilberry_copybot::control::requested() {
            println!("已停止；持倉與待確認訂單均保留。");
            break;
        }
        if (s.halted.as_deref() == Some("execution_confirmation_pending")
            || s.halted.as_deref() == Some("restart_with_pending_order"))
            && let Some(l) = live.as_mut()
        {
            if !s
                .records
                .values()
                .filter(|r| pending(&r.status))
                .all(|r| r.order_id.is_some() && r.live_evidence.is_some())
            {
                bail!(
                    "unknown submission without order ID requires independent reconciliation; never resend"
                )
            }
            if let Err(e) = reconcile_all(&mut s, &store, l).await {
                halt(&mut s, &store, None, "execution_reconciliation_unknown")?;
                return Err(e);
            }
            if s.halted.is_some() {
                println!("{}", serde_json::to_string(&summary(&s))?);
                tokio::time::sleep(std::time::Duration::from_secs(c.poll_seconds)).await;
                continue;
            }
        }
        if let Err(e) = one(&mut s, &store, &c, &api, &mut live).await {
            let error = e
                .downcast_ref::<PublicReadStopped>()
                .map(|e| &e.0)
                .unwrap_or(&e);
            log_error(
                "public_read_blocked",
                error,
                json!({"collection_watermark":s.watermark,"queued_sources":s.source_queue.len(),"pending_orders":s.records.values().filter(|r|pending(&r.status)).count(),"mode":s.mode}),
            );
            if !e.is::<PublicReadStopped>() || s.halted.is_some() || c.stop_file.exists() {
                return Err(e);
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(c.poll_seconds)).await;
    }
    Ok(())
}

#[cfg(test)]
fn test_directory(label: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    std::env::temp_dir().join(format!(
        "bilberry-{label}-{}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}

#[cfg(test)]
mod execution_tests {
    use super::*;
    use bilberry_copybot::store::check_overlap;
    fn setup() -> (State, Store, String, Fill) {
        let ts = now();
        let a=Activity::parse(json!({"proxy_wallet":"0x1111111111111111111111111111111111111111","timestamp":ts-1,"condition_id":"condition","event_slug":"single-event","token_id":"101","type":"TRADE","side":"BUY","outcome":"Yes","size":"100","price":"0.5","usdc_size":"50","transaction_hash":"test-hash"})).unwrap();
        let mut s = State::new(
            Mode::DryRun,
            a.wallet.clone(),
            "config".into(),
            D::from(100),
            ts - 2,
        );
        let id = a.id.clone();
        let intent = OrderIntent {
            id: "intent".into(),
            source_id: id.clone(),
            event_slug: a.event_slug.clone(),
            condition_id: a.condition_id.clone(),
            token_id: a.token_id.clone(),
            side: "BUY".into(),
            quantity: D::from(10),
            limit_price: D::new(5, 1),
            max_cash: D::from(6),
            fee_rate: D::new(5, 2),
            fee_exponent: 1,
            tick_size: D::new(1, 2),
            neg_risk: false,
            source_size: D::from(100),
            created_at: ts - 1,
            expires_at: ts + 10,
        };
        let mut r = record(a, "prepared", "before-submit", ts);
        r.intent = Some(intent);
        s.records.insert(id.clone(), r);
        s.reserved_cash = D::from(6);
        let dir = test_directory("commit");
        let store = Store::open(&dir, &Mode::DryRun).unwrap();
        store.save(&s).unwrap();
        let fill = Fill {
            order_id: "dry-intent".into(),
            quantity: D::from(10),
            cash: D::new(51, 1),
            fee: D::new(1, 1),
            confirmed: true,
            simulation: true,
        };
        (s, store, id, fill)
    }
    #[test]
    fn restart_and_duplicate_confirmation_never_book_twice() {
        let (mut s, store, id, f) = setup();
        fill_commit(&mut s, &store, &id, f.clone()).unwrap();
        let mut restarted = store.load().unwrap().unwrap();
        let before = serde_json::to_value(&restarted).unwrap();
        assert!(fill_commit(&mut restarted, &store, &id, f).is_err());
        assert_eq!(before, serde_json::to_value(&restarted).unwrap());
        assert_eq!(restarted.reserved_cash, D::ZERO);
        assert_eq!(restarted.positions["101"].quantity, D::from(10));
    }
    #[test]
    fn source_recovery_cannot_clear_a_pending_order_or_its_reserved_cash() {
        let (mut s, _store, id, _) = setup();
        s.halted = Some("source_history_changed".into());
        let before = serde_json::to_value(&s).unwrap();
        let rows = vec![s.records[&id].source.clone()];
        assert!(recover_dry_source(&s, rows, 300, now()).is_err());
        assert_eq!(before, serde_json::to_value(&s).unwrap());
    }
    #[test]
    fn unknown_submit_survives_restart_with_all_funds_reserved() {
        let (mut s, store, id, _) = setup();
        halt(&mut s, &store, Some(&id), "execution_submission_unknown").unwrap();
        let restored = store.load().unwrap().unwrap();
        assert!(restored.halted.is_some());
        assert_eq!(restored.reserved_cash, D::from(6));
        assert!(pending(&restored.records[&id].status));
        assert!(restored.records[&id].order_id.is_none());
        assert!(check_overlap(&restored, &[], restored.started_at, now()).is_err());
    }
}

#[cfg(test)]
mod intake_tests {
    use super::*;
    use bilberry_copybot::{
        read_policy::ReadError,
        store::{check_overlap, validate},
    };
    use std::cell::{Cell, RefCell};

    struct Fake {
        rows: Vec<Activity>,
        invalid_batch: Cell<bool>,
        stale_feed: Cell<bool>,
        fail_market: Cell<bool>,
        market_calls: RefCell<Vec<String>>,
    }
    impl Fake {
        fn new(rows: Vec<Activity>) -> Self {
            Self {
                rows,
                invalid_batch: Cell::new(false),
                stale_feed: Cell::new(false),
                fail_market: Cell::new(false),
                market_calls: RefCell::new(vec![]),
            }
        }
    }
    impl PublicData for Fake {
        async fn activity(&self, _: &str, _: i64, _: i64, _: usize) -> Result<Vec<Activity>> {
            if self.invalid_batch.get() {
                return Err(ReadError::new("activity", "invalid_activity_batch", json!({})).into());
            }
            Ok(self.rows.clone())
        }
        async fn freshness(&self, _: i64) -> Result<FreshnessReport> {
            if self.stale_feed.get() {
                return Err(ReadError::new("freshness", "freshness_rejected", json!({})).into());
            }
            Ok(FreshnessReport {
                received_at: now(),
                computed_at: now(),
                reported_snapshot_age: 0,
                mechanisms: BTreeMap::from([("activity_feed".into(), Some(0))]),
            })
        }
        async fn market_and_book(&self, a: &Activity) -> Result<(Market, Book)> {
            self.market_calls.borrow_mut().push(a.id.clone());
            if self.fail_market.get() {
                return Err(ReadError::new("book", "rate_limit", json!({})).into());
            }
            Ok((
                Market {
                    condition_id: a.condition_id.clone(),
                    event_slug: a.event_slug.clone(),
                    token_id: a.token_id.clone(),
                    outcome: a.outcome.clone(),
                    accepting_orders: true,
                    closed: false,
                    neg_risk: false,
                    tick_size: D::new(1, 2),
                    min_order_size: D::ONE,
                    fee_rate: D::ZERO,
                    fee_exponent: 1,
                },
                Book {
                    timestamp_ms: now() * 1000,
                    received_at: now(),
                    bids: vec![Level {
                        price: D::new(49, 2),
                        size: D::from(1000),
                    }],
                    asks: vec![Level {
                        price: D::new(5, 1),
                        size: D::from(1000),
                    }],
                },
            ))
        }
        async fn ensure_region(&self) -> Result<()> {
            panic!("dry-run intake must never enter live preflight");
        }
    }
    fn trade(side: &str, timestamp: i64) -> Activity {
        Activity::parse(json!({"proxy_wallet":"0x1111111111111111111111111111111111111111","timestamp":timestamp,"condition_id":"condition","event_slug":"one-market","token_id":"101","type":"TRADE","side":side,"outcome":"Yes","size":"402","price":if side=="BUY" {"0.50"} else {"0.49"},"usdc_size":if side=="BUY" {"201"} else {"196.98"},"transaction_hash":side})).unwrap()
    }
    fn setup() -> (State, Store, Config) {
        let mut c = Config::load(&PathBuf::from("config.toml")).unwrap();
        c.source_wallet = trade("BUY", now()).wallet;
        c.state_dir = test_directory("intake");
        c.stop_file = c.state_dir.join("STOP");
        let store = Store::open(&c.state_dir, &Mode::DryRun).unwrap();
        let state = State::new(
            Mode::DryRun,
            c.source_wallet.clone(),
            c.fingerprint(),
            c.paper_cash,
            now() - 120,
        );
        store.save(&state).unwrap();
        (state, store, c)
    }
    #[tokio::test]
    async fn intake_survives_stale_feed_and_restart_then_copies_once_without_reserving_early() {
        let (mut state, store, c) = setup();
        let buy = trade("BUY", now() - 2);
        let mut lifecycle = buy.raw.clone();
        lifecycle["type"] = json!("MERGE");
        lifecycle["side"] = json!("");
        let lifecycle = Activity::parse(lifecycle).unwrap();
        let fake = Fake::new(vec![buy.clone(), lifecycle.clone()]);
        fake.stale_feed.set(true);
        let old_watermark = state.watermark;
        assert!(
            one(&mut state, &store, &c, &fake, &mut None)
                .await
                .unwrap_err()
                .is::<PublicReadStopped>()
        );
        assert!(state.watermark > old_watermark);
        assert_eq!(state.source_queue.len(), 1);
        assert_eq!(state.records[&lifecycle.id].status, "observed");
        assert_eq!(state.reserved_cash, D::ZERO);
        assert_eq!(state.cash, c.paper_cash);
        assert!(fake.market_calls.borrow().is_empty());
        drop(store);
        let store = Store::open(&c.state_dir, &Mode::DryRun).unwrap();
        let mut state = store.load().unwrap().unwrap();
        fake.stale_feed.set(false);
        one(&mut state, &store, &c, &fake, &mut None).await.unwrap();
        assert!(state.source_queue.is_empty());
        assert_eq!(state.records[&buy.id].status, "simulated");
        let cash = state.cash;
        let units = state.positions["101"].quantity;
        one(&mut state, &store, &c, &fake, &mut None).await.unwrap();
        assert_eq!(state.cash, cash);
        assert_eq!(state.positions["101"].quantity, units);
        assert_eq!(fake.market_calls.borrow().len(), 1);
    }
    #[tokio::test]
    async fn expired_queued_source_is_never_chased_after_data_recovers() {
        let (mut state, store, c) = setup();
        assert_eq!(c.max_signal_age_secs, 90);
        let buy = trade("BUY", now() - 91);
        state.source_queue.push(QueuedSource {
            source: buy.clone(),
            observed_at: buy.timestamp + 1,
        });
        store.save(&state).unwrap();
        let fake = Fake::new(vec![buy.clone()]);
        one(&mut state, &store, &c, &fake, &mut None).await.unwrap();
        assert_eq!(
            state.records[&buy.id].reason,
            "source_expired_while_waiting_for_public_data"
        );
        assert!(state.source_queue.is_empty());
        assert!(state.positions.is_empty());
        assert!(fake.market_calls.borrow().is_empty());
        assert_eq!(state.cash, c.paper_cash);
    }
    #[tokio::test]
    async fn invalid_source_batch_never_advances_collection_or_executes_waiting_trade() {
        let (mut state, store, c) = setup();
        let buy = trade("BUY", now() - 2);
        state.source_queue.push(QueuedSource {
            source: buy.clone(),
            observed_at: now(),
        });
        store.save(&state).unwrap();
        let before = serde_json::to_value(&state).unwrap();
        let fake = Fake::new(vec![buy]);
        fake.invalid_batch.set(true);
        assert!(one(&mut state, &store, &c, &fake, &mut None).await.is_err());
        assert_eq!(serde_json::to_value(&state).unwrap(), before);
        assert!(fake.market_calls.borrow().is_empty());
    }
    #[tokio::test]
    async fn waiting_buy_keeps_same_second_sell_in_order_across_restart() {
        let (mut state, store, c) = setup();
        let buy = trade("BUY", now() - 2);
        let sell = trade("SELL", buy.timestamp);
        let fake = Fake::new(vec![buy.clone(), sell.clone()]);
        fake.fail_market.set(true);
        one(&mut state, &store, &c, &fake, &mut None).await.unwrap();
        assert_eq!(state.source_queue.len(), 2);
        assert_eq!(&*fake.market_calls.borrow(), std::slice::from_ref(&buy.id));
        assert_eq!(state.reserved_cash, D::ZERO);
        drop(store);
        let store = Store::open(&c.state_dir, &Mode::DryRun).unwrap();
        let mut state = store.load().unwrap().unwrap();
        fake.fail_market.set(false);
        one(&mut state, &store, &c, &fake, &mut None).await.unwrap();
        assert_eq!(
            &*fake.market_calls.borrow(),
            &[buy.id.clone(), buy.id.clone(), sell.id.clone()]
        );
        assert_eq!(state.records[&buy.id].status, "simulated");
        assert_eq!(state.records[&sell.id].status, "simulated");
        assert!(state.source_queue.is_empty());
        assert_eq!(state.positions["101"].quantity, D::ZERO);
        assert_eq!(state.reserved_cash, D::ZERO);
        validate(&state).unwrap();
    }
    #[test]
    fn queued_source_is_validated_and_included_in_overlap_checks_without_breaking_old_ledgers() {
        let (mut state, _store, _c) = setup();
        let legacy = serde_json::to_value(&state).unwrap();
        assert!(legacy.get("source_queue").is_none());
        assert!(
            serde_json::from_value::<State>(legacy)
                .unwrap()
                .source_queue
                .is_empty()
        );
        let buy = trade("BUY", now() - 2);
        state.source_queue.push(QueuedSource {
            source: buy.clone(),
            observed_at: now(),
        });
        validate(&state).unwrap();
        assert!(check_overlap(&state, &[], state.started_at, now()).is_err());
        check_overlap(&state, std::slice::from_ref(&buy), state.started_at, now()).unwrap();
        state.source_queue.push(state.source_queue[0].clone());
        assert!(validate(&state).is_err());
        state.source_queue.pop();
        state.source_queue[0].source.wallet = "foreign".into();
        assert!(validate(&state).is_err());
        state.source_queue[0].source.wallet = buy.wallet.clone();
        state
            .records
            .insert(buy.id.clone(), record(buy, "skipped", "test", now()));
        assert!(validate(&state).is_err());
    }
}
