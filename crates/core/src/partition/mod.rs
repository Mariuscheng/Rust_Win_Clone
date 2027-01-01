use std::path::Path;

use uuid::Uuid;

use crate::device::BlockDevice;
use crate::error::{CoreError, GptInvalidReason, Result};
use crate::types::{ByteOffset, PartitionInfo, PartitionRole, PartitionTableKind, SectorSize};

const GPT_SIGNATURE: &[u8; 8] = b"EFI PART";
const MBR_SIGNATURE: [u8; 2] = [0x55, 0xAA];

// Well-known GPT Partition Type GUIDs (RFC 4122 / UEFI standard text order).
const GUID_EFI_SYSTEM: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
const GUID_MICROSOFT_RESERVED: &str = "e3c9e316-0b5c-4db8-817d-f92df00215ae";
const GUID_MICROSOFT_BASIC_DATA: &str = "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7";
const GUID_WINDOWS_RECOVERY: &str = "de94bba4-06d1-4d40-a16a-bfd50179d6ac";
const GUID_LINUX_FILESYSTEM: &str = "0fc63daf-8483-4772-8e79-3d69d8477de4";
const GUID_LINUX_SWAP: &str = "0657fd6d-a4ab-43c4-84e5-0933c84b4f4f";

#[derive(Debug, Clone)]
pub struct PartitionTableSummary {
    pub kind: PartitionTableKind,
    pub disk_guid: Option<String>,
    pub partitions: Vec<PartitionInfo>,
}

#[derive(Debug, Clone)]
pub struct GptHeader {
    pub revision: u32,
    pub header_size: u32,
    pub header_crc32: u32,
    pub my_lba: u64,
    pub alternate_lba: u64,
    pub first_usable_lba: u64,
    pub last_usable_lba: u64,
    pub disk_guid_raw: [u8; 16],
    pub partition_entry_lba: u64,
    pub num_partition_entries: u32,
    pub size_of_partition_entry: u32,
    pub partition_entry_array_crc32: u32,
}

impl GptHeader {
    pub fn parse(sector: &[u8]) -> Result<Self> {
        if sector.len() < 92 || &sector[0..8] != GPT_SIGNATURE {
            return Err(CoreError::InvalidGpt {
                reason: GptInvalidReason::SignatureMismatch,
            });
        }

        let revision = read_u32_le(sector, 8);
        let header_size = read_u32_le(sector, 12);
        if header_size < 92 || (header_size as usize) > sector.len() {
            return Err(CoreError::InvalidGpt {
                reason: GptInvalidReason::HeaderSizeInvalid,
            });
        }

        let stored_crc = read_u32_le(sector, 16);
        let computed_crc = compute_gpt_header_crc32(sector, header_size as usize);
        if stored_crc != computed_crc {
            return Err(CoreError::InvalidGpt {
                reason: GptInvalidReason::HeaderCrcMismatch,
            });
        }

        let mut disk_guid_raw = [0u8; 16];
        disk_guid_raw.copy_from_slice(&sector[56..72]);

        Ok(Self {
            revision,
            header_size,
            header_crc32: stored_crc,
            my_lba: read_u64_le(sector, 24),
            alternate_lba: read_u64_le(sector, 32),
            first_usable_lba: read_u64_le(sector, 40),
            last_usable_lba: read_u64_le(sector, 48),
            disk_guid_raw,
            partition_entry_lba: read_u64_le(sector, 72),
            num_partition_entries: read_u32_le(sector, 80),
            size_of_partition_entry: read_u32_le(sector, 84),
            partition_entry_array_crc32: read_u32_le(sector, 88),
        })
    }

