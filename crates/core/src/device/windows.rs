use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, FlushFileBuffers, ReadFile,
    SetFilePointerEx, WriteFile, FILE_BEGIN, FILE_FLAG_WRITE_THROUGH, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    PropertyStandardQuery, StorageDeviceProperty, DISK_GEOMETRY_EX, FSCTL_DISMOUNT_VOLUME,
    FSCTL_LOCK_VOLUME, IOCTL_DISK_DELETE_DRIVE_LAYOUT, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
    IOCTL_DISK_UPDATE_PROPERTIES, IOCTL_STORAGE_QUERY_PROPERTY, STORAGE_DEVICE_DESCRIPTOR,
    STORAGE_PROPERTY_QUERY, VOLUME_DISK_EXTENTS,
};

// CTL_CODE('V' (0x56), 0, METHOD_BUFFERED (0), FILE_ANY_ACCESS (0))
const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;

use crate::device::BlockDevice;
use crate::error::{CoreError, Result};
use crate::partition::inspect_partition_table;
use crate::types::{BusType, ByteOffset, DiskId, DiskInfo, SectorSize};

const MAX_PHYSICAL_DRIVES: u32 = 32;

/// Native Windows physical disk handle (`\\.\PhysicalDriveN`).
/// When opened for writing, holds volume lock handles (`FSCTL_LOCK_VOLUME` + `FSCTL_DISMOUNT_VOLUME`)
/// for the lifetime of the write operation so Windows does not reject raw sector writes.
pub struct WindowsPhysicalDisk {
    handle: HANDLE,
    locked_volumes: Vec<HANDLE>,
    size_bytes: u64,
    sector_size: SectorSize,
    writable: bool,
}

impl Drop for WindowsPhysicalDisk {
    fn drop(&mut self) {
        // SAFETY: All stored handles were returned by `CreateFileW` and checked != INVALID_HANDLE_VALUE.
        unsafe {
            if self.handle != INVALID_HANDLE_VALUE && !self.handle.is_null() {
                CloseHandle(self.handle);
            }
            for vol in self.locked_volumes.drain(..) {
                if vol != INVALID_HANDLE_VALUE && !vol.is_null() {
                    CloseHandle(vol);
                }
            }
        }
    }
}

impl WindowsPhysicalDisk {
    pub fn open_read_only(path: &Path, size_bytes: u64, sector_size: SectorSize) -> Result<Self> {
        let handle = open_win32_handle(path, GENERIC_READ, 0)?;
        Ok(Self {
            handle,
            locked_volumes: Vec::new(),
            size_bytes,
            sector_size,
            writable: false,
        })
    }

    pub fn open_read_write(path: &Path, size_bytes: u64, sector_size: SectorSize) -> Result<Self> {
        let disk_num = parse_physical_drive_number(path);
        let locked_volumes = match disk_num {
            Some(num) => lock_and_dismount_volumes_on_disk(num),
            None => Vec::new(),
        };

        let handle = match open_win32_handle(
            path,
            GENERIC_READ | GENERIC_WRITE,
            FILE_FLAG_WRITE_THROUGH,
        ) {
            Ok(h) => h,
            Err(e) => {
                // Release volume locks if opening physical drive fails.
                for vol in locked_volumes {
                    // SAFETY: `vol` is a valid Win32 handle opened above.
                    unsafe {
                        CloseHandle(vol);
                    }
                }
                return Err(e);
            }
        };

        // Clear any pre-existing partition table in the Windows storage stack so hidden
        // volumes (EFI / Recovery without drive letters) cannot reject raw WriteFile with
        // ERROR_ACCESS_DENIED (OS code 5).
        let mut returned: u32 = 0;
        // SAFETY: `handle` is a valid read-write physical disk handle; these IOCTLs take no buffers.
        unsafe {
            let _ = DeviceIoControl(
                handle,
                IOCTL_DISK_DELETE_DRIVE_LAYOUT,
                ptr::null(),
                0,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
            );
            let _ = DeviceIoControl(
                handle,
                IOCTL_DISK_UPDATE_PROPERTIES,
                ptr::null(),
                0,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
            );
        }

        Ok(Self {
            handle,
            locked_volumes,
            size_bytes,
            sector_size,
            writable: true,
        })
    }

