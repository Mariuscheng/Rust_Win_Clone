use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use chrono::Utc;
use rayon::prelude::*;

use crate::device::BlockDevice;
use crate::error::{CoreError, Result};
use crate::format::{
    bytes_to_hex, ChunkEncoding, ImageHeaderMetadata, ImageReader, ImageWriter, DEFAULT_CHUNK_SIZE,
};
use crate::partition::{inspect_partition_table, repair_gpt_for_target};
use crate::types::{
    ByteOffset, ChunkIndex, OperationKind, OperationReport, ProgressPhase, ProgressSnapshot,
};

#[derive(Debug, Clone)]
pub struct BackupOptions {
    pub chunk_size: u32,
    pub zstd_level: i32,
    pub source_model: String,
    pub batch_chunks: usize,
}

impl Default for BackupOptions {
    fn default() -> Self {
        Self {
            chunk_size: DEFAULT_CHUNK_SIZE,
            zstd_level: 3,
            source_model: "Unknown Disk".to_string(),
            batch_chunks: 4,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RestoreOptions {
    pub repair_gpt: bool,
    pub regenerate_disk_guid: bool,
    pub ignore_sector_size_mismatch: bool,
    pub batch_chunks: usize,
}

impl Default for RestoreOptions {
    fn default() -> Self {
        Self {
            repair_gpt: true,
            regenerate_disk_guid: false,
            ignore_sector_size_mismatch: false,
            batch_chunks: 4,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CloneOptions {
    pub chunk_size: u32,
    pub repair_gpt: bool,
    pub regenerate_disk_guid: bool,
    pub ignore_sector_size_mismatch: bool,
}

impl Default for CloneOptions {
    fn default() -> Self {
        Self {
            chunk_size: DEFAULT_CHUNK_SIZE,
            repair_gpt: true,
            regenerate_disk_guid: false,
            ignore_sector_size_mismatch: false,
        }
    }
}

struct CompressedChunk {
    index: ChunkIndex,
    encoding: ChunkEncoding,
    raw_len: u32,
    blake3_hash: [u8; 32],
    payload: Vec<u8>,
}

/// Backs up a block device to a compressed, checksummed `.wimg` image file.
pub fn backup_disk_to_image<D, F>(
    source: &mut D,
    image_path: impl AsRef<Path>,
    opts: &BackupOptions,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<OperationReport>
where
    D: BlockDevice,
    F: FnMut(&ProgressSnapshot),
{
    let start = Instant::now();
    let total_bytes = source.size_bytes();
    let chunk_size = opts.chunk_size.max(64 * 1024);
    let total_chunks = total_bytes.div_ceil(chunk_size as u64);
    let batch_size = opts.batch_chunks.clamp(1, 16);

    let mut snapshot = ProgressSnapshot {
        phase: ProgressPhase::Preparing,
        total_bytes,
        chunks_total: total_chunks,
        ..Default::default()
    };
    on_progress(&snapshot);

    let pt = inspect_partition_table(source)?;
    let metadata = ImageHeaderMetadata {
        created_at_utc: Utc::now().to_rfc3339(),
        source_size_bytes: total_bytes,
        sector_size: source.sector_size().0,
        chunk_size,
        total_chunks,
        zstd_level: opts.zstd_level,
        source_model: opts.source_model.clone(),
        table_kind: pt.kind,
        disk_guid: pt.disk_guid,
        partitions: pt.partitions,
    };

    let mut writer = ImageWriter::create(image_path.as_ref(), &metadata)?;
    let mut disk_hasher = blake3::Hasher::new();

    snapshot.phase = ProgressPhase::Streaming;
    let mut next_chunk_idx = 0u64;
    let mut last_tick = Instant::now();
    let mut bytes_since_tick = 0u64;

    while next_chunk_idx < total_chunks {
        if cancel.load(Ordering::Relaxed) {
            return Err(CoreError::Cancelled);
        }

        // 1. Read a bounded batch of raw chunks sequentially from source disk.
        let mut raw_batch: Vec<(ChunkIndex, Vec<u8>)> = Vec::with_capacity(batch_size);
        for _ in 0..batch_size {
            if next_chunk_idx >= total_chunks {
                break;
            }
            let offset = next_chunk_idx * chunk_size as u64;
            let len = (total_bytes - offset).min(chunk_size as u64) as usize;
            let mut buf = vec![0u8; len];
            source.read_exact_at(ByteOffset(offset), &mut buf)?;
            disk_hasher.update(&buf);
            raw_batch.push((ChunkIndex(next_chunk_idx), buf));
            next_chunk_idx += 1;
        }

        // 2. Compress and hash chunks in parallel across CPU cores.
        let zstd_level = opts.zstd_level;
        let processed: Result<Vec<CompressedChunk>> = raw_batch
            .into_par_iter()
            .map(|(index, raw)| compress_single_chunk(index, &raw, zstd_level))
            .collect();
        let processed = processed?;

        // 3. Write processed chunks sequentially into the .wimg stream.
        for chunk in processed {
            let written = writer.write_chunk(
                chunk.index,
                chunk.encoding,
                chunk.raw_len,
                &chunk.blake3_hash,
                &chunk.payload,
            )?;
            snapshot.processed_bytes += chunk.raw_len as u64;
            snapshot.written_bytes += written;
            if chunk.encoding == ChunkEncoding::Zero {
                snapshot.zero_skipped_bytes += chunk.raw_len as u64;
            }
            snapshot.chunks_done += 1;
            bytes_since_tick += chunk.raw_len as u64;
        }

        let now = Instant::now();
        let dt = now.duration_since(last_tick).as_secs_f64();
        if dt >= 0.05 || snapshot.chunks_done == total_chunks {
            snapshot.elapsed_secs = now.duration_since(start).as_secs_f64();
            snapshot.instant_bytes_per_sec = if dt > 0.0001 {
                bytes_since_tick as f64 / dt
            } else {
                snapshot.avg_bytes_per_sec()
            };
            on_progress(&snapshot);
            last_tick = now;
            bytes_since_tick = 0;
        }
    }

    snapshot.phase = ProgressPhase::Finalizing;
    on_progress(&snapshot);

    let disk_hash = *disk_hasher.finalize().as_bytes();
    let final_file_size = writer.finish(disk_hash)?;
    let elapsed_secs = start.elapsed().as_secs_f64();

    snapshot.phase = ProgressPhase::Completed;
    snapshot.elapsed_secs = elapsed_secs;
    on_progress(&snapshot);

    Ok(OperationReport {
        kind: OperationKind::BackupToImage,
        source_bytes: total_bytes,
        stored_or_written_bytes: final_file_size,
        zero_skipped_bytes: snapshot.zero_skipped_bytes,
        chunks_processed: total_chunks,
        disk_blake3: bytes_to_hex(&disk_hash),
        gpt_repaired: false,
        disk_guid_regenerated: None,
        elapsed_secs,
    })
}

/// Verifies a `.wimg` image file's footer, per-chunk BLAKE3 hashes, and whole-disk BLAKE3 hash.
pub fn verify_image<F>(
    image_path: impl AsRef<Path>,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<OperationReport>
where
    F: FnMut(&ProgressSnapshot),
{
    let start = Instant::now();
    let mut reader = ImageReader::open(image_path.as_ref())?;
    let meta = reader.metadata().clone();
    let expected_disk_hash = reader.footer().disk_blake3;

    let mut snapshot = ProgressSnapshot {
        phase: ProgressPhase::Streaming,
        total_bytes: meta.source_size_bytes,
        chunks_total: meta.total_chunks,
        ..Default::default()
    };
    on_progress(&snapshot);

    let mut disk_hasher = blake3::Hasher::new();
    let mut last_tick = Instant::now();
    let mut bytes_since_tick = 0u64;

    while let Some((hdr, payload)) = reader.read_next_chunk()? {
        if cancel.load(Ordering::Relaxed) {
            return Err(CoreError::Cancelled);
        }

        let raw = decode_and_verify_chunk(&hdr, &payload)?;
        disk_hasher.update(&raw);

        snapshot.processed_bytes += hdr.raw_len as u64;
        snapshot.written_bytes += hdr.stored_len as u64;
        if hdr.encoding == ChunkEncoding::Zero {
            snapshot.zero_skipped_bytes += hdr.raw_len as u64;
        }
        snapshot.chunks_done += 1;
        bytes_since_tick += hdr.raw_len as u64;

        let now = Instant::now();
        let dt = now.duration_since(last_tick).as_secs_f64();
        if dt >= 0.05 || snapshot.chunks_done == meta.total_chunks {
            snapshot.elapsed_secs = now.duration_since(start).as_secs_f64();
            snapshot.instant_bytes_per_sec = if dt > 0.0001 {
                bytes_since_tick as f64 / dt
            } else {
                snapshot.avg_bytes_per_sec()
            };
            on_progress(&snapshot);
            last_tick = now;
            bytes_since_tick = 0;
        }
    }

    let actual_disk_hash = *disk_hasher.finalize().as_bytes();
    if actual_disk_hash != expected_disk_hash {
        return Err(CoreError::DiskChecksumMismatch {
            expected: bytes_to_hex(&expected_disk_hash),
            actual: bytes_to_hex(&actual_disk_hash),
        });
    }

    let elapsed_secs = start.elapsed().as_secs_f64();
    snapshot.phase = ProgressPhase::Completed;
    snapshot.elapsed_secs = elapsed_secs;
    on_progress(&snapshot);

    Ok(OperationReport {
        kind: OperationKind::VerifyImage,
        source_bytes: meta.source_size_bytes,
        stored_or_written_bytes: reader.inspect_info().file_size_bytes,
        zero_skipped_bytes: snapshot.zero_skipped_bytes,
        chunks_processed: meta.total_chunks,
        disk_blake3: bytes_to_hex(&actual_disk_hash),
        gpt_repaired: false,
        disk_guid_regenerated: None,
        elapsed_secs,
    })
}

/// Restores a `.wimg` image file onto a target block device, validating every chunk's BLAKE3
/// checksum and optionally relocating the Backup GPT Header to the end of the target SSD.
pub fn restore_image_to_disk<D, F>(
    image_path: impl AsRef<Path>,
    target: &mut D,
    opts: &RestoreOptions,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<OperationReport>
where
    D: BlockDevice,
    F: FnMut(&ProgressSnapshot),
{
    let start = Instant::now();
    let mut reader = ImageReader::open(image_path.as_ref())?;
    let meta = reader.metadata().clone();
    let expected_disk_hash = reader.footer().disk_blake3;

    if target.size_bytes() < meta.source_size_bytes {
        return Err(CoreError::TargetTooSmall {
            source_bytes: meta.source_size_bytes,
            target_bytes: target.size_bytes(),
        });
    }
    if !opts.ignore_sector_size_mismatch && meta.sector_size != target.sector_size().0 {
        return Err(CoreError::SectorSizeMismatch {
            source_sector_size: meta.sector_size,
            target_sector_size: target.sector_size().0,
        });
    }

    let mut snapshot = ProgressSnapshot {
        phase: ProgressPhase::Streaming,
        total_bytes: meta.source_size_bytes,
        chunks_total: meta.total_chunks,
        ..Default::default()
    };
    on_progress(&snapshot);

    let batch_size = opts.batch_chunks.clamp(1, 16);
    let mut disk_hasher = blake3::Hasher::new();
    let mut write_offset = 0u64;
    let mut last_tick = Instant::now();
    let mut bytes_since_tick = 0u64;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(CoreError::Cancelled);
        }

        let mut encoded_batch = Vec::with_capacity(batch_size);
        for _ in 0..batch_size {
            match reader.read_next_chunk()? {
                Some(item) => encoded_batch.push(item),
                None => break,
            }
        }
        if encoded_batch.is_empty() {
            break;
        }

        let decoded: Result<Vec<(ChunkEncoding, Vec<u8>)>> = encoded_batch
            .into_par_iter()
            .map(|(hdr, payload)| {
                let raw = decode_and_verify_chunk(&hdr, &payload)?;
                Ok((hdr.encoding, raw))
            })
            .collect();
        let decoded = decoded?;

        for (encoding, raw) in decoded {
            disk_hasher.update(&raw);
            target.write_all_at(ByteOffset(write_offset), &raw)?;
            write_offset += raw.len() as u64;

            snapshot.processed_bytes += raw.len() as u64;
            snapshot.written_bytes += raw.len() as u64;
            if encoding == ChunkEncoding::Zero {
                snapshot.zero_skipped_bytes += raw.len() as u64;
            }
            snapshot.chunks_done += 1;
            bytes_since_tick += raw.len() as u64;
        }

        let now = Instant::now();
        let dt = now.duration_since(last_tick).as_secs_f64();
        if dt >= 0.05 || snapshot.chunks_done == meta.total_chunks {
            snapshot.elapsed_secs = now.duration_since(start).as_secs_f64();
            snapshot.instant_bytes_per_sec = if dt > 0.0001 {
                bytes_since_tick as f64 / dt
            } else {
                snapshot.avg_bytes_per_sec()
            };
            on_progress(&snapshot);
            last_tick = now;
            bytes_since_tick = 0;
        }
    }

    let actual_disk_hash = *disk_hasher.finalize().as_bytes();
    if actual_disk_hash != expected_disk_hash {
        return Err(CoreError::DiskChecksumMismatch {
            expected: bytes_to_hex(&expected_disk_hash),
            actual: bytes_to_hex(&actual_disk_hash),
        });
    }

    target.flush_all()?;

    let mut gpt_repaired = false;
    let mut disk_guid_regenerated = None;
    if opts.repair_gpt {
        snapshot.phase = ProgressPhase::RepairingGpt;
        on_progress(&snapshot);
        let res = repair_gpt_for_target(target, opts.regenerate_disk_guid)?;
        gpt_repaired = res.repaired;
        disk_guid_regenerated = res.new_disk_guid;
    }

    let elapsed_secs = start.elapsed().as_secs_f64();
    snapshot.phase = ProgressPhase::Completed;
    snapshot.elapsed_secs = elapsed_secs;
    on_progress(&snapshot);

    Ok(OperationReport {
        kind: OperationKind::RestoreFromImage,
        source_bytes: meta.source_size_bytes,
        stored_or_written_bytes: write_offset,
        zero_skipped_bytes: snapshot.zero_skipped_bytes,
        chunks_processed: meta.total_chunks,
        disk_blake3: bytes_to_hex(&actual_disk_hash),
        gpt_repaired,
        disk_guid_regenerated,
        elapsed_secs,
    })
}

/// Directly clones one block device onto another block device (Disk-to-Disk), computing a live
/// BLAKE3 digest and repairing the Backup GPT Header when cloning onto a larger SSD.
pub fn clone_disk_to_disk<S, T, F>(
    source: &mut S,
    target: &mut T,
    opts: &CloneOptions,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<OperationReport>
where
    S: BlockDevice,
    T: BlockDevice,
    F: FnMut(&ProgressSnapshot),
{
    let start = Instant::now();
    let total_bytes = source.size_bytes();
    if target.size_bytes() < total_bytes {
        return Err(CoreError::TargetTooSmall {
            source_bytes: total_bytes,
            target_bytes: target.size_bytes(),
        });
    }
    if !opts.ignore_sector_size_mismatch && source.sector_size() != target.sector_size() {
        return Err(CoreError::SectorSizeMismatch {
            source_sector_size: source.sector_size().0,
            target_sector_size: target.sector_size().0,
        });
    }

    let chunk_size = opts.chunk_size.max(64 * 1024);
    let total_chunks = total_bytes.div_ceil(chunk_size as u64);

    let mut snapshot = ProgressSnapshot {
        phase: ProgressPhase::Streaming,
        total_bytes,
        chunks_total: total_chunks,
        ..Default::default()
    };
    on_progress(&snapshot);

    let mut buf = vec![0u8; chunk_size as usize];
    let mut disk_hasher = blake3::Hasher::new();
    let mut offset = 0u64;
    let mut last_tick = Instant::now();
    let mut bytes_since_tick = 0u64;

    for _ in 0..total_chunks {
        if cancel.load(Ordering::Relaxed) {
            return Err(CoreError::Cancelled);
        }

        let len = (total_bytes - offset).min(chunk_size as u64) as usize;
        let slice = &mut buf[..len];
        source.read_exact_at(ByteOffset(offset), slice)?;
        disk_hasher.update(slice);
        if is_all_zero(slice) {
            snapshot.zero_skipped_bytes += len as u64;
        }
        target.write_all_at(ByteOffset(offset), slice)?;

        offset += len as u64;
        snapshot.processed_bytes = offset;
        snapshot.written_bytes = offset;
        snapshot.chunks_done += 1;
        bytes_since_tick += len as u64;

        let now = Instant::now();
        let dt = now.duration_since(last_tick).as_secs_f64();
        if dt >= 0.05 || snapshot.chunks_done == total_chunks {
            snapshot.elapsed_secs = now.duration_since(start).as_secs_f64();
            snapshot.instant_bytes_per_sec = if dt > 0.0001 {
                bytes_since_tick as f64 / dt
            } else {
                snapshot.avg_bytes_per_sec()
            };
            on_progress(&snapshot);
            last_tick = now;
            bytes_since_tick = 0;
        }
    }

    target.flush_all()?;

    let mut gpt_repaired = false;
    let mut disk_guid_regenerated = None;
    if opts.repair_gpt {
        snapshot.phase = ProgressPhase::RepairingGpt;
        on_progress(&snapshot);
        let res = repair_gpt_for_target(target, opts.regenerate_disk_guid)?;
        gpt_repaired = res.repaired;
        disk_guid_regenerated = res.new_disk_guid;
    }

    let disk_hash = *disk_hasher.finalize().as_bytes();
    let elapsed_secs = start.elapsed().as_secs_f64();

    snapshot.phase = ProgressPhase::Completed;
    snapshot.elapsed_secs = elapsed_secs;
    on_progress(&snapshot);

    Ok(OperationReport {
        kind: OperationKind::CloneDiskToDisk,
        source_bytes: total_bytes,
        stored_or_written_bytes: offset,
        zero_skipped_bytes: snapshot.zero_skipped_bytes,
        chunks_processed: total_chunks,
        disk_blake3: bytes_to_hex(&disk_hash),
        gpt_repaired,
        disk_guid_regenerated,
        elapsed_secs,
    })
}

fn compress_single_chunk(
    index: ChunkIndex,
    raw: &[u8],
    zstd_level: i32,
) -> Result<CompressedChunk> {
    let blake3_hash = *blake3::hash(raw).as_bytes();
    let raw_len = raw.len() as u32;

    if is_all_zero(raw) {
        return Ok(CompressedChunk {
            index,
            encoding: ChunkEncoding::Zero,
            raw_len,
            blake3_hash,
            payload: Vec::new(),
        });
    }

    let compressed = zstd::bulk::compress(raw, zstd_level)?;
    if compressed.len() < raw.len() {
        Ok(CompressedChunk {
            index,
            encoding: ChunkEncoding::Zstd,
            raw_len,
            blake3_hash,
            payload: compressed,
        })
    } else {
        Ok(CompressedChunk {
            index,
            encoding: ChunkEncoding::Raw,
            raw_len,
            blake3_hash,
            payload: raw.to_vec(),
        })
    }
}

fn decode_and_verify_chunk(
    hdr: &crate::format::ChunkRecordHeader,
    payload: &[u8],
) -> Result<Vec<u8>> {
    let raw = match hdr.encoding {
        ChunkEncoding::Zero => vec![0u8; hdr.raw_len as usize],
        ChunkEncoding::Raw => payload.to_vec(),
        ChunkEncoding::Zstd => zstd::bulk::decompress(payload, hdr.raw_len as usize)?,
    };

    let actual_hash = *blake3::hash(&raw).as_bytes();
    if actual_hash != hdr.blake3_hash {
        return Err(CoreError::ChunkChecksumMismatch {
            index: hdr.chunk_index,
            expected: bytes_to_hex(&hdr.blake3_hash),
            actual: bytes_to_hex(&actual_hash),
        });
    }
    Ok(raw)
}

#[inline]
fn is_all_zero(buf: &[u8]) -> bool {
    let (chunks, rem) = buf.as_chunks::<16>();
    chunks.iter().all(|c| u128::from_ne_bytes(*c) == 0) && rem.iter().all(|&b| b == 0)
}