    pub fn serialize(&self, sector_size: SectorSize) -> Vec<u8> {
        let mut buf = vec![0u8; sector_size.as_usize().max(92)];
        buf[0..8].copy_from_slice(GPT_SIGNATURE);
        write_u32_le(&mut buf, 8, self.revision);
        write_u32_le(&mut buf, 12, self.header_size);
        write_u32_le(&mut buf, 16, 0); // zeroed before CRC
        write_u32_le(&mut buf, 20, 0);
        write_u64_le(&mut buf, 24, self.my_lba);
        write_u64_le(&mut buf, 32, self.alternate_lba);
        write_u64_le(&mut buf, 40, self.first_usable_lba);
        write_u64_le(&mut buf, 48, self.last_usable_lba);
        buf[56..72].copy_from_slice(&self.disk_guid_raw);
        write_u64_le(&mut buf, 72, self.partition_entry_lba);
        write_u32_le(&mut buf, 80, self.num_partition_entries);
        write_u32_le(&mut buf, 84, self.size_of_partition_entry);
        write_u32_le(&mut buf, 88, self.partition_entry_array_crc32);

        let crc = compute_gpt_header_crc32(&buf, self.header_size as usize);
        write_u32_le(&mut buf, 16, crc);
        buf
    }

    pub fn disk_guid_string(&self) -> String {
        format_mixed_endian_guid(&self.disk_guid_raw)
    }
}

/// Inspects a block device's partition table (GPT first, falling back to MBR).
pub fn inspect_partition_table<D: BlockDevice>(device: &mut D) -> Result<PartitionTableSummary> {
    let sector_size = device.sector_size();
    let ss = sector_size.as_usize();
    if device.size_bytes() < (ss as u64) * 2 {
        return Ok(PartitionTableSummary {
            kind: PartitionTableKind::Uninitialized,
            disk_guid: None,
            partitions: Vec::new(),
        });
    }

    let mut lba0 = vec![0u8; ss];
    let mut lba1 = vec![0u8; ss];
    device.read_exact_at(ByteOffset(0), &mut lba0)?;
    device.read_exact_at(ByteOffset(ss as u64), &mut lba1)?;

    if &lba1[0..8] == GPT_SIGNATURE
        && let Ok(header) = GptHeader::parse(&lba1)
    {
        let entries = read_gpt_entries(device, &header, sector_size)?;
        let partitions = parse_gpt_partitions(&entries, &header, sector_size);
        return Ok(PartitionTableSummary {
            kind: PartitionTableKind::Gpt,
            disk_guid: Some(header.disk_guid_string()),
            partitions,
        });
    }

    if lba0.len() >= 512 && lba0[510..512] == MBR_SIGNATURE {
        let partitions = parse_mbr_partitions(&lba0, sector_size);
        if !partitions.is_empty() {
            return Ok(PartitionTableSummary {
                kind: PartitionTableKind::Mbr,
                disk_guid: None,
                partitions,
            });
        }
    }

    Ok(PartitionTableSummary {
        kind: PartitionTableKind::Uninitialized,
        disk_guid: None,
        partitions: Vec::new(),
    })
}

#[derive(Debug, Clone)]
pub struct GptRepairResult {
    pub repaired: bool,
    pub new_disk_guid: Option<String>,
    pub new_backup_lba: u64,
    pub new_last_usable_lba: u64,
}