    fn seek_to(&mut self, offset: u64) -> Result<()> {
        let mut new_pos: i64 = 0;
        // SAFETY: `self.handle` is a valid open Win32 handle and `new_pos` is a valid stack pointer.
        let ok = unsafe { SetFilePointerEx(self.handle, offset as i64, &mut new_pos, FILE_BEGIN) };
        if ok == 0 {
            return Err(last_os_err("SetFilePointerEx"));
        }
        Ok(())
    }
}

impl BlockDevice for WindowsPhysicalDisk {
    fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    fn sector_size(&self) -> SectorSize {
        self.sector_size
    }

    fn read_exact_at(&mut self, offset: ByteOffset, buf: &mut [u8]) -> Result<()> {
        let ss = self.sector_size.as_u64();
        if !offset.0.is_multiple_of(ss) || !(buf.len() as u64).is_multiple_of(ss) {
            return Err(CoreError::UnalignedAccess {
                offset: offset.0,
                len: buf.len(),
                sector_size: self.sector_size.0,
            });
        }
        self.seek_to(offset.0)?;
        let mut done = 0usize;
        while done < buf.len() {
            let chunk = &mut buf[done..];
            let to_read = chunk.len().min(u32::MAX as usize) as u32;
            let mut bytes_read: u32 = 0;
            // SAFETY: `self.handle` is valid; `chunk.as_mut_ptr()` has at least `to_read` writable bytes.
            let ok = unsafe {
                ReadFile(
                    self.handle,
                    chunk.as_mut_ptr(),
                    to_read,
                    &mut bytes_read,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(last_os_err("ReadFile"));
            }
            if bytes_read == 0 {
                return Err(CoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "unexpected EOF reading physical disk",
                )));
            }
            done += bytes_read as usize;
        }
        Ok(())
    }

    fn write_all_at(&mut self, offset: ByteOffset, buf: &[u8]) -> Result<()> {
        let ss = self.sector_size.as_u64();
        if !offset.0.is_multiple_of(ss) || !(buf.len() as u64).is_multiple_of(ss) {
            return Err(CoreError::UnalignedAccess {
                offset: offset.0,
                len: buf.len(),
                sector_size: self.sector_size.0,
            });
        }
        self.seek_to(offset.0)?;
        let mut done = 0usize;
        while done < buf.len() {
            let chunk = &buf[done..];
            let to_write = chunk.len().min(u32::MAX as usize) as u32;
            let mut bytes_written: u32 = 0;
            // SAFETY: `self.handle` is valid; `chunk.as_ptr()` has at least `to_write` readable bytes.
            let ok = unsafe {
                WriteFile(
                    self.handle,
                    chunk.as_ptr(),
                    to_write,
                    &mut bytes_written,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(last_os_err("WriteFile"));
            }
            done += bytes_written as usize;
        }
        Ok(())
    }

    fn flush_all(&mut self) -> Result<()> {
        if !self.writable {
            return Ok(());
        }
        // SAFETY: `self.handle` is a valid writable disk handle.
        let ok = unsafe { FlushFileBuffers(self.handle) };
        if ok == 0 {
            return Err(last_os_err("FlushFileBuffers"));
        }
        // Ask Windows storage stack to re-read partition layout.
        let mut returned: u32 = 0;
        // SAFETY: IOCTL_DISK_UPDATE_PROPERTIES requires no input/output buffers.
        unsafe {
            DeviceIoControl(
                self.handle,
                IOCTL_DISK_UPDATE_PROPERTIES,
                ptr::null(),
                0,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
            );
        }
        Ok(())
    }
}

pub fn discover_windows_disks() -> Result<Vec<DiskInfo>> {
    let sys_disk_num = detect_system_disk_number();
    let mut disks = Vec::new();

    for idx in 0..MAX_PHYSICAL_DRIVES {
        let path_str = format!(r"\\.\PhysicalDrive{idx}");
        let path = PathBuf::from(&path_str);
        if let Ok(info) = probe_windows_disk_inner(&path, Some(idx), sys_disk_num) {
            disks.push(info);
        }
    }
    Ok(disks)
}

