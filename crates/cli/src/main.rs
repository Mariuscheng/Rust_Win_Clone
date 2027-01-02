mod tui;

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::{bail, Context, Result};
use chrono::Local;
use clap::{Parser, Subcommand, ValueEnum};
use indicatif::{ProgressBar, ProgressStyle};

use winimg_core::device::{
    create_demo_mock_environment, discover_disks, open_path_read_with_vss, open_path_write,
};
use winimg_core::engine::{
    backup_disk_to_image, clone_disk_to_disk, restore_image_to_disk, verify_image, BackupOptions,
    CloneOptions, RestoreOptions,
};
use winimg_core::format::{inspect_image, DEFAULT_CHUNK_SIZE};
use winimg_core::usb::make_usb::{
    execute_make_usb, plan_make_usb, MakeUsbOptions, UsbDataFs, DEFAULT_USB_BOOT_SIZE_MB,
};
use winimg_core::usb::{discover_default_backup_dir, discover_volumes, discover_wimg_files};
use winimg_core::{format_bytes, format_duration, DiskInfo, ProgressSnapshot};

#[derive(Debug, Parser)]
#[command(
    name = "winimg",
    version,
    about = "Modern open-source Rust disk imaging & cloning tool (Norton Ghost alternative)"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum DataFsArg {
    Ntfs,
    Exfat,
}

