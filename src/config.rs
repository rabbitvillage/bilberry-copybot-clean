use crate::model::{Mode, hash};
use anyhow::{Context, Result, bail};
use rust_decimal::Decimal as D;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub source_wallet: String,
    pub sizing: String,
    pub copy_ratio: D,
    pub source_buy_cash_threshold: D,
    pub fixed_buy_cash: D,
    pub paper_cash: D,
    pub max_order_cash: D,
    pub max_event_cost: D,
    pub max_total_cost: D,
    pub max_daily_buy_cash: D,
    pub max_daily_loss: D,
    pub max_price_slippage: D,
    pub max_relative_slippage: D,
    pub max_signal_age_secs: i64,
    pub max_book_age_secs: i64,
    pub max_feed_age_secs: i64,
    pub poll_seconds: u64,
    pub overlap_seconds: i64,
    pub max_pages: usize,
    pub state_dir: PathBuf,
    pub credentials_file: PathBuf,
    pub stop_file: PathBuf,
}
impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let canonical = std::fs::canonicalize(path).context("configuration path unavailable")?;
        let base = canonical
            .parent()
            .context("configuration parent unavailable")?;
        let mut c: Self = toml::from_str(&std::fs::read_to_string(&canonical)?)?;
        for p in [&mut c.state_dir, &mut c.credentials_file, &mut c.stop_file] {
            if p.is_relative() {
                *p = base.join(&*p);
            }
        }
        c.validate()?;
        Ok(c)
    }
    pub fn validate(&self) -> Result<()> {
        if !address(&self.source_wallet) {
            bail!("source_wallet must be a complete public wallet address")
        }
        if !["ratio", "fixed"].contains(&self.sizing.as_str()) {
            bail!("sizing must be ratio or fixed")
        }
        if self.source_buy_cash_threshold < D::ZERO {
            bail!("source buy cash threshold must be nonnegative")
        }
        for n in [
            self.copy_ratio,
            self.fixed_buy_cash,
            self.paper_cash,
            self.max_order_cash,
            self.max_event_cost,
            self.max_total_cost,
            self.max_daily_buy_cash,
            self.max_daily_loss,
        ] {
            if n <= D::ZERO {
                bail!("cash and sizing limits must be positive")
            }
        }
        if self.copy_ratio > D::ONE
            || self.max_relative_slippage > D::ONE
            || self.max_relative_slippage < D::ZERO
            || self.max_price_slippage < D::ZERO
            || self.max_price_slippage > D::ONE
        {
            bail!("invalid ratio/slippage")
        }
        if self.max_order_cash > self.max_event_cost || self.max_event_cost > self.max_total_cost {
            bail!("order <= event <= total limits required")
        }
        if self.max_signal_age_secs < 1
            || self.max_book_age_secs < 1
            || self.max_feed_age_secs < 1
            || self.poll_seconds < 1
            || self.overlap_seconds < self.max_signal_age_secs
            || self.max_pages < 1
            || self.max_pages > 1000
        {
            bail!("invalid time or pagination limits")
        }
        Ok(())
    }
    pub fn fingerprint(&self) -> String {
        hash(&serde_json::to_string(self).expect("config serializable"))
    }
}
pub fn address(v: &str) -> bool {
    v.len() == 42 && v.starts_with("0x") && v[2..].bytes().all(|b| b.is_ascii_hexdigit())
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Credentials {
    #[serde(default)]
    pub private_key: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub api_secret: String,
    #[serde(default)]
    pub api_passphrase: String,
    #[serde(default)]
    pub funder: String,
    #[serde(default)]
    pub expected_signer: String,
    #[serde(default)]
    pub signature_type: Option<u8>,
}
impl Credentials {
    pub fn load(path: &Path, force_dry: bool) -> Result<(Mode, Option<Self>)> {
        if force_dry {
            return Ok((Mode::DryRun, None));
        }
        let text = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Mode::DryRun, None)),
            Err(_) => bail!("cannot read credentials file"),
        };
        let c: Self = toml::from_str(&text)
            .map_err(|_| anyhow::anyhow!("credentials file parse error (contents suppressed)"))?;
        let n = [
            &c.private_key,
            &c.api_key,
            &c.api_secret,
            &c.api_passphrase,
            &c.funder,
            &c.expected_signer,
        ]
        .iter()
        .filter(|s| !s.trim().is_empty())
        .count();
        if n == 0 && c.signature_type.is_none() {
            return Ok((Mode::DryRun, None));
        }
        if n != 6 || c.signature_type.is_none() {
            bail!("partial credentials: startup refused; no credentials derived")
        }
        if !address(&c.funder) || !address(&c.expected_signer) || c.signature_type.unwrap() > 3 {
            bail!("invalid wallet identity or signature type")
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if std::fs::metadata(path)
                .context("credential metadata unavailable")?
                .permissions()
                .mode()
                & 0o077
                != 0
            {
                bail!("credentials must be owner-only (0600)")
            }
        }
        Ok((Mode::Live, Some(c)))
    }
}
