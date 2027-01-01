use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};
use std::sync::atomic::AtomicBool;

use tempfile::tempdir;
use winimg_core::device::file::FileBlockDevice;
use winimg_core::device::overlay::{OverlayBlockDevice, OverlayRange};
use winimg_core::device::{open_disk_write, BlockDevice};
use winimg_core::engine::{
    backup_disk_to_image, clone_disk_to_disk, restore_image_to_disk, verify_image, BackupOptions,
    CloneOptions, RestoreOptions,
};
use winimg_core::format::inspect_image;
use winimg_core::partition::{
    create_synthetic_gpt_disk, inspect_partition_table, validate_gpt_both,
};
use winimg_core::usb::discover_wimg_files;
use winimg_core::usb::make_usb::{
    build_start_winimg_cmd, extract_bcd_guid, plan_make_usb, MakeUsbOptions, UsbDataFs,
    DEFAULT_USB_BOOT_SIZE_MB,
};
use winimg_core::{
    BusType, ByteOffset, CoreError, DiskId, DiskInfo, PartitionTableKind, SectorSize,
};

#[test]
fn backup_verify_and_restore_to_larger_ssd_repairs_gpt() {
    let dir = tempdir().unwrap();
    let src_path = dir.path().join("old_os_16m.img");
    let img_path = dir.path().join("old_os.wimg");
    let dst_path = dir.path().join("new_m2_32m.img");

    let src_size = 16 * 1024 * 1024;
    let dst_size = 32 * 1024 * 1024;
    create_synthetic_gpt_disk(&src_path, src_size).unwrap();
    let _ = FileBlockDevice::create_zeroed(&dst_path, dst_size).unwrap();

    // 1. Backup 16 MiB disk -> .wimg (using 1 MiB chunks for test coverage).
    let mut src_dev = FileBlockDevice::open_read_only(&src_path).unwrap();
    let orig_pt = inspect_partition_table(&mut src_dev).unwrap();
    assert_eq!(orig_pt.kind, PartitionTableKind::Gpt);
    assert_eq!(orig_pt.partitions.len(), 3);

    let cancel = AtomicBool::new(false);
    let backup_opts = BackupOptions {
        chunk_size: 1024 * 1024,
        zstd_level: 3,
        source_model: "Old SATA SSD".into(),
        batch_chunks: 4,
    };
    let backup_report =
        backup_disk_to_image(&mut src_dev, &img_path, &backup_opts, &cancel, |_| {}).unwrap();

    assert_eq!(backup_report.source_bytes, src_size);
    assert!(
        backup_report.stored_or_written_bytes < src_size / 2,
        "expected sparse + zstd compression to shrink image dramatically, got {} bytes",
        backup_report.stored_or_written_bytes
    );
    assert!(
        backup_report.zero_skipped_bytes > 0,
        "expected at least one all-zero chunk to be skipped"
    );

    // 2. Inspect & Verify .wimg image.
    let info = inspect_image(&img_path).unwrap();
    assert_eq!(info.metadata.source_size_bytes, src_size);
    assert_eq!(info.metadata.partitions.len(), 3);

    let verify_report = verify_image(&img_path, &cancel, |_| {}).unwrap();
    assert_eq!(verify_report.disk_blake3, backup_report.disk_blake3);

    // 3. Restore to 32 MiB larger SSD with automatic GPT tail repair & Disk GUID regeneration.
    let mut dst_dev = FileBlockDevice::open_read_write(&dst_path).unwrap();
    let restore_opts = RestoreOptions {
        repair_gpt: true,
        regenerate_disk_guid: true,
        ..Default::default()
    };
    let restore_report =
        restore_image_to_disk(&img_path, &mut dst_dev, &restore_opts, &cancel, |_| {}).unwrap();

    assert_eq!(restore_report.disk_blake3, backup_report.disk_blake3);
    assert!(restore_report.gpt_repaired);
    assert!(restore_report.disk_guid_regenerated.is_some());

    // 4. Validate Primary & Backup GPT headers at 32 MiB boundaries.
    let (primary, backup) = validate_gpt_both(&mut dst_dev).unwrap();
    let expected_last_lba = (dst_size / 512) - 1;
    assert_eq!(primary.alternate_lba, expected_last_lba);
    assert_eq!(backup.my_lba, expected_last_lba);
    assert_eq!(backup.alternate_lba, 1);
    assert_ne!(
        Some(primary.disk_guid_string()),
        orig_pt.disk_guid,
        "regenerated Disk GUID should differ from original"
    );

    // 5. Verify partition payload data matches byte-for-byte.
    let win_part = &orig_pt.partitions[1];
    let payload_offset = win_part.start_lba * 512;
    let check_len = 256 * 1024;
    let mut src_sample = vec![0u8; check_len];
    let mut dst_sample = vec![0u8; check_len];
    src_dev
        .read_exact_at(ByteOffset(payload_offset), &mut src_sample)
        .unwrap();
    dst_dev
        .read_exact_at(ByteOffset(payload_offset), &mut dst_sample)
        .unwrap();
    assert_eq!(src_sample, dst_sample);
}

