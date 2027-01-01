use std::path::Path;
use std::process::Command;

use crate::device::overlay::{OverlayBlockDevice, OverlayRange};
use crate::device::windows::{
    find_mounted_volumes_on_disk, parse_physical_drive_num, WindowsPhysicalDisk,
};
use crate::device::BlockDevice;
use crate::error::{CoreError, Result};
use crate::types::{ByteOffset, SectorSize};

/// RAII guard that cleans up all temporary VSS shadow copies when dropped.
struct VssShadowGuard {
    shadow_ids: Vec<String>,
}

impl Drop for VssShadowGuard {
    fn drop(&mut self) {
        for id in &self.shadow_ids {
            let _ = delete_vss_shadow_copy(id);
        }
    }
}

/// Live-consistent read-only view of a Windows physical disk.
/// Reads mounted NTFS partitions (such as `C:`) from frozen Windows VSS shadow copies while
/// reading partition tables and unmounted partitions (EFI/MSR/Recovery) from the base disk.
pub struct WindowsVssDisk {
    // Declared first so open shadow handles are dropped BEFORE `guard` deletes the VSS snapshots.
    inner: Option<OverlayBlockDevice<WindowsPhysicalDisk, WindowsPhysicalDisk>>,
    _guard: VssShadowGuard,
    size_bytes: u64,
    sector_size: SectorSize,
    snapshotted_volumes: Vec<String>,
}

impl Drop for WindowsVssDisk {
    fn drop(&mut self) {
        // Explicitly release all open shadow device handles before `_guard` removes snapshots.
        self.inner = None;
    }
}

impl WindowsVssDisk {
    pub fn open(path: &Path, size_bytes: u64, sector_size: SectorSize) -> Result<Self> {
        let disk_num = parse_physical_drive_num(path).ok_or(CoreError::VssFailed {
            operation: "parse_disk_number",
            detail: "VSS live backup requires a \\\\.\\PhysicalDriveN path",
        })?;

        let base = WindowsPhysicalDisk::open_read_only(path, size_bytes, sector_size)?;
        let volumes = find_mounted_volumes_on_disk(disk_num);

        let mut guard = VssShadowGuard {
            shadow_ids: Vec::new(),
        };
        let mut overlays = Vec::new();
        let mut snapshotted_volumes = Vec::new();

        for vol in volumes {
            let root = format!("{}:\\", vol.drive_letter);
            let (shadow_id, device_object) = create_vss_shadow_copy(&root)?;
            guard.shadow_ids.push(shadow_id);

            let shadow_dev = WindowsPhysicalDisk::open_read_only(
                Path::new(&device_object),
                vol.length_bytes,
                sector_size,
            )?;
            overlays.push(OverlayRange {
                disk_start_offset: vol.starting_offset,
                length_bytes: vol.length_bytes,
                label: root.clone(),
                overlay: shadow_dev,
            });
            snapshotted_volumes.push(root);
        }

        let inner = OverlayBlockDevice::new(base, overlays);
        Ok(Self {
            inner: Some(inner),
            _guard: guard,
            size_bytes,
            sector_size,
            snapshotted_volumes,
        })
    }

    pub fn snapshotted_volumes(&self) -> &[String] {
        &self.snapshotted_volumes
    }
}

impl BlockDevice for WindowsVssDisk {
    fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    fn sector_size(&self) -> SectorSize {
        self.sector_size
    }

    fn read_exact_at(&mut self, offset: ByteOffset, buf: &mut [u8]) -> Result<()> {
        self.inner
            .as_mut()
            .ok_or(CoreError::VssFailed {
                operation: "read",
                detail: "VSS overlay handle already closed",
            })?
            .read_exact_at(offset, buf)
    }

    fn write_all_at(&mut self, _offset: ByteOffset, _buf: &[u8]) -> Result<()> {
        Err(CoreError::InvalidConfig {
            reason: "WindowsVssDisk is strictly read-only",
        })
    }

    fn flush_all(&mut self) -> Result<()> {
        Ok(())
    }
}

fn create_vss_shadow_copy(volume_root: &str) -> Result<(String, String)> {
    // Volume root is strictly validated as e.g. "C:\".
    let script = format!(
        "$ErrorActionPreference = 'Stop'; \
         $r = Invoke-CimMethod -ClassName Win32_ShadowCopy -MethodName Create -Arguments @{{ Volume = '{volume_root}'; Context = 'ClientAccessible' }}; \
         if ($r.ReturnValue -ne 0) {{ exit [int]$r.ReturnValue }}; \
         $sc = Get-CimInstance -ClassName Win32_ShadowCopy | Where-Object {{ $_.ID -eq $r.ShadowID }}; \
         if (-not $sc) {{ exit 99 }}; \
         Write-Output ($sc.ID + '|' + $sc.DeviceObject)"
    );

    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()?;

    if !output.status.success() {
        return Err(CoreError::VssFailed {
            operation: "Win32_ShadowCopy.Create",
            detail: "Ensure winimg is run as Administrator and the Windows Volume Shadow Copy (VSS) service is enabled on an NTFS volume",
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout
        .lines()
        .rev()
        .find(|l| l.contains('|'))
        .ok_or(CoreError::VssFailed {
            operation: "parse_shadow_output",
            detail: "unexpected output from Win32_ShadowCopy",
        })?;

    let (id, dev_obj) = line.split_once('|').ok_or(CoreError::VssFailed {
        operation: "parse_shadow_output",
        detail: "missing delimiter in VSS output",
    })?;

    Ok((id.trim().to_string(), dev_obj.trim().to_string()))
}

fn delete_vss_shadow_copy(shadow_id: &str) -> Result<()> {
    let escaped = shadow_id.replace('\'', "");
    let script = format!(
        "Get-CimInstance -ClassName Win32_ShadowCopy | Where-Object {{ $_.ID -eq '{escaped}' }} | Remove-CimInstance -ErrorAction SilentlyContinue"
    );
    let _ = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()?;
    Ok(())
}
