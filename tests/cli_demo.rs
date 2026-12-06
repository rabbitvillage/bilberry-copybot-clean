use std::{path::PathBuf, process::Command};
#[test]
fn source_recovery_requires_explicit_dry_run_before_reading_config_or_credentials() {
    let result = Command::new(env!("CARGO_BIN_EXE_bilberry-copybot"))
        .args([
            "recover-source",
            "--config",
            "/definitely-absent-bilberry-config.toml",
        ])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("recover-source requires --dry-run"));
}
#[test]
fn check_reports_the_paper_entry_threshold_without_authentication() {
    let out = Command::new(env!("CARGO_BIN_EXE_bilberry-copybot"))
        .args(["check", "--dry-run"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["來源單筆買入門檻"], "200");
    assert_eq!(value["模式"], "dry_run");
    assert_eq!(value["強制乾跑"], true);
}

#[test]
fn offline_demo_keeps_one_event_and_does_not_fake_lifecycle_execution() {
    let bin = env!("CARGO_BIN_EXE_bilberry-copybot");
    let out = Command::new(bin)
        .args(["demo", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["摘要"]["模擬成交數"], 3);
    assert_eq!(value["摘要"]["確認實際成交數"], 0);
    assert_eq!(value["摘要"]["來源活動數"], 5);
    assert_eq!(value["重啟回讀一致"], true);
    let p = PathBuf::from(value["事件樹"].as_str().unwrap());
    let data: serde_json::Value = serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap();
    assert_eq!(data["events"].as_array().unwrap().len(), 1);
    assert_eq!(data["events"][0]["conditions"].as_array().unwrap().len(), 2);
    assert_eq!(data["positions"]["101"]["quantity"], "10");
    assert_eq!(data["positions"]["102"]["quantity"], "10");
    let out = Command::new(bin).arg("demo").output().unwrap();
    assert!(!out.status.success());
}
