use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::Result;
use chrono::Local;
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph, Sparkline, Wrap,
};
use ratatui::{Frame, Terminal};

use winimg_core::device::{
    create_demo_mock_environment, discover_disks, open_disk_read_with_vss, open_disk_write,
};
use winimg_core::engine::{
    backup_disk_to_image, clone_disk_to_disk, restore_image_to_disk, verify_image, BackupOptions,
    CloneOptions, RestoreOptions,
};
use winimg_core::format::{inspect_image, ImageInspectInfo, DEFAULT_CHUNK_SIZE};
use winimg_core::usb::{
    discover_default_backup_dir, discover_wimg_files, DiscoveredImage, DiscoveredVolume,
};
use winimg_core::{
    format_bytes, format_duration, DiskInfo, OperationKind, OperationReport, PartitionRole,
    ProgressSnapshot,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    SelectMode,
    SelectSource,
    SelectTarget,
    PreviewDiff,
    ConfirmWipe,
    Running,
    Finished,
}

impl Step {
    fn index(self) -> usize {
        match self {
            Self::SelectMode => 0,
            Self::SelectSource => 1,
            Self::SelectTarget => 2,
            Self::PreviewDiff => 3,
            Self::ConfirmWipe => 4,
            Self::Running => 5,
            Self::Finished => 6,
        }
    }
}

enum WorkerMsg {
    Progress(ProgressSnapshot),
    Done(std::result::Result<OperationReport, String>),
}

struct App {
    mock_dir: Option<PathBuf>,
    disks: Vec<DiskInfo>,
    default_usb_volume: Option<DiscoveredVolume>,
    discovered_images: Vec<DiscoveredImage>,
    discovered_img_idx: usize,
    manual_image_path_mode: bool,

    step: Step,
    mode_idx: usize,
    mode: OperationKind,

    source_disk_idx: usize,
    target_disk_idx: usize,
    image_path_input: String,
    inspected_image: Option<ImageInspectInfo>,

    repair_gpt: bool,
    regenerate_disk_guid: bool,
    use_vss: bool,
    zstd_level: i32,

    confirm_input: String,
    status_error: Option<String>,

    progress: ProgressSnapshot,
    speed_history_mbps: Vec<u64>,
    cancel_flag: Arc<AtomicBool>,
    worker_rx: Option<Receiver<WorkerMsg>>,
    final_report: Option<OperationReport>,
    final_error: Option<String>,

    should_quit: bool,
}

const MODES: [(OperationKind, &str, &str); 4] = [
    (
        OperationKind::BackupToImage,
        "Disk -> USB Image (.wimg) [Win 11 Backup]",
        "Back up your OS drive into a compressed + BLAKE3-verified .wimg stored on USB",
    ),
    (
        OperationKind::RestoreFromImage,
        "USB Image (.wimg) -> New SSD [Migrate]",
        "Restore a verified .wimg backup from USB onto your new M.2 2280 SATA/NVMe SSD",
    ),
    (
        OperationKind::CloneDiskToDisk,
        "Disk -> Disk Direct Clone",
        "Clone your old OS drive straight to a new SSD (with automatic GPT tail repair)",
    ),
    (
        OperationKind::VerifyImage,
        "Verify Image (.wimg)",
        "Verify every chunk & whole-disk BLAKE3 checksum of an existing .wimg file",
    ),
];

impl App {
    fn new(mock_dir: Option<PathBuf>, disks: Vec<DiskInfo>) -> Self {
        let (default_img, default_usb_volume) = build_default_backup_path(mock_dir.as_deref());
        let discovered_images = discover_wimg_files(mock_dir.as_deref());
        let manual_image_path_mode = discovered_images.is_empty();

        Self {
            mock_dir,
            disks,
            default_usb_volume,
            discovered_images,
            discovered_img_idx: 0,
            manual_image_path_mode,
            step: Step::SelectMode,
            mode_idx: 0,
            mode: OperationKind::BackupToImage,
            source_disk_idx: 0,
            target_disk_idx: 1,
            image_path_input: default_img,
            inspected_image: None,
            repair_gpt: true,
            regenerate_disk_guid: false,
            use_vss: false,
            zstd_level: 3,
            confirm_input: String::new(),
            status_error: None,
            progress: ProgressSnapshot::default(),
            speed_history_mbps: Vec::with_capacity(120),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            worker_rx: None,
            final_report: None,
            final_error: None,
            should_quit: false,
        }
    }

    fn reload_environment(&mut self) {
        match discover_disks(self.mock_dir.as_deref()) {
            Ok(d) => {
                self.disks = d;
                if self.source_disk_idx >= self.disks.len() {
                    self.source_disk_idx = 0;
                }
                if self.target_disk_idx >= self.disks.len() {
                    self.target_disk_idx = self.disks.len().saturating_sub(1);
                }
                self.status_error = None;
            }
            Err(e) => {
                self.status_error = Some(format!("Failed to refresh disks: {e}"));
            }
        }
        let (_, usb_vol) = build_default_backup_path(self.mock_dir.as_deref());
        self.default_usb_volume = usb_vol;
        self.discovered_images = discover_wimg_files(self.mock_dir.as_deref());
        if self.discovered_img_idx >= self.discovered_images.len() {
            self.discovered_img_idx = 0;
        }
    }

