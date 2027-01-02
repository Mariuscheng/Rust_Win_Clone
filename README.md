<div align="center">

# winimg

**A modern, open-source Rust alternative to Norton Ghost — single static binary with a visual `ratatui` TUI, `zstd` + `BLAKE3` sparse disk imaging, UEFI WinRE rescue USB builder, Windows VSS live backup, and automatic GPT tail repair for SSD upgrades.**

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Rust](https://img.shields.io/badge/rust-edition%202024-orange.svg)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20WinRE%20%7C%20Linux-lightgrey.svg)](#)

**English** | [繁體中文說明書](README.zh-TW.md)

</div>

---

## Why `winimg`?

Upgrading an old PC or laptop to a new **M.2 SATA / NVMe SSD** usually means reinstalling Windows from scratch or relying on bloated, closed-source cloning tools.

`winimg` compiles to a **single ~2.9 MB zero-dependency executable** (built with `+crt-static` on Windows so it runs directly inside **WinPE / WinRE** without `VCRUNTIME140.dll`), featuring a modern step-by-step TUI dashboard designed to make disk migration fast, transparent, and safe against accidental data loss.

```text
┌─ WINIMG [USB READY: Z:\] 1.Mode > 2.Source > 3.Target > 4.Diff > 5.Confirm > 6.Transfer > 7.Report ─┐
│ ▶ [Disk 0] Samsung 256GB SSD (238.47 GiB) [SATA | GPT | 512B]                                       │
│   └─ [█EFI███████████████NTFS/Win███████████████Rec█]                                               │
│                                                                                                     │
│   [Disk 1] New M.2 2280 SATA SSD (1.00 TiB) [SATA | Uninitialized | 512B]                           │
│   └─ [░░░░░░░░░░░░░░░░░░░░░░░ Unallocated 1.00 TiB ░░░░░░░░░░░░░░░░░░░░░░░]                         │
├─────────────────────────────────────────────────────────────────────────────────────────────────────┤
│ Transferring  64.2% (153.1 GiB / 238.47 GiB)   │ Speed: 412 MiB/s  ▂▃▄▅▆▇▇█▇                        │
│ Written/Stored: 71.4 GiB │ Ratio: 2.14x        │ Zero Skipped: 42.0 GiB │ ETA: 00m 52s              │
└─────────────────────────────────────────────────────────────────────────────────────────────────────┘
```

---

## Key Features

- **Zero-Download Bootable Rescue USB Builder (`winimg make-usb`)**:
  - Uses your PC's own built-in Windows Recovery Environment (`Winre.wim`) via `dism` + `diskpart` + `bcdedit` — no third-party WinPE or Linux ISO required.
  - Creates a **dual-partition GPT USB/SSD**:
    - `WINIMG_BOOT` (FAT32, 1.5 GiB, UEFI bootable — automatically initializes storage drivers and launches `winimg` in **full-screen**).
    - `WINIMG_DATA` (NTFS / exFAT, remaining space — stores large `.wimg` backups without FAT32's 4 GiB limit).
- **Dual-Mode Streaming Engine**:
  - **Disk ↔ Image (`.wimg`)**: 4 MiB chunked parallel `zstd` compression, automatic all-zero sparse chunk skipping, per-chunk + whole-disk `BLAKE3` integrity verification.
  - **Disk → Disk Direct Clone**: Direct sector-level cloning straight onto a new SSD (e.g., via USB-M.2 enclosure) with zero intermediate image storage needed.
  - **Windows VSS Live Backup (`--vss`)**: Safely snapshots mounted NTFS volumes (`C:`) via `Win32_ShadowCopy` while Windows 11 is running.
- **Built for SSD Upgrades & Data Safety**:
  - **Automatic Backup GPT Tail Repair**: Relocates and recalculates Primary & Backup GPT headers (CRC32) to the end of a larger target SSD, with optional **Disk GUID regeneration** (`--regen-guid`) to avoid dual-drive signature collisions.
  - **Sector Size Guard (512B vs 4096B)**: Blocks cloning/restoring across mismatched logical sector sizes to prevent unbootable GPT layouts.
  - **Multi-Layer Safety Guards**: Active OS boot disk write protection, red Dry-Run Diff preview, mandatory `WIPE-XXXX` confirmation code, two-step cancel confirmation during transfers, and built-in `.wimg` backup manager (`Manage / Delete .wimg Backups`).

---

## Quick Safe Tryout (Zero Risk — Virtual Disk Sandbox)

Test the entire TUI and CLI workflow safely on your development machine using synthetic virtual disks (never touches real hardware):

```bash
git clone https://github.com/Mariuscheng/Rust_Win_Clone.git
cd Rust_Win_Clone

# Launch interactive visual TUI with synthetic 32 MiB GPT OS disk + 64 MiB blank M.2 disk
cargo run -- tui --demo
```

---

## Real-World Migration Guide (Win 11 → New M.2 SSD)

### Prerequisites
1. **Disable BitLocker / Device Encryption** on the old Windows 11 machine before backing up (encrypted sectors are incompressible ~1.0x and may trigger recovery key prompts after hardware swap):
   ```powershell
   manage-bde -status
   ```
2. *(Optional)* Reclaim space and zero unused SSD blocks before backup:
   ```powershell
   powercfg -h off
   Optimize-Volume -DriveLetter C -ReTrim -Verbose
   ```
3. Build the static release binary (Windows):
   ```powershell
   cargo build --release
   # Output: target\release\winimg.exe (~2.9 MB, no VCRUNTIME140.dll required)
   ```

### Option 1: Backup to USB / Spare External SSD → Swap SSD → Restore

1. **Create a bootable `winimg` rescue USB / SSD** (run PowerShell as Administrator):
   ```powershell
   .\target\release\winimg.exe list
   .\target\release\winimg.exe make-usb --disk \\.\PhysicalDrive2 --data-fs exfat --dry-run
   .\target\release\winimg.exe make-usb --disk \\.\PhysicalDrive2 --data-fs exfat
   ```
   *(If antivirus software such as Bitdefender blocks `diskpart clean` with Access Denied, temporarily pause real-time protection while creating the bootable drive.)*
2. **Boot from the rescue drive** (`F10` boot menu / `F2` BIOS: set `Fast BIOS Mode = Disabled`, `OS Mode = UEFI OS`, keep `TPM 2.0 = Enabled`). `winimg` launches automatically in full screen.
3. **Back up the old OS drive**:
   - Select **`Disk -> USB Image (.wimg) [Win 11 Backup]`** → choose your old internal SSD → confirm destination path on `WINIMG_DATA` (or another attached backup SSD) → start backup.
4. **Verify before opening the laptop (strongly recommended)**:
   - Return to the main menu → select **`Verify Image (.wimg)`** → confirm whole-disk `BLAKE3` passes.
   - Exit (`q`) and run `wpeutil shutdown`.
5. **Swap in the new M.2 SSD & Restore**:
   - Install the new M.2 SSD, boot from the rescue drive, choose **`USB Image (.wimg) -> New SSD [Migrate]`**, pick the auto-detected `.wimg`, select the new blank SSD, keep **`Auto-Repair Backup GPT Header: ON`**, and enter the `WIPE-XXXX` confirmation code.
   - Once complete, exit (`q`), unplug the rescue drive, and run `wpeutil reboot`.

### Option 2: Direct Clone via USB-to-M.2 Enclosure (Fastest)

If you have a USB-to-M.2 enclosure, boot from the rescue drive with the new M.2 connected via USB, select **`Disk -> Disk Direct Clone`**, clone directly to the new SSD, then swap it into the motherboard slot and boot.

---

## CLI Reference

```text
winimg                     Launch interactive visual TUI (default)
winimg tui --demo          Launch TUI in safe virtual-disk sandbox mode
winimg tui --fullscreen    Launch TUI in full-screen console mode
winimg list                List physical disks and partition tables
winimg usb-list            List mounted USB / WINIMG_DATA volumes and .wimg files
winimg make-usb --disk ... Build dual-partition UEFI WinRE rescue + backup USB
winimg backup -s ...       Back up disk to .wimg (defaults to USB; supports --vss)
winimg inspect <FILE>      Inspect .wimg metadata, partitions, and BLAKE3 hash
winimg verify <FILE>       Verify every chunk and whole-disk BLAKE3 checksum
winimg restore -i ... -t . Restore .wimg to target disk (auto GPT tail repair)
winimg clone -s ... -t ... Direct Disk-to-Disk clone (supports --vss)
winimg delete <FILE>       Safely delete an unwanted/incomplete .wimg file
```

---

## `.wimg` v1 Open Image Format

| Section | Contents | Purpose |
| :--- | :--- | :--- |
| **Header** | Magic (`WIMG\0\0\0\x01`) + version + JSON metadata + CRC32 | Stores source disk size, sector size, chunk size (4 MiB), partition table snapshot, and compression settings |
| **Chunk Stream** | Sequential chunk records (`Zero` / `Zstd` / `Raw` + lengths + per-chunk `BLAKE3`) | Skips all-zero regions, parallel zstd compression, pinpoint corruption detection |
| **Footer & Index** | Chunk file-offset table + whole-disk `BLAKE3` + Footer CRC32 + `WIMGEND1` | Fast truncation detection and end-to-end integrity verification |

---

## Project Architecture

```text
Rust_Win_Clone/
├── Cargo.toml                  # Cargo Workspace (Rust Edition 2024)
├── .cargo/config.toml          # Static CRT (+crt-static) for WinPE / WinRE portability
├── crates/
│   ├── core/                   # winimg-core (zero UI dependencies)
│   │   ├── src/device/         # BlockDevice, FileBlockDevice, Windows, Linux, Overlay, VSS
│   │   ├── src/partition/      # MBR / GPT parser & Backup GPT tail repair engine
│   │   ├── src/format/         # .wimg v1 streaming image reader/writer
│   │   ├── src/engine/         # Multi-threaded backup / restore / clone / verify pipelines
│   │   ├── src/usb/            # USB/volume discovery & UEFI WinRE make-usb builder
│   │   └── tests/              # End-to-end virtual disk integration tests
│   └── cli/                    # winimg binary (clap CLI + ratatui visual TUI)
├── README.md                   # English documentation
└── README.zh-TW.md             # 繁體中文完整實戰說明書
```

### Development & Testing

```bash
cargo check --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release
```

---

## Disclaimer

Disk imaging and cloning tools perform destructive low-level writes to block devices. Although `winimg` includes active OS disk protection, sector-size validation, Dry-Run Diff previews, and mandatory `WIPE-XXXX` confirmation codes, **always back up irreplaceable data and verify your `.wimg` backups before wiping or replacing drives**.

## License

Dual-licensed under **[MIT](LICENSE-MIT)** or **[Apache-2.0](LICENSE-APACHE)** at your option.