/// Relocates and recalculates the Backup GPT Header and Partition Entry Array to the end
/// of `target` disk (essential when cloning/restoring a smaller disk onto a larger M.2 SSD).
///
/// If `regenerate_disk_guid` is true, assigns a fresh random Disk GUID to prevent Windows
/// disk signature collisions when both old and new drives remain connected simultaneously.
pub fn repair_gpt_for_target<D: BlockDevice>(
    target: &mut D,
    regenerate_disk_guid: bool,
) -> Result<GptRepairResult> {
    let sector_size = target.sector_size();
    let ss = sector_size.as_u64();
    let total_sectors = target.size_bytes() / ss;
    if total_sectors < 68 {
        return Ok(GptRepairResult {
            repaired: false,
            new_disk_guid: None,
            new_backup_lba: 0,
            new_last_usable_lba: 0,
        });
    }

    let mut lba1 = vec![0u8; ss as usize];
    target.read_exact_at(ByteOffset(ss), &mut lba1)?;
    if &lba1[0..8] != GPT_SIGNATURE {
        // Not a GPT disk (e.g., MBR or uninitialized); nothing to repair.
        return Ok(GptRepairResult {
            repaired: false,
            new_disk_guid: None,
            new_backup_lba: 0,
            new_last_usable_lba: 0,
        });
    }

    let mut primary = GptHeader::parse(&lba1)?;
    let entries = read_gpt_entries(target, &primary, sector_size)?;

    let entries_bytes = entries.len() as u64;
    let entries_sectors = entries_bytes.div_ceil(ss);
    let last_lba = total_sectors - 1;
    let new_backup_entries_lba = last_lba
        .checked_sub(entries_sectors)
        .ok_or(CoreError::InvalidGpt {
            reason: GptInvalidReason::TargetTooSmallForBackup,
        })?;
    let new_last_usable_lba = new_backup_entries_lba
        .checked_sub(1)
        .ok_or(CoreError::InvalidGpt {
            reason: GptInvalidReason::TargetTooSmallForBackup,
        })?;

    if new_last_usable_lba < primary.first_usable_lba {
        return Err(CoreError::InvalidGpt {
            reason: GptInvalidReason::TargetTooSmallForBackup,
        });
    }

    let new_disk_guid = if regenerate_disk_guid {
        let fresh = Uuid::new_v4();
        primary.disk_guid_raw = uuid_to_mixed_endian(fresh);
        Some(fresh.to_string())
    } else {
        None
    };

    // Check whether relocation or GUID update is actually needed.
    let needs_update = primary.alternate_lba != last_lba
        || primary.last_usable_lba != new_last_usable_lba
        || regenerate_disk_guid;

    if !needs_update {
        return Ok(GptRepairResult {
            repaired: false,
            new_disk_guid: None,
            new_backup_lba: last_lba,
            new_last_usable_lba,
        });
    }

    // Update Primary GPT Header at LBA 1.
    primary.my_lba = 1;
    primary.alternate_lba = last_lba;
    primary.last_usable_lba = new_last_usable_lba;
    primary.partition_entry_array_crc32 = crc32fast::hash(&entries);
    let primary_bytes = primary.serialize(sector_size);
    target.write_all_at(ByteOffset(ss), &primary_bytes)?;

    // Build and write Backup Partition Entries + Backup GPT Header at disk tail.
    let mut padded_entries = vec![0u8; (entries_sectors * ss) as usize];
    padded_entries[..entries.len()].copy_from_slice(&entries);
    target.write_all_at(ByteOffset(new_backup_entries_lba * ss), &padded_entries)?;

    let mut backup = primary.clone();
    backup.my_lba = last_lba;
    backup.alternate_lba = 1;
    backup.partition_entry_lba = new_backup_entries_lba;
    let backup_bytes = backup.serialize(sector_size);
    target.write_all_at(ByteOffset(last_lba * ss), &backup_bytes)?;

    // Update Protective MBR size field if LBA 0 is a protective MBR (type 0xEE).
    let mut lba0 = vec![0u8; ss as usize];
    target.read_exact_at(ByteOffset(0), &mut lba0)?;
    if lba0.len() >= 512 && lba0[510..512] == MBR_SIGNATURE && lba0[446 + 4] == 0xEE {
        let prot_size = (total_sectors - 1).min(u32::MAX as u64) as u32;
        write_u32_le(&mut lba0, 446 + 12, prot_size);
        target.write_all_at(ByteOffset(0), &lba0)?;
    }

    target.flush_all()?;

    Ok(GptRepairResult {
        repaired: true,
        new_disk_guid,
        new_backup_lba: last_lba,
        new_last_usable_lba,
    })
}

/// Validates both Primary GPT (LBA 1) and Backup GPT (last LBA) headers & entry arrays.
pub fn validate_gpt_both<D: BlockDevice>(device: &mut D) -> Result<(GptHeader, GptHeader)> {
    let sector_size = device.sector_size();
    let ss = sector_size.as_u64();
    let total_sectors = device.size_bytes() / ss;
    if total_sectors < 68 {
        return Err(CoreError::InvalidGpt {
            reason: GptInvalidReason::TargetTooSmallForBackup,
        });
    }

    let mut lba1 = vec![0u8; ss as usize];
    device.read_exact_at(ByteOffset(ss), &mut lba1)?;
    let primary = GptHeader::parse(&lba1)?;
    let primary_entries = read_gpt_entries(device, &primary, sector_size)?;

    let last_lba = total_sectors - 1;
    let mut tail = vec![0u8; ss as usize];
    device.read_exact_at(ByteOffset(last_lba * ss), &mut tail)?;
    let backup = GptHeader::parse(&tail)?;
    let backup_entries = read_gpt_entries(device, &backup, sector_size)?;

    if primary_entries != backup_entries {
        return Err(CoreError::InvalidGpt {
            reason: GptInvalidReason::EntriesCrcMismatch,
        });
    }
    Ok((primary, backup))
}