pub fn probe_windows_disk_path(path: &Path) -> Result<DiskInfo> {
    let sys_disk_num = detect_system_disk_number();
    let idx = parse_physical_drive_number(path);
    probe_windows_disk_inner(path, idx, sys_disk_num)
}

fn probe_windows_disk_inner(
    path: &Path,
    idx: Option<u32>,
    sys_disk_num: Option<u32>,
) -> Result<DiskInfo> {
    let handle = open_win32_handle(path, GENERIC_READ, 0)?;

    let (size_bytes, sector_size) = match query_disk_geometry(handle) {
        Ok(g) => g,
        Err(e) => {
            // SAFETY: handle is valid.
            unsafe {
                CloseHandle(handle);
            }
            return Err(e);
        }
    };

    let (model, serial, bus_type) = query_storage_descriptor(handle)
        .unwrap_or_else(|| ("Physical Disk".to_string(), String::new(), BusType::Unknown));

    let mut disk_dev = WindowsPhysicalDisk {
        handle,
        locked_volumes: Vec::new(),
        size_bytes,
        sector_size,
        writable: false,
    };

    let pt = inspect_partition_table(&mut disk_dev).unwrap_or_else(|_| {
        crate::partition::PartitionTableSummary {
            kind: crate::types::PartitionTableKind::Uninitialized,
            disk_guid: None,
            partitions: Vec::new(),
        }
    });

    let display_name = match idx {
        Some(n) => format!("Disk {n}"),
        None => path.to_string_lossy().to_string(),
    };
    let is_system_disk = idx.is_some() && idx == sys_disk_num;

    Ok(DiskInfo {
        id: DiskId::new(path.to_string_lossy().to_string()),
        path: path.to_path_buf(),
        display_name,
        model,
        serial,
        bus_type,
        size_bytes,
        sector_size,
        table_kind: pt.kind,
        disk_guid: pt.disk_guid,
        partitions: pt.partitions,
        is_system_disk,
        is_read_only: false,
        is_mock: false,
    })
}

fn detect_system_disk_number() -> Option<u32> {
    let sys_drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
    let vol_path = format!(r"\\.\{}", sys_drive.trim_end_matches('\\'));
    let handle = open_win32_handle(Path::new(&vol_path), 0, 0).ok()?;
    let res = query_volume_disk_number(handle);
    // SAFETY: handle is valid.
    unsafe {
        CloseHandle(handle);
    }
    res
}

fn lock_and_dismount_volumes_on_disk(target_disk: u32) -> Vec<HANDLE> {
    let mut locked = Vec::new();
    let mut volume_paths: Vec<String> = Vec::new();

    // 1. Enumerate ALL Windows volumes via FindFirstVolumeW/FindNextVolumeW — this catches
    // hidden partitions without drive letters (such as EFI System Partition & Recovery)!
    let mut name_buf = [0u16; 1024];
    // SAFETY: `name_buf` is valid writable storage of length `name_buf.len()`.
    let find_h = unsafe { FindFirstVolumeW(name_buf.as_mut_ptr(), name_buf.len() as u32) };
    if find_h != INVALID_HANDLE_VALUE && !find_h.is_null() {
        loop {
            let len = name_buf.iter().position(|&c| c == 0).unwrap_or(name_buf.len());
            let vol = String::from_utf16_lossy(&name_buf[..len]);
            let trimmed = vol.trim_end_matches('\\').to_string();
            if !trimmed.is_empty() {
                volume_paths.push(trimmed);
            }
            // SAFETY: `find_h` is a valid volume search handle and `name_buf` is valid.
            let more = unsafe { FindNextVolumeW(find_h, name_buf.as_mut_ptr(), name_buf.len() as u32) };
            if more == 0 {
                break;
            }
        }
        // SAFETY: `find_h` was opened by `FindFirstVolumeW`.
        unsafe {
            FindVolumeClose(find_h);
        }
    }

    // 2. Also probe A:..Z: as a fallback in case any drive letter was not listed above.
    for letter in b'A'..=b'Z' {
        volume_paths.push(format!(r"\\.\{}:", letter as char));
    }

    for vol_path in volume_paths {
        let Ok(probe_h) = open_win32_handle(Path::new(&vol_path), 0, 0) else {
            continue;
        };
        let disk_num = query_volume_disk_number(probe_h);
        // SAFETY: probe_h is valid.
        unsafe {
            CloseHandle(probe_h);
        }
        if disk_num != Some(target_disk) {
            continue;
        }
        if let Ok(vol_h) =
            open_win32_handle(Path::new(&vol_path), GENERIC_READ | GENERIC_WRITE, 0)
        {
            let mut returned: u32 = 0;
            // SAFETY: Standard Win32 volume lock & dismount IOCTLs require no buffers.
            unsafe {
                let _ = DeviceIoControl(
                    vol_h,
                    FSCTL_LOCK_VOLUME,
                    ptr::null(),
                    0,
                    ptr::null_mut(),
                    0,
                    &mut returned,
                    ptr::null_mut(),
                );
                let _ = DeviceIoControl(
                    vol_h,
                    FSCTL_DISMOUNT_VOLUME,
                    ptr::null(),
                    0,
                    ptr::null_mut(),
                    0,
                    &mut returned,
                    ptr::null_mut(),
                );
            }
            locked.push(vol_h);
        }
    }
    locked
}

