use std::path::{Path, PathBuf};

use crate::error::{CoreError, Result};
use crate::types::{BusType, DiskInfo};
use crate::usb::{WINIMG_BOOT_LABEL, WINIMG_DATA_LABEL};

pub const DEFAULT_USB_BOOT_SIZE_MB: u32 = 1536;
pub const MIN_USB_CAPACITY_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbDataFs {
    Ntfs,
    ExFat,
}

impl UsbDataFs {
    pub const fn diskpart_name(self) -> &'static str {
        match self {
            Self::Ntfs => "ntfs",
            Self::ExFat => "exfat",
        }
    }
}

#[derive(Debug, Clone)]
pub struct MakeUsbOptions {
    pub disk_path: PathBuf,
    pub boot_size_mb: u32,
    pub data_fs: UsbDataFs,
    pub winimg_exe: PathBuf,
    pub dry_run: bool,
    pub allow_non_usb: bool,
}

#[derive(Debug, Clone)]
pub struct MakeUsbPlan {
    pub disk: DiskInfo,
    pub disk_number: u32,
    pub boot_size_mb: u32,
    pub data_fs: UsbDataFs,
    pub boot_letter: char,
    pub data_letter: char,
    pub winre_source: Option<PathBuf>,
    pub winimg_exe: PathBuf,
    pub diskpart_script: String,
    pub winpeshl_ini: String,
}

#[derive(Debug, Clone)]
pub struct MakeUsbReport {
    pub boot_volume: PathBuf,
    pub data_volume: PathBuf,
    pub backups_dir: PathBuf,
    pub dry_run: bool,
}

/// Generates the `diskpart` script for creating a dual-partition UEFI rescue + data USB:
/// - Partition 1: FAT32 (`WINIMG_BOOT`), bootable UEFI partition containing WinRE + `winimg.exe`
/// - Partition 2: NTFS/exFAT (`WINIMG_DATA`), full remaining space for storing `.wimg` OS backups
pub fn build_diskpart_script(
    disk_number: u32,
    boot_size_mb: u32,
    data_fs: UsbDataFs,
    boot_letter: char,
    data_letter: char,
) -> String {
    format!(
        "select disk {disk_number}\r\n\
         clean\r\n\
         convert gpt\r\n\
         create partition primary size={boot_size_mb}\r\n\
         format fs=fat32 quick label=\"{WINIMG_BOOT_LABEL}\"\r\n\
         assign letter={boot_letter}\r\n\
         create partition primary\r\n\
         format fs={} quick label=\"{WINIMG_DATA_LABEL}\"\r\n\
         assign letter={data_letter}\r\n\
         exit\r\n",
        data_fs.diskpart_name()
    )
}

/// Generates `Windows\System32\winpeshl.ini` so WinRE boots straight into `winimg.exe`.
pub fn build_winpeshl_ini() -> String {
    "[LaunchApps]\r\n\
     %SYSTEMROOT%\\System32\\cmd.exe, /k %SYSTEMROOT%\\System32\\start_winimg.cmd\r\n"
        .to_string()
}

/// Generates `Windows\System32\start_winimg.cmd` which initializes PnP storage drivers
/// (`wpeinit`) so M.2 SATA / NVMe / USB drives appear before launching `winimg.exe`.
pub fn build_start_winimg_cmd() -> String {
    "@echo off\r\n\
     title winimg Rescue Environment\r\n\
     echo Initializing storage & USB drivers (wpeinit)...\r\n\
     wpeinit\r\n\
     echo Launching winimg TUI (Full Screen)...\r\n\
     %SYSTEMROOT%\\System32\\winimg.exe tui --fullscreen\r\n\
     echo.\r\n\
     echo Exited winimg. You are in the WinRE recovery command prompt.\r\n\
     echo Type 'winimg' to re-launch, or 'wpeutil reboot' to reboot.\r\n"
        .to_string()
}