fn read_gpt_entries<D: BlockDevice>(
    device: &mut D,
    header: &GptHeader,
    sector_size: SectorSize,
) -> Result<Vec<u8>> {
    let entry_size = header.size_of_partition_entry as usize;
    let count = header.num_partition_entries as usize;
    // Cap absurdly large corrupt values to protect against OOM.
    if entry_size < 128 || count == 0 || count > 4096 || entry_size > 1024 {
        return Err(CoreError::InvalidGpt {
            reason: GptInvalidReason::HeaderSizeInvalid,
        });
    }
    let total_bytes = count * entry_size;
    let offset = header.partition_entry_lba * sector_size.as_u64();
    let mut entries = vec![0u8; total_bytes];
    device.read_exact_at(ByteOffset(offset), &mut entries)?;

    let crc = crc32fast::hash(&entries);
    if crc != header.partition_entry_array_crc32 {
        return Err(CoreError::InvalidGpt {
            reason: GptInvalidReason::EntriesCrcMismatch,
        });
    }
    Ok(entries)
}

fn parse_gpt_partitions(
    entries: &[u8],
    header: &GptHeader,
    sector_size: SectorSize,
) -> Vec<PartitionInfo> {
    let entry_size = header.size_of_partition_entry as usize;
    let count = header.num_partition_entries as usize;
    let mut out = Vec::new();

    for idx in 0..count {
        let base = idx * entry_size;
        let raw = &entries[base..base + entry_size];
        if raw[0..16].iter().all(|&b| b == 0) {
            continue;
        }
        let type_guid = format_mixed_endian_guid(&raw[0..16]);
        let start_lba = read_u64_le(raw, 32);
        let end_lba = read_u64_le(raw, 40);
        let attrs = read_u64_le(raw, 48);
        let name = decode_utf16le(&raw[56..128]);
        let (role, type_label) = classify_gpt_type(&type_guid);

        let sectors = end_lba.saturating_sub(start_lba).saturating_add(1);
        out.push(PartitionInfo {
            index: (idx + 1) as u32,
            name: if name.is_empty() {
                type_label.to_string()
            } else {
                name
            },
            role,
            type_label: type_label.to_string(),
            start_lba,
            end_lba,
            size_bytes: sectors * sector_size.as_u64(),
            bootable: (attrs & (1 << 2)) != 0 || role == PartitionRole::EfiSystem,
        });
    }
    out
}

fn parse_mbr_partitions(lba0: &[u8], sector_size: SectorSize) -> Vec<PartitionInfo> {
    let mut out = Vec::new();
    for i in 0..4 {
        let base = 446 + i * 16;
        let status = lba0[base];
        let part_type = lba0[base + 4];
        let start_lba = read_u32_le(lba0, base + 8) as u64;
        let num_sectors = read_u32_le(lba0, base + 12) as u64;
        if part_type == 0 || num_sectors == 0 || part_type == 0xEE {
            continue;
        }
        let (role, label) = match part_type {
            0x07 => (PartitionRole::WindowsData, "NTFS / exFAT"),
            0x0B | 0x0C => (PartitionRole::WindowsData, "FAT32"),
            0x27 => (PartitionRole::WindowsRecovery, "Windows Recovery"),
            0x82 => (PartitionRole::LinuxSwap, "Linux Swap"),
            0x83 => (PartitionRole::LinuxData, "Linux Filesystem"),
            0xEF => (PartitionRole::EfiSystem, "EFI System"),
            _ => (PartitionRole::Other, "MBR Partition"),
        };
        out.push(PartitionInfo {
            index: (i + 1) as u32,
            name: label.to_string(),
            role,
            type_label: format!("{label} (0x{part_type:02X})"),
            start_lba,
            end_lba: start_lba + num_sectors - 1,
            size_bytes: num_sectors * sector_size.as_u64(),
            bootable: status == 0x80,
        });
    }
    out
}