    fn poll_worker(&mut self) {
        let mut finished = false;
        if let Some(rx) = &self.worker_rx {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    WorkerMsg::Progress(snap) => {
                        let mbps = (snap.instant_bytes_per_sec / (1024.0 * 1024.0)).round() as u64;
                        self.speed_history_mbps.push(mbps.max(1));
                        if self.speed_history_mbps.len() > 80 {
                            self.speed_history_mbps.remove(0);
                        }
                        self.progress = snap;
                    }
                    WorkerMsg::Done(res) => {
                        match res {
                            Ok(report) => {
                                self.final_report = Some(report);
                                self.final_error = None;
                            }
                            Err(e) => {
                                self.final_report = None;
                                self.final_error = Some(e);
                            }
                        }
                        self.step = Step::Finished;
                        finished = true;
                    }
                }
            }
        }
        if finished {
            self.worker_rx = None;
            self.reload_environment();
        }
    }

    fn handle_key(&mut self, code: KeyCode) {
        self.status_error = None;

        match self.step {
            Step::SelectMode => match code {
                KeyCode::Char('q') | KeyCode::Esc => self.should_quit = true,
                KeyCode::Char('r') => self.reload_environment(),
                KeyCode::Up | KeyCode::Char('k') => {
                    self.mode_idx = self.mode_idx.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if self.mode_idx + 1 < MODES.len() {
                        self.mode_idx += 1;
                    }
                }
                KeyCode::Enter => {
                    self.mode = MODES[self.mode_idx].0;
                    self.reload_environment();
                    match self.mode {
                        OperationKind::RestoreFromImage | OperationKind::VerifyImage => {
                            self.manual_image_path_mode = self.discovered_images.is_empty();
                            if let Some(first) = self.discovered_images.first() {
                                self.image_path_input =
                                    first.path.to_string_lossy().to_string();
                            }
                        }
                        OperationKind::BackupToImage => {
                            let (default_path, usb_vol) =
                                build_default_backup_path(self.mock_dir.as_deref());
                            self.image_path_input = default_path;
                            self.default_usb_volume = usb_vol;
                        }
                        OperationKind::CloneDiskToDisk => {}
                    }
                    self.step = Step::SelectSource;
                }
                _ => {}
            },

            Step::SelectSource => match self.mode {
                OperationKind::CloneDiskToDisk | OperationKind::BackupToImage => match code {
                    KeyCode::Esc => self.step = Step::SelectMode,
                    KeyCode::Char('r') => self.reload_environment(),
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.source_disk_idx = self.source_disk_idx.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if self.source_disk_idx + 1 < self.disks.len() {
                            self.source_disk_idx += 1;
                        }
                    }
                    KeyCode::Enter => {
                        if let Some(src) = self.disks.get(self.source_disk_idx) {
                            // Auto-enable Windows VSS when backing up/cloning the active OS disk.
                            self.use_vss = cfg!(windows) && src.is_system_disk && !src.is_mock;
                            if self.mode == OperationKind::CloneDiskToDisk
                                && self.target_disk_idx == self.source_disk_idx
                                && self.disks.len() > 1
                            {
                                self.target_disk_idx =
                                    (self.source_disk_idx + 1) % self.disks.len();
                            }
                            self.step = Step::SelectTarget;
                        } else {
                            self.status_error =
                                Some("No disks available. Run as Admin or try --demo.".into());
                        }
                    }
                    _ => {}
                },

                OperationKind::RestoreFromImage | OperationKind::VerifyImage => {
                    if self.manual_image_path_mode {
                        match code {
                            KeyCode::Esc => {
                                if !self.discovered_images.is_empty() {
                                    self.manual_image_path_mode = false;
                                } else {
                                    self.step = Step::SelectMode;
                                }
                            }
                            KeyCode::Backspace => {
                                self.image_path_input.pop();
                            }
                            KeyCode::Char(c) => {
                                self.image_path_input.push(c);
                            }
                            KeyCode::Enter => self.try_inspect_selected_image(),
                            _ => {}
                        }
                    } else {
                        match code {
                            KeyCode::Esc => self.step = Step::SelectMode,
                            KeyCode::Char('r') => self.reload_environment(),
                            KeyCode::Char('e') => {
                                self.manual_image_path_mode = true;
                            }
                            KeyCode::Up | KeyCode::Char('k') => {
                                self.discovered_img_idx =
                                    self.discovered_img_idx.saturating_sub(1);
                                if let Some(img) =
                                    self.discovered_images.get(self.discovered_img_idx)
                                {
                                    self.image_path_input =
                                        img.path.to_string_lossy().to_string();
                                }
                            }
                            KeyCode::Down | KeyCode::Char('j') => {
                                if self.discovered_img_idx + 1 < self.discovered_images.len() {
                                    self.discovered_img_idx += 1;
                                    if let Some(img) =
                                        self.discovered_images.get(self.discovered_img_idx)
                                    {
                                        self.image_path_input =
                                            img.path.to_string_lossy().to_string();
                                    }
                                }
                            }
                            KeyCode::Enter => {
                                if let Some(img) =
                                    self.discovered_images.get(self.discovered_img_idx)
                                {
                                    self.image_path_input =
                                        img.path.to_string_lossy().to_string();
                                }
                                self.try_inspect_selected_image();
                            }
                            _ => {}
                        }
                    }
                }
            },

            Step::SelectTarget => match self.mode {
                OperationKind::BackupToImage => match code {
                    KeyCode::Esc => self.step = Step::SelectSource,
                    KeyCode::Backspace => {
                        self.image_path_input.pop();
                    }
                    KeyCode::Char(c) => {
                        self.image_path_input.push(c);
                    }
                    KeyCode::Enter => {
                        if self.image_path_input.trim().is_empty() {
                            self.status_error = Some("Please enter an output .wimg path.".into());
                        } else {
                            self.step = Step::PreviewDiff;
                        }
                    }
                    _ => {}
                },
                OperationKind::CloneDiskToDisk | OperationKind::RestoreFromImage => match code {
                    KeyCode::Esc => self.step = Step::SelectSource,
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.target_disk_idx = self.target_disk_idx.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if self.target_disk_idx + 1 < self.disks.len() {
                            self.target_disk_idx += 1;
                        }
                    }
                    KeyCode::Enter => {
                        if let Err(msg) = self.validate_target_selection() {
                            self.status_error = Some(msg);
                        } else {
                            self.step = Step::PreviewDiff;
                        }
                    }
                    _ => {}
                },
                OperationKind::VerifyImage => {
                    self.step = Step::PreviewDiff;
                }
            },

            Step::PreviewDiff => match code {
                KeyCode::Esc => {
                    self.step = if self.mode == OperationKind::VerifyImage {
                        Step::SelectSource
                    } else {
                        Step::SelectTarget
                    };
                }
                KeyCode::Char('g') | KeyCode::Char('G') => {
                    self.repair_gpt = !self.repair_gpt;
                }
                KeyCode::Char('u') | KeyCode::Char('U') => {
                    self.regenerate_disk_guid = !self.regenerate_disk_guid;
                }
                KeyCode::Char('v') | KeyCode::Char('V') => {
                    if cfg!(windows)
                        && matches!(
                            self.mode,
                            OperationKind::BackupToImage | OperationKind::CloneDiskToDisk
                        )
                    {
                        self.use_vss = !self.use_vss;
                    }
                }
                KeyCode::Char('+') | KeyCode::Char('=') => {
                    self.zstd_level = (self.zstd_level + 1).min(19);
                }
                KeyCode::Char('-') => {
                    self.zstd_level = (self.zstd_level - 1).max(1);
                }
                KeyCode::Enter => {
                    if matches!(
                        self.mode,
                        OperationKind::CloneDiskToDisk | OperationKind::RestoreFromImage
                    ) {
                        self.confirm_input.clear();
                        self.step = Step::ConfirmWipe;
                    } else {
                        self.start_operation();
                    }
                }
                _ => {}
            },

            Step::ConfirmWipe => match code {
                KeyCode::Esc => self.step = Step::PreviewDiff,
                KeyCode::Backspace => {
                    self.confirm_input.pop();
                }
                KeyCode::Char(c) => {
                    self.confirm_input.push(c.to_ascii_uppercase());
                }
                KeyCode::Enter => {
                    let expected = self
                        .disks
                        .get(self.target_disk_idx)
                        .map(DiskInfo::wipe_confirm_code)
                        .unwrap_or_default();
                    if self.confirm_input.trim() == expected {
                        self.start_operation();
                    } else {
                        self.status_error = Some(format!(
                            "Confirmation mismatch! Type exact code: {expected}"
                        ));
                    }
                }
                _ => {}
            },

            Step::Running => match code {
                KeyCode::Esc | KeyCode::Char('c') => {
                    self.cancel_flag.store(true, Ordering::Relaxed);
                    self.status_error = Some("Cancelling after current chunk...".into());
                }
                _ => {}
            },

            Step::Finished => match code {
                KeyCode::Char('q') => self.should_quit = true,
                KeyCode::Enter | KeyCode::Esc => {
                    self.final_report = None;
                    self.final_error = None;
                    self.step = Step::SelectMode;
                }
                _ => {}
            },
        }
    }

    fn try_inspect_selected_image(&mut self) {
        let p = PathBuf::from(self.image_path_input.trim());
        match inspect_image(&p) {
            Ok(info) => {
                self.inspected_image = Some(info);
                if self.mode == OperationKind::VerifyImage {
                    self.step = Step::PreviewDiff;
                } else {
                    self.step = Step::SelectTarget;
                }
            }
            Err(e) => {
                self.status_error = Some(format!("Cannot inspect .wimg: {e}"));
            }
        }
    }

    fn validate_target_selection(&self) -> std::result::Result<(), String> {
        let Some(dst) = self.disks.get(self.target_disk_idx) else {
            return Err("No target disk selected.".into());
        };
        if dst.is_system_disk {
            return Err(format!(
                "Safety block: {} is the active OS boot disk and cannot be overwritten.",
                dst.display_name
            ));
        }
        if self.mode == OperationKind::CloneDiskToDisk {
            let Some(src) = self.disks.get(self.source_disk_idx) else {
                return Err("No source disk selected.".into());
            };
            if src.id == dst.id {
                return Err("Source and target cannot be the same disk.".into());
            }
            if dst.size_bytes < src.size_bytes {
                return Err(format!(
                    "Target ({}) is smaller than source ({}).",
                    format_bytes(dst.size_bytes),
                    format_bytes(src.size_bytes)
                ));
            }
            if dst.sector_size != src.sector_size {
                return Err(format!(
                    "Sector size mismatch: source is {}B but target is {}B (GPT LBA misalignment risk).",
                    src.sector_size.0, dst.sector_size.0
                ));
            }
        }
        if self.mode == OperationKind::RestoreFromImage
            && let Some(info) = &self.inspected_image
        {
            if dst.size_bytes < info.metadata.source_size_bytes {
                return Err(format!(
                    "Target ({}) is smaller than image source size ({}).",
                    format_bytes(dst.size_bytes),
                    format_bytes(info.metadata.source_size_bytes)
                ));
            }
            if dst.sector_size.0 != info.metadata.sector_size {
                return Err(format!(
                    "Sector size mismatch: image is {}B but target SSD is {}B.",
                    info.metadata.sector_size, dst.sector_size.0
                ));
            }
        }
        Ok(())
    }

    fn start_operation(&mut self) {
        self.step = Step::Running;
        self.progress = ProgressSnapshot::default();
        self.speed_history_mbps.clear();
        self.final_report = None;
        self.final_error = None;
        self.cancel_flag = Arc::new(AtomicBool::new(false));

        let (tx, rx) = mpsc::channel::<WorkerMsg>();
        self.worker_rx = Some(rx);

        let mode = self.mode;
        let cancel = Arc::clone(&self.cancel_flag);
        let src_disk = self.disks.get(self.source_disk_idx).cloned();
        let dst_disk = self.disks.get(self.target_disk_idx).cloned();
        let image_path = PathBuf::from(self.image_path_input.trim());
        let repair_gpt = self.repair_gpt;
        let regen_guid = self.regenerate_disk_guid;
        let use_vss = self.use_vss;
        let zstd_level = self.zstd_level;

        thread::spawn(move || {
            let result = match mode {
                OperationKind::BackupToImage => (|| -> winimg_core::Result<OperationReport> {
                    if let Some(parent) = image_path.parent()
                        && !parent.as_os_str().is_empty()
                    {
                        fs::create_dir_all(parent)?;
                    }
                    let src_info = src_disk.ok_or(winimg_core::CoreError::InvalidConfig {
                        reason: "missing source disk",
                    })?;
                    let mut src = open_disk_read_with_vss(&src_info, use_vss)?;
                    let opts = BackupOptions {
                        chunk_size: DEFAULT_CHUNK_SIZE,
                        zstd_level,
                        source_model: src_info.model,
                        batch_chunks: 4,
                    };
                    backup_disk_to_image(&mut src, &image_path, &opts, &cancel, |s| {
                        let _ = tx.send(WorkerMsg::Progress(s.clone()));
                    })
                })(),

                OperationKind::RestoreFromImage => (|| -> winimg_core::Result<OperationReport> {
                    let dst_info = dst_disk.ok_or(winimg_core::CoreError::InvalidConfig {
                        reason: "missing target disk",
                    })?;
                    let mut dst = open_disk_write(&dst_info, false)?;
                    let opts = RestoreOptions {
                        repair_gpt,
                        regenerate_disk_guid: regen_guid,
                        ignore_sector_size_mismatch: false,
                        batch_chunks: 4,
                    };
                    restore_image_to_disk(&image_path, &mut dst, &opts, &cancel, |s| {
                        let _ = tx.send(WorkerMsg::Progress(s.clone()));
                    })
                })(),

                OperationKind::CloneDiskToDisk => (|| -> winimg_core::Result<OperationReport> {
                    let src_info = src_disk.ok_or(winimg_core::CoreError::InvalidConfig {
                        reason: "missing source disk",
                    })?;
                    let dst_info = dst_disk.ok_or(winimg_core::CoreError::InvalidConfig {
                        reason: "missing target disk",
                    })?;
                    let mut src = open_disk_read_with_vss(&src_info, use_vss)?;
                    let mut dst = open_disk_write(&dst_info, false)?;
                    let opts = CloneOptions {
                        chunk_size: DEFAULT_CHUNK_SIZE,
                        repair_gpt,
                        regenerate_disk_guid: regen_guid,
                        ignore_sector_size_mismatch: false,
                    };
                    clone_disk_to_disk(&mut src, &mut dst, &opts, &cancel, |s| {
                        let _ = tx.send(WorkerMsg::Progress(s.clone()));
                    })
                })(),

                OperationKind::VerifyImage => verify_image(&image_path, &cancel, |s| {
                    let _ = tx.send(WorkerMsg::Progress(s.clone()));
                }),
            };

            let _ = tx.send(WorkerMsg::Done(result.map_err(|e| e.to_string())));
        });
    }
}

