# bilberry-copybot

A Rust **copy-trading bot for Polymarket** that follows one public source wallet and
mirrors its trades at a configurable ratio or fixed size, with strict risk limits.
It defaults to **dry-run (paper trading)**: with an empty credentials file it never
authenticates or places orders. Live mode requires an explicit credentials file.

> This software is provided for research. It is not investment advice. Running it in
> live mode can lose money; review the code and limits before using real funds.

## Features

- Polls the public Polymarket Data API for the source wallet's activity and processes
  complete, overlapping batches (no gaps, no duplicates, restart-safe watermark).
- Sizing: `ratio` (source size x `copy_ratio`) or `fixed` (`fixed_buy_cash` per buy).
- Risk gates: per-order / per-event / total / daily-buy caps, daily loss stop,
  absolute and relative slippage limits, signal / order-book / feed age limits,
  minimum source buy size, `STOP` file kill-switch.
- Fees accounted once on buys and once on sells; full order-book depth required.
- Persistent ledger with process lock, atomic writes, config fingerprint
  (changing risk settings requires `--accept-config-change`).
- Live executor via the official `polymarket_client_sdk_v2` (CLOB V2) with
  reconciliation of pending orders after restarts.

## Architecture

| File | Role |
|------|------|
| `src/main.rs` | CLI, main loop, demo |
| `src/config.rs` | `config.toml` / `credentials.toml` loading and validation |
| `src/public.rs` | Public Data / Gamma / CLOB read APIs, geoblock check |
| `src/source.rs` | Source batch verification and recovery |
| `src/engine.rs` | Sizing, risk gates, fills, paper simulation |
| `src/live.rs` | Authenticated live executor (CLOB V2) |
| `src/store.rs` | Ledger persistence and locking |
| `src/model.rs`, `src/read_policy.rs`, `src/control.rs` | Data model, read policy, stop control |
| `fixtures/demo.json` | Synthetic activity for `demo` |
| `deploy/` | Example hardened systemd unit (dry-run) and build script |

## Build & test

Requires Rust 1.93+.

```bash
cargo test --locked --all-targets
cargo build --release --locked
```

## Usage

```bash
# 1. Edit config.toml: set source_wallet to the public wallet to follow and review limits.
# 2. Dry run (no credentials needed):
./target/release/bilberry-copybot check --dry-run
./target/release/bilberry-copybot demo --dry-run          # synthetic demo, writes runtime/demo-*
./target/release/bilberry-copybot once --dry-run
./target/release/bilberry-copybot run --dry-run
./target/release/bilberry-copybot status
./target/release/bilberry-copybot export --output events.json
```

Other commands: `reconcile`, `recover-source --dry-run`. Options: `--config <path>`,
`--accept-config-change`. Create an empty file at `stop_file` to halt new risk.

## Configuration & secrets

- `config.toml` — sizing and risk limits, paths. Ships with the zero address as
  `source_wallet` (follows nobody) — replace it.
- `credentials.toml` — **secrets for live mode** (private key, CLOB API key/secret/passphrase,
  funder, expected signer). Copy `credentials.example.toml`, keep it out of version
  control (`.gitignore` covers it) and set permissions to `0600`. All-empty = dry-run.

Secrets are read from this file rather than environment variables; there are no
environment variables to set.

| Key (`credentials.toml`) | Description |
|------|-------------|
| `private_key` | Signer private key (live only) |
| `api_key` / `api_secret` / `api_passphrase` | Polymarket CLOB API credentials |
| `funder` | Funding (proxy) wallet address |
| `expected_signer` | Address the private key must resolve to (safety check) |
| `signature_type` | Optional; must match the wallet type |

## License

MIT — see [LICENSE](LICENSE).

---

## 繁體中文說明

這是用 Rust 寫的 Polymarket 跟單機器人：觀察一個公開錢包的成交，依比例或固定金額跟單，
並有單筆、單一事件、總額、每日買入、每日虧損、滑價、資料新鮮度等多道風控，以及 `STOP` 檔緊急停止。
**預設為乾跑（模擬帳冊）**：憑證檔全空時不會登入、也不會下單；要實盤必須自行填 `credentials.toml`（權限 0600，不可提交）。

使用前請先把 `config.toml` 的 `source_wallet` 從零地址換成要觀察的公開錢包，並檢查各項額度。
`cargo test --locked --all-targets` 可跑全部檢查。本軟體僅供研究，不構成投資建議；實盤可能虧損。授權為 MIT。
