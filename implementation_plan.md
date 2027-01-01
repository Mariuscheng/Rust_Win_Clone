# 開源 Rust 現代版 Ghost 系統實作計畫

打造一款跨平台（優先支援 WinPE / Linux Live USB 離線執行）、單一靜態執行檔、具備現代視覺化 TUI 儀表板的開源磁碟映像與對拷工具，解決更換新 M.2 SSD 時的作業系統移轉與長期備份需求。

> [!IMPORTANT]
> **資料安全第一原則**
> 磁碟底層讀寫具有不可逆的破壞性風險。本專案開發初期將全面使用**虛擬磁碟檔（`FileBlockDevice`）**進行端對端實測與位元級校驗，並在實體磁碟寫入階段強制實作「防寫入開機系統碟保護」、「變更差異預覽（Dry-Run Diff）」與「二次確認碼」。

---

## 1. 專案名稱與環境

- **本機工具鏈**：已確認安裝 `rustc 1.101.0` / `cargo 1.101.0`
- **工作目錄**：`c:\Users\mariu\Desktop\window-image`
- **暫定專案 / 執行檔名稱**：`winimg`（若你有偏好的開源名稱，可在動工前直接修改）
- **授權建議**：雙授權 `MIT OR Apache-2.0`（Rust 開源生態標準）

---

## 2. Cargo Workspace 模組架構

採用**核心引擎與介面徹底解耦**的 Workspace 結構，未來若要擴充 GUI 或 Web UI 完全無需重寫底層：

```text
window-image/
├── Cargo.toml                  # Workspace 定義
├── crates/
│   ├── core/                   # 純底層引擎（無 UI 依賴）
│   │   └── src/
│   │       ├── error.rs        # thiserror 強型別錯誤（嚴禁 String 錯誤）
│   │       ├── types.rs        # Newtype 語意型別 (ByteOffset, ChunkIndex, DiskInfo...)
│   │       ├── device/         # 區塊裝置抽象 (FileBlockDevice / Windows / Linux)
│   │       ├── partition/      # MBR / GPT 解析與 Backup GPT 尾端自動修復
│   │       ├── format/         # .wimg 串流映像格式 (chunked zstd + blake3 + sparse)
│   │       └── engine/         # backup / restore / clone / verify 多執行緒管線
│   └── cli/                    # 單一執行檔入口 (CLI + ratatui 視覺化 TUI)
│       └── src/
│           ├── main.rs         # clap 子指令 (list/inspect/backup/restore/clone/verify/tui)
│           └── tui/            # ratatui 現代儀表板 (步驟精靈 / 分區視覺條 / Sparkline)
└── tests/                      # 虛擬磁碟端對端整合測試
```

### 核心設計重點（符合 Rust 最佳實踐）
- **熱路徑零動態派發**：區塊讀寫與管線採用 `enum` 派發或靜態泛型（`impl BlockDevice`），避免 `Box<dyn Trait>`。
- **最小化 `unsafe`**：僅於作業系統原生存取層（Windows `DeviceIoControl` / Linux `ioctl`）封裝，並附上完整 `SAFETY` 註解；格式解析、GPT 修復與壓縮引擎 100% Safe Rust。
- **固定記憶體上限**：串流管線以固定 chunk（預設 4 MiB）搭配 bounded channel 控制緩衝池，在低記憶體 WinPE 環境也能穩定以 GB/s 級別全速對拷。

---

## 3. 開源映像格式設計（`.wimg` v1）

為取代封閉的 `.gho`，設計簡潔、可驗證且抗截斷的串流格式：

| 區段 | 內容 | 用途 |
| :--- | :--- | :--- |
| **Header** | Magic (`WIMG\0\0\0\x01`) + 版本 + JSON/CBOR Metadata | 記錄來源碟容量、Sector Size、Chunk Size、分區表快照與壓縮參數 |
| **Chunk Stream** | 連續資料塊（每塊含 `Zero` / `Zstd` / `Raw` 旗標 + 長度 + `blake3`） | 自動跳過全零扇區、多執行緒高速壓縮、單塊損壞可精準定位 |
| **Footer & Index** | Chunk Offset 索引表 + 整碟原始內容 `blake3` 總雜湊 + Footer Magic | 還原前快速驗證檔案完整性、防止拷貝中斷產生殘缺映像 |

