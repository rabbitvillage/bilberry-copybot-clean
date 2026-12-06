use bilberry_copybot::{
    config::{Config, Credentials},
    model::Mode,
};
use std::path::PathBuf;

fn folder() -> PathBuf {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let p = PathBuf::from(format!(
        "target/test-artifacts/config-{}-{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}
#[test]
fn absent_and_all_empty_credentials_are_dry() {
    let p = folder().join("credentials.toml");
    assert_eq!(Credentials::load(&p, false).unwrap().0, Mode::DryRun);
    std::fs::write(&p, include_str!("../credentials.example.toml")).unwrap();
    assert_eq!(Credentials::load(&p, false).unwrap().0, Mode::DryRun);
}
#[test]
fn incomplete_credentials_are_error_not_silent_live_or_paper() {
    let p = folder().join("credentials.toml");
    std::fs::write(&p, "api_key = 'offline-test-placeholder'").unwrap();
    assert!(Credentials::load(&p, false).is_err());
}
#[test]
fn force_dry_does_not_even_parse_credentials() {
    let p = folder().join("credentials.toml");
    std::fs::write(&p, "INVALID TOML PRIVATE CONTENT MUST NEVER BE PARSED").unwrap();
    let (m, c) = Credentials::load(&p, true).unwrap();
    assert_eq!(m, Mode::DryRun);
    assert!(c.is_none());
}
#[test]
fn credential_error_does_not_echo_contents() {
    let p = folder().join("credentials.toml");
    std::fs::write(&p, "secret-plaintext-for-error-test").unwrap();
    let error = Credentials::load(&p, false).err().unwrap().to_string();
    assert!(!error.contains("secret-plaintext"));
}
#[test]
fn complete_fields_select_live_without_authentication() {
    let p = folder().join("credentials.toml");
    let text = "private_key='offline-test-only'\napi_key='offline-test-only'\napi_secret='offline-test-only'\napi_passphrase='offline-test-only'\nfunder='0x1111111111111111111111111111111111111111'\nexpected_signer='0x1111111111111111111111111111111111111111'\nsignature_type=0\n";
    std::fs::write(&p, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    assert_eq!(Credentials::load(&p, false).unwrap().0, Mode::Live);
}
#[test]
fn config_rejects_unknown_key_or_nonpositive_budget() {
    let text = include_str!("../config.toml");
    let c: Config = toml::from_str(text).unwrap();
    c.validate().unwrap();
    assert!(toml::from_str::<Config>(&format!("{text}\nmisspelled_risk_limit=9999\n")).is_err());
    let mut c = c;
    c.max_order_cash = rust_decimal::Decimal::ZERO;
    assert!(c.validate().is_err());
}
#[test]
fn paths_are_anchored_to_config_not_callers_directory() {
    let dir = folder();
    let file = dir.join("config.toml");
    std::fs::write(&file, include_str!("../config.toml")).unwrap();
    let c = Config::load(&file).unwrap();
    let canonical = std::fs::canonicalize(&dir).unwrap();
    assert_eq!(c.state_dir, canonical.join("runtime"));
    assert_eq!(c.stop_file, canonical.join("runtime/STOP"));
    assert_eq!(c.credentials_file, canonical.join("credentials.toml"));
}

#[test]
fn source_buy_threshold_is_explicit_nonnegative_and_changes_fingerprint() {
    let text = include_str!("../config.toml");
    let mut c: Config = toml::from_str(text).unwrap();
    assert_eq!(
        c.source_buy_cash_threshold,
        rust_decimal::Decimal::from(200)
    );
    let fingerprint = c.fingerprint();
    c.source_buy_cash_threshold = rust_decimal::Decimal::ZERO;
    c.validate().unwrap();
    assert_ne!(c.fingerprint(), fingerprint);
    c.source_buy_cash_threshold = -rust_decimal::Decimal::ONE;
    assert!(c.validate().is_err());
    let missing = text
        .lines()
        .filter(|line| !line.starts_with("source_buy_cash_threshold"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(toml::from_str::<Config>(&missing).is_err());
}
