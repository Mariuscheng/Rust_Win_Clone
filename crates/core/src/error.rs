use std::path::PathBuf;
use thiserror::Error;

use crate::types::{ChunkIndex, DiskId};

pub type Result<T> = std::result::Result<T, CoreError>;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),

    #[error("disk not found: {0}")]
    DiskNotFound(DiskId),

    #[error("source and target refer to the same disk: {0}")]
    SameDisk(DiskId),

    #[error("refusing to write to active system/boot disk: {0}")]
    ProtectedSystemDisk(DiskId),

    #[error("target disk ({target_bytes} bytes) is smaller than required source size ({source_bytes} bytes)")]
    TargetTooSmall { source_bytes: u64, target_bytes: u64 },

    #[error("logical sector size mismatch: source is {source_sector_size} B, target is {target_sector_size} B (may cause unbootable GPT layout)")]
    SectorSizeMismatch {
        source_sector_size: u32,
        target_sector_size: u32,
    },

    #[error("VSS snapshot error during {operation}: {detail}")]
    VssFailed {
        operation: &'static str,
        detail: &'static str,
    },

    #[error("USB rescue media creation failed at step {step}: {detail}")]
    UsbBuilderFailed {
        step: &'static str,
        detail: &'static str,
    },

    #[error("invalid alignment: offset {offset} or length {len} not aligned to sector size {sector_size}")]
    UnalignedAccess {
        offset: u64,
        len: usize,
        sector_size: u32,
    },

    #[error("invalid .wimg image magic header at {path}")]
    InvalidImageMagic { path: PathBuf },

    #[error("unsupported .wimg image format version: {version}")]
    UnsupportedImageVersion { version: u32 },

    #[error("corrupted .wimg image footer or truncated file at {path}")]
    CorruptedImageFooter { path: PathBuf },

    #[error("chunk {index} checksum mismatch (expected {expected}, got {actual})")]
    ChunkChecksumMismatch {
        index: ChunkIndex,
        expected: String,
        actual: String,
    },

    #[error("whole-disk checksum mismatch (expected {expected}, got {actual})")]
    DiskChecksumMismatch { expected: String, actual: String },

    #[error("invalid GPT header: {reason}")]
    InvalidGpt { reason: GptInvalidReason },

    #[error("operation cancelled by user")]
    Cancelled,

    #[error("invalid configuration: {reason}")]
    InvalidConfig { reason: &'static str },

    #[error("platform error during {operation}: OS code {code}")]
    Platform {
        operation: &'static str,
        code: i32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GptInvalidReason {
    SignatureMismatch,
    HeaderSizeInvalid,
    HeaderCrcMismatch,
    EntriesCrcMismatch,
    TargetTooSmallForBackup,
}

impl std::fmt::Display for GptInvalidReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SignatureMismatch => write!(f, "GPT signature 'EFI PART' not found"),
            Self::HeaderSizeInvalid => write!(f, "GPT header size is out of bounds"),
            Self::HeaderCrcMismatch => write!(f, "GPT header CRC32 checksum mismatch"),
            Self::EntriesCrcMismatch => write!(f, "GPT partition entry array CRC32 mismatch"),
            Self::TargetTooSmallForBackup => {
                write!(f, "target disk is too small to place backup GPT header")
            }
        }
    }
}