/// Validates target USB disk safety constraints and builds a complete execution plan.
pub fn plan_make_usb(disk: &DiskInfo, opts: &MakeUsbOptions) -> Result<MakeUsbPlan> {
    if disk.is_system_disk {
        return Err(CoreError::ProtectedSystemDisk(disk.id.clone()));
    }
    if !opts.allow_non_usb && disk.bus_type != BusType::Usb {
        return Err(CoreError::UsbBuilderFailed {
            step: "validate_usb_bus",
            detail: "target disk is not reported as USB; pass --allow-non-usb only if you are certain",
        });
    }
    if disk.size_bytes < MIN_USB_CAPACITY_BYTES {
        return Err(CoreError::TargetTooSmall {
            source_bytes: MIN_USB_CAPACITY_BYTES,
            target_bytes: disk.size_bytes,
        });
    }
    let boot_size_mb = opts.boot_size_mb.max(1024);
    let boot_bytes = (boot_size_mb as u64) * 1024 * 1024;
    if disk.size_bytes <= boot_bytes + 512 * 1024 * 1024 {
        return Err(CoreError::TargetTooSmall {
            source_bytes: boot_bytes + 512 * 1024 * 1024,
            target_bytes: disk.size_bytes,
        });
    }

    let disk_number = parse_disk_number_from_id(disk.id.as_str()).unwrap_or(0);
    let (boot_letter, data_letter) = pick_two_free_drive_letters();
    let winre_source = locate_windows_winre_wim();

    let diskpart_script =
        build_diskpart_script(disk_number, boot_size_mb, opts.data_fs, boot_letter, data_letter);
    let winpeshl_ini = build_winpeshl_ini();

    Ok(MakeUsbPlan {
        disk: disk.clone(),
        disk_number,
        boot_size_mb,
        data_fs: opts.data_fs,
        boot_letter,
        data_letter,
        winre_source,
        winimg_exe: opts.winimg_exe.clone(),
        diskpart_script,
        winpeshl_ini,
    })
}