pub fn run_tui(mut mock_dir: Option<PathBuf>, demo: bool) -> Result<()> {
    let disks = if demo {
        let dir = mock_dir.unwrap_or_else(|| PathBuf::from("demo_disks"));
        mock_dir = Some(dir.clone());
        create_demo_mock_environment(&dir)?
    } else {
        discover_disks(mock_dir.as_deref())?
    };

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(mock_dir, disks);
    let run_res = run_event_loop(&mut terminal, &mut app);

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    run_res
}

fn run_event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> Result<()> {
    while !app.should_quit {
        app.poll_worker();
        terminal.draw(|f| draw_ui(f, app))?;

        if event::poll(Duration::from_millis(60))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            app.handle_key(key.code);
        }
    }
    Ok(())
}

fn draw_ui(f: &mut Frame, app: &App) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Header + Stepper
            Constraint::Min(10),   // Main workspace
            Constraint::Length(3), // Footer / Hotkeys / Error
        ])
        .split(f.area());

    draw_header(f, root[0], app);

    match app.step {
        Step::SelectMode => draw_select_mode(f, root[1], app),
        Step::SelectSource => draw_select_source(f, root[1], app),
        Step::SelectTarget => draw_select_target(f, root[1], app),
        Step::PreviewDiff => draw_preview_diff(f, root[1], app),
        Step::ConfirmWipe => {
            draw_preview_diff(f, root[1], app);
            draw_confirm_modal(f, f.area(), app);
        }
        Step::Running => draw_running_dashboard(f, root[1], app),
        Step::Finished => draw_finished_report(f, root[1], app),
    }

    draw_footer(f, root[2], app);
}

