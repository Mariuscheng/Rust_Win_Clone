# winimg — 現代開源 Rust 磁碟映像與硬碟對拷工具

一款以 Rust 打造的現代化 **Norton Ghost** 替代方案：單一靜態執行檔、支援 **單支 USB 兩階段 Win 11 遷移**（本機內建 WinRE 開機碟 + `WINIMG_DATA` 大容量備份區 + Windows VSS 熱備份）、現代視覺化 TUI 儀表板、多執行緒 `zstd` 壓縮、`blake3` 端到端完整性校驗，以及換上更大容量新 M.2 SSD 時必備的 **Backup GPT 尾端自動修復**。

## 核心特色

- **單支 USB 完整遷移流程（免另載第三方 WinPE / Linux ISO）**：
  - `winimg make-usb` 直接利用本機 Windows 內建 `Winre.wim`，將 USB 切成 **雙分區**：
    - `WINIMG_BOOT`（FAT32，UEFI 開機，自動載入驅動並啟動 `winimg.exe`）
    - `WINIMG_DATA`（NTFS/exFAT，剩餘空間預設存放 `.wimg` 備份檔，突破 4 GiB 單檔限制）
  - **Windows VSS 熱備份（`--vss` / TUI 自動啟用）**：在正常運作的 Win 11 裡，自動針對 `C:` 建立凍結快照並備份至 USB。
  - **TUI 自動掃描 USB 映像檔**：開機進入救援環境後，自動列出 USB 裡的 `*.wimg` 清單，免手打路徑。
- **雙模式串流引擎**：
  - **Disk ↔ Image (`.wimg`)**：4 MiB 分塊多執行緒 `zstd` 壓縮 + 自動跳過全零區塊（Sparse）+ 逐塊與整碟 `BLAKE3` 校驗。
  - **Disk → Disk 直接對拷**：支援舊碟直接克隆至新 SSD。
- **換新 M.2 2280 SATA / NVMe SSD 自動修復與防呆**：
  - **Backup GPT 尾端自動遷移與 CRC32 重算**（從小碟移轉到更大容量新 SSD 時必備）。
  - **邏輯扇區大小（512B / 4096B）一致性防呆**：提前阻擋扇區大小不同導致的 GPT 錯位問題。
  - **三重寫入防呆**：禁止覆寫運作中的系統碟 + 紅框 Diff 預覽 + 強制輸入 `WIPE-XXXX` 確認碼。

---

## 推薦實戰流程：Win 11 備份進 USB → 換上新 M.2 2280 SATA SSD 遷移

### 步驟 0：編譯 Release 執行檔
```powershell
cargo build --release
# 產出單一執行檔：target\release\winimg.exe
```

### 步驟 1：製作「可開機 + 存放備份」雙分區 USB（以系統管理員執行）
```powershell
# 查看你的 USB 隨身碟編號（確認 Bus 顯示 USB，例如 \\.\PhysicalDrive2）
.\target\release\winimg.exe list

# 先用 --dry-run 預覽分割與 WinRE 注入計畫（不改動 USB）
.\target\release\winimg.exe make-usb --disk \\.\PhysicalDrive2 --dry-run

# 確認無誤後正式製作（會清空該 USB 隨身碟！）
.\target\release\winimg.exe make-usb --disk \\.\PhysicalDrive2
```

### 步驟 2：在現有 Win 11 裡將系統碟熱備份進 USB
```powershell
# 預設自動存到 USB 的 WINIMG_DATA\backups\win11_*.wimg，並自動開啟 Windows VSS 凍結快照
.\target\release\winimg.exe backup --source \\.\PhysicalDrive0 --vss

# 或直接打開視覺化 TUI（選 Backup 時會自動偵測 USB 與開啟 VSS）
.\target\release\winimg.exe
```
*(建議備份後用 `winimg verify <路徑>` 或在 TUI 選 Verify 確認 USB 裡的 `.wimg` 通過 BLAKE3 校驗。)*

### 步驟 3：裝上新 M.2 2280 SATA SSD → 插 USB 開機還原
1. 關機，拆下舊系統碟並安裝新的 **M.2 2280 SATA SSD**。
2. 插上這支 USB 隨身碟，進 BIOS 選擇從 USB UEFI 開機。
3. 開機後自動進入 **`winimg` 現代視覺化 TUI**：
   - 選擇 **`USB Image (.wimg) -> New SSD [Migrate]`**。
   - 用上下鍵直接選擇自動偵測到的 `WINIMG_DATA` 內 Win 11 映像檔。
   - 選擇目標為新安裝的 **M.2 2280 SATA SSD**，確認 **Auto-Repair Backup GPT Header: ON**。
   - 輸入目標硬碟 `WIPE-XXXX` 確認碼開始還原。
4. 完成後拔除 USB，輸入 `wpeutil reboot` 重新開機，即進入原本的 Windows 11！

---

## 快速安全體驗（完全不碰真實硬碟）

內建虛擬磁碟安全沙盒模式，可在開發機上安全演練完整 TUI 與 CLI 流程：

```powershell
# 啟動安全示範 TUI（自動建立 32 MiB GPT 虛擬系統碟 + 64 MiB 空白 M.2 虛擬碟）
cargo run -- tui --demo

# 檢查本機已掛載 USB 與自動偵測到的 .wimg
cargo run -- usb-list
```

---

## Workspace 結構

- `crates/core`（`winimg-core`）：零 UI 依賴的核心引擎（`device`、`overlay`、`vss`、`partition`、`format`、`engine`、`usb`、`error`、`types`）。
- `crates/cli`（`winimg`）：`clap` CLI 指令列與 `ratatui` 視覺化 TUI 介面。

## 開發指令

```powershell
cargo check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release
```

## 授權

Dual-licensed under **MIT OR Apache-2.0**.
