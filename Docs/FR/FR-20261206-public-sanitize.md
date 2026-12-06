# FR-20261206：公開版去敏感化（bilberry-copybot）

## 1. 這次改了什麼
- 移除 `NOTE-RETIRED.md`：內含主機商名稱、主機上的部署路徑與雲端備份位置。
- 移除 `runtime/demo-*/`（`dry-run.json`、`dry-run.previous.json`、`events.json`、`process.lock`）：這是執行 `demo` 指令（也包含跑測試時）自動產生的帳冊與事件紀錄，屬於執行產物，不該進版本控管；內容是合成示範資料。
- `.gitignore` 新增 `/runtime/`、`.env`、資料庫、日誌、備份檔等。
- `config.toml`：`source_wallet` 原本是先前去敏留下的文字佔位 `<SOURCE_WALLET>`，會讓設定檢查失敗（程式拒絕啟動、13 支測試失敗）；改為「零地址」並加註解：格式合法、不會跟到任何人，使用者需換成自己要觀察的地址。
- `tests/engine_safety.rs`：測試用錢包常數原本也是 `<SOURCE_WALLET>`，改成合成的假地址（全 `a`），並註明不是真實帳號。
- 新增 `README.md`、`LICENSE`（MIT）、本 FR。

## 2. 為什麼要改
準備以全新歷史公開成 `rabbitvillage/bilberry-copybot-clean`。需要移除維運細節與執行產物；同時讓公開版能直接編譯、通過測試。

## 3. 修改前行為
- `config.toml` 的佔位字不是合法地址：`check`／`once`／`run`／`demo` 一啟動就報「source_wallet must be a complete public wallet address」；`cargo test` 有 21 項失敗（main 內 5 項、engine_safety 16 項；config_modes 也依賴 config.toml）。
- repo 內附一份示範執行產生的帳冊檔。

## 4. 修改後行為
- 預設設定可以啟動；零地址沒有任何成交，乾跑時不會產生任何跟單。
- `cargo test --locked --all-targets` 全部 79 項通過。
- 交易邏輯、風控規則、憑證讀取方式完全沒改。

## 5. 影響檔案
`config.toml`、`tests/engine_safety.rs`、`.gitignore`、`README.md`（新）、`LICENSE`（新）、本 FR（新）；移除 `NOTE-RETIRED.md`、`runtime/demo-*/` 四個檔。

## 6. 是否影響交易、下單、風控或資料判斷
- 交易與風控程式碼（`src/`）沒有任何改動。
- 預設跟隨對象由「無法啟動的佔位字」改為「零地址」：實際效果是不跟任何人。若要使用，必須自行填入真實的公開錢包地址；預設仍是乾跑，憑證檔全空時不會登入或下單。
- **查詢結果不可直接拿去下單**：`status`／`export` 輸出的是本機模擬帳冊，不代表真實持倉。