fn classify_gpt_type(guid_lower: &str) -> (PartitionRole, &'static str) {
    match guid_lower {
        GUID_EFI_SYSTEM => (PartitionRole::EfiSystem, "EFI System Partition"),
        GUID_MICROSOFT_RESERVED => (PartitionRole::MicrosoftReserved, "Microsoft Reserved"),
        GUID_MICROSOFT_BASIC_DATA => (PartitionRole::WindowsData, "Microsoft Basic Data"),
        GUID_WINDOWS_RECOVERY => (PartitionRole::WindowsRecovery, "Windows Recovery"),
        GUID_LINUX_FILESYSTEM => (PartitionRole::LinuxData, "Linux Filesystem"),
        GUID_LINUX_SWAP => (PartitionRole::LinuxSwap, "Linux Swap"),
        _ => (PartitionRole::Other, "GPT Partition"),
    }
}

/// Creates a realistic synthetic Windows-like GPT virtual disk file for testing and TUI demos.
/// Includes Protective MBR, valid Primary & Backup GPT, EFI + NTFS + Recovery partitions,
/// and deterministic non-zero payload blocks mixed with sparse zero regions.
pub fn create_synthetic_gpt_disk(path: &Path, size_bytes: u64) -> Result<()> {
    use crate::device::file::FileBlockDevice;

    let mut dev = FileBlockDevice::create_zeroed(path, size_bytes)?;
    let sector_size = SectorSize::default();
    let ss = sector_size.as_u64();
    let total_sectors = size_bytes / ss;
    if total_sectors < 2048 {
        return Err(CoreError::InvalidConfig {
            reason: "synthetic GPT disk must be at least 1 MiB",
        });
    }

    // 1. Write Protective MBR at LBA 0.
    let mut mbr = vec![0u8; ss as usize];
    mbr[446 + 4] = 0xEE; // GPT Protective
    write_u32_le(&mut mbr, 446 + 8, 1);
    write_u32_le(&mut mbr, 446 + 12, (total_sectors - 1).min(u32::MAX as u64) as u32);
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    dev.write_all_at(ByteOffset(0), &mbr)?;

    // 2. Define 3 Windows-style partitions within usable range [34, total_sectors - 34].
    let first_usable = 34u64;
    let last_usable = total_sectors - 34;
    let usable = last_usable - first_usable + 1;

    let efi_sectors = (usable / 10).max(64);
    let rec_sectors = (usable / 10).max(64);
    let efi_start = first_usable;
    let efi_end = efi_start + efi_sectors - 1;
    let win_start = efi_end + 1;
    let win_end = last_usable - rec_sectors;
    let rec_start = win_end + 1;
    let rec_end = last_usable;

    let mut entries = vec![0u8; 128 * 128];
    write_gpt_entry(
        &mut entries,
        0,
        GUID_EFI_SYSTEM,
        efi_start,
        efi_end,
        "EFI system partition",
    );
    write_gpt_entry(
        &mut entries,
        1,
        GUID_MICROSOFT_BASIC_DATA,
        win_start,
        win_end,
        "Windows OS (C:)",
    );
    write_gpt_entry(
        &mut entries,
        2,
        GUID_WINDOWS_RECOVERY,
        rec_start,
        rec_end,
        "Windows Recovery",
    );

    let entries_crc = crc32fast::hash(&entries);
    let disk_guid = uuid_to_mixed_endian(Uuid::new_v4());

    let primary = GptHeader {
        revision: 0x0001_0000,
        header_size: 92,
        header_crc32: 0,
        my_lba: 1,
        alternate_lba: total_sectors - 1,
        first_usable_lba: first_usable,
        last_usable_lba: last_usable,
        disk_guid_raw: disk_guid,
        partition_entry_lba: 2,
        num_partition_entries: 128,
        size_of_partition_entry: 128,
        partition_entry_array_crc32: entries_crc,
    };

    let backup = GptHeader {
        my_lba: total_sectors - 1,
        alternate_lba: 1,
        partition_entry_lba: total_sectors - 33,
        ..primary.clone()
    };

    dev.write_all_at(ByteOffset(ss), &primary.serialize(sector_size))?;
    dev.write_all_at(ByteOffset(2 * ss), &entries)?;
    dev.write_all_at(ByteOffset((total_sectors - 33) * ss), &entries)?;
    dev.write_all_at(ByteOffset((total_sectors - 1) * ss), &backup.serialize(sector_size))?;

    // 3. Populate deterministic non-zero data in EFI and first half of Windows OS partition,
    // leaving the second half zeroed so sparse zero-skipping + zstd compression can be observed.
    let efi_marker = b"WINIMG_EFI_BOOT_PAYLOAD_V1\0\0\0\0\0\0";
    dev.write_all_at(ByteOffset(efi_start * ss), efi_marker)?;

    let mut pattern_block = vec![0u8; 64 * 1024];
    for (i, byte) in pattern_block.iter_mut().enumerate() {
        *byte = ((i.wrapping_mul(31) ^ (i >> 3)) & 0xFF) as u8;
    }
    let win_bytes = (win_end - win_start + 1) * ss;
    let populate_bytes = (win_bytes / 2).min(8 * 1024 * 1024);
    let mut written = 0u64;
    while written < populate_bytes {
        let chunk = (populate_bytes - written).min(pattern_block.len() as u64) as usize;
        dev.write_all_at(ByteOffset(win_start * ss + written), &pattern_block[..chunk])?;
        written += chunk as u64;
    }

    dev.flush_all()?;
    Ok(())
}

