use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;

/// Logical sector size in bytes (typically 512 or 4096).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SectorSize(pub u32);

impl Default for SectorSize {
    fn default() -> Self {
        Self(512)
    }
}

impl SectorSize {
    pub const fn as_u64(self) -> u64 {
        self.0 as u64
    }

    pub const fn as_usize(self) -> usize {
        self.0 as usize
    }
}

/// Byte offset from the start of a disk or image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
pub struct ByteOffset(pub u64);

/// Zero-based index of a fixed-size stream chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
pub struct ChunkIndex(pub u64);

impl fmt::Display for ChunkIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// Stable identifier of a disk (e.g., `\\.\PhysicalDrive0`, `/dev/nvme0n1`, or mock file path).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct DiskId(pub String);

impl DiskId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DiskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum BusType {
    Nvme,
    Sata,
    Usb,
    Scsi,
    VirtIo,
    FileMock,
    #[default]
    Unknown,
}

impl fmt::Display for BusType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nvme => write!(f, "NVMe"),
            Self::Sata => write!(f, "SATA"),
            Self::Usb => write!(f, "USB"),
            Self::Scsi => write!(f, "SCSI"),
            Self::VirtIo => write!(f, "VirtIO"),
            Self::FileMock => write!(f, "VirtualFile"),
            Self::Unknown => write!(f, "Unknown"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PartitionTableKind {
    Gpt,
    Mbr,
    #[default]
    Uninitialized,
}

impl fmt::Display for PartitionTableKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Gpt => write!(f, "GPT"),
            Self::Mbr => write!(f, "MBR"),
            Self::Uninitialized => write!(f, "Uninitialized"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PartitionRole {
    EfiSystem,
    MicrosoftReserved,
    WindowsData,
    WindowsRecovery,
    LinuxData,
    LinuxSwap,
    #[default]
    Other,
}

impl PartitionRole {
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::EfiSystem => "EFI",
            Self::MicrosoftReserved => "MSR",
            Self::WindowsData => "NTFS/Win",
            Self::WindowsRecovery => "Recovery",
            Self::LinuxData => "Linux",
            Self::LinuxSwap => "Swap",
            Self::Other => "Data",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionInfo {
    pub index: u32,
    pub name: String,
    pub role: PartitionRole,
    pub type_label: String,
    pub start_lba: u64,
    pub end_lba: u64,
    pub size_bytes: u64,
    pub bootable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskInfo {
    pub id: DiskId,
    pub path: PathBuf,
    pub display_name: String,
    pub model: String,
    pub serial: String,
    pub bus_type: BusType,
    pub size_bytes: u64,
    pub sector_size: SectorSize,
    pub table_kind: PartitionTableKind,
    pub disk_guid: Option<String>,
    pub partitions: Vec<PartitionInfo>,
    pub is_system_disk: bool,
    pub is_read_only: bool,
    pub is_mock: bool,
}

impl DiskInfo {
    /// Short confirmation token the user must type before wiping this target disk.
    pub fn wipe_confirm_code(&self) -> String {
        let cleaned_serial: String = self
            .serial
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        if cleaned_serial.len() >= 4 {
            let tail = &cleaned_serial[cleaned_serial.len() - 4..];
            format!("WIPE-{}", tail.to_ascii_uppercase())
        } else {
            let cleaned_name: String = self
                .display_name
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect();
            let suffix = if cleaned_name.len() >= 4 {
                &cleaned_name[cleaned_name.len() - 4..]
            } else if !cleaned_name.is_empty() {
                cleaned_name.as_str()
            } else {
                "DISK"
            };
            format!("WIPE-{}", suffix.to_ascii_uppercase())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OperationKind {
    BackupToImage,
    RestoreFromImage,
    CloneDiskToDisk,
    VerifyImage,
}

impl fmt::Display for OperationKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BackupToImage => write!(f, "Disk -> Image (.wimg)"),
            Self::RestoreFromImage => write!(f, "Image (.wimg) -> Disk"),
            Self::CloneDiskToDisk => write!(f, "Disk -> Disk Direct Clone"),
            Self::VerifyImage => write!(f, "Verify Image Integrity"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProgressPhase {
    #[default]
    Preparing,
    Streaming,
    RepairingGpt,
    Finalizing,
    Completed,
}

impl fmt::Display for ProgressPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Preparing => write!(f, "Preparing"),
            Self::Streaming => write!(f, "Transferring"),
            Self::RepairingGpt => write!(f, "Repairing GPT Backup Header"),
            Self::Finalizing => write!(f, "Finalizing & Verifying"),
            Self::Completed => write!(f, "Completed"),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProgressSnapshot {
    pub phase: ProgressPhase,
    pub processed_bytes: u64,
    pub total_bytes: u64,
    pub written_bytes: u64,
    pub zero_skipped_bytes: u64,
    pub chunks_done: u64,
    pub chunks_total: u64,
    pub elapsed_secs: f64,
    pub instant_bytes_per_sec: f64,
}

impl ProgressSnapshot {
    pub fn fraction(&self) -> f64 {
        if self.total_bytes == 0 {
            1.0
        } else {
            (self.processed_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0)
        }
    }

    pub fn avg_bytes_per_sec(&self) -> f64 {
        if self.elapsed_secs <= 0.001 {
            0.0
        } else {
            self.processed_bytes as f64 / self.elapsed_secs
        }
    }

    pub fn compression_ratio(&self) -> f64 {
        if self.written_bytes == 0 {
            1.0
        } else {
            self.processed_bytes as f64 / self.written_bytes as f64
        }
    }

    pub fn eta_secs(&self) -> Option<f64> {
        let speed = self.avg_bytes_per_sec();
        if speed < 1.0 || self.processed_bytes >= self.total_bytes {
            return None;
        }
        Some((self.total_bytes - self.processed_bytes) as f64 / speed)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationReport {
    pub kind: OperationKind,
    pub source_bytes: u64,
    pub stored_or_written_bytes: u64,
    pub zero_skipped_bytes: u64,
    pub chunks_processed: u64,
    pub disk_blake3: String,
    pub gpt_repaired: bool,
    pub disk_guid_regenerated: Option<String>,
    pub elapsed_secs: f64,
}

/// Formats a byte count into human-readable binary units (KiB/MiB/GiB/TiB).
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;

    let v = bytes as f64;
    if v >= TIB {
        format!("{:.2} TiB", v / TIB)
    } else if v >= GIB {
        format!("{:.2} GiB", v / GIB)
    } else if v >= MIB {
        format!("{:.1} MiB", v / MIB)
    } else if v >= KIB {
        format!("{:.1} KiB", v / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_duration(secs: f64) -> String {
    let total = secs.max(0.0).round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h:02}h {m:02}m {s:02}s")
    } else {
        format!("{m:02}m {s:02}s")
    }
}
