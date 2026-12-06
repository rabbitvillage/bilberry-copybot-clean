use crate::model::{Activity, Mode, State};
use anyhow::{Context, Result, bail};
use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

pub fn pending(status: &str) -> bool {
    matches!(status, "prepared" | "submitting" | "submitted" | "unknown")
}

pub struct Store {
    pub path: PathBuf,
    _lock: File,
}
fn state_path(dir: &Path, mode: &Mode) -> PathBuf {
    dir.join(if *mode == Mode::DryRun {
        "dry-run.json"
    } else {
        "live.json"
    })
}
impl Store {
    pub fn open(dir: &Path, mode: &Mode) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("process.lock"))?;
        lock.try_lock()
            .context("another process owns this runtime directory")?;
        Ok(Self {
            path: state_path(dir, mode),
            _lock: lock,
        })
    }
    pub fn load(&self) -> Result<Option<State>> {
        Self::load_path(&self.path)
    }
    /// Atomic rename gives readers one complete snapshot without acquiring the
    /// writer lock. This API never creates a directory, lock, or state file.
    pub fn snapshot(dir: &Path, mode: &Mode) -> Result<Option<State>> {
        Self::load_path(&state_path(dir, mode))
    }
    fn load_path(path: &Path) -> Result<Option<State>> {
        match std::fs::read(path) {
            Ok(bytes) => {
                let state: State = serde_json::from_slice(&bytes)
                    .context("state corrupt: refusing to reset or trade")?;
                validate(&state)?;
                Ok(Some(state))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
    pub fn save(&self, state: &State) -> Result<()> {
        validate(state)?;
        let bytes = serde_json::to_vec_pretty(state)?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let temp = self
            .path
            .with_extension(format!("{}.{}.tmp", std::process::id(), stamp));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        if self.path.exists() {
            std::fs::copy(&self.path, self.path.with_extension("previous.json"))?;
        }
        std::fs::rename(&temp, &self.path)?;
        File::open(self.path.parent().context("missing state parent")?)?.sync_all()?;
        Ok(())
    }
}
pub fn validate(s: &State) -> Result<()> {
    use rust_decimal::Decimal as D;
    if s.version != 1
        || s.cash < D::ZERO
        || s.reserved_cash < D::ZERO
        || s.reserved_cash > s.cash
        || s.watermark < s.started_at
    {
        bail!("invalid state version, timestamps or cash")
    }
    let mut realized = D::ZERO;
    for (id, r) in &s.records {
        if id != &r.source.id || !r.source.wallet.eq_ignore_ascii_case(&s.source_wallet) {
            bail!("record identity corrupt")
        }
        if ![
            "observed",
            "skipped",
            "prepared",
            "submitting",
            "submitted",
            "unknown",
            "rejected",
            "filled",
            "simulated",
        ]
        .contains(&r.status.as_str())
        {
            bail!("unknown stored execution status")
        }
        if pending(&r.status) && r.intent.is_none() {
            bail!("pending operation has no reserved intent")
        }
        if let Some(i) = &r.intent
            && (i.source_id != *id
                || i.token_id != r.source.token_id
                || i.condition_id != r.source.condition_id
                || i.event_slug != r.source.event_slug
                || i.side != r.source.side)
        {
            bail!("stored intent differs from source identity")
        }
        if matches!(r.status.as_str(), "filled" | "simulated") {
            let f = r.fill.as_ref().context("completed operation has no fill")?;
            if !f.confirmed
                || f.simulation != (s.mode == Mode::DryRun)
                || (r.status == "simulated") != f.simulation
            {
                bail!("stored fill mode or confirmation mismatch")
            }
            realized = realized
                .checked_add(r.realized)
                .context("stored pnl overflow")?;
        } else if r.fill.is_some() || r.realized != D::ZERO {
            bail!("non-final operation contains booked fill")
        }
    }
    let mut cost = D::ZERO;
    let mut queued_ids = BTreeSet::new();
    for queued in &s.source_queue {
        let a = &queued.source;
        if !queued_ids.insert(&a.id)
            || s.records.contains_key(&a.id)
            || !a.wallet.eq_ignore_ascii_case(&s.source_wallet)
            || a.kind != "TRADE"
            || a.timestamp < s.started_at
            || a.size <= D::ZERO
            || a.price <= D::ZERO
            || a.price >= D::ONE
            || a.cash < D::ZERO
        {
            bail!("invalid or duplicate queued source activity")
        }
    }
    for annotation in &s.source_annotations {
        let original = s
            .records
            .get(&annotation.source_id)
            .context("source annotation has no original record")?;
        if original.status != "observed"
            || original.intent.is_some()
            || original.fill.is_some()
            || !original
                .source
                .same_lifecycle_economics(&annotation.replacement)
        {
            bail!("source annotation changes economics or an executable record")
        }
    }
    for p in s.positions.values() {
        if p.quantity < D::ZERO
            || p.cost < D::ZERO
            || p.source_units < D::ZERO
            || p.quantity == D::ZERO && (p.cost != D::ZERO || p.source_units != D::ZERO)
        {
            bail!("invalid stored position")
        };
        cost = cost.checked_add(p.cost).context("stored cost overflow")?;
    }
    let lhs = s
        .initial_cash
        .checked_add(realized)
        .context("stored cash overflow")?;
    let rhs = s.cash.checked_add(cost).context("stored cost overflow")?;
    if (lhs - rhs).abs() > D::new(1, 18) {
        bail!("cash, booked pnl and position cost do not conserve")
    }
    let reserved = s
        .records
        .values()
        .filter(|r| pending(&r.status))
        .filter_map(|r| r.intent.as_ref())
        .filter(|i| i.side == "BUY")
        .map(|i| i.max_cash)
        .sum::<D>();
    if reserved != s.reserved_cash {
        bail!("reserved funds do not match unresolved order intents")
    }
    Ok(())
}
pub fn check_overlap(state: &State, rows: &[Activity], start: i64, end: i64) -> Result<()> {
    let ids: BTreeSet<_> = rows.iter().map(|r| r.id.as_str()).collect();
    if ids.len() != rows.len() {
        bail!("source activity identifiers are not unique")
    }
    for source in state
        .records
        .values()
        .map(|r| &r.source)
        .chain(state.source_queue.iter().map(|q| &q.source))
    {
        if source.timestamp >= start && source.timestamp <= end && !ids.contains(source.id.as_str())
        {
            bail!(
                "previous source row disappeared or changed: id={} timestamp={} type={}; source reconciliation required",
                source.id,
                source.timestamp,
                source.kind
            )
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;
    fn directory() -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        PathBuf::from(format!(
            "target/test-artifacts/store-{}-{n}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ))
    }
    #[test]
    fn process_lock_and_mode_separation() {
        let dir = directory();
        let a = Store::open(&dir, &Mode::DryRun).unwrap();
        assert!(Store::open(&dir, &Mode::Live).is_err());
        let s = State::new(
            Mode::DryRun,
            "wallet".into(),
            "config".into(),
            Decimal::from(100),
            100,
        );
        a.save(&s).unwrap();
        assert_eq!(a.load().unwrap().unwrap().cash, Decimal::from(100));
        assert_eq!(
            Store::snapshot(&dir, &Mode::DryRun).unwrap().unwrap().cash,
            Decimal::from(100)
        );
        assert!(Store::snapshot(&dir, &Mode::Live).unwrap().is_none());
        drop(a);
        let live = Store::open(&dir, &Mode::Live).unwrap();
        assert!(live.load().unwrap().is_none());
    }
    #[test]
    fn corrupt_state_never_becomes_empty() {
        let dir = directory();
        let store = Store::open(&dir, &Mode::DryRun).unwrap();
        std::fs::write(&store.path, b"{broken").unwrap();
        assert!(store.load().is_err());
    }
    #[test]
    fn unresolved_reservation_cannot_be_forgotten() {
        let mut s = State::new(
            Mode::Live,
            "wallet".into(),
            "config".into(),
            Decimal::from(100),
            100,
        );
        s.reserved_cash = Decimal::ONE;
        assert!(validate(&s).is_err());
    }
}
