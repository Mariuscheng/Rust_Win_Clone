use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::device::BlockDevice;
use crate::error::Result;
use crate::types::{ByteOffset, SectorSize};

/// A file-backed virtual block device used for safe development, integration testing,
/// and TUI mock demonstrations without touching real hardware.
#[derive(Debug)]
pub struct FileBlockDevice {
    path: PathBuf,
    file: File,
    size_bytes: u64,
    sector_size: SectorSize,
    writable: bool,
}

impl FileBlockDevice {
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = File::open(&path)?;
        let size_bytes = file.metadata()?.len();
        Ok(Self {
            path,
            file,
            size_bytes,
            sector_size: SectorSize::default(),
            writable: false,
        })
    }

    pub fn open_read_write(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new().read(true).write(true).open(&path)?;
        let size_bytes = file.metadata()?.len();
        Ok(Self {
            path,
            file,
            size_bytes,
            sector_size: SectorSize::default(),
            writable: true,
        })
    }

    pub fn create_zeroed(path: impl AsRef<Path>, size_bytes: u64) -> Result<Self> {
        Self::create_zeroed_with_sector_size(path, size_bytes, SectorSize::default())
    }

    pub fn create_zeroed_with_sector_size(
        path: impl AsRef<Path>,
        size_bytes: u64,
        sector_size: SectorSize,
    ) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)?;
        file.set_len(size_bytes)?;
        Ok(Self {
            path,
            file,
            size_bytes,
            sector_size,
            writable: true,
        })
    }

    pub fn with_sector_size(mut self, sector_size: SectorSize) -> Self {
        self.sector_size = sector_size;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_writable(&self) -> bool {
        self.writable
    }
}

impl BlockDevice for FileBlockDevice {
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