pub(crate) fn query_volume_disk_extent(handle: HANDLE) -> Option<(u32, u64, u64)> {
    let mut extents = VOLUME_DISK_EXTENTS {
        NumberOfDiskExtents: 0,
        Extents: [unsafe { std::mem::zeroed() }],
    };
    let mut returned: u32 = 0;
    // SAFETY: `extents` is properly sized for `IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS`.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
            ptr::null(),
            0,
            (&mut extents as *mut VOLUME_DISK_EXTENTS).cast(),
            std::mem::size_of::<VOLUME_DISK_EXTENTS>() as u32,
            &mut returned,
            ptr::null_mut(),
        )
    };
    if ok != 0 && extents.NumberOfDiskExtents == 1 {
        let ext = extents.Extents[0];
        Some((
            ext.DiskNumber,
            ext.StartingOffset.max(0) as u64,
            ext.ExtentLength.max(0) as u64,
        ))
    } else {
        None
    }
}

fn query_volume_disk_number(handle: HANDLE) -> Option<u32> {
    query_volume_disk_extent(handle).map(|(disk_num, _, _)| disk_num)
}

#[derive(Debug, Clone)]
pub struct MountedVolumeExtent {
    pub drive_letter: char,
    pub starting_offset: u64,
    pub length_bytes: u64,
}

/// Finds all mounted drive-letter volumes residing on a given physical disk number,
/// along with their exact byte offset and length on that physical disk.
pub fn find_mounted_volumes_on_disk(target_disk: u32) -> Vec<MountedVolumeExtent> {
    let mut result = Vec::new();
    for letter in b'A'..=b'Z' {
        let vol_path = format!(r"\\.\{}:", letter as char);
        let Ok(h) = open_win32_handle(Path::new(&vol_path), 0, 0) else {
            continue;
        };
        let ext = query_volume_disk_extent(h);
        // SAFETY: `h` is a valid Win32 handle.
        unsafe {
            CloseHandle(h);
        }
        if let Some((disk_num, starting_offset, length_bytes)) = ext
            && disk_num == target_disk
            && length_bytes > 0
        {
            result.push(MountedVolumeExtent {
                drive_letter: letter as char,
                starting_offset,
                length_bytes,
            });
        }
    }
    result
}

/// Returns the bus type of the physical disk backing a given drive letter (e.g., `'E'`).
pub fn drive_letter_bus_type(letter: char) -> Option<BusType> {
    let vol_path = format!(r"\\.\{letter}:");
    let h = open_win32_handle(Path::new(&vol_path), 0, 0).ok()?;
    let disk_num = query_volume_disk_number(h);
    // SAFETY: `h` is valid.
    unsafe {
        CloseHandle(h);
    }
    let disk_num = disk_num?;
    let disk_path = format!(r"\\.\PhysicalDrive{disk_num}");
    let dh = open_win32_handle(Path::new(&disk_path), GENERIC_READ, 0).ok()?;
    let bus = query_storage_descriptor(dh).map(|(_, _, b)| b);
    // SAFETY: `dh` is valid.
    unsafe {
        CloseHandle(dh);
    }
    bus
}

