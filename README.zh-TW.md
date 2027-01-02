<div align="center">

# winimg — 現代開源 Rust 磁碟映像與硬碟對拷工具

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Rust](https://img.shields.io/badge/rust-edition%202024-orange.svg)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20WinRE%20%7C%20Linux-lightgrey.svg)](#)

[English](README.md) | **繁體中文說明書**

</div>

---

一款以 Rust 打造的現代化 **Norton Ghost** 替代方案：單一靜態執行檔（啟用 `+crt-static`，WinPE / WinRE 免 `VCRUNTIME140.dll` 直接執行）、支援 **全螢幕離線救援開機 USB/SSD** 與 **Windows VSS 熱備份**、現代視覺化 `ratatui` TUI 儀表板、多執行緒 `zstd` 壓縮、`blake3` 端到端完整性校驗，以及換上更大容量新 M.2 SSD 時必備的 **Backup GPT 尾端自動修復**。

## 核心特色

- **自建免下載 UEFI 救援開機碟（`winimg make-usb`）**：
  - 直接利用本機 Windows 內建的 `Winre.wim`，將 USB 隨身碟／外接 SSD 切成 **雙分區**：
    - `WINIMG_BOOT`（FAT32，1.5 GiB，UEFI 開機，自動載入儲存驅動並以**全螢幕**啟動 `winimg.exe`）
    - `WINIMG_DATA`（NTFS / exFAT，剩餘空間預設存放 `.wimg` 備份檔，突破 FAT32 4 GiB 單檔限制）
  - **TUI 自動掃描與管理映像檔**：進救援環境後自動列出所有外接磁碟上的 `*.wimg` 清單，並內建 **`Manage / Delete .wimg Backups`** 方便刪除殘留或舊備份。
- **雙模式串流引擎**：
  - **Disk ↔ Image (`.wimg`)**：4 MiB 分塊多執行緒 `zstd` 壓縮 + 自動跳過全零區塊（Sparse）+ 逐塊與整碟 `BLAKE3` 校驗。
  - **Disk → Disk 直接對拷**：支援舊碟直接克隆至新 SSD（完全不佔映像空間）。
  - **Windows VSS 熱備份（`--vss`）**：可在運作中的 Windows 11 內透過凍結快照備份 `C:`。
- **換新 M.2 2280 SATA / NVMe SSD 自動修復與防呆**：
  - **Backup GPT 尾端自動遷移與 CRC32 重算**（從小碟移轉到更大容量新 SSD 時必備）。
  - **邏輯扇區大小（512B / 4096B）一致性防呆**：提前阻擋扇區大小不同導致的 GPT 錯位問題。
  - **多重安全防護**：禁止覆寫運作中的系統碟 + 紅框 Diff 預覽 + 強制輸入 `WIPE-XXXX` 確認碼 + 傳輸中防誤按取消二次確認。

---

## 完整實戰操作說明書（開機碟 + 256GB 備用外接 SSD 遷移指南）

> **適用情境**：原本筆電（如 Samsung Notebook 7 Spin 256GB）系統已使用約 200+ GB，使用**「開機碟／256GB 備用外接 SSD（含 `WINIMG_BOOT` + `WINIMG_DATA`）」**將完整 Windows 11 無痛移轉到全新 **M.2 2280 SATA / NVMe SSD**。

### 事前準備與檢查（換碟前先在原本筆電確認）

1. **檢查空間與 BitLocker**（在原本 Win 11 開「以系統管理員身分執行」的 PowerShell）：
   ```powershell
   # 1. 確認 BitLocker / 裝置加密為 Off（開著加密會讓壓縮率掉到 1.0x，換碟也可能觸發復原金鑰）
   manage-bde -status

   # 2. （選用）暫時關閉休眠檔與執行 TRIM，可節省 8～20 GB 空間並加快備份
   powercfg -h off
   Optimize-Volume -DriveLetter C -ReTrim -Verbose
   ```
2. **準備 256GB 備用外接 SSD**：
   - 透過 USB 外接盒插上電腦，確認檔案系統為 **NTFS 或 exFAT**（⚠️ 切勿用 FAT32，單檔超過 4 GB 會失敗）。
   - 確保可用空間足夠（原 256GB SSD 已用 222 GB 經壓縮後約需 **120～160 GiB**；256GB 外接 SSD 切完開機區後 `WINIMG_DATA` 仍有約 **231 GiB**，空間充裕且寫入速度比 SD 卡快 5～10 倍！）。
3. **全程插電**：備份與還原過程中，筆電務必插著電源變壓器，且不要合上螢幕蓋子。

---

### 階段一：製作 `winimg` UEFI 開機救援碟（已有開機碟可跳過）

> 若你已經做好並驗證過開機碟（內含 `WINIMG_BOOT` + `WINIMG_DATA`），**可以直接跳到階段二**；若只需要把新版 `winimg.exe` 寫入現有 `Y:\sources\boot.wim`，直接右鍵以系統管理員執行 [update_boot_wim.bat](update_boot_wim.bat) 即可！

全新製作開機 USB / 外接 SSD 時，在開發機開「**以系統管理員身分執行**」的 PowerShell：

```powershell
cd C:\Users\mariu\Desktop\window-image

# 1. 編譯靜態單一執行檔（已透過 .cargo/config.toml 啟用 +crt-static）
cargo build --release

# 2. 列出實體硬碟，記下要做成開機碟的 USB 編號（例如 \\.\PhysicalDrive2）
.\target\release\winimg.exe list

# 3. 先用 --dry-run 預覽分割與 Winre.wim 偵測結果（不改動磁碟）
.\target\release\winimg.exe make-usb --disk \\.\PhysicalDrive2 --data-fs exfat --dry-run

# 4. 確認無誤後正式製作（⚠️ 會清空目標 USB！輸入全大寫 YES 確認）
.\target\release\winimg.exe make-usb --disk \\.\PhysicalDrive2 --data-fs exfat
```

*(若電腦裝有防毒軟體如 Bitdefender 導致 `diskpart` 出現「存取被拒」，請暫時關閉即時防護 5 分鐘，製作完成後再開啟。)*

---

### 階段二：進離線救援環境，把舊 256GB Win 11 備份到 256GB 備用外接 SSD

1. **插上開機碟／備用 SSD**（並插上筆電電源線）。
2. **進入 UEFI 開機選單**：
   - 開機連按 **`F10`**（Samsung 筆電）選擇你的 USB 外接碟開機。
   - 若看不到 USB 開機項，重開按 **`F2`** 進 BIOS 確認：
     - `Fast BIOS Mode` → **`Disabled`**
     - `Secure Boot Control` → **`Disabled`**
     - `OS Mode Selection` → **`UEFI OS`**（⚠️ 勿選 `CSM OS`）
     - `TPM 2.0` → 保持 **`Enabled`**（⚠️ 切勿 Clear TPM）
3. **確認 256GB 備用 SSD 的磁碟機代號（若有同時插多顆外接碟時）**：
   - 開機自動全螢幕進入 `winimg` UI 後，確認頂部綠色標籤 `[USB READY: X:\]`；如果不確定代號，可先按 **`q`** 退回命令列輸入 **`winimg usb-list`** 查看各磁碟容量與代號，再輸入 **`winimg`** 回到 UI。
4. **在 `winimg` UI 執行備份**：
   - **1.Mode**：選 **`Disk -> USB Image (.wimg) [Win 11 Backup]`**，按 `Enter`。
   - **2.Source**：選筆電內建 **256GB 舊系統碟**（容量約 **`238.47 GiB`**、下方彩色分區條顯示 `[EFI][NTFS/Win][Recovery]`），按 `Enter`。
   - **3.Target**：確認預設帶入的路徑指向 `WINIMG_DATA`（約 231 GiB 剩餘空間的 256GB 備用 SSD），例如 `E:\backups\win11_xxxx.wimg`，按 `Enter`。
   - **4.Diff Preview**：
     - `Windows VSS Live Snapshot` 保持 **`OFF`**（已在離線環境，無需 VSS）。
     - `Zstd Compression Level` 維持 **`3`**。
     - 按 `Enter` 開始備份！（寫入外接 SSD 通常約 **10～20 分鐘**完成；傳輸中若不小心碰到 `Esc`/`c` 會跳出確認視窗不會誤取消）。
5. **⭐ 拆機前必做：驗證 `.wimg` 100% 完好！**
   - 備份完成看到 **`✔ Operation Completed Successfully`** 後，按 `Enter` 回主選單。
   - 選第 4 項 **`Verify Image (.wimg)`** → 用上下鍵選剛備份好的 `.wimg` 檔 → 按 `Enter` 跑完整 `BLAKE3` 驗證。
   - 確認看到 **`✔ Operation Completed Successfully`** 才安全關機拆機！
6. **安全關機**：按 `q` 退出 UI，輸入 **`wpeutil shutdown`** 讓筆電完全關機。

---

### 階段三：換上新 M.2 2280 SATA SSD → 還原並開機！

1. 拔掉電源線與所有 USB，拆下舊 256GB SSD，裝上全新 **M.2 2280 SATA SSD**。
2. 鎖好背蓋、插回電源線，重新插上 **256GB 開機＋備份 SSD**。
3. 開機按 **`F10`** 從 USB 開機，自動全螢幕進入 **`winimg` UI**。
4. **執行還原**：
   - **1.Mode**：選 **`USB Image (.wimg) -> New SSD [Migrate]`**，按 `Enter`。
   - **2.Source**：畫面會自動掃描列出 `WINIMG_DATA` 裡的 **`win11_*.wimg`**，用上下鍵選中它按 `Enter`。
   - **3.Target**：選新裝上的 **M.2 2280 SATA SSD**（顯示 `Uninitialized` 空白碟），按 `Enter`。
   - **4.Diff Preview**：
     - 確認 **`[G] Auto-Repair Backup GPT Header: ON`**（自動將備份 GPT 標頭修復至新 SSD 尾端！）。
     - 確認 **`Checks: Capacity OK | Sector Size Match OK`**，按 `Enter`。
   - **5.Safety Confirm**：依紅框提示輸入目標硬碟專屬確認碼 **`WIPE-XXXX`** 後按 `Enter` 開始還原。
5. **完成重開機**：
   - 看到 **`✔ Operation Completed Successfully`** 且 **`GPT Tail Repair: Repaired & relocated Backup GPT to SSD tail`**。
   - 按 `q` 退出 UI，**拔除 USB 外接 SSD**。
   - 輸入 **`wpeutil reboot`** 重新開機，即直接進入原本完整的 Windows 11！

---

### 階段四：進新 SSD 的 Windows 11 後收尾

1. **延伸新 SSD 多出來的空間**：
   - 右鍵點「開始」→ **磁碟管理** → 可以看到新 M.2 SSD 右側有「未配置」空間。
   - 若右邊緊鄰著 `C:`，可直接右鍵 `C:` 選「延伸磁碟區」；若中間隔著 `Windows Recovery` 修復磁區，也可直接在未配置空間「新增簡單磁碟區」當作 `D:` 資料槽。
2. **還原設定（選用）**：
   - 若事前有關閉休眠檔，開系統管理員 PowerShell 執行 `powercfg -h on` 開回。
   - 若事前在 BIOS 暫時關閉了 `Secure Boot Control`，可重開進 BIOS 重新改回 `Enabled`。

---

## 替代方案：若備有 M.2 USB 外接盒，直接對拷（Disk → Disk）

若買新 M.2 時同時有 USB-M.2 外接盒，連備份檔都不用做：
1. 將新 M.2 裝進外接盒插上筆電，插上開機碟按 `F10` 進 `winimg` UI。
2. 選 **`Disk -> Disk Direct Clone`** → 來源選舊 256GB SSD → 目標選外接盒裡的新 M.2 → 保持 `GPT Repair: ON` → 輸入 `WIPE-XXXX` 直接對拷（約 10 分鐘）。
3. 關機把新 M.2 裝進筆電即可開機。

---

## WinRE 救援環境常用指令速查與排錯（FAQ）

| 情境 / 問題 | 處理方式 |
| :--- | :--- |
| **進救援環境後退出 UI 想重開** | 在命令列輸入 `winimg` |
| **刪除取消或寫失敗的殘留 `.wimg`** | 在失敗頁按 **`[d]`**，或回主選單選 **`Manage / Delete .wimg Backups`** 按 **`[d]` / `Delete`** |
| **查看所有外接硬碟代號與剩餘容量** | 按 `q` 退回命令列，輸入 `winimg usb-list` 或 `winimg list` |
| **在 WinRE 正常關機 / 重開機** | 關機：`wpeutil shutdown` ／ 重開：`wpeutil reboot` |
| **`make-usb` 出現 `Diskpart: 存取被拒`** | 1. 檢查 SD 卡側邊 **LOCK** 防寫開關是否解鎖<br>2. 暫時停用防毒軟體（如 **Bitdefender** 即時/勒索防護）與關閉檔案總管視窗後重試 |
| **`make-usb` 出現 `Aborted by user`** | 確認提示必須輸入 **全大寫 `YES`**（或指令加上 `--yes`） |
| **備份中途報 `空間不足 (os error 112)`** | 目標碟空間不足以容納壓縮後映像檔；原系統碟為純唯讀毫髮無傷，按 `[d]` 刪除殘檔並改存至更大空間的外接碟即可 |
| **檢查 `boot.wim` 找不到檔案** | Windows 原始 `Winre.wim` 帶隱藏系統屬性，PowerShell 需加 `-Force`：`Get-ChildItem -Force Y:\sources\boot.wim` |

---

## 快速安全體驗（開發機虛擬碟沙盒，完全不碰真實硬碟）

```powershell
# 啟動安全示範 TUI（自動建立 32 MiB GPT 虛擬系統碟 + 64 MiB 空白 M.2 虛擬碟）
cargo run -- tui --demo

# 檢查本機已掛載 USB 與自動偵測到的 .wimg
cargo run -- usb-list
```

## 開發指令與授權

```powershell
cargo check --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release
```

Dual-licensed under **[MIT](LICENSE-MIT)** OR **[Apache-2.0](LICENSE-APACHE)**.
