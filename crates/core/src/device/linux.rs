use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::device::BlockDevice;
use crate::error::Result;
use crate::partition::inspect_partition_table;
use crate::types::{BusType, ByteOffset, DiskId, DiskInfo, SectorSize};

/// Native Linux block device (`/dev/nvme0n1`, `/dev/sda`, etc.) for Linux Live USB environments.
pub struct LinuxBlockDevice {
    file: File,
    size_bytes: u64,
    sector_size: SectorSize,
}

impl LinuxBlockDevice {
    pub fn open_read_only(path: &Path, size_bytes: u64, sector_size: SectorSize) -> Result<Self> {
        let file = File::open(path)?;
        Ok(Self {
            file,
            size_bytes,
            sector_size,
        })
    }

    pub fn open_read_write(path: &Path, size_bytes: u64, sector_size: SectorSize) -> Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Ok(Self {
            file,
            size_bytes,
            sector_size,
        })
    }
}

impl BlockDevice for LinuxBlockDevice {
    fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    fn sector_size(&self) -> SectorSize {
        self.sector_size
    }

    fn read_exact_at(&mut self, offset: ByteOffset, buf: &mut [u8]) -> Result<()> {
        self.file.seek(SeekFrom::Start(offset.0))?;
        self.file.read_exact(buf)?;
        Ok(())
    }

    fn write_all_at(&mut self, offset: ByteOffset, buf: &[u8]) -> Result<()> {
        self.file.seek(SeekFrom::Start(offset.0))?;
        self.file.write_all(buf)?;
        Ok(())
    }

    fn flush_all(&mut self) -> Result<()> {
        self.file.flush()?;
        self.file.sync_all()?;
        Ok(())
    }
}

pub fn discover_linux_disks() -> Result<Vec<DiskInfo>> {
    let sys_block = Path::new("/sys/block");
    if !sys_block.exists() {
        return Ok(Vec::new());
    }

    let root_dev_name = detect_root_disk_name();
    let mut names = Vec::new();
    for entry in fs::read_dir(sys_block)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("loop")
            || name.starts_with("ram")
            || name.starts_with("zram")
            || name.starts_with("dm-")
            || name.starts_with("sr")
        {
            continue;
        }
        names.push(name);
    }
    names.sort();

    let mut disks = Vec::new();
    for name in names {
        let dev_path = PathBuf::from("/dev").join(&name);
        if let Ok(info) = probe_linux_disk_inner(&name, &dev_path, root_dev_name.as_deref()) {
            disks.push(info);
        }
    }
    Ok(disks)
}

pub fn probe_linux_disk_path(path: &Path) -> Result<DiskInfo> {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string();
    let root_dev_name = detect_root_disk_name();
    probe_linux_disk_inner(&name, path, root_dev_name.as_deref())
}

fn probe_linux_disk_inner(
    name: &str,
    dev_path: &Path,
    root_disk: Option<&str>,
) -> Result<DiskInfo> {
    let base = PathBuf::from("/sys/block").join(name);
    let sectors_512: u64 = read_trimmed(&base.join("size"))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let size_bytes = sectors_512 * 512;
    let logical_bs: u32 = read_trimmed(&base.join("queue/logical_block_size"))
        .and_then(|s| s.parse().ok())
        .unwrap_or(512);
    let model = read_trimmed(&base.join("device/model")).unwrap_or_else(|| name.to_string());
    let serial = read_trimmed(&base.join("device/serial")).unwrap_or_default();
    let ro = read_trimmed(&base.join("ro")).as_deref() == Some("1");

    let bus_type = if name.starts_with("nvme") {
        BusType::Nvme
    } else if name.starts_with("vd") {
        BusType::VirtIo
    } else if fs::canonicalize(&base)
        .map(|p| p.to_string_lossy().contains("/usb"))
        .unwrap_or(false)
    {
        BusType::Usb
    } else if name.starts_with("sd") {
        BusType::Sata
    } else {
        BusType::Unknown
    };

    let sector_size = SectorSize(logical_bs);
    let pt = if let Ok(mut dev) = LinuxBlockDevice::open_read_only(dev_path, size_bytes, sector_size)
    {
        inspect_partition_table(&mut dev).unwrap_or_else(|_| {
            crate::partition::PartitionTableSummary {
                kind: crate::types::PartitionTableKind::Uninitialized,
                disk_guid: None,
                partitions: Vec::new(),
            }
        })
    } else {
        crate::partition::PartitionTableSummary {
            kind: crate::types::PartitionTableKind::Uninitialized,
            disk_guid: None,
            partitions: Vec::new(),
        }
    };

    Ok(DiskInfo {
        id: DiskId::new(dev_path.to_string_lossy().to_string()),
        path: dev_path.to_path_buf(),
        display_name: name.to_string(),
        model,
        serial,
        bus_type,
        size_bytes,
        sector_size,
        table_kind: pt.kind,
        disk_guid: pt.disk_guid,
        partitions: pt.partitions,
        is_system_disk: root_disk == Some(name),
        is_read_only: ro,
        is_mock: false,
    })
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn detect_root_disk_name() -> Option<String> {
    let mounts = fs::read_to_string("/proc/mounts").ok()?;
    for line in mounts.lines() {
        let mut parts = line.split_whitespace();
        let source = parts.next()?;
        let target = parts.next()?;
        if target == "/" && source.starts_with("/dev/") {
            let dev_name = source.trim_start_matches("/dev/");
            if dev_name.starts_with("nvme") {
                if let Some((base, _)) = dev_name.rsplit_once('p') {
                    return Some(base.to_string());
                }
            }
            return Some(dev_name.trim_end_matches(|c: char| c.is_ascii_digit()).to_string());
        }
    }
    None
}