fn draw_header(f: &mut Frame, area: Rect, app: &App) {
    let step_labels = [
        "1.Mode",
        "2.Source",
        "3.Target",
        "4.Diff",
        "5.Confirm",
        "6.Transfer",
        "7.Report",
    ];
    let cur = app.step.index();
    let mut spans = vec![
        Span::styled(
            " WINIMG ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];
    if app.mock_dir.is_some() {
        spans.push(Span::styled(
            "[MOCK SAFE MODE] ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    } else if let Some(usb) = &app.default_usb_volume {
        spans.push(Span::styled(
            format!("[USB READY: {}] ", usb.mount_point.display()),
            Style::default()
                .fg(Color::Black)
                .bg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ));
    }

    for (i, label) in step_labels.iter().enumerate() {
        let style = if i == cur {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else if i < cur {
            Style::default().fg(Color::Green)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        spans.push(Span::styled(*label, style));
        if i + 1 < step_labels.len() {
            spans.push(Span::styled(" > ", Style::default().fg(Color::DarkGray)));
        }
    }

    let header = Paragraph::new(Line::from(spans)).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan)),
    );
    f.render_widget(header, area);
}

fn draw_select_mode(f: &mut Frame, area: Rect, app: &App) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(46), Constraint::Percentage(54)])
        .split(area);

    let items: Vec<ListItem> = MODES
        .iter()
        .enumerate()
        .map(|(i, (_, title, desc))| {
            let marker = if i == app.mode_idx { "▶ " } else { "  " };
            let title_style = if i == app.mode_idx {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            ListItem::new(vec![
                Line::from(Span::styled(format!("{marker}{title}"), title_style)),
                Line::from(Span::styled(
                    format!("   {desc}"),
                    Style::default().fg(Color::DarkGray),
                )),
                Line::from(""),
            ])
        })
        .collect();

    let mut state = ListState::default();
    state.select(Some(app.mode_idx));
    let list = List::new(items).block(
        Block::default()
            .title(" Select Operation Mode ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan)),
    );
    f.render_stateful_widget(list, cols[0], &mut state);

    draw_disk_inventory_panel(
        f,
        cols[1],
        &app.disks,
        None,
        " Detected Disks & Partitions ",
    );
}

fn draw_select_source(f: &mut Frame, area: Rect, app: &App) {
    match app.mode {
        OperationKind::CloneDiskToDisk | OperationKind::BackupToImage => {
            draw_disk_picker(
                f,
                area,
                &app.disks,
                app.source_disk_idx,
                " Step 2: Select SOURCE Disk ",
                Color::Cyan,
            );
        }
        OperationKind::RestoreFromImage | OperationKind::VerifyImage => {
            if app.manual_image_path_mode {
                draw_path_input_panel(
                    f,
                    area,
                    " Step 2: Enter .wimg Image Path (Manual Mode) ",
                    &app.image_path_input,
                    "Type the path to an existing .wimg backup file and press Enter to inspect its metadata & partition table.",
                    None,
                );
            } else {
                draw_image_picker_panel(f, area, app);
            }
        }
    }
}

fn draw_image_picker_panel(f: &mut Frame, area: Rect, app: &App) {
    let items: Vec<ListItem> = app
        .discovered_images
        .iter()
        .enumerate()
        .map(|(i, img)| {
            let sel = i == app.discovered_img_idx;
            let marker = if sel { "▶ " } else { "  " };
            let badge = if img.is_from_winimg_data {
                ("[WINIMG_DATA USB]", Color::Green)
            } else if img.is_from_usb {
                ("[USB]", Color::Yellow)
            } else {
                ("[LOCAL]", Color::DarkGray)
            };
            ListItem::new(vec![
                Line::from(vec![
                    Span::styled(
                        marker,
                        Style::default()
                            .fg(if sel { Color::Cyan } else { Color::White })
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("{} ", badge.0),
                        Style::default().fg(badge.1).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        img.path.display().to_string(),
                        Style::default()
                            .fg(if sel { Color::Cyan } else { Color::White })
                            .add_modifier(if sel { Modifier::BOLD } else { Modifier::empty() }),
                    ),
                    Span::styled(
                        format!("  ({})", format_bytes(img.file_size_bytes)),
                        Style::default().fg(Color::Green),
                    ),
                ]),
                Line::from(""),
            ])
        })
        .collect();

    let list = List::new(items).block(
        Block::default()
            .title(" Step 2: Select .wimg Backup from USB / Disk ([e] Type Custom Path, [r] Rescan) ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan)),
    );
    f.render_widget(list, area);
}

fn draw_select_target(f: &mut Frame, area: Rect, app: &App) {
    match app.mode {
        OperationKind::BackupToImage => {
            let usb_banner = app
                .default_usb_volume
                .as_ref()
                .map(|v| format!("Auto-detected USB target: {}", v.summary_badge()));
            draw_path_input_panel(
                f,
                area,
                " Step 3: Output .wimg Backup Path (Default: USB Drive) ",
                &app.image_path_input,
                "Press Enter to save to the default USB path, or edit the path directly.",
                usb_banner.as_deref(),
            );
        }
        OperationKind::CloneDiskToDisk | OperationKind::RestoreFromImage => {
            draw_disk_picker(
                f,
                area,
                &app.disks,
                app.target_disk_idx,
                " Step 3: Select TARGET Disk (e.g. New M.2 2280 SATA SSD — WILL BE ERASED!) ",
                Color::Red,
            );
        }
        OperationKind::VerifyImage => {}
    }
}

fn draw_disk_picker(
    f: &mut Frame,
    area: Rect,
    disks: &[DiskInfo],
    selected: usize,
    title: &str,
    accent: Color,
) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(60), Constraint::Percentage(40)])
        .split(area);

    draw_disk_inventory_panel(f, rows[0], disks, Some(selected), title);

    let detail_lines = if let Some(d) = disks.get(selected) {
        let mut lines = vec![
            Line::from(vec![
                Span::styled("Device: ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    format!("{} ({})", d.display_name, d.id),
                    Style::default().fg(accent).add_modifier(Modifier::BOLD),
                ),
                Span::raw("   "),
                Span::styled("Bus: ", Style::default().fg(Color::DarkGray)),
                Span::raw(format!("{}", d.bus_type)),
                Span::raw("   "),
                Span::styled("Sector: ", Style::default().fg(Color::DarkGray)),
                Span::raw(format!("{} B", d.sector_size.0)),
            ]),
            Line::from(vec![
                Span::styled("Table:  ", Style::default().fg(Color::DarkGray)),
                Span::raw(format!("{}", d.table_kind)),
                Span::raw("   "),
                Span::styled("Serial: ", Style::default().fg(Color::DarkGray)),
                Span::raw(if d.serial.is_empty() { "N/A" } else { &d.serial }),
                Span::raw("   "),
                Span::styled("GUID: ", Style::default().fg(Color::DarkGray)),
                Span::raw(d.disk_guid.as_deref().unwrap_or("None")),
            ]),
            Line::from(""),
        ];
        if d.partitions.is_empty() {
            lines.push(Line::from(Span::styled(
                "  (Disk is blank / uninitialized — ready for migration)",
                Style::default().fg(Color::Green),
            )));
        } else {
            for p in &d.partitions {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("  #{} [{:<8}] ", p.index, p.role.short_label()),
                        Style::default()
                            .fg(role_color(p.role))
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(format!(
                        "{:<24} {:>10}  (LBA {}..{})",
                        p.name,
                        format_bytes(p.size_bytes),
                        p.start_lba,
                        p.end_lba
                    )),
                ]));
            }
        }
        lines
    } else {
        vec![Line::from(
            "No disks detected. Run with Administrator/root privileges or try `winimg tui --demo`.",
        )]
    };

    let detail = Paragraph::new(detail_lines)
        .block(
            Block::default()
                .title(" Selected Disk Details ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(accent)),
        )
        .wrap(Wrap { trim: false });
    f.render_widget(detail, rows[1]);
}