---

## 4. 換新 M.2 SSD 的關鍵自動處理

1. **GPT Backup Header 自動遷移與修復**：
   - 當來源碟（如 500 GB）克隆到新 M.2 SSD（如 2 TB）時，原本位於 500 GB 尾端的 Backup GPT 會變成「不在磁碟尾端」。
   - 引擎寫完資料後，自動讀取新碟 Primary GPT，更新 `BackupLBA`、`LastUsableLBA`，重算 CRC32，並將完整的 Backup Partition Entries + Backup Header 寫入新 SSD 尾端。
2. **相容性檢查警告**：
   - 自動偵測來源是否為 MBR vs GPT、目標容量是否小於來源（提前阻擋並提示），以及偵測來源與目標是否為同一實體磁碟。

---

## 5. 現代視覺化 TUI 設計（`ratatui`）

- **步驟精靈（Wizard Stepper）**：`1. 選擇模式與來源` → `2. 選擇目標` → `3. 變更差異預覽` → `4. 防呆確認` → `5. 執行儀表板` → `6. 校驗總結`
- **視覺化分區條**：直覺對照來源碟與目標碟的 EFI / NTFS / Recovery / 未分配空間比例與 NVMe/SATA/USB 介面類型。
- **防呆確認**：紅框標示目標碟即將被抹除的所有分區，強制輸入目標磁碟確認碼才允許啟動寫入。
- **即時遙測**：進度條、吞吐量折線圖（Sparkline）、跳零節省量、壓縮率、預估剩餘時間（ETA）。

---

## 6. 分階段開發與驗證計畫

### Phase 1：核心引擎與虛擬磁碟端對端驗證（MVP）
- 建立 Workspace 與 `crates/core`、`crates/cli` 骨架。
- 實作 `FileBlockDevice`、GPT/MBR 解析與 **Backup GPT 尾端修復**。
- 實作 `.wimg` 讀寫格式（`zstd` + `blake3` + 全零跳過）與多執行緒 `backup` / `restore` / `clone` / `verify` 引擎。
- **驗證方式**：撰寫自動化整合測試，程式產生含 EFI + NTFS 假分區的 32 MiB 虛擬 GPT 磁碟，實測：
  1. `backup` → `verify` → `restore` 至 64 MiB 虛擬碟，確認前 32 MiB 除 GPT Header 外位元一致、且新 64 MiB 磁碟的 Primary/Backup GPT CRC32 皆完全有效。
  2. `clone` 直接對拷 32 MiB → 64 MiB 虛擬碟並通過相同驗證。

### Phase 2：現代視覺化 TUI 儀表板
- 使用 `ratatui` + `crossterm` 打造上述步驟精靈、視覺化分區條、Dry-Run 差異預覽、確認碼防呆與即時吞吐量 Sparkline。
- 支援 `--mock-dir <目錄>` 模式，讓開發者在開發機上直接載入數個虛擬磁碟檔，安全體驗完整 TUI 流程。

### Phase 3：實體硬碟原生支援（Windows / Linux）
- **Windows**：透過 `windows-sys` 列舉 `\\.\PhysicalDriveN`（取得型號、序號、匯流排類型 NVMe/SATA/USB、容量）、識別目前 OS 開機碟（禁止設為目標）、寫入前自動鎖定並卸載目標磁碟上的所有卷（`FSCTL_LOCK_VOLUME` / `FSCTL_DISMOUNT_VOLUME`）。
- **Linux**：讀取 `/sys/block` 與 `/dev/*`，支援 Linux Live USB 執行環境。
- 產出 WinPE 與 Linux Live USB 製作及使用說明文件。

### Phase 4（後續開源擴充方向）
- 解析 NTFS `$Bitmap`，僅備份已使用叢集（支援「大碟轉小碟」）。
- 克隆後可選自動重新產生目標碟 Disk GUID（避免新舊兩顆碟同時插在主機板上發生簽章衝突）。
- Windows VSS 熱備份模式。
