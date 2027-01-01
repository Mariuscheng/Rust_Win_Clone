pub mod make_usb;

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::types::format_bytes;

pub const WINIMG_BOOT_LABEL: &str = "WINIMG_BOOT";
pub const WINIMG_DATA_LABEL: &str = "WINIMG_DATA";

#[derive(Debug, Clone)]
pub struct DiscoveredVolume {
    pub mount_point: PathBuf,
    pub label: String,
    pub is_winimg_data: bool,
    pub is_removable_or_usb: bool,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

impl DiscoveredVolume {
    pub fn summary_badge(&self) -> String {
        let tag = if self.is_winimg_data {
            "WINIMG_DATA USB"
        } else if self.is_removable_or_usb {
            "USB"
        } else {
            "Disk"
        };
        format!(
            "[{}] {} ({} free)",
            tag,
            self.mount_point.display(),
            format_bytes(self.free_bytes)
        )
    }
}

#[derive(Debug, Clone)]
pub struct DiscoveredImage {
    pub path: PathBuf,
    pub file_size_bytes: u64,
    pub volume_label: String,
    pub is_from_winimg_data: bool,
    pub is_from_usb: bool,
    pub modified: Option<SystemTime>,
}

/// Discovers mounted filesystem volumes across the host OS, identifying `WINIMG_DATA`
/// and USB removable/external storage volumes.
pub fn discover_volumes() -> Vec<DiscoveredVolume> {
    #[cfg(windows)]
    {
        discover_windows_volumes()
    }
    #[cfg(target_os = "linux")]
    {
        discover_linux_volumes()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Vec::new()
    }
}

/// Picks the best default directory for saving a new `.wimg` backup:
/// 1. `mock_dir` when running in safe mock mode
/// 2. `<WINIMG_DATA>\backups` when a `winimg make-usb` rescue drive is plugged in
/// 3. Largest removable/USB volume `<USB>\backups`
/// 4. Current working directory `.`
pub fn discover_default_backup_dir(mock_dir: Option<&Path>) -> (PathBuf, Option<DiscoveredVolume>) {
    if let Some(dir) = mock_dir {
        return (dir.to_path_buf(), None);
    }

    let volumes = discover_volumes();
    if let Some(v) = volumes.iter().find(|v| v.is_winimg_data) {
        return (v.mount_point.join("backups"), Some(v.clone()));
    }

    if let Some(v) = volumes
        .iter()
        .filter(|v| v.is_removable_or_usb && v.free_bytes > 0)
        .max_by_key(|v| v.free_bytes)
    {
        return (v.mount_point.join("backups"), Some(v.clone()));
    }

    (PathBuf::from("."), None)
}

/// Scans `mock_dir` (if provided) or all mounted volumes (prioritizing `WINIMG_DATA` and USB)
/// plus the current working directory for `.wimg` backup image files.
pub fn discover_wimg_files(mock_dir: Option<&Path>) -> Vec<DiscoveredImage> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();

    if let Some(dir) = mock_dir {
        scan_dir_for_wimg(dir, "MockDir", true, true, &mut seen, &mut found);
        sort_discovered_images(&mut found);
        return found;
    }

    let volumes = discover_volumes();
    for vol in &volumes {
        scan_dir_for_wimg(
            &vol.mount_point,
            &vol.label,
            vol.is_winimg_data,
            vol.is_removable_or_usb,
            &mut seen,
            &mut found,
        );
        for sub in ["backups", "winimg", "images"] {
            let sub_dir = vol.mount_point.join(sub);
            if sub_dir.is_dir() {
                scan_dir_for_wimg(
                    &sub_dir,
                    &vol.label,
                    vol.is_winimg_data,
                    vol.is_removable_or_usb,
                    &mut seen,
                    &mut found,
                );
            }
        }
    }

    scan_dir_for_wimg(Path::new("."), "CurrentDir", false, false, &mut seen, &mut found);
    sort_discovered_images(&mut found);
    found
}