impl From<DataFsArg> for UsbDataFs {
    fn from(v: DataFsArg) -> Self {
        match v {
            DataFsArg::Ntfs => Self::Ntfs,
            DataFsArg::Exfat => Self::ExFat,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Launch the interactive visual TUI dashboard (default when no subcommand is given)
    Tui {
        /// Load virtual `.img`/`.raw` disk files from this directory instead of host hardware
        #[arg(long)]
        mock_dir: Option<PathBuf>,

        /// Create and launch a safe virtual disk demo environment in ./demo_disks
        #[arg(long)]
        demo: bool,

        /// Force full-screen / maximized console window (enabled automatically in WinRE boot)
        #[arg(long)]
        fullscreen: bool,
    },

    /// List detected disks and their partition tables
    List {
        /// List virtual disks inside this mock directory instead of host hardware
        #[arg(long)]
        mock_dir: Option<PathBuf>,
    },

    /// List detected USB / WINIMG_DATA volumes and auto-discovered .wimg backup files
    UsbList {
        /// Optional mock directory to scan instead of mounted OS volumes
        #[arg(long)]
        mock_dir: Option<PathBuf>,
    },

    /// Build a dual-partition UEFI bootable rescue + WINIMG_DATA backup USB drive (Windows)
    MakeUsb {
        /// Target USB disk path (e.g. \\.\PhysicalDrive2) — WILL BE ERASED!
        #[arg(short, long)]
        disk: PathBuf,

        /// Size in MiB for the FAT32 UEFI boot partition (WINIMG_BOOT, default 1536)
        #[arg(long, default_value_t = DEFAULT_USB_BOOT_SIZE_MB)]
        boot_size_mb: u32,

        /// Filesystem for the remaining WINIMG_DATA backup partition (ntfs or exfat)
        #[arg(long, value_enum, default_value_t = DataFsArg::Ntfs)]
        data_fs: DataFsArg,

        /// Preview the partitioning plan & diskpart script without modifying the USB
        #[arg(long)]
        dry_run: bool,

        /// Allow targeting a disk not reported as USB bus (use with extreme caution)
        #[arg(long)]
        allow_non_usb: bool,

        /// Skip interactive YES confirmation prompt
        #[arg(long)]
        yes: bool,
    },

    /// Inspect metadata, partitions, and checksum of a .wimg image file
    Inspect {
        /// Path to the .wimg file
        image: PathBuf,
    },

    /// Back up a disk or virtual disk file into a compressed .wimg image (defaults to USB drive)
    Backup {
        /// Source disk path (e.g. \\.\PhysicalDrive0, /dev/nvme0n1, or disk.img)
        #[arg(short, long)]
        source: PathBuf,

        /// Destination .wimg image path (defaults to detected WINIMG_DATA / USB drive)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Use Windows VSS live snapshot to safely back up a running Windows OS disk
        #[arg(long)]
        vss: bool,

        /// Zstd compression level (1..=19, default 3)
        #[arg(long, default_value_t = 3)]
        zstd_level: i32,

        /// Chunk size in MiB (default 4)
        #[arg(long, default_value_t = 4)]
        chunk_mib: u32,
    },

    /// Restore a .wimg image file onto a target disk (e.g. new M.2 2280 SATA SSD)
    Restore {
        /// Input .wimg image file
        #[arg(short, long)]
        input: PathBuf,

        /// Target disk path (DESTRUCTIVE!)
        #[arg(short, long)]
        target: PathBuf,

        /// Skip automatic GPT Backup Header relocation when restoring onto a larger SSD
        #[arg(long)]
        no_gpt_repair: bool,

        /// Regenerate Disk GUID after restore to prevent collision when both drives stay plugged in
        #[arg(long)]
        regen_guid: bool,

        /// Override logical sector size mismatch guard (not recommended for bootable OS disks)
        #[arg(long)]
        ignore_sector_size: bool,

        /// Skip interactive confirmation prompt (for automation/scripts)
        #[arg(long)]
        yes: bool,
    },

    /// Directly clone one disk onto another disk (Disk-to-Disk)
    Clone {
        /// Source disk path
        #[arg(short, long)]
        source: PathBuf,

        /// Target disk path (DESTRUCTIVE!)
        #[arg(short, long)]
        target: PathBuf,

        /// Use Windows VSS live snapshot on the source disk
        #[arg(long)]
        vss: bool,

        /// Skip automatic GPT Backup Header relocation
        #[arg(long)]
        no_gpt_repair: bool,

        /// Regenerate Disk GUID on the target disk
        #[arg(long)]
        regen_guid: bool,

        /// Override logical sector size mismatch guard
        #[arg(long)]
        ignore_sector_size: bool,

        /// Skip interactive confirmation prompt (for automation/scripts)
        #[arg(long)]
        yes: bool,
    },

    /// Verify every chunk and whole-disk BLAKE3 checksum of a .wimg file
    Verify {
        /// Path to the .wimg image file
        image: PathBuf,
    },

    /// Delete an unwanted or incomplete .wimg backup image file to reclaim space
    Delete {
        /// Path to the .wimg image file to delete
        image: PathBuf,

        /// Skip interactive YES confirmation prompt
        #[arg(long)]
        yes: bool,
    },

    /// Create safe synthetic virtual disks (32 MiB GPT OS + 64 MiB blank M.2) for testing
    DemoInit {
        /// Output directory for virtual disks
        #[arg(long, default_value = "demo_disks")]
        dir: PathBuf,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        None => tui::run_tui(None, false, false),
        Some(Commands::Tui {
            mock_dir,
            demo,
            fullscreen,
        }) => tui::run_tui(mock_dir, demo, fullscreen),
        Some(Commands::List { mock_dir }) => cmd_list(mock_dir.as_deref()),
        Some(Commands::UsbList { mock_dir }) => cmd_usb_list(mock_dir.as_deref()),
        Some(Commands::MakeUsb {
            disk,
            boot_size_mb,
            data_fs,
            dry_run,
            allow_non_usb,
            yes,
        }) => cmd_make_usb(&disk, boot_size_mb, data_fs.into(), dry_run, allow_non_usb, yes),
        Some(Commands::Inspect { image }) => cmd_inspect(&image),
        Some(Commands::Backup {
            source,
            output,
            vss,
            zstd_level,
            chunk_mib,
        }) => cmd_backup(&source, output.as_deref(), vss, zstd_level, chunk_mib),
        Some(Commands::Restore {
            input,
            target,
            no_gpt_repair,
            regen_guid,
            ignore_sector_size,
            yes,
        }) => cmd_restore(
            &input,
            &target,
            !no_gpt_repair,
            regen_guid,
            ignore_sector_size,
            yes,
        ),
        Some(Commands::Clone {
            source,
            target,
            vss,
            no_gpt_repair,
            regen_guid,
            ignore_sector_size,
            yes,
        }) => cmd_clone(
            &source,
            &target,
            vss,
            !no_gpt_repair,
            regen_guid,
            ignore_sector_size,
            yes,
        ),
        Some(Commands::Verify { image }) => cmd_verify(&image),
        Some(Commands::Delete { image, yes }) => cmd_delete(&image, yes),
        Some(Commands::DemoInit { dir }) => cmd_demo_init(&dir),
    }
}

fn cmd_list(mock_dir: Option<&Path>) -> Result<()> {
    let disks = discover_disks(mock_dir)?;
    if disks.is_empty() {
        println!("No disks detected.");
        if mock_dir.is_none() {
            println!("Tip: Accessing raw physical disks requires Administrator / root privileges (or WinRE / Linux Live).");
            println!("Tip: Try `winimg tui --demo` to explore with safe virtual disks!");
        }
        return Ok(());
    }

    for disk in &disks {
        print_disk_summary(disk);
    }
    Ok(())
}

fn cmd_usb_list(mock_dir: Option<&Path>) -> Result<()> {
    let (default_dir, usb_vol) = discover_default_backup_dir(mock_dir);
    println!("=== Mounted Volumes ===");
    let vols = discover_volumes();
    if vols.is_empty() {
        println!("  (No mounted volumes found)");
    } else {
        for v in &vols {
            println!(
                "  {} | Label: {:<14} | Free: {} / {}",
                v.summary_badge(),
                if v.label.is_empty() { "(none)" } else { &v.label },
                format_bytes(v.free_bytes),
                format_bytes(v.total_bytes),
            );
        }
    }

    println!("\nDefault Backup Folder: {}", default_dir.display());
    if let Some(v) = usb_vol {
        println!("  (Auto-selected USB volume: {})", v.summary_badge());
    }

    println!("\n=== Discovered .wimg Backup Images ===");
    let images = discover_wimg_files(mock_dir);
    if images.is_empty() {
        println!("  (No .wimg backup files found yet)");
    } else {
        for img in &images {
            let tag = if img.is_from_winimg_data {
                "[WINIMG_DATA]"
            } else if img.is_from_usb {
                "[USB]"
            } else {
                "[LOCAL]"
            };
            println!(
                "  {:<13} {} ({})",
                tag,
                img.path.display(),
                format_bytes(img.file_size_bytes)
            );
        }
    }
    Ok(())
}

fn cmd_make_usb(
    disk_path: &Path,
    boot_size_mb: u32,
    data_fs: UsbDataFs,
    dry_run: bool,
    allow_non_usb: bool,
    yes: bool,
) -> Result<()> {
    let disks = discover_disks(None)?;
    let target_str = disk_path.to_string_lossy();
    let disk = disks
        .into_iter()
        .find(|d| d.id.as_str().eq_ignore_ascii_case(&target_str))
        .with_context(|| {
            format!(
                "Disk {} not found. Run `winimg list` as Administrator to see available USB disks.",
                disk_path.display()
            )
        })?;

    let winimg_exe = std::env::current_exe().context("locating current winimg executable")?;
    let opts = MakeUsbOptions {
        disk_path: disk_path.to_path_buf(),
        boot_size_mb,
        data_fs,
        winimg_exe,
        dry_run,
        allow_non_usb,
    };

    let plan = plan_make_usb(&disk, &opts)?;

    println!("=== winimg Rescue + Backup USB Plan ===");
    println!(
        "Target USB Disk: {} ({}, {}, {})",
        plan.disk.display_name,
        plan.disk.model,
        plan.disk.bus_type,
        format_bytes(plan.disk.size_bytes)
    );
    println!(
        "Partition 1:     WINIMG_BOOT (FAT32, {} MiB, UEFI Bootable, letter {}:\\)",
        plan.boot_size_mb, plan.boot_letter
    );
    println!(
        "Partition 2:     WINIMG_DATA ({}, remaining space, letter {}:\\)",
        plan.data_fs.diskpart_name().to_uppercase(),
        plan.data_letter
    );
    println!(
        "WinRE Source:    {}",
        plan.winre_source
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(Not found — requires Administrator on Windows with WinRE enabled)".into())
    );
    println!("Injected Binary: {}", plan.winimg_exe.display());
    println!("\n--- Generated diskpart script ---\n{}", plan.diskpart_script);

    if !dry_run && !yes {
        println!("=== DESTRUCTIVE USB WIPE WARNING ===");
        confirm_destructive(&format!("{} ({})", plan.disk.display_name, plan.disk.model))?;
    }

    let report = execute_make_usb(&plan, dry_run, |msg| println!(">> {msg}"))?;
    if report.dry_run {
        println!("\nDry-run complete. Re-run without --dry-run (as Administrator) to build the USB.");
    } else {
        println!("\n✔ Bootable winimg USB created successfully!");
        println!("  Boot Partition: {}", report.boot_volume.display());
        println!("  Data Partition: {}", report.data_volume.display());
        println!("  Backups Folder: {}", report.backups_dir.display());
        println!("\nNext Step 1: Back up your current Win 11 to this USB:");
        println!("  winimg backup --source \\\\.\\PhysicalDrive0 --vss");
        println!("Next Step 2: Install your new M.2 2280 SATA SSD, boot from this USB, and Restore!");
    }
    Ok(())
}

fn print_disk_summary(disk: &DiskInfo) {
    let sys_badge = if disk.is_system_disk {
        " [OS PROTECTED]"
    } else {
        ""
    };
    println!(
        "{} | {} | {} | {} | {} ({}B sec) | {}{}",
        disk.display_name,
        disk.id,
        disk.model,
        disk.bus_type,
        format_bytes(disk.size_bytes),
        disk.sector_size.0,
        disk.table_kind,
        sys_badge
    );
    if disk.partitions.is_empty() {
        println!("  └─ (No partitions / Uninitialized)");
    } else {
        for p in &disk.partitions {
            println!(
                "  ├─ #{} [{}] {} ({}) LBA {}..{}",
                p.index,
                p.role.short_label(),
                p.name,
                format_bytes(p.size_bytes),
                p.start_lba,
                p.end_lba
            );
        }
    }
}

fn cmd_inspect(image: &Path) -> Result<()> {
    let info = inspect_image(image).with_context(|| format!("inspecting {}", image.display()))?;
    let ratio = if info.file_size_bytes > 0 {
        info.metadata.source_size_bytes as f64 / info.file_size_bytes as f64
    } else {
        1.0
    };
    println!("Image File:      {}", info.path.display());
    println!(
        "File Size:       {} (ratio {:.2}x)",
        format_bytes(info.file_size_bytes),
        ratio
    );
    println!("Created (UTC):   {}", info.metadata.created_at_utc);
    println!("Source Model:    {}", info.metadata.source_model);
    println!(
        "Source Capacity: {} ({}B sector)",
        format_bytes(info.metadata.source_size_bytes),
        info.metadata.sector_size
    );
    println!(
        "Chunk Size:      {} ({} chunks)",
        format_bytes(info.metadata.chunk_size as u64),
        info.metadata.total_chunks
    );
    println!(
        "Zero Skipped:    {}",
        format_bytes(info.footer.total_zero_skipped_bytes)
    );
    println!("Partition Table: {}", info.metadata.table_kind);
    if let Some(guid) = &info.metadata.disk_guid {
        println!("Disk GUID:       {guid}");
    }
    println!("Disk BLAKE3:     {}", info.footer.disk_blake3_hex());
    if !info.metadata.partitions.is_empty() {
        println!("Partitions:");
        for p in &info.metadata.partitions {
            println!(
                "  ├─ #{} [{}] {} ({})",
                p.index,
                p.role.short_label(),
                p.name,
                format_bytes(p.size_bytes)
            );
        }
    }
    Ok(())
}

fn cmd_backup(
    source: &Path,
    output: Option<&Path>,
    use_vss: bool,
    zstd_level: i32,
    chunk_mib: u32,
) -> Result<()> {
    let resolved_output = match output {
        Some(p) => p.to_path_buf(),
        None => {
            let (dir, vol) = discover_default_backup_dir(None);
            let name = format!("win11_{}.wimg", Local::now().format("%Y%m%d_%H%M%S"));
            let path = dir.join(name);
            if let Some(v) = vol {
                println!(
                    "Auto-selected USB destination: {} -> {}",
                    v.summary_badge(),
                    path.display()
                );
            } else {
                println!("Saving backup image to: {}", path.display());
            }
            path
        }
    };

    if let Some(parent) = resolved_output.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    if use_vss {
        println!("Creating Windows VSS live snapshot(s) for consistent OS backup...");
    }
    let mut src = open_path_read_with_vss(source, use_vss)
        .with_context(|| format!("opening {}", source.display()))?;
    let opts = BackupOptions {
        chunk_size: chunk_mib.max(1).saturating_mul(1024 * 1024).max(64 * 1024),
        zstd_level,
        source_model: source.to_string_lossy().to_string(),
        batch_chunks: 4,
    };

    let pb = make_progress_bar("Backing up");
    let cancel = AtomicBool::new(false);
    let report = backup_disk_to_image(&mut src, &resolved_output, &opts, &cancel, |snap| {
        update_progress_bar(&pb, snap);
    })?;
    pb.finish_with_message("Backup complete");

    print_report(&report);
    println!("Saved Image:     {}", resolved_output.display());
    Ok(())
}

fn cmd_restore(
    input: &Path,
    target: &Path,
    repair_gpt: bool,
    regen_guid: bool,
    ignore_sector_size: bool,
    yes: bool,
) -> Result<()> {
    let info = inspect_image(input)?;
    if !yes {
        println!("=== DESTRUCTIVE OPERATION WARNING ===");
        println!(
            "Restore {} ({}) -> {}",
            input.display(),
            format_bytes(info.metadata.source_size_bytes),
            target.display()
        );
        confirm_destructive(&target.to_string_lossy())?;
    }

    let mut dst =
        open_path_write(target, false).with_context(|| format!("opening {}", target.display()))?;
    let opts = RestoreOptions {
        repair_gpt,
        regenerate_disk_guid: regen_guid,
        ignore_sector_size_mismatch: ignore_sector_size,
        batch_chunks: 4,
    };
    let pb = make_progress_bar("Restoring");
    let cancel = AtomicBool::new(false);
    let report = restore_image_to_disk(input, &mut dst, &opts, &cancel, |snap| {
        update_progress_bar(&pb, snap);
    })?;
    pb.finish_with_message("Restore complete");
    print_report(&report);
    Ok(())
}

fn cmd_clone(
    source: &Path,
    target: &Path,
    use_vss: bool,
    repair_gpt: bool,
    regen_guid: bool,
    ignore_sector_size: bool,
    yes: bool,
) -> Result<()> {
    if source == target {
        bail!("source and target point to the same path: {}", source.display());
    }
    if !yes {
        println!("=== DESTRUCTIVE OPERATION WARNING ===");
        println!("Direct Clone {} -> {}", source.display(), target.display());
        confirm_destructive(&target.to_string_lossy())?;
    }

    if use_vss {
        println!("Creating Windows VSS live snapshot(s) on source disk...");
    }
    let mut src = open_path_read_with_vss(source, use_vss)
        .with_context(|| format!("opening {}", source.display()))?;
    let mut dst =
        open_path_write(target, false).with_context(|| format!("opening {}", target.display()))?;
    let opts = CloneOptions {
        chunk_size: DEFAULT_CHUNK_SIZE,
        repair_gpt,
        regenerate_disk_guid: regen_guid,
        ignore_sector_size_mismatch: ignore_sector_size,
    };
    let pb = make_progress_bar("Cloning");
    let cancel = AtomicBool::new(false);
    let report = clone_disk_to_disk(&mut src, &mut dst, &opts, &cancel, |snap| {
        update_progress_bar(&pb, snap);
    })?;
    pb.finish_with_message("Clone complete");
    print_report(&report);
    Ok(())
}

fn cmd_verify(image: &Path) -> Result<()> {
    let pb = make_progress_bar("Verifying");
    let cancel = AtomicBool::new(false);
    let report = verify_image(image, &cancel, |snap| {
        update_progress_bar(&pb, snap);
    })?;
    pb.finish_with_message("Verification passed");
    print_report(&report);
    Ok(())
}

fn cmd_delete(image: &Path, yes: bool) -> Result<()> {
    if !image.exists() {
        bail!("Image file not found: {}", image.display());
    }
    let is_wimg = image
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("wimg"));
    if !is_wimg {
        bail!(
            "Refusing to delete non-.wimg file for safety: {}",
            image.display()
        );
    }
    let size = fs::metadata(image)?.len();
    if !yes {
        println!(
            "Delete backup image: {} ({})",
            image.display(),
            format_bytes(size)
        );
        confirm_destructive(&image.display().to_string())?;
    }
    fs::remove_file(image).with_context(|| format!("deleting {}", image.display()))?;
    println!(
        "✔ Deleted {} (freed {})",
        image.display(),
        format_bytes(size)
    );
    Ok(())
}

fn cmd_demo_init(dir: &Path) -> Result<()> {
    let disks = create_demo_mock_environment(dir)?;
    println!("Created safe virtual demo disks in {}:", dir.display());
    for d in &disks {
        print_disk_summary(d);
    }
    println!("\nLaunch TUI with: winimg tui --mock-dir {}", dir.display());
    Ok(())
}

fn confirm_destructive(target_label: &str) -> Result<()> {
    print!("ALL DATA on [{target_label}] will be PERMANENTLY ERASED. Type YES to continue: ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    if line.trim() != "YES" {
        bail!("Aborted by user.");
    }
    Ok(())
}

fn make_progress_bar(prefix: &str) -> ProgressBar {
    let pb = ProgressBar::new(100);
    pb.set_style(
        ProgressStyle::with_template(
            "{prefix:.cyan.bold} [{bar:40.green/dark_gray}] {bytes}/{total_bytes} ({bytes_per_sec}, ETA {eta}) {msg}",
        )
        .unwrap()
        .progress_chars("█▓░"),
    );
    pb.set_prefix(prefix.to_string());
    pb
}

fn update_progress_bar(pb: &ProgressBar, snap: &ProgressSnapshot) {
    if pb.length() != Some(snap.total_bytes) && snap.total_bytes > 0 {
        pb.set_length(snap.total_bytes);
    }
    pb.set_position(snap.processed_bytes);
    pb.set_message(format!("{}", snap.phase));
}

fn print_report(report: &winimg_core::OperationReport) {
    println!("\n--- Operation Summary ---");
    println!("Mode:            {}", report.kind);
    println!("Source Size:     {}", format_bytes(report.source_bytes));
    println!(
        "Written/Stored:  {}",
        format_bytes(report.stored_or_written_bytes)
    );
    println!(
        "Zero Skipped:    {}",
        format_bytes(report.zero_skipped_bytes)
    );
    println!("Elapsed:         {}", format_duration(report.elapsed_secs));
    println!("Disk BLAKE3:     {}", report.disk_blake3);
    if report.gpt_repaired {
        println!("GPT Repair:      Relocated Backup GPT Header to target disk tail");
    }
    if let Some(guid) = &report.disk_guid_regenerated {
        println!("New Disk GUID:   {guid}");
    }
}