/// Executes the dual-partition UEFI rescue USB build on Windows using built-in OS tools
/// (`diskpart`, `dism`, `bcdedit`) — requiring zero third-party ISO downloads.
#[cfg(windows)]
pub fn execute_make_usb<F>(plan: &MakeUsbPlan, dry_run: bool, mut on_step: F) -> Result<MakeUsbReport>
where
    F: FnMut(&str),
{
    use std::fs;
    use std::process::Command;

    let boot_vol = PathBuf::from(format!("{}:\\", plan.boot_letter));
    let data_vol = PathBuf::from(format!("{}:\\", plan.data_letter));
    let backups_dir = data_vol.join("backups");

    if dry_run {
        on_step("Dry-run mode: no changes written to USB.");
        return Ok(MakeUsbReport {
            boot_volume: boot_vol,
            data_volume: data_vol,
            backups_dir,
            dry_run: true,
        });
    }

    let winre_src = plan.winre_source.as_ref().ok_or(CoreError::UsbBuilderFailed {
        step: "locate_winre",
        detail: "Could not locate built-in Winre.wim (run as Administrator and verify `reagentc /info` shows Windows RE Enabled)",
    })?;

    let work_dir = std::env::temp_dir().join(format!("winimg_usb_{}", std::process::id()));
    let mount_dir = work_dir.join("mount");
    let patched_wim = work_dir.join("boot.wim");
    fs::create_dir_all(&mount_dir)?;

    // Cleanup helper ensures temp mount is discarded if any step fails.
    let result = (|| -> Result<()> {
        on_step("1/6 Copying built-in Windows Recovery Image (Winre.wim)...");
        fs::copy(winre_src, &patched_wim)?;
        // Remove Windows FILE_ATTRIBUTE_READONLY if Winre.wim had it set (function is #[cfg(windows)]).
        if let Ok(meta) = fs::metadata(&patched_wim) {
            let mut perms = meta.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = fs::set_permissions(&patched_wim, perms);
        }

        on_step("2/6 Mounting Winre.wim with DISM and injecting winimg.exe...");
        run_checked(
            "dism.exe",
            &[
                "/Mount-Wim",
                &format!("/WimFile:{}", patched_wim.display()),
                "/Index:1",
                &format!("/MountDir:{}", mount_dir.display()),
            ],
            "dism_mount",
        )?;

        let sys32 = mount_dir.join("Windows").join("System32");
        fs::copy(&plan.winimg_exe, sys32.join("winimg.exe"))?;
        fs::write(sys32.join("winpeshl.ini"), &plan.winpeshl_ini)?;
        fs::write(sys32.join("start_winimg.cmd"), build_start_winimg_cmd())?;

        on_step("3/6 Committing injected boot.wim with DISM...");
        run_checked(
            "dism.exe",
            &[
                "/Unmount-Wim",
                &format!("/MountDir:{}", mount_dir.display()),
                "/Commit",
            ],
            "dism_commit",
        )?;

        on_step("4/6 Partitioning & formatting USB (WINIMG_BOOT FAT32 + WINIMG_DATA)...");
        let dp_path = work_dir.join("partition_usb.txt");
        fs::write(&dp_path, &plan.diskpart_script)?;
        run_checked(
            "diskpart.exe",
            &["/s", &dp_path.to_string_lossy()],
            "diskpart",
        )?;

        on_step("5/6 Installing UEFI Bootloader, Fonts & boot.wim onto WINIMG_BOOT...");
        fs::create_dir_all(boot_vol.join("EFI").join("Boot"))?;
        fs::create_dir_all(boot_vol.join("EFI").join("Microsoft").join("Boot").join("Fonts"))?;
        fs::create_dir_all(boot_vol.join("Boot"))?;
        fs::create_dir_all(boot_vol.join("sources"))?;

        fs::copy(&patched_wim, boot_vol.join("sources").join("boot.wim"))?;
        let boot_wim_dst = boot_vol.join("sources").join("boot.wim");
        let _ = Command::new("attrib.exe")
            .args(["-h", "-s", "-r", &boot_wim_dst.to_string_lossy()])
            .output();

        let win_boot = Path::new(r"C:\Windows\Boot");
        let efi_mgr = win_boot.join("EFI").join("bootmgfw.efi");
        let boot_sdi = [
            win_boot.join("DVD").join("EFI").join("boot.sdi"),
            win_boot.join("DVD").join("PCAT").join("boot.sdi"),
        ]
        .into_iter()
        .find(|p| p.exists());

        let Some(boot_sdi) = boot_sdi else {
            return Err(CoreError::UsbBuilderFailed {
                step: "copy_uefi_files",
                detail: "Missing C:\\Windows\\Boot\\DVD\\EFI\\boot.sdi (and PCAT fallback)",
            });
        };
        if !efi_mgr.exists() {
            return Err(CoreError::UsbBuilderFailed {
                step: "copy_uefi_files",
                detail: "Missing C:\\Windows\\Boot\\EFI\\bootmgfw.efi",
            });
        }
        fs::copy(&efi_mgr, boot_vol.join("EFI").join("Boot").join("bootx64.efi"))?;
        fs::copy(&boot_sdi, boot_vol.join("Boot").join("boot.sdi"))?;

        // Copy UEFI boot fonts if present so boot menus render cleanly.
        let src_fonts = win_boot.join("Fonts");
        let dst_fonts = boot_vol
            .join("EFI")
            .join("Microsoft")
            .join("Boot")
            .join("Fonts");
        if let Ok(entries) = fs::read_dir(&src_fonts) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("ttf"))
                    && let Some(name) = path.file_name()
                {
                    let _ = fs::copy(&path, dst_fonts.join(name));
                }
            }
        }

        // Build clean UEFI BCD store pointing to \sources\boot.wim.
        let bcd_path = boot_vol.join("EFI").join("Microsoft").join("Boot").join("BCD");
        let bcd_str = bcd_path.to_string_lossy().to_string();
        run_checked("bcdedit.exe", &["/createstore", &bcd_str], "bcd_create")?;
        run_checked(
            "bcdedit.exe",
            &["/store", &bcd_str, "/create", "{ramdiskoptions}"],
            "bcd_ramdisk",
        )?;
        run_checked(
            "bcdedit.exe",
            &[
                "/store",
                &bcd_str,
                "/set",
                "{ramdiskoptions}",
                "ramdisksdidevice",
                "boot",
            ],
            "bcd_sdi_dev",
        )?;
        run_checked(
            "bcdedit.exe",
            &[
                "/store",
                &bcd_str,
                "/set",
                "{ramdiskoptions}",
                "ramdisksdipath",
                r"\Boot\boot.sdi",
            ],
            "bcd_sdi_path",
        )?;

        let out = Command::new("bcdedit.exe")
            .args([
                "/store",
                &bcd_str,
                "/create",
                "/d",
                "winimg Rescue Environment (WinRE)",
                "/application",
                "osloader",
            ])
            .output()?;
        if !out.status.success() {
            return Err(CoreError::UsbBuilderFailed {
                step: "bcd_osloader",
                detail: "failed to create osloader entry in USB BCD store",
            });
        }
        let guid = extract_bcd_guid(&String::from_utf8_lossy(&out.stdout)).ok_or(
            CoreError::UsbBuilderFailed {
                step: "bcd_osloader_guid",
                detail: "could not parse newly created BCD entry GUID",
            },
        )?;

        for args in [
            vec!["/store", &bcd_str, "/set", &guid, "device", "ramdisk=[boot]\\sources\\boot.wim,{ramdiskoptions}"],
            vec!["/store", &bcd_str, "/set", &guid, "osdevice", "ramdisk=[boot]\\sources\\boot.wim,{ramdiskoptions}"],
            vec!["/store", &bcd_str, "/set", &guid, "path", r"\Windows\System32\boot\winload.efi"],
            vec!["/store", &bcd_str, "/set", &guid, "systemroot", r"\Windows"],
            vec!["/store", &bcd_str, "/set", &guid, "winpe", "yes"],
            vec!["/store", &bcd_str, "/set", &guid, "detecthal", "yes"],
            vec!["/store", &bcd_str, "/create", "{bootmgr}", "/d", "winimg Boot Manager"],
            vec!["/store", &bcd_str, "/set", "{bootmgr}", "default", &guid],
            vec!["/store", &bcd_str, "/set", "{bootmgr}", "displayorder", &guid],
            vec!["/store", &bcd_str, "/set", "{bootmgr}", "timeout", "3"],
        ] {
            run_checked("bcdedit.exe", &args, "bcd_configure")?;
        }

        on_step("6/6 Preparing WINIMG_DATA\\backups folder & standalone winimg.exe...");
        fs::create_dir_all(&backups_dir)?;
        fs::copy(&plan.winimg_exe, data_vol.join("winimg.exe"))?;
        Ok(())
    })();

    if result.is_err() {
        let _ = Command::new("dism.exe")
            .args([
                "/Unmount-Wim",
                &format!("/MountDir:{}", mount_dir.display()),
                "/Discard",
            ])
            .output();
    }
    let _ = fs::remove_dir_all(&work_dir);

    result?;
    Ok(MakeUsbReport {
        boot_volume: boot_vol,
        data_volume: data_vol,
        backups_dir,
        dry_run: false,
    })
}