fn draw_disk_inventory_panel(
    f: &mut Frame,
    area: Rect,
    disks: &[DiskInfo],
    selected: Option<usize>,
    title: &str,
) {
    let inner_width = area.width.saturating_sub(6) as usize;
    let bar_width = inner_width.clamp(20, 64);

    let items: Vec<ListItem> = if disks.is_empty() {
        vec![ListItem::new(vec![
            Line::from(Span::styled(
                " No disks detected.",
                Style::default().fg(Color::Yellow),
            )),
            Line::from(" Launch as Administrator (WinRE/Windows) or root (Linux Live),"),
            Line::from(" or run `winimg tui --demo` to test safely with virtual disks."),
        ])]
    } else {
        disks
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let is_sel = selected == Some(i);
                let prefix = if is_sel { "▶ " } else { "  " };
                let mut header_spans = vec![
                    Span::styled(
                        format!("{prefix}[{}] ", d.display_name),
                        Style::default()
                            .fg(if is_sel { Color::Cyan } else { Color::White })
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("{} ", d.model),
                        Style::default().fg(Color::White),
                    ),
                    Span::styled(
                        format!("({}) ", format_bytes(d.size_bytes)),
                        Style::default().fg(Color::Green),
                    ),
                    Span::styled(
                        format!("[{} | {} | {}B]", d.bus_type, d.table_kind, d.sector_size.0),
                        Style::default().fg(Color::DarkGray),
                    ),
                ];
                if d.is_system_disk {
                    header_spans.push(Span::styled(
                        " [OS PROTECTED]",
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::Red)
                            .add_modifier(Modifier::BOLD),
                    ));
                }

                let bar_line = build_partition_bar_line(d, bar_width);
                ListItem::new(vec![Line::from(header_spans), bar_line, Line::from("")])
            })
            .collect()
    };

    let list = List::new(items).block(
        Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Gray)),
    );
    f.render_widget(list, area);
}