pub(crate) fn parse_physical_drive_num(path: &Path) -> Option<u32> {
    parse_physical_drive_number(path)
}

fn query_disk_geometry(handle: HANDLE) -> Result<(u64, SectorSize)> {
    // SAFETY: Zero-initializing a POD C struct is valid.
    let mut geom: DISK_GEOMETRY_EX = unsafe { std::mem::zeroed() };
    let mut returned: u32 = 0;
    // SAFETY: `geom` is sized for `IOCTL_DISK_GET_DRIVE_GEOMETRY_EX`.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
            ptr::null(),
            0,
            (&mut geom as *mut DISK_GEOMETRY_EX).cast(),
            std::mem::size_of::<DISK_GEOMETRY_EX>() as u32,
            &mut returned,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(last_os_err("IOCTL_DISK_GET_DRIVE_GEOMETRY_EX"));
    }
    let size_bytes = geom.DiskSize.max(0) as u64;
    let bps = geom.Geometry.BytesPerSector.max(512);
    Ok((size_bytes, SectorSize(bps)))
}

fn query_storage_descriptor(handle: HANDLE) -> Option<(String, String, BusType)> {
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut buf = vec![0u8; 4096];
    let mut returned: u32 = 0;
    // SAFETY: `query` and `buf` are valid buffers for `IOCTL_STORAGE_QUERY_PROPERTY`.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&query as *const STORAGE_PROPERTY_QUERY).cast(),
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
            &mut returned,
            ptr::null_mut(),
        )
    };
    if ok == 0 || (returned as usize) < std::mem::size_of::<STORAGE_DEVICE_DESCRIPTOR>() {
        return None;
    }

    // SAFETY: `buf` is at least `size_of::<STORAGE_DEVICE_DESCRIPTOR>()` bytes long; use unaligned read.
    let desc: STORAGE_DEVICE_DESCRIPTOR =
        unsafe { ptr::read_unaligned(buf.as_ptr().cast::<STORAGE_DEVICE_DESCRIPTOR>()) };

    let vendor = read_c_string_at(&buf, desc.VendorIdOffset as usize);
    let product = read_c_string_at(&buf, desc.ProductIdOffset as usize);
    let serial = read_c_string_at(&buf, desc.SerialNumberOffset as usize);

    let model = match (vendor.is_empty(), product.is_empty()) {
        (false, false) => format!("{vendor} {product}"),
        (true, false) => product,
        (false, true) => vendor,
        (true, true) => "Physical Disk".to_string(),
    };

    let bus_type = match desc.BusType {
        17 => BusType::Nvme,
        11 => BusType::Sata,
        7 => BusType::Usb,
        1 | 8 | 10 => BusType::Scsi,
        _ => BusType::Unknown,
    };

    Some((model, serial, bus_type))
}

fn read_c_string_at(buf: &[u8], offset: usize) -> String {
    if offset == 0 || offset >= buf.len() {
        return String::new();
    }
    let slice = &buf[offset..];
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    String::from_utf8_lossy(&slice[..end]).trim().to_string()
}

fn open_win32_handle(path: &Path, desired_access: u32, flags: u32) -> Result<HANDLE> {
    let wide = to_wide_null(path.as_os_str());
    // SAFETY: `wide` is null-terminated UTF-16.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            desired_access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            flags,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Err(last_os_err("CreateFileW"));
    }
    Ok(handle)
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_wide().collect();
    v.push(0);
    v
}

fn parse_physical_drive_number(path: &Path) -> Option<u32> {
    let s = path.to_string_lossy();
    let lower = s.to_ascii_lowercase();
    lower
        .strip_prefix(r"\\.\physicaldrive")
        .and_then(|n| n.parse::<u32>().ok())
}

fn last_os_err(operation: &'static str) -> CoreError {
    // SAFETY: `GetLastError` is always safe to call.
    let code = unsafe { GetLastError() } as i32;
    CoreError::Platform { operation, code }
}
