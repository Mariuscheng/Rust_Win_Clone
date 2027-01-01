use crate::device::BlockDevice;
use crate::error::{CoreError, Result};
use crate::types::{ByteOffset, SectorSize};

/// Maps a contiguous byte range on a base physical disk to a frozen read-only overlay
/// (e.g., a Windows VSS shadow copy of a mounted NTFS volume such as `C:`).
pub struct OverlayRange<O: BlockDevice> {
    pub disk_start_offset: u64,
    pub length_bytes: u64,
    pub label: String,
    pub overlay: O,
}

impl<O: BlockDevice> OverlayRange<O> {
    pub fn disk_end_offset(&self) -> u64 {
        self.disk_start_offset.saturating_add(self.length_bytes)
    }
}

/// Read-only composite block device that routes reads overlapping any registered `OverlayRange`
/// to the frozen snapshot device while reading all other regions (MBR, GPT, EFI, MSR, unallocated)
/// from the underlying base disk.
pub struct OverlayBlockDevice<B: BlockDevice, O: BlockDevice> {
    base: B,
    overlays: Vec<OverlayRange<O>>,
}

impl<B: BlockDevice, O: BlockDevice> OverlayBlockDevice<B, O> {
    pub fn new(base: B, mut overlays: Vec<OverlayRange<O>>) -> Self {
        overlays.sort_by_key(|r| r.disk_start_offset);
        Self { base, overlays }
    }

    pub fn overlay_count(&self) -> usize {
        self.overlays.len()
    }
}

impl<B: BlockDevice, O: BlockDevice> BlockDevice for OverlayBlockDevice<B, O> {
    fn size_bytes(&self) -> u64 {
        self.base.size_bytes()
    }

    fn sector_size(&self) -> SectorSize {
        self.base.sector_size()
    }

    fn read_exact_at(&mut self, offset: ByteOffset, buf: &mut [u8]) -> Result<()> {
        let mut cursor = offset.0;
        let mut written = 0usize;

        while written < buf.len() {
            let remaining = (buf.len() - written) as u64;
            let req_end = cursor.saturating_add(remaining);

            // Check if `cursor` falls inside any overlay range.
            if let Some(ov) = self
                .overlays
                .iter_mut()
                .find(|r| cursor >= r.disk_start_offset && cursor < r.disk_end_offset())
            {
                let seg_end = req_end.min(ov.disk_end_offset());
                let seg_len = (seg_end - cursor) as usize;
                let ov_off = cursor - ov.disk_start_offset;
                ov.overlay
                    .read_exact_at(ByteOffset(ov_off), &mut buf[written..written + seg_len])?;
                cursor += seg_len as u64;
                written += seg_len;
                continue;
            }

            // Otherwise read from base disk up to the start of the next overlay (or end of request).
            let next_ov_start = self
                .overlays
                .iter()
                .filter(|r| r.disk_start_offset > cursor)
                .map(|r| r.disk_start_offset)
                .min()
                .unwrap_or(req_end);
            let seg_end = req_end.min(next_ov_start);
            let seg_len = (seg_end - cursor) as usize;

            self.base
                .read_exact_at(ByteOffset(cursor), &mut buf[written..written + seg_len])?;
            cursor += seg_len as u64;
            written += seg_len;
        }

        Ok(())
    }

    fn write_all_at(&mut self, _offset: ByteOffset, _buf: &[u8]) -> Result<()> {
        Err(CoreError::InvalidConfig {
            reason: "OverlayBlockDevice (VSS snapshot view) is read-only",
        })
    }

    fn flush_all(&mut self) -> Result<()> {
        Ok(())
    }
}