fn build_partition_bar_line(disk: &DiskInfo, total_cols: usize) -> Line<'static> {
    let mut spans = vec![Span::raw("   └─ [")];
    if disk.partitions.is_empty() || disk.size_bytes == 0 {
        let label = format!(" Unallocated {} ", format_bytes(disk.size_bytes));
        let fill_len = total_cols.saturating_sub(label.len());
        let left = fill_len / 2;
        let right = fill_len - left;
        spans.push(Span::styled(
            format!("{}{}{}", "░".repeat(left), label, "░".repeat(right)),
            Style::default().fg(Color::DarkGray),
        ));
        spans.push(Span::raw("]"));
        return Line::from(spans);
    }

    let mut used_cols = 0usize;
    for p in &disk.partitions {
        let frac = p.size_bytes as f64 / disk.size_bytes as f64;
        let cols = ((frac * total_cols as f64).round() as usize).max(4);
        let avail = total_cols.saturating_sub(used_cols);
        if avail == 0 {
            break;
        }
        let width = cols.min(avail);
        used_cols += width;

        let tag = p.role.short_label();
        let text = if width >= tag.len() + 2 {
            let pad = width - tag.len();
            format!(
                "{}{}{}",
                "█".repeat(pad / 2),
                tag,
                "█".repeat(pad - pad / 2)
            )
        } else {
            "█".repeat(width)
        };
        spans.push(Span::styled(
            text,
            Style::default().fg(Color::Black).bg(role_color(p.role)),
        ));
    }

    if used_cols < total_cols {
        spans.push(Span::styled(
            "░".repeat(total_cols - used_cols),
            Style::default().fg(Color::DarkGray),
        ));
    }
    spans.push(Span::raw("]"));
    Line::from(spans)
}