fn write_gpt_entry(
    entries: &mut [u8],
    slot: usize,
    type_guid_str: &str,
    start_lba: u64,
    end_lba: u64,
    name: &str,
) {
    let base = slot * 128;
    let type_uuid = Uuid::parse_str(type_guid_str).expect("hardcoded valid GUID");
    let unique_uuid = Uuid::new_v4();

    entries[base..base + 16].copy_from_slice(&uuid_to_mixed_endian(type_uuid));
    entries[base + 16..base + 32].copy_from_slice(&uuid_to_mixed_endian(unique_uuid));
    write_u64_le(entries, base + 32, start_lba);
    write_u64_le(entries, base + 40, end_lba);
    write_u64_le(entries, base + 48, 0);

    let mut utf16 = Vec::with_capacity(36);
    for code_unit in name.encode_utf16().take(35) {
        utf16.extend_from_slice(&code_unit.to_le_bytes());
    }
    entries[base + 56..base + 56 + utf16.len()].copy_from_slice(&utf16);
}

fn compute_gpt_header_crc32(sector: &[u8], header_size: usize) -> u32 {
    let mut copy = sector[..header_size].to_vec();
    copy[16..20].fill(0);
    crc32fast::hash(&copy)
}

fn format_mixed_endian_guid(raw: &[u8]) -> String {
    let d1 = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let d2 = u16::from_le_bytes([raw[4], raw[5]]);
    let d3 = u16::from_le_bytes([raw[6], raw[7]]);
    format!(
        "{d1:08x}-{d2:04x}-{d3:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15]
    )
}

fn uuid_to_mixed_endian(u: Uuid) -> [u8; 16] {
    let (d1, d2, d3, d4) = u.as_fields();
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&d1.to_le_bytes());
    out[4..6].copy_from_slice(&d2.to_le_bytes());
    out[6..8].copy_from_slice(&d3.to_le_bytes());
    out[8..16].copy_from_slice(d4);
    out
}

fn decode_utf16le(bytes: &[u8]) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let v = u16::from_le_bytes(*pair);
        if v == 0 {
            break;
        }
        units.push(v);
    }
    String::from_utf16_lossy(&units).trim().to_string()
}

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

fn write_u32_le(buf: &mut [u8], off: usize, val: u32) {
    buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
}

fn write_u64_le(buf: &mut [u8], off: usize, val: u64) {
    buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
}