#[test]
fn clone_disk_to_larger_disk_matches_and_repairs_gpt() {
    let dir = tempdir().unwrap();
    let src_path = dir.path().join("src_16m.img");
    let dst_path = dir.path().join("dst_32m.img");

    let src_size = 16 * 1024 * 1024;
    let dst_size = 32 * 1024 * 1024;
    create_synthetic_gpt_disk(&src_path, src_size).unwrap();
    let _ = FileBlockDevice::create_zeroed(&dst_path, dst_size).unwrap();

    let mut src_dev = FileBlockDevice::open_read_only(&src_path).unwrap();
    let mut dst_dev = FileBlockDevice::open_read_write(&dst_path).unwrap();
    let cancel = AtomicBool::new(false);

    let clone_opts = CloneOptions {
        chunk_size: 1024 * 1024,
        repair_gpt: true,
        regenerate_disk_guid: false,
        ..Default::default()
    };
    let report = clone_disk_to_disk(&mut src_dev, &mut dst_dev, &clone_opts, &cancel, |_| {}).unwrap();
    assert!(report.gpt_repaired);
    assert!(report.disk_guid_regenerated.is_none());

    let (primary, backup) = validate_gpt_both(&mut dst_dev).unwrap();
    let expected_last_lba = (dst_size / 512) - 1;
    assert_eq!(primary.alternate_lba, expected_last_lba);
    assert_eq!(backup.my_lba, expected_last_lba);
}

#[test]
fn corrupted_image_chunk_is_detected() {
    let dir = tempdir().unwrap();
    let src_path = dir.path().join("src_4m.img");
    let img_path = dir.path().join("corrupt.wimg");

    create_synthetic_gpt_disk(&src_path, 4 * 1024 * 1024).unwrap();
    let mut src_dev = FileBlockDevice::open_read_only(&src_path).unwrap();
    let cancel = AtomicBool::new(false);
    let opts = BackupOptions {
        chunk_size: 512 * 1024,
        zstd_level: 1,
        source_model: "Test".into(),
        batch_chunks: 2,
    };
    backup_disk_to_image(&mut src_dev, &img_path, &opts, &cancel, |_| {}).unwrap();

    // Flip a byte in the middle of the image file (inside chunk data).
    let file_len = std::fs::metadata(&img_path).unwrap().len();
    let mut f = OpenOptions::new().read(true).write(true).open(&img_path).unwrap();
    f.seek(SeekFrom::Start(file_len / 2)).unwrap();
    f.write_all(&[0xFF]).unwrap();
    f.sync_all().unwrap();

    let res = verify_image(&img_path, &cancel, |_| {});
    assert!(res.is_err(), "corrupted .wimg must fail verification");
}

