use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::types::{ChunkIndex, PartitionInfo, PartitionTableKind};

pub const IMAGE_MAGIC: &[u8; 8] = b"WIMG\x00\x00\x00\x01";
pub const FOOTER_MAGIC: &[u8; 8] = b"WIMGEND1";
pub const FORMAT_VERSION: u32 = 1;
pub const DEFAULT_CHUNK_SIZE: u32 = 4 * 1024 * 1024; // 4 MiB
pub const FOOTER_FIXED_TAIL_BYTES: usize = 32 + 8 + 8 + 4 + 8; // 60 bytes

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ChunkEncoding {
    Zero = 0,
    Zstd = 1,
    Raw = 2,
}

impl ChunkEncoding {
    pub fn from_u8(val: u8) -> Option<Self> {
        match val {
            0 => Some(Self::Zero),
            1 => Some(Self::Zstd),
            2 => Some(Self::Raw),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageHeaderMetadata {
    pub created_at_utc: String,
    pub source_size_bytes: u64,
    pub sector_size: u32,
    pub chunk_size: u32,
    pub total_chunks: u64,
    pub zstd_level: i32,
    pub source_model: String,
    pub table_kind: PartitionTableKind,
    pub disk_guid: Option<String>,
    pub partitions: Vec<PartitionInfo>,
}

#[derive(Debug, Clone, Copy)]
pub struct ChunkIndexEntry {
    pub file_offset: u64,
    pub encoding: ChunkEncoding,
    pub stored_len: u32,
}

#[derive(Debug, Clone)]
pub struct ImageFooter {
    pub disk_blake3: [u8; 32],
    pub total_zero_skipped_bytes: u64,
    pub index_offset: u64,
}

impl ImageFooter {
    pub fn disk_blake3_hex(&self) -> String {
        bytes_to_hex(&self.disk_blake3)
    }
}

#[derive(Debug, Clone)]
pub struct ImageInspectInfo {
    pub path: PathBuf,
    pub file_size_bytes: u64,
    pub metadata: ImageHeaderMetadata,
    pub footer: ImageFooter,
}

pub struct ChunkRecordHeader {
    pub chunk_index: ChunkIndex,
    pub encoding: ChunkEncoding,
    pub raw_len: u32,
    pub stored_len: u32,
    pub blake3_hash: [u8; 32],
}

pub struct ImageWriter {
    writer: BufWriter<File>,
    position: u64,
    index: Vec<ChunkIndexEntry>,
    total_zero_skipped: u64,
}

impl ImageWriter {
    pub fn create(path: impl AsRef<Path>, metadata: &ImageHeaderMetadata) -> Result<Self> {
        let file = File::create(path.as_ref())?;
        let mut writer = BufWriter::with_capacity(2 * 1024 * 1024, file);

        let json_bytes = serde_json::to_vec(metadata)?;
        let json_len: u32 = json_bytes
            .len()
            .try_into()
            .map_err(|_| CoreError::InvalidConfig {
                reason: "image header metadata exceeds 4 GiB",
            })?;
        let header_crc = crc32fast::hash(&json_bytes);

        writer.write_all(IMAGE_MAGIC)?;
        writer.write_all(&FORMAT_VERSION.to_le_bytes())?;
        writer.write_all(&json_len.to_le_bytes())?;
        writer.write_all(&json_bytes)?;
        writer.write_all(&header_crc.to_le_bytes())?;

        let position = (IMAGE_MAGIC.len() + 4 + 4 + json_bytes.len() + 4) as u64;
        Ok(Self {
            writer,
            position,
            index: Vec::with_capacity(metadata.total_chunks as usize),
            total_zero_skipped: 0,
        })
    }

    pub fn write_chunk(
        &mut self,
        chunk_index: ChunkIndex,
        encoding: ChunkEncoding,
        raw_len: u32,
        blake3_hash: &[u8; 32],
        payload: &[u8],
    ) -> Result<u64> {
        let stored_len: u32 = if encoding == ChunkEncoding::Zero {
            self.total_zero_skipped += raw_len as u64;
            0
        } else {
            payload
                .len()
                .try_into()
                .map_err(|_| CoreError::InvalidConfig {
                    reason: "chunk payload exceeds u32::MAX",
                })?
        };

        let record_offset = self.position;
        self.writer.write_all(&chunk_index.0.to_le_bytes())?;
        self.writer.write_all(&[encoding as u8])?;
        self.writer.write_all(&raw_len.to_le_bytes())?;
        self.writer.write_all(&stored_len.to_le_bytes())?;
        self.writer.write_all(blake3_hash)?;
        if stored_len > 0 {
            self.writer.write_all(payload)?;
        }

        let written = (8 + 1 + 4 + 4 + 32) as u64 + stored_len as u64;
        self.position += written;
        self.index.push(ChunkIndexEntry {
            file_offset: record_offset,
            encoding,
            stored_len,
        });
        Ok(written)
    }

    pub fn finish(mut self, disk_blake3: [u8; 32]) -> Result<u64> {
        let index_offset = self.position;
        for entry in &self.index {
            self.writer.write_all(&entry.file_offset.to_le_bytes())?;
            self.writer.write_all(&[entry.encoding as u8])?;
            self.writer.write_all(&entry.stored_len.to_le_bytes())?;
            self.position += 13;
        }

        let mut footer_body = Vec::with_capacity(48);
        footer_body.extend_from_slice(&disk_blake3);
        footer_body.extend_from_slice(&self.total_zero_skipped.to_le_bytes());
        footer_body.extend_from_slice(&index_offset.to_le_bytes());
        let footer_crc = crc32fast::hash(&footer_body);

        self.writer.write_all(&footer_body)?;
        self.writer.write_all(&footer_crc.to_le_bytes())?;
        self.writer.write_all(FOOTER_MAGIC)?;
        self.position += FOOTER_FIXED_TAIL_BYTES as u64;

        self.writer.flush()?;
        self.writer.into_inner().map_err(|e| e.into_error())?.sync_all()?;
        Ok(self.position)
    }
}

pub struct ImageReader {
    path: PathBuf,
    reader: BufReader<File>,
    file_size_bytes: u64,
    metadata: ImageHeaderMetadata,
    footer: ImageFooter,
    chunks_read: u64,
}

impl ImageReader {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let mut file = File::open(&path)?;
        let file_size_bytes = file.metadata()?.len();

        // 1. Validate and read footer first to detect truncated files immediately.
        let footer = read_and_validate_footer(&mut file, file_size_bytes, &path)?;

        // 2. Seek back to beginning and read header.
        file.seek(SeekFrom::Start(0))?;
        let mut reader = BufReader::with_capacity(2 * 1024 * 1024, file);

        let mut magic = [0u8; 8];
        reader.read_exact(&mut magic)?;
        if &magic != IMAGE_MAGIC {
            return Err(CoreError::InvalidImageMagic { path });
        }

        let mut ver_buf = [0u8; 4];
        reader.read_exact(&mut ver_buf)?;
        let version = u32::from_le_bytes(ver_buf);
        if version != FORMAT_VERSION {
            return Err(CoreError::UnsupportedImageVersion { version });
        }

        let mut len_buf = [0u8; 4];
        reader.read_exact(&mut len_buf)?;
        let json_len = u32::from_le_bytes(len_buf) as usize;
        if json_len > 64 * 1024 * 1024 {
            return Err(CoreError::CorruptedImageFooter { path });
        }

        let mut json_bytes = vec![0u8; json_len];
        reader.read_exact(&mut json_bytes)?;

        let mut crc_buf = [0u8; 4];
        reader.read_exact(&mut crc_buf)?;
        let stored_crc = u32::from_le_bytes(crc_buf);
        if crc32fast::hash(&json_bytes) != stored_crc {
            return Err(CoreError::CorruptedImageFooter { path });
        }

        let metadata: ImageHeaderMetadata = serde_json::from_slice(&json_bytes)?;

        Ok(Self {
            path,
            reader,
            file_size_bytes,
            metadata,
            footer,
            chunks_read: 0,
        })
    }

    pub fn inspect_info(&self) -> ImageInspectInfo {
        ImageInspectInfo {
            path: self.path.clone(),
            file_size_bytes: self.file_size_bytes,
            metadata: self.metadata.clone(),
            footer: self.footer.clone(),
        }
    }

    pub fn metadata(&self) -> &ImageHeaderMetadata {
        &self.metadata
    }

    pub fn footer(&self) -> &ImageFooter {
        &self.footer
    }

    pub fn read_next_chunk(&mut self) -> Result<Option<(ChunkRecordHeader, Vec<u8>)>> {
        if self.chunks_read >= self.metadata.total_chunks {
            return Ok(None);
        }

        let mut hdr = [0u8; 8 + 1 + 4 + 4 + 32];
        self.reader.read_exact(&mut hdr)?;

        let chunk_index = ChunkIndex(u64::from_le_bytes(hdr[0..8].try_into().unwrap()));
        let encoding = ChunkEncoding::from_u8(hdr[8]).ok_or_else(|| {
            CoreError::CorruptedImageFooter {
                path: self.path.clone(),
            }
        })?;
        let raw_len = u32::from_le_bytes(hdr[9..13].try_into().unwrap());
        let stored_len = u32::from_le_bytes(hdr[13..17].try_into().unwrap());
        let mut blake3_hash = [0u8; 32];
        blake3_hash.copy_from_slice(&hdr[17..49]);

        let mut payload = vec![0u8; stored_len as usize];
        if stored_len > 0 {
            self.reader.read_exact(&mut payload)?;
        }

        self.chunks_read += 1;
        Ok(Some((
            ChunkRecordHeader {
                chunk_index,
                encoding,
                raw_len,
                stored_len,
                blake3_hash,
            },
            payload,
        )))
    }
}

pub fn inspect_image(path: impl AsRef<Path>) -> Result<ImageInspectInfo> {
    let reader = ImageReader::open(path)?;
    Ok(reader.inspect_info())
}

fn read_and_validate_footer(file: &mut File, file_size: u64, path: &Path) -> Result<ImageFooter> {
    if file_size < FOOTER_FIXED_TAIL_BYTES as u64 + 16 {
        return Err(CoreError::CorruptedImageFooter {
            path: path.to_path_buf(),
        });
    }

    file.seek(SeekFrom::End(-(FOOTER_FIXED_TAIL_BYTES as i64)))?;
    let mut tail = [0u8; FOOTER_FIXED_TAIL_BYTES];
    file.read_exact(&mut tail)?;

    if &tail[52..60] != FOOTER_MAGIC {
        return Err(CoreError::CorruptedImageFooter {
            path: path.to_path_buf(),
        });
    }

    let stored_crc = u32::from_le_bytes(tail[48..52].try_into().unwrap());
    let computed_crc = crc32fast::hash(&tail[0..48]);
    if stored_crc != computed_crc {
        return Err(CoreError::CorruptedImageFooter {
            path: path.to_path_buf(),
        });
    }

    let mut disk_blake3 = [0u8; 32];
    disk_blake3.copy_from_slice(&tail[0..32]);
    let total_zero_skipped_bytes = u64::from_le_bytes(tail[32..40].try_into().unwrap());
    let index_offset = u64::from_le_bytes(tail[40..48].try_into().unwrap());

    Ok(ImageFooter {
        disk_blake3,
        total_zero_skipped_bytes,
        index_offset,
    })
}

pub fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}