#[cfg(not(windows))]
pub fn execute_make_usb<F>(plan: &MakeUsbPlan, dry_run: bool, mut on_step: F) -> Result<MakeUsbReport>
where
    F: FnMut(&str),
{
    if dry_run {
        on_step("Dry-run mode: printed Windows UEFI rescue USB plan.");
        return Ok(MakeUsbReport {
            boot_volume: PathBuf::from(format!("{}:\\", plan.boot_letter)),
            data_volume: PathBuf::from(format!("{}:\\", plan.data_letter)),
            backups_dir: PathBuf::from(format!("{}:\\backups", plan.data_letter)),
            dry_run: true,
        });
    }
    Err(CoreError::UsbBuilderFailed {
        step: "platform",
        detail: "WinRE rescue USB creation is only supported on Windows hosts",
    })
}

#[cfg(windows)]
fn run_checked(program: &str, args: &[&str], step: &'static str) -> Result<()> {
    let status = std::process::Command::new(program).args(args).status()?;
    if !status.success() {
        return Err(CoreError::UsbBuilderFailed {
            step,
            detail: "Windows system utility returned non-zero exit code (ensure Administrator privileges)",
        });
    }
    Ok(())
}

fn parse_disk_number_from_id(id: &str) -> Option<u32> {
    let lower = id.to_ascii_lowercase();
    lower
        .strip_prefix(r"\\.\physicaldrive")
        .and_then(|n| n.parse::<u32>().ok())
}

fn pick_two_free_drive_letters() -> (char, char) {
    let mut free = Vec::new();
    for ch in ('M'..='Z').rev() {
        let p = PathBuf::from(format!("{ch}:\\"));
        if !p.exists() {
            free.push(ch);
            if free.len() == 2 {
                return (free[1], free[0]);
            }
        }
    }
    ('V', 'W')
}

#[cfg(windows)]
fn locate_windows_winre_wim() -> Option<PathBuf> {
    let standard = PathBuf::from(r"C:\Windows\System32\Recovery\Winre.wim");
    if standard.exists() {
        return Some(standard);
    }

    // Query `reagentc /info` to locate Winre.wim on the hidden Windows Recovery partition.
    let out = std::process::Command::new("reagentc.exe")
        .arg("/info")
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if let Some(pos) = line.find(r"\\?\GLOBALROOT\") {
            let dir_part = line[pos..].trim().trim_end_matches('\\');
            let candidate = PathBuf::from(dir_part).join("Winre.wim");
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(not(windows))]
fn locate_windows_winre_wim() -> Option<PathBuf> {
    None
}

pub fn extract_bcd_guid(output: &str) -> Option<String> {
    let start = output.find('{')?;
    let end = output[start..].find('}')?;
    Some(output[start..=start + end].to_string())
}