fn draw_path_input_panel(
    f: &mut Frame,
    area: Rect,
    title: &str,
    value: &str,
    hint: &str,
    banner: Option<&str>,
) {
    let mut text = vec![Line::from("")];
    if let Some(b) = banner {
        text.push(Line::from(Span::styled(
            format!(" ✔ {b}"),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )));
        text.push(Line::from(""));
    }
    text.push(Line::from(Span::styled(
        format!(" {hint}"),
        Style::default().fg(Color::Gray),
    )));
    text.push(Line::from(""));
    text.push(Line::from(vec![
        Span::styled(
            " Path: ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("{value}▌"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    ]));

    let p = Paragraph::new(text)
        .block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        )
        .wrap(Wrap { trim: false });
    f.render_widget(p, area);
}

fn draw_preview_diff(f: &mut Frame, area: Rect, app: &App) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(8), Constraint::Length(8)])
        .split(area);

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(rows[0]);

    let src_lines = match app.mode {
        OperationKind::CloneDiskToDisk | OperationKind::BackupToImage => {
            if let Some(d) = app.disks.get(app.source_disk_idx) {
                vec![
                    Line::from(Span::styled(
                        format!("{} — {}", d.display_name, d.model),
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    )),
                    Line::from(format!("Path:       {}", d.id)),
                    Line::from(format!(
                        "Size:       {} ({}B sector)",
                        format_bytes(d.size_bytes),
                        d.sector_size.0
                    )),
                    Line::from(format!(
                        "Table:      {} ({} partitions)",
                        d.table_kind,
                        d.partitions.len()
                    )),
                    Line::from(""),
                    build_partition_bar_line(d, 36),
                ]
            } else {
                vec![Line::from("No source selected")]
            }
        }
        OperationKind::RestoreFromImage | OperationKind::VerifyImage => {
            if let Some(info) = &app.inspected_image {
                vec![
                    Line::from(Span::styled(
                        format!("Image: {}", info.path.display()),
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    )),
                    Line::from(format!("File Size:   {}", format_bytes(info.file_size_bytes))),
                    Line::from(format!(
                        "Raw Disk:    {} ({}B sector)",
                        format_bytes(info.metadata.source_size_bytes),
                        info.metadata.sector_size
                    )),
                    Line::from(format!("Source Disk: {}", info.metadata.source_model)),
                    Line::from(format!("Table:       {}", info.metadata.table_kind)),
                    Line::from(format!(
                        "BLAKE3:      {}...",
                        &info.footer.disk_blake3_hex()[..16]
                    )),
                ]
            } else {
                vec![Line::from("No image inspected")]
            }
        }
    };

    f.render_widget(
        Paragraph::new(src_lines)
            .block(
                Block::default()
                    .title(" SOURCE (Read-Only) ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Cyan)),
            )
            .wrap(Wrap { trim: false }),
        cols[0],
    );

    let (dst_title, dst_color, dst_lines) = match app.mode {
        OperationKind::CloneDiskToDisk | OperationKind::RestoreFromImage => {
            if let Some(d) = app.disks.get(app.target_disk_idx) {
                let mut lines = vec![
                    Line::from(Span::styled(
                        format!("{} — {}", d.display_name, d.model),
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                    )),
                    Line::from(format!("Path:       {}", d.id)),
                    Line::from(format!(
                        "Capacity:   {} ({}B sector)",
                        format_bytes(d.size_bytes),
                        d.sector_size.0
                    )),
                    Line::from(Span::styled(
                        "Checks:     Capacity OK | Sector Size Match OK",
                        Style::default().fg(Color::Green),
                    )),
                    Line::from(""),
                ];
                if d.partitions.is_empty() {
                    lines.push(Line::from(Span::styled(
                        "Status: Uninitialized / Blank target disk.",
                        Style::default().fg(Color::Green),
                    )));
                } else {
                    lines.push(Line::from(Span::styled(
                        format!(
                            "WARNING: {} existing partition(s) will be ERASED:",
                            d.partitions.len()
                        ),
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                    )));
                    for p in &d.partitions {
                        lines.push(Line::from(Span::styled(
                            format!(
                                "  - #{} {} ({})",
                                p.index,
                                p.name,
                                format_bytes(p.size_bytes)
                            ),
                            Style::default().fg(Color::LightRed),
                        )));
                    }
                }
                (" TARGET (DESTRUCTIVE OVERWRITE) ", Color::Red, lines)
            } else {
                (" TARGET ", Color::Red, vec![Line::from("No target selected")])
            }
        }
        OperationKind::BackupToImage => (
            " OUTPUT IMAGE (.wimg on USB) ",
            Color::Green,
            vec![
                Line::from(Span::styled(
                    app.image_path_input.clone(),
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(format!("Compression: Zstd level {}", app.zstd_level)),
                Line::from("Sparse Mode: All-zero 4 MiB chunks skipped automatically"),
                Line::from("Integrity:   Per-chunk + whole-disk BLAKE3 checksums"),
            ],
        ),
        OperationKind::VerifyImage => (
            " VERIFICATION PLAN ",
            Color::Green,
            vec![
                Line::from("Read-only integrity check:"),
                Line::from("  1. Validate Header & Footer CRC32"),
                Line::from("  2. Decompress & verify every chunk BLAKE3"),
                Line::from("  3. Verify full-disk BLAKE3 digest"),
            ],
        ),
    };

    f.render_widget(
        Paragraph::new(dst_lines)
            .block(
                Block::default()
                    .title(dst_title)
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(dst_color)),
            )
            .wrap(Wrap { trim: false }),
        cols[1],
    );

    let mut opt_lines = vec![Line::from(Span::styled(
        format!("Mode: {}", app.mode),
        Style::default().add_modifier(Modifier::BOLD),
    ))];
    if cfg!(windows)
        && matches!(
            app.mode,
            OperationKind::BackupToImage | OperationKind::CloneDiskToDisk
        )
    {
        opt_lines.push(Line::from(format!(
            "  [V] Windows VSS Live Snapshot (safe for active Win 11): {}",
            if app.use_vss { "ON" } else { "OFF" }
        )));
    }
    if matches!(
        app.mode,
        OperationKind::CloneDiskToDisk | OperationKind::RestoreFromImage
    ) {
        opt_lines.push(Line::from(format!(
            "  [G] Auto-Repair Backup GPT Header at SSD tail: {}",
            if app.repair_gpt { "ON" } else { "OFF" }
        )));
        opt_lines.push(Line::from(format!(
            "  [U] Regenerate Disk GUID (avoid dual-drive collision): {}",
            if app.regenerate_disk_guid { "ON" } else { "OFF" }
        )));
    } else if app.mode == OperationKind::BackupToImage {
        opt_lines.push(Line::from(format!(
            "  [+/-] Zstd Compression Level: {} (1=fastest, 3=balanced, 19=max)",
            app.zstd_level
        )));
    }
    opt_lines.push(Line::from(Span::styled(
        "Press [Enter] to proceed, or [Esc] to go back.",
        Style::default().fg(Color::Yellow),
    )));

    f.render_widget(
        Paragraph::new(opt_lines).block(
            Block::default()
                .title(" Engine Options ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow)),
        ),
        rows[1],
    );
}

fn draw_confirm_modal(f: &mut Frame, area: Rect, app: &App) {
    let popup = centered_rect(64, 42, area);
    f.render_widget(Clear, popup);

    let (target_name, code) = app
        .disks
        .get(app.target_disk_idx)
        .map(|d| (format!("{} ({})", d.display_name, d.model), d.wipe_confirm_code()))
        .unwrap_or_else(|| ("Target Disk".into(), "WIPE-DISK".into()));

    let lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            "DANGER: ALL EXISTING DATA ON TARGET DISK WILL BE DESTROYED!",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(format!("Target: {target_name}")),
        Line::from(""),
        Line::from(vec![
            Span::raw("Type exact code "),
            Span::styled(
                &code,
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" and press [Enter]:"),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            format!("  > {}▌", app.confirm_input),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )),
    ];

    let modal = Paragraph::new(lines)
        .block(
            Block::default()
                .title(" SAFETY CONFIRMATION GATE ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
        )
        .wrap(Wrap { trim: false });
    f.render_widget(modal, popup);
}

fn draw_running_dashboard(f: &mut Frame, area: Rect, app: &App) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(5), // Progress Gauge
            Constraint::Length(8), // Telemetry Stats
            Constraint::Min(5),    // Throughput Sparkline
        ])
        .split(area);

    let snap = &app.progress;
    let pct = (snap.fraction() * 100.0).clamp(0.0, 100.0);
    let label = format!(
        "{:.1}%  ({} / {})  —  {}",
        pct,
        format_bytes(snap.processed_bytes),
        format_bytes(snap.total_bytes),
        snap.phase
    );
    let gauge = Gauge::default()
        .block(
            Block::default()
                .title(format!(" {} ", app.mode))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        )
        .gauge_style(
            Style::default()
                .fg(Color::Green)
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .ratio(snap.fraction())
        .label(label);
    f.render_widget(gauge, rows[0]);

    let eta_str = snap
        .eta_secs()
        .map(format_duration)
        .unwrap_or_else(|| "--".into());
    let stats_lines = vec![
        Line::from(format!(
            " Instant Speed:  {:>10}/s   │  Average Speed:  {:>10}/s",
            format_bytes(snap.instant_bytes_per_sec as u64),
            format_bytes(snap.avg_bytes_per_sec() as u64),
        )),
        Line::from(format!(
            " Written/Stored: {:>12}   │  Zero Skipped:   {:>12}",
            format_bytes(snap.written_bytes),
            format_bytes(snap.zero_skipped_bytes),
        )),
        Line::from(format!(
            " Ratio:          {:>11.2}x   │  Chunks:         {} / {}",
            snap.compression_ratio(),
            snap.chunks_done,
            snap.chunks_total,
        )),
        Line::from(format!(
            " Elapsed:        {:>12}   │  ETA:            {:>12}",
            format_duration(snap.elapsed_secs),
            eta_str,
        )),
    ];
    f.render_widget(
        Paragraph::new(stats_lines).block(
            Block::default()
                .title(" Live Telemetry ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Gray)),
        ),
        rows[1],
    );

    let spark_data = if app.speed_history_mbps.is_empty() {
        vec![0u64]
    } else {
        app.speed_history_mbps.clone()
    };
    let sparkline = Sparkline::default()
        .block(
            Block::default()
                .title(" Throughput History (MiB/s) ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        )
        .data(&spark_data)
        .style(Style::default().fg(Color::Cyan));
    f.render_widget(sparkline, rows[2]);
}

fn draw_finished_report(f: &mut Frame, area: Rect, app: &App) {
    let (title, color, lines) = if let Some(report) = &app.final_report {
        let mut l = vec![
            Line::from(Span::styled(
                "✔ Operation Completed Successfully!",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(format!(" Mode:            {}", report.kind)),
            Line::from(format!(
                " Source Size:     {}",
                format_bytes(report.source_bytes)
            )),
            Line::from(format!(
                " Written/Stored:  {}",
                format_bytes(report.stored_or_written_bytes)
            )),
            Line::from(format!(
                " Zero Skipped:    {}",
                format_bytes(report.zero_skipped_bytes)
            )),
            Line::from(format!(
                " Elapsed Time:    {}",
                format_duration(report.elapsed_secs)
            )),
            Line::from(format!(" Disk BLAKE3:     {}", report.disk_blake3)),
            Line::from(format!(
                " GPT Tail Repair: {}",
                if report.gpt_repaired {
                    "Repaired & relocated Backup GPT to SSD tail"
                } else {
                    "Not needed / skipped"
                }
            )),
        ];
        if let Some(guid) = &report.disk_guid_regenerated {
            l.push(Line::from(format!(" New Disk GUID:   {guid}")));
        }
        l.push(Line::from(""));
        l.push(Line::from(Span::styled(
            "Press [Enter] to return to main menu, or [q] to quit.",
            Style::default().fg(Color::Yellow),
        )));
        (" Verification Report ", Color::Green, l)
    } else {
        let err_msg = app
            .final_error
            .as_deref()
            .unwrap_or("Unknown error occurred");
        (
            " Operation Failed ",
            Color::Red,
            vec![
                Line::from(Span::styled(
                    "✖ Operation did not complete:",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(err_msg, Style::default().fg(Color::LightRed))),
                Line::from(""),
                Line::from("Press [Enter] to return to main menu, or [q] to quit."),
            ],
        )
    };

    f.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .title(title)
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(color)),
            )
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_footer(f: &mut Frame, area: Rect, app: &App) {
    let line = if let Some(err) = &app.status_error {
        Line::from(Span::styled(
            format!(" ⚠ {err}"),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ))
    } else {
        let help = match app.step {
            Step::SelectMode => " [↑/↓] Select Mode  [Enter] Next  [r] Refresh Disks/USB  [q] Quit",
            Step::SelectSource => match app.mode {
                OperationKind::RestoreFromImage | OperationKind::VerifyImage
                    if !app.manual_image_path_mode =>
                {
                    " [↑/↓] Choose USB Backup  [e] Type Custom Path  [r] Rescan  [Enter] Inspect  [Esc] Back"
                }
                _ => " [↑/↓ or Type] Choose Source  [Enter] Next  [Esc] Back",
            },
            Step::SelectTarget => " [↑/↓ or Type] Choose Target  [Enter] Preview Diff  [Esc] Back",
            Step::PreviewDiff => {
                " [V] Toggle VSS  [G] Toggle GPT Repair  [U] Toggle New GUID  [Enter] Continue  [Esc] Back"
            }
            Step::ConfirmWipe => " Type exact WIPE code  [Enter] Start  [Esc] Cancel",
            Step::Running => " [Esc / c] Cancel Operation",
            Step::Finished => " [Enter] Main Menu  [q] Quit",
        };
        Line::from(Span::styled(help, Style::default().fg(Color::Gray)))
    };

    let footer = Paragraph::new(line).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(footer, area);
}

fn role_color(role: PartitionRole) -> Color {
    match role {
        PartitionRole::EfiSystem => Color::Yellow,
        PartitionRole::MicrosoftReserved => Color::DarkGray,
        PartitionRole::WindowsData => Color::Cyan,
        PartitionRole::WindowsRecovery => Color::Magenta,
        PartitionRole::LinuxData => Color::Green,
        PartitionRole::LinuxSwap => Color::Blue,
        PartitionRole::Other => Color::Gray,
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let v = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(v[1])[1]
}

fn build_default_backup_path(mock_dir: Option<&Path>) -> (String, Option<DiscoveredVolume>) {
    let (dir, vol) = discover_default_backup_dir(mock_dir);
    let name = format!("win11_{}.wimg", Local::now().format("%Y%m%d_%H%M%S"));
    (dir.join(name).to_string_lossy().to_string(), vol)
}
