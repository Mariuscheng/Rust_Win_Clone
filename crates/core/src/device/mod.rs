pub mod file;
#[cfg(target_os = "linux")]
pub mod linux;
pub mod overlay;
#[cfg(windows)]
pub mod vss;
#[cfg(windows)]
pub mod windows;

use std::fs;
use std::path::Path;

use crate::device::file::FileBlockDevice;
use crate::error::{CoreError, Result};
use crate::partition::{create_synthetic_gpt_disk, inspect_partition_table};
use crate::types::{BusType, ByteOffset, DiskId, DiskInfo, SectorSize};

/// Low-level random-access block device abstraction.
pub trait BlockDevice {
    fn size_bytes(&self) -> u64;
    fn sector_size(&self) -> SectorSize;
    fn read_exact_at(&mut self, offset: ByteOffset, buf: &mut [u8]) -> Result<()>;
    fn write_all_at(&mut self, offset: ByteOffset, buf: &[u8]) -> Result<()>;
    fn flush_all(&mut self) -> Result<()>;
}

/// Static-dispatch handle over all concrete block device backends (no `Box<dyn Trait>` on hot path).
pub enum DeviceHandle {
    File(FileBlockDevice),
    #[cfg(windows)]
    Windows(windows::WindowsPhysicalDisk),
    #[cfg(windows)]
    WindowsVss(Box<vss::WindowsVssDisk>),
    #[cfg(target_os = "linux")]
    Linux(linux::LinuxBlockDevice),
}

impl BlockDevice for DeviceHandle {
    fn size_bytes(&self) -> u64 {
        match self {
            Self::File(d) => d.size_bytes(),
            #[cfg(windows)]
            Self::Windows(d) => d.size_bytes(),
            #[cfg(windows)]
            Self::WindowsVss(d) => d.size_bytes(),
            #[cfg(target_os = "linux")]
            Self::Linux(d) => d.size_bytes(),
        }
    }

    fn sector_size(&self) -> SectorSize {
        match self {
            Self::File(d) => d.sector_size(),
            #[cfg(windows)]
            Self::Windows(d) => d.sector_size(),
            #[cfg(windows)]
            Self::WindowsVss(d) => d.sector_size(),
            #[cfg(target_os = "linux")]
            Self::Linux(d) => d.sector_size(),
        }
    }

    fn read_exact_at(&mut self, offset: ByteOffset, buf: &mut [u8]) -> Result<()> {
        match self {
            Self::File(d) => d.read_exact_at(offset, buf),
            #[cfg(windows)]
            Self::Windows(d) => d.read_exact_at(offset, buf),
            #[cfg(windows)]
            Self::WindowsVss(d) => d.read_exact_at(offset, buf),
            #[cfg(target_os = "linux")]
            Self::Linux(d) => d.read_exact_at(offset, buf),
        }
    }

    fn write_all_at(&mut self, offset: ByteOffset, buf: &[u8]) -> Result<()> {
        match self {
            Self::File(d) => d.write_all_at(offset, buf),
            #[cfg(windows)]
            Self::Windows(d) => d.write_all_at(offset, buf),
            #[cfg(windows)]
            Self::WindowsVss(d) => d.write_all_at(offset, buf),
            #[cfg(target_os = "linux")]
            Self::Linux(d) => d.write_all_at(offset, buf),
        }
    }

    fn flush_all(&mut self) -> Result<()> {
        match self {
            Self::File(d) => d.flush_all(),
            #[cfg(windows)]
            Self::Windows(d) => d.flush_all(),
            #[cfg(windows)]
            Self::WindowsVss(d) => d.flush_all(),
            #[cfg(target_os = "linux")]
            Self::Linux(d) => d.flush_all(),
        }
    }
}

/// Discovers disks from either a mock directory (virtual `.img`/`.raw` files) or the host OS.
pub fn discover_disks(mock_dir: Option<&Path>) -> Result<Vec<DiskInfo>> {
    if let Some(dir) = mock_dir {
        discover_mock_disks(dir)
    } else {
        discover_system_disks()
    }
}

pub fn discover_system_disks() -> Result<Vec<DiskInfo>> {
    #[cfg(windows)]
    {
        windows::discover_windows_disks()
    }
    #[cfg(target_os = "linux")]
    {
        linux::discover_linux_disks()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Ok(Vec::new())
    }
}

/// Discovers virtual disk files (`*.img`, `*.raw`) inside a directory for safe testing & demos.
pub fn discover_mock_disks(dir: &Path) -> Result<Vec<DiskInfo>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }

    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase());
        if matches!(ext.as_deref(), Some("img" | "raw")) {
            paths.push(path);
        }
    }
    paths.sort();

    let mut disks = Vec::with_capacity(paths.len());
    for (idx, path) in paths.into_iter().enumerate() {
        let mut dev = FileBlockDevice::open_read_only(&path)?;
        let pt = inspect_partition_table(&mut dev)?;
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("virtual.img")
            .to_string();

        let lower = file_name.to_ascii_lowercase();
        let bus_type = if lower.contains("nvme") || lower.contains("m2") {
            BusType::Nvme
        } else if lower.contains("sata") {
            BusType::Sata
        } else if lower.contains("usb") {
            BusType::Usb
        } else {
            BusType::FileMock
        };

        disks.push(DiskInfo {
            id: DiskId::new(path.to_string_lossy().to_string()),
            path: path.clone(),
            display_name: format!("MockDisk {idx}"),
            model: file_name.clone(),
            serial: format!("MOCK{idx:04}"),
            bus_type,
            size_bytes: dev.size_bytes(),
            sector_size: dev.sector_size(),
            table_kind: pt.kind,
            disk_guid: pt.disk_guid,
            partitions: pt.partitions,
            is_system_disk: false,
            is_read_only: false,
            is_mock: true,
        });
    }

    Ok(disks)
}