#[test]
fn target_too_small_is_rejected() {
    let dir = tempdir().unwrap();
    let src_path = dir.path().join("src_8m.img");
    let dst_path = dir.path().join("dst_4m.img");

    create_synthetic_gpt_disk(&src_path, 8 * 1024 * 1024).unwrap();
    let _ = FileBlockDevice::create_zeroed(&dst_path, 4 * 1024 * 1024).unwrap();

    let mut src_dev = FileBlockDevice::open_read_only(&src_path).unwrap();
    let mut dst_dev = FileBlockDevice::open_read_write(&dst_path).unwrap();
    let cancel = AtomicBool::new(false);

    let err = clone_disk_to_disk(
        &mut src_dev,
        &mut dst_dev,
        &CloneOptions::default(),
        &cancel,
        |_| {},
    )
    .unwrap_err();
    assert!(matches!(err, CoreError::TargetTooSmall { .. }));
}

#[test]
fn protected_system_disk_cannot_be_opened_for_write() {
    let fake_sys = DiskInfo {
        id: DiskId::new(r"\\.\PhysicalDrive0"),
        path: r"\\.\PhysicalDrive0".into(),
        display_name: "Disk 0".into(),
        model: "OS Drive".into(),
        serial: "SYS0001".into(),
        bus_type: BusType::Nvme,
        size_bytes: 512 * 1024 * 1024 * 1024,
        sector_size: SectorSize::default(),
        table_kind: PartitionTableKind::Gpt,
        disk_guid: None,
        partitions: Vec::new(),
        is_system_disk: true,
        is_read_only: false,
        is_mock: true,
    };

    let err = match open_disk_write(&fake_sys, false) {
        Ok(_) => panic!("opening active system disk for write must fail"),
        Err(e) => e,
    };
    assert!(matches!(err, CoreError::ProtectedSystemDisk(_)));
}

#[test]
fn sector_size_mismatch_is_blocked_on_clone_and_restore() {
    let dir = tempdir().unwrap();
    let src_path = dir.path().join("src_512.img");
    let dst_path = dir.path().join("dst_4096.img");
    let img_path = dir.path().join("src_512.wimg");

    create_synthetic_gpt_disk(&src_path, 4 * 1024 * 1024).unwrap();
    let mut dst_4k =
        FileBlockDevice::create_zeroed_with_sector_size(&dst_path, 8 * 1024 * 1024, SectorSize(4096))
            .unwrap();
    let mut src_512 = FileBlockDevice::open_read_only(&src_path).unwrap();
    let cancel = AtomicBool::new(false);

    // 1. Direct clone must fail on 512B -> 4096B mismatch.
    let clone_err = clone_disk_to_disk(
        &mut src_512,
        &mut dst_4k,
        &CloneOptions::default(),
        &cancel,
        |_| {},
    )
    .unwrap_err();
    assert!(matches!(
        clone_err,
        CoreError::SectorSizeMismatch {
            source_sector_size: 512,
            target_sector_size: 4096
        }
    ));

    // 2. Restore from 512B .wimg onto 4096B disk must also fail.
    backup_disk_to_image(
        &mut src_512,
        &img_path,
        &BackupOptions::default(),
        &cancel,
        |_| {},
    )
    .unwrap();
    let restore_err = restore_image_to_disk(
        &img_path,
        &mut dst_4k,
        &RestoreOptions::default(),
        &cancel,
        |_| {},
    )
    .unwrap_err();
    assert!(matches!(
        restore_err,
        CoreError::SectorSizeMismatch {
            source_sector_size: 512,
            target_sector_size: 4096
        }
    ));
}

#[test]
fn overlay_block_device_routes_vss_ranges_accurately() {
    let dir = tempdir().unwrap();
    let base_path = dir.path().join("base.img");
    let snap_path = dir.path().join("vss_c.img");

    let mut base = FileBlockDevice::create_zeroed(&base_path, 8192).unwrap();
    base.write_all_at(ByteOffset(0), &vec![0xAA; 8192]).unwrap();
    base.flush_all().unwrap();

    let mut snap = FileBlockDevice::create_zeroed(&snap_path, 2048).unwrap();
    snap.write_all_at(ByteOffset(0), &vec![0xBB; 2048]).unwrap();
    snap.flush_all().unwrap();

    let mut overlay = OverlayBlockDevice::new(
        base,
        vec![OverlayRange {
            disk_start_offset: 1024,
            length_bytes: 2048,
            label: "C:\\".into(),
            overlay: snap,
        }],
    );

    // Read across all three segments: [512..1024) base, [1024..3072) VSS snap, [3072..3584) base.
    let mut buf = vec![0u8; 3072];
    overlay.read_exact_at(ByteOffset(512), &mut buf).unwrap();
    assert!(buf[..512].iter().all(|&b| b == 0xAA));
    assert!(buf[512..2560].iter().all(|&b| b == 0xBB));
    assert!(buf[2560..].iter().all(|&b| b == 0xAA));
}