fn scan_dir_for_wimg(
    dir: &Path,
    volume_label: &str,
    is_winimg_data: bool,
    is_usb: bool,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<DiscoveredImage>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_wimg = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("wimg"));
        if !is_wimg {
            continue;
        }
        let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if !seen.insert(canonical) {
            continue;
        }
        let meta = entry.metadata().ok();
        out.push(DiscoveredImage {
            path,
            file_size_bytes: meta.as_ref().map(|m| m.len()).unwrap_or(0),
            volume_label: volume_label.to_string(),
            is_from_winimg_data: is_winimg_data,
            is_from_usb: is_usb,
            modified: meta.and_then(|m| m.modified().ok()),
        });
    }
}

fn sort_discovered_images(images: &mut [DiscoveredImage]) {
    images.sort_by(|a, b| {
        b.is_from_winimg_data
            .cmp(&a.is_from_winimg_data)
            .then_with(|| b.is_from_usb.cmp(&a.is_from_usb))
            .then_with(|| b.modified.cmp(&a.modified))
            .then_with(|| a.path.cmp(&b.path))
    });
}

#[cfg(windows)]
fn discover_windows_volumes() -> Vec<DiscoveredVolume> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    use windows_sys::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetVolumeInformationW,
    };

    use crate::device::windows::drive_letter_bus_type;
    use crate::types::BusType;

    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;

    let mut volumes = Vec::new();
    for letter in b'A'..=b'Z' {
        let ch = letter as char;
        let root = format!("{ch}:\\");
        let wide: Vec<u16> = OsStr::new(&root)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        // SAFETY: `wide` is null-terminated UTF-16.
        let drive_type = unsafe { GetDriveTypeW(wide.as_ptr()) };
        if drive_type != DRIVE_REMOVABLE && drive_type != DRIVE_FIXED {
            continue;
        }

        let mut label_buf = [0u16; 261];
        // SAFETY: `wide` is null-terminated; `label_buf` has 261 elements.
        let vol_ok = unsafe {
            GetVolumeInformationW(
                wide.as_ptr(),
                label_buf.as_mut_ptr(),
                label_buf.len() as u32,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                0,
            )
        };
        if vol_ok == 0 {
            continue;
        }

        let end = label_buf.iter().position(|&c| c == 0).unwrap_or(label_buf.len());
        let label = String::from_utf16_lossy(&label_buf[..end]).trim().to_string();

        let mut free_avail: u64 = 0;
        let mut total_bytes: u64 = 0;
        let mut total_free: u64 = 0;
        // SAFETY: Valid stack pointers for `GetDiskFreeSpaceExW`.
        unsafe {
            let _ = GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_avail,
                &mut total_bytes,
                &mut total_free,
            );
        }

        let is_winimg_data = label.eq_ignore_ascii_case(WINIMG_DATA_LABEL);
        let is_usb_bus = drive_letter_bus_type(ch) == Some(BusType::Usb);
        let is_removable_or_usb = drive_type == DRIVE_REMOVABLE || is_usb_bus || is_winimg_data;

        volumes.push(DiscoveredVolume {
            mount_point: PathBuf::from(&root),
            label,
            is_winimg_data,
            is_removable_or_usb,
            free_bytes: free_avail,
            total_bytes,
        });
    }

    volumes.sort_by(|a, b| {
        b.is_winimg_data
            .cmp(&a.is_winimg_data)
            .then_with(|| b.is_removable_or_usb.cmp(&a.is_removable_or_usb))
            .then_with(|| a.mount_point.cmp(&b.mount_point))
    });
    volumes
}

#[cfg(target_os = "linux")]
fn discover_linux_volumes() -> Vec<DiscoveredVolume> {
    let Ok(mounts) = fs::read_to_string("/proc/mounts") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in mounts.lines() {
        let mut parts = line.split_whitespace();
        let Some(dev) = parts.next() else { continue };
        let Some(mp) = parts.next() else { continue };
        if !dev.starts_with("/dev/") {
            continue;
        }
        if mp == "/" || mp.starts_with("/boot") || mp.starts_with("/snap") {
            continue;
        }
        let path = PathBuf::from(mp);
        let label = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let is_winimg_data = label.eq_ignore_ascii_case(WINIMG_DATA_LABEL);
        let is_removable_or_usb =
            mp.starts_with("/media/") || mp.starts_with("/run/media/") || mp.starts_with("/mnt/");
        out.push(DiscoveredVolume {
            mount_point: path,
            label,
            is_winimg_data,
            is_removable_or_usb,
            free_bytes: 0,
            total_bytes: 0,
        });
    }
    out
}