/// Generates a safe demo workspace with two virtual disks:
/// - `old_sata_os_32m.img` (32 MiB synthetic Windows GPT disk with EFI + OS + Recovery)
/// - `new_m2_nvme_64m.img` (64 MiB blank uninitialized target SSD)
pub fn create_demo_mock_environment(dir: &Path) -> Result<Vec<DiskInfo>> {
    fs::create_dir_all(dir)?;
    let src_path = dir.join("old_sata_os_32m.img");
    let dst_path = dir.join("new_m2_nvme_64m.img");

    if !src_path.exists() {
        create_synthetic_gpt_disk(&src_path, 32 * 1024 * 1024)?;
    }
    if !dst_path.exists() {
        let _ = FileBlockDevice::create_zeroed(&dst_path, 64 * 1024 * 1024)?;
    }
    discover_mock_disks(dir)
}

/// Opens any discovered `DiskInfo` for reading.
/// When `use_vss` is true on a real Windows disk, creates temporary VSS snapshots of mounted
/// partitions (e.g. `C:`) so a running Windows 11 OS can be backed up consistently.
pub fn open_disk_read_with_vss(disk: &DiskInfo, use_vss: bool) -> Result<DeviceHandle> {
    if disk.is_mock {
        return Ok(DeviceHandle::File(FileBlockDevice::open_read_only(&disk.path)?));
    }
    #[cfg(windows)]
    {
        if use_vss {
            let vss_disk = vss::WindowsVssDisk::open(&disk.path, disk.size_bytes, disk.sector_size)?;
            return Ok(DeviceHandle::WindowsVss(Box::new(vss_disk)));
        }
        Ok(DeviceHandle::Windows(
            windows::WindowsPhysicalDisk::open_read_only(&disk.path, disk.size_bytes, disk.sector_size)?,
        ))
    }
    #[cfg(target_os = "linux")]
    {
        let _ = use_vss;
        Ok(DeviceHandle::Linux(linux::LinuxBlockDevice::open_read_only(
            &disk.path,
            disk.size_bytes,
            disk.sector_size,
        )?))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = use_vss;
        Ok(DeviceHandle::File(FileBlockDevice::open_read_only(&disk.path)?))
    }
}

pub fn open_disk_read(disk: &DiskInfo) -> Result<DeviceHandle> {
    open_disk_read_with_vss(disk, false)
}

/// Opens any discovered `DiskInfo` for destructive writing, enforcing the active OS disk guard.
pub fn open_disk_write(disk: &DiskInfo, allow_system_disk: bool) -> Result<DeviceHandle> {
    if disk.is_system_disk && !allow_system_disk {
        return Err(CoreError::ProtectedSystemDisk(disk.id.clone()));
    }
    if disk.is_mock {
        return Ok(DeviceHandle::File(FileBlockDevice::open_read_write(&disk.path)?));
    }
    #[cfg(windows)]
    {
        Ok(DeviceHandle::Windows(
            windows::WindowsPhysicalDisk::open_read_write(&disk.path, disk.size_bytes, disk.sector_size)?,
        ))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(DeviceHandle::Linux(linux::LinuxBlockDevice::open_read_write(
            &disk.path,
            disk.size_bytes,
            disk.sector_size,
        )?))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Ok(DeviceHandle::File(FileBlockDevice::open_read_write(&disk.path)?))
    }
}

/// Opens a direct path (physical device or file) for reading, optionally with Windows VSS.
pub fn open_path_read_with_vss(path: &Path, use_vss: bool) -> Result<DeviceHandle> {
    let raw_str = path.to_string_lossy();
    #[cfg(windows)]
    if raw_str.starts_with(r"\\.\") {
        let info = windows::probe_windows_disk_path(path)?;
        return open_disk_read_with_vss(&info, use_vss);
    }
    #[cfg(target_os = "linux")]
    if raw_str.starts_with("/dev/") {
        let info = linux::probe_linux_disk_path(path)?;
        return open_disk_read_with_vss(&info, use_vss);
    }
    let _ = (raw_str, use_vss);
    Ok(DeviceHandle::File(FileBlockDevice::open_read_only(path)?))
}

pub fn open_path_read(path: &Path) -> Result<DeviceHandle> {
    open_path_read_with_vss(path, false)
}

/// Opens a direct path (physical device or file) for writing with system disk protection.
pub fn open_path_write(path: &Path, allow_system_disk: bool) -> Result<DeviceHandle> {
    let raw_str = path.to_string_lossy();
    #[cfg(windows)]
    if raw_str.starts_with(r"\\.\") {
        let info = windows::probe_windows_disk_path(path)?;
        return open_disk_write(&info, allow_system_disk);
    }
    #[cfg(target_os = "linux")]
    if raw_str.starts_with("/dev/") {
        let info = linux::probe_linux_disk_path(path)?;
        return open_disk_write(&info, allow_system_disk);
    }
    let _ = (raw_str, allow_system_disk);
    Ok(DeviceHandle::File(FileBlockDevice::open_read_write(path)?))
}