#[test]
fn make_usb_plan_validates_safety_and_generates_dual_partition_script() {
    let opts = MakeUsbOptions {
        disk_path: r"\\.\PhysicalDrive2".into(),
        boot_size_mb: DEFAULT_USB_BOOT_SIZE_MB,
        data_fs: UsbDataFs::Ntfs,
        winimg_exe: r"C:\tools\winimg.exe".into(),
        dry_run: true,
        allow_non_usb: false,
    };

    let internal_sata = DiskInfo {
        id: DiskId::new(r"\\.\PhysicalDrive1"),
        path: r"\\.\PhysicalDrive1".into(),
        display_name: "Disk 1".into(),
        model: "Internal SATA SSD".into(),
        serial: "SATA1234".into(),
        bus_type: BusType::Sata,
        size_bytes: 256 * 1024 * 1024 * 1024,
        sector_size: SectorSize::default(),
        table_kind: PartitionTableKind::Gpt,
        disk_guid: None,
        partitions: Vec::new(),
        is_system_disk: false,
        is_read_only: false,
        is_mock: false,
    };
    assert!(matches!(
        plan_make_usb(&internal_sata, &opts).unwrap_err(),
        CoreError::UsbBuilderFailed { .. }
    ));

    let usb_stick = DiskInfo {
        id: DiskId::new(r"\\.\PhysicalDrive2"),
        path: r"\\.\PhysicalDrive2".into(),
        display_name: "Disk 2".into(),
        model: "SanDisk Extreme Pro 128GB".into(),
        serial: "USB9988".into(),
        bus_type: BusType::Usb,
        size_bytes: 128 * 1024 * 1024 * 1024,
        sector_size: SectorSize::default(),
        table_kind: PartitionTableKind::Mbr,
        disk_guid: None,
        partitions: Vec::new(),
        is_system_disk: false,
        is_read_only: false,
        is_mock: false,
    };
    let plan = plan_make_usb(&usb_stick, &opts).unwrap();
    assert_eq!(plan.disk_number, 2);
    assert!(plan.diskpart_script.contains("select disk 2"));
    assert!(plan.diskpart_script.contains("convert gpt"));
    assert!(plan.diskpart_script.contains("WINIMG_BOOT"));
    assert!(plan.diskpart_script.contains("format fs=fat32"));
    assert!(plan.diskpart_script.contains("WINIMG_DATA"));
    assert!(plan.diskpart_script.contains("format fs=ntfs"));
    assert!(plan.winpeshl_ini.contains("start_winimg.cmd"));
    assert!(build_start_winimg_cmd().contains("wpeinit"));
    assert_eq!(
        extract_bcd_guid("The entry {12345678-1234-1234-1234-1234567890ab} was successfully created."),
        Some("{12345678-1234-1234-1234-1234567890ab}".to_string())
    );
}

#[test]
fn discover_wimg_files_finds_mock_backups() {
    let dir = tempdir().unwrap();
    let src_path = dir.path().join("os.img");
    let img_path = dir.path().join("win11_backup.wimg");

    create_synthetic_gpt_disk(&src_path, 4 * 1024 * 1024).unwrap();
    let mut src = FileBlockDevice::open_read_only(&src_path).unwrap();
    let cancel = AtomicBool::new(false);
    backup_disk_to_image(&mut src, &img_path, &BackupOptions::default(), &cancel, |_| {}).unwrap();

    let found = discover_wimg_files(Some(dir.path()));
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].path, img_path);
}
