// The window app. Windows gets no console; the table version is the `loose-ends-cli` binary.
#![cfg_attr(windows, windows_subsystem = "windows")]

use eframe::egui;
use loose_ends::{
    ArchiveFile, Branch, Cleanup, DEPS_WARNING, Repo, apply_cleanup, archive, archive_blocker, clean, cleanup_candidates, fetch,
    fmt_bytes, group_key, list_archives, outdated, push, quiet, rebuild_hint, repair_index, restore, scan, scan_each_cached, status,
};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{SystemTime, UNIX_EPOCH};

/// Window code of individual features (dialogs, panels), one file each.
mod gui;

fn main() -> eframe::Result {
    // `loose-ends [--remind GB] [PATHS...]`; --remind is what the weekly task runs.
    let mut remind = None;
    let mut roots = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--remind" {
            remind = args.next().and_then(|g| g.parse::<u64>().ok());
        }
        // [backup] main args
        else if a == "--backup" {
            // `--backup DIR ROOTS...` is what the weekly backup task runs: back up, no window.
            let dir = PathBuf::from(args.next().unwrap_or_default());
            roots.extend(args.by_ref().map(PathBuf::from));
            // Same ignore and build-folder rules as the window; nobody sees this run, so a broken settings file is reported in the folder.
            let (cfg, settings_error) = loose_ends::Config::load();
            loose_ends::set_config(cfg);
            std::process::exit(i32::from(loose_ends::scheduled_backup(&dir, &roots, settings_error.as_deref()).is_err()));
        }

        // [settings] main args

        else if !a.starts_with('-') {
            // Other options (e.g. an old `--list`) are ignored rather than scanned as a folder; the table is loose-ends-cli.
            roots.push(PathBuf::from(a));
        }
    }
    if let Some(gb) = remind {
        loose_ends::set_config(loose_ends::Config::load().0); // skip the same folders as the window
        let total: u64 = scan(&roots).iter().map(Repo::junk_bytes).sum();
        if total < gb << 30 {
            return Ok(()); // below the threshold: stay quiet
        }
        remind = Some(total);
    }
    let viewport = egui::ViewportBuilder::default().with_inner_size([1250.0, 720.0]).with_app_id("loose-ends");
    // [icon] window icon
    let viewport = match eframe::icon_data::from_png_bytes(ICON_PNG) {
        Ok(icon) => viewport.with_icon(icon),
        Err(_) => viewport, // eframe then shows its default icon; better that than no window (test below)
    };

    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native("loose-ends", options, Box::new(move |cc| Ok(Box::new(App::new(cc, roots, remind)))))
}

const ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");

#[test]
fn icon_png_decodes() {
    // A broken asset (truncated, a Git LFS pointer) would otherwise only show as egui's logo in the title bar.
    eframe::icon_data::from_png_bytes(ICON_PNG).unwrap();
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn home() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map_or_else(|| ".".into(), PathBuf::from)
}

fn open_folder(p: &Path) {
    let cmd = if cfg!(windows) { "explorer" } else { "xdg-open" };
    let _ = std::process::Command::new(cmd).arg(p).spawn();
}

enum Msg {
    /// One repo read during a scan; the scan goes on.
    Row(Box<Repo>),
    /// The scan finished; these are all repos it found.
    ScanDone(Vec<PathBuf>),
    /// Fresh rows after an action, plus any errors to show.
    Updated(Vec<Repo>, Vec<String>, String),
    Branches(PathBuf, Result<(Vec<Branch>, Option<String>), String>),
    Cleanup(PathBuf, Result<Cleanup, String>),
    Outdated(PathBuf, String),
    Archived(PathBuf, Result<PathBuf, String>),
    Restored(Result<PathBuf, String>),
    // [speed] messages

    // [backup] messages
    BackedUp(Result<loose_ends::Backup, String>),

    // [settings] messages

    // [navigation] messages
    /// Dependency check results of several repos, from one job.
    DepsChecked(Vec<(PathBuf, String)>),

    // [stash] messages
    Stash(gui::stash::StashMsg),

    // [remotes] messages
    /// A row's menu asked to check these repos' remotes (the menu cannot start a job itself).
    CheckRemotes(Vec<PathBuf>),

    // [overview] messages

}

/// The sort column. Saved by name, so the old names (Junk, Idle, Name) must stay.
#[derive(PartialEq, Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
enum Sort { Junk, Idle, Name, Branch, State, OnlyHere }

/// One repo in the clean dialog, with a checkbox per folder.
struct CleanItem {
    repo: PathBuf,
    folders: Vec<(PathBuf, u64, bool)>,
}

struct PushDialog {
    repo: PathBuf,
    branches: Vec<(Branch, bool)>,
    default_remote: Option<String>,
}

struct TidyDialog {
    repo: PathBuf,
    c: Cleanup,
    branches: Vec<bool>,
    worktrees: Vec<bool>,
}

struct RestoreDialog {
    files: Vec<(ArchiveFile, String)>,
}

struct App {
    roots: String,
    repos: Vec<Repo>,
    scanned_at: i64,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    /// A running scan; rows already read in it are in `fresh` and can be acted on.
    scanning: bool,
    fresh: HashSet<PathBuf>,
    /// A running action (clean, push, fetch, …); one at a time.
    busy: Option<String>,
    only_unfinished: bool,
    only_junk: bool,
    only_clones: bool,
    stale_days: i64,
    sort: Sort,
    cleaning: Vec<CleanItem>,
    pushing: Option<PushDialog>,
    tidying: Option<TidyDialog>,
    restoring: Option<RestoreDialog>,
    archiving: Option<PathBuf>,
    deps: HashMap<PathBuf, String>,
    status: String,
    remind_total: Option<u64>,
    remind_gb: u32,
    reminder_on: bool,
    archive_dir: String,
    // [speed] fields

    // [backup] fields
    backup_dir: String,
    backing_up: Option<gui::backup::BackupDialog>,
    /// Set by a row's menu, where the rows hold `self` borrowed; the dialog opens from it.
    backup_row: std::cell::Cell<Option<PathBuf>>,

    // [settings] fields
    /// The open Settings dialog: the settings being edited, and what the last Save refused.
    settings: Option<(loose_ends::Config, Vec<String>)>,
    /// The settings file could not be read or saved; shown in the toolbar until a Save works.
    config_error: Option<String>,

    // [navigation] fields
    /// Rows must match this to be shown.
    search: String,
    /// The sort column's header was clicked again: sort against its usual direction.
    sort_reversed: bool,
    /// Ticked rows. Actions use only the ones currently shown.
    selected: HashSet<PathBuf>,

    // [stash] fields
    stash_view: Option<gui::stash::StashDialog>,

    // [remotes] fields
    only_remote_problems: bool,

    // [overview] fields
    overview_open: bool,
    /// The folders the running (or last) scan covers, frozen while it runs because the Folders field stays editable.
    overview_roots: Vec<PathBuf>,
    /// Totals after each scan, oldest first, for the "Disk overview" line chart.
    overview_history: Vec<gui::overview::Snapshot>,

}

const SEP: &str = if cfg!(windows) { ";" } else { ":" };

impl App {
    fn new(cc: &eframe::CreationContext, roots: Vec<PathBuf>, remind_total: Option<u64>) -> Self {
        let storage = cc.storage;
        let get = |k: &str| storage.and_then(|s| eframe::get_value::<String>(s, k));
        let roots = if roots.is_empty() {
            get("roots").unwrap_or_else(|| home().display().to_string())
        } else {
            roots.iter().map(|r| r.display().to_string()).collect::<Vec<_>>().join(SEP)
        };
        let (tx, rx) = channel();
        let mut app = App {
            repos: storage.and_then(|s| eframe::get_value(s, "cache")).unwrap_or_default(),
            scanned_at: storage.and_then(|s| eframe::get_value(s, "scanned_at")).unwrap_or(0),
            stale_days: storage.and_then(|s| eframe::get_value(s, "stale_days")).unwrap_or(30),
            sort: storage.and_then(|s| eframe::get_value(s, "sort")).unwrap_or(Sort::Junk),
            remind_gb: storage.and_then(|s| eframe::get_value(s, "remind_gb")).unwrap_or(20),
            archive_dir: get("archive_dir").unwrap_or_else(|| home().join("loose-ends-archive").display().to_string()),
            roots, tx, rx, scanning: false, fresh: HashSet::new(), busy: None,
            only_unfinished: false, only_junk: false, only_clones: false,
            cleaning: vec![], pushing: None, tidying: None, restoring: None, archiving: None,
            deps: HashMap::new(), status: String::new(), remind_total, reminder_on: reminder_exists(),
            // [speed] field init

            // [backup] field init
            backup_dir: get("backup_dir").unwrap_or_else(|| home().join("loose-ends-backups").display().to_string()),
            backing_up: None, backup_row: Default::default(),

            // [settings] field init
            settings: None, config_error: None,

            // [navigation] field init
            search: String::new(), selected: HashSet::new(),
            sort_reversed: storage.and_then(|s| eframe::get_value(s, "sort_reversed")).unwrap_or(false),

            // [stash] field init
            stash_view: None,

            // [remotes] field init
            only_remote_problems: false,

            // [overview] field init
            overview_open: false,
            overview_roots: vec![],
            overview_history: storage.and_then(|s| eframe::get_value(s, "overview_history")).unwrap_or_default(),

        };
        // [settings] after load
        let (cfg, err) = loose_ends::Config::load();
        loose_ends::set_config(cfg);
        app.config_error = err;

        // [overview] after load
        app.overview_roots = app.root_paths();


        app.start_scan();
        app
    }

    fn root_paths(&self) -> Vec<PathBuf> {
        std::env::split_paths(&self.roots).filter(|p| !p.as_os_str().is_empty()).collect()
    }

    fn job(&mut self, what: &str, f: impl FnOnce() -> Msg + Send + 'static) {
        let tx = self.tx.clone();
        std::thread::spawn(move || { let _ = tx.send(f()); });
        self.busy = Some(what.into());
    }

    fn start_scan(&mut self) {
        let roots = self.root_paths();
        let previous = self.repos.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let found = scan_each_cached(&roots, &previous, |r| { let _ = tx.send(Msg::Row(Box::new(r))); });
            let _ = tx.send(Msg::ScanDone(found));
        });
        self.scanning = true;
        self.fresh.clear();
    }

    /// Insert or replace rows, drop rows whose folder is gone, and redo the cross-row links.
    fn upsert(&mut self, rows: Vec<Repo>) {
        for fresh in rows {
            match self.repos.iter_mut().find(|r| r.path == fresh.path) {
                // [remotes] carry over fields from the old row
                Some(r) if r.remotes_checked_at.is_some() => *r = loose_ends::carry_remote_health(r, fresh),

                Some(r) => *r = fresh,
                None => self.repos.push(fresh),
            }
        }
        self.repos.retain(|r| r.path.exists());
        loose_ends::link(&mut self.repos);
    }

    /// A row can be acted on once this scan has read it (or when no scan runs).
    fn ready(&self, r: &Repo) -> bool {
        self.busy.is_none() && (!self.scanning || self.fresh.contains(&r.path))
    }

    fn receive(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Row(r) => {
                    self.fresh.insert(r.path.clone());
                    self.upsert(vec![*r]);
                }
                Msg::ScanDone(found) => {
                    self.repos.retain(|r| found.contains(&r.path));
                    loose_ends::link(&mut self.repos);
                    self.scanning = false;
                    self.scanned_at = now();
                    self.status = format!("{} repos", self.repos.len());
                    // [speed] after scan
                    let unchanged = self.repos.iter().filter(|r| r.reused).count();
                    if unchanged > 0 { self.status = format!("{} repos, {unchanged} unchanged", self.repos.len()); }

                    // [overview] after scan
                    self.record_overview();


                }
                Msg::Updated(rows, errors, done) => {
                    self.busy = None;
                    self.upsert(rows);
                    self.status = if errors.is_empty() { done } else { errors.join("  |  ") };
                }
                Msg::Branches(repo, Ok((bs, default_remote))) => {
                    self.busy = None;
                    // New branches start unticked: publishing a branch is a bigger step than updating one.
                    let branches = bs.into_iter().map(|b| { let on = b.pushable() && b.upstream.is_some(); (b, on) }).collect();
                    self.pushing = Some(PushDialog { repo, branches, default_remote });
                }
                Msg::Cleanup(repo, Ok(c)) => {
                    self.busy = None;
                    // Branches start ticked (git refuses unmerged ones anyway); worktrees start unticked,
                    // since their folder goes to the trash with any ignored files in it.
                    let (branches, worktrees) = (vec![true; c.branches.len()], vec![false; c.worktrees.len()]);
                    self.tidying = Some(TidyDialog { repo, c, branches, worktrees });
                }
                Msg::Branches(_, Err(e)) | Msg::Cleanup(_, Err(e)) => { self.busy = None; self.status = e; }
                Msg::Outdated(repo, text) => { self.busy = None; self.deps.insert(repo, text); }
                Msg::Archived(repo, res) => {
                    self.busy = None;
                    match res {
                        Ok(out) => {
                            self.repos.retain(|r| r.path != repo);
                            loose_ends::link(&mut self.repos);
                            self.status = format!("Archived to {}. The repo folder is in the trash.", out.display());
                        }
                        Err(e) => self.status = e,
                    }
                }
// [speed] message handling

                // [backup] message handling
                Msg::BackedUp(res) => {
                    self.busy = None;
                    self.status = res.map_or_else(|e| format!("Backup failed: {e}"), |b| b.summary());
                }

                // [settings] message handling

                // [navigation] message handling
                Msg::DepsChecked(rows) => {
                    self.busy = None;
                    self.status = format!("Checked dependencies of {} repo(s).", rows.len());
                    self.deps.extend(rows);
                }

                // [stash] message handling
                Msg::Stash(m) => self.stash_message(m),

                // [remotes] message handling
                Msg::CheckRemotes(repos) => self.check_remotes(repos),

                // [overview] message handling

                Msg::Restored(res) => {
                    self.busy = None;
                    match res {
                        Ok(dest) => {
                            self.status = format!("Restored to {}.", dest.display());
                            self.upsert(vec![status(&dest)]);
                        }
                        Err(e) => self.status = e,
                    }
                }
            }
        }
    }

    fn confirm_clean(&mut self, repos: Vec<PathBuf>) {
        self.cleaning = self.repos.iter().filter(|r| repos.contains(&r.path)).map(|r| CleanItem {
            repo: r.path.clone(),
            folders: r.junk.iter().map(|j| (j.path.clone(), j.size, true)).collect(),
        }).collect();
    }

    fn fetch_rows(&mut self, repos: Vec<PathBuf>) {
        let n = repos.len();
        self.job("Fetching…", move || {
            let res: Vec<(Repo, Option<String>)> = repos.par_iter().map(|p| {
                let e = fetch(p).err().map(|e| format!("{}: {e}", p.file_name().unwrap_or_default().to_string_lossy()));
                (status(p), e)
            }).collect();
            let errors = res.iter().filter_map(|r| r.1.clone()).collect();
            Msg::Updated(res.into_iter().map(|r| r.0).collect(), errors, format!("Fetched {n} repo(s)."))
        });
    }

    /// Sum of build output per group (a repo plus its worktrees), and the group's size.
    fn groups(&self) -> HashMap<PathBuf, (u64, usize)> {
        let mut g: HashMap<PathBuf, (u64, usize)> = HashMap::new();
        for r in &self.repos {
            let e = g.entry(group_key(r).0.to_path_buf()).or_default();
            e.0 += r.junk_bytes();
            e.1 += 1;
        }
        g
    }

    fn sorted(&self) -> Vec<&Repo> {
        let mut shown: Vec<&Repo> = self.repos.iter()
            .filter(|r| (!self.only_unfinished || r.unfinished()) && (!self.only_junk || r.junk_bytes() > 0) && (!self.only_clones || !r.clones.is_empty()))
            .filter(|r| gui::navigation::matches_search(r, &self.search))
            .collect();
        shown.retain(|r| !self.only_remote_problems || r.remote_problem());
        // Rank groups by their combined value, keep worktrees under their repo.
        gui::navigation::sort_rows(&mut shown, &self.repos, self.sort, self.sort_desc());
        shown
    }
}

// ---- weekly reminder (Windows: Task Scheduler; Linux: a crontab line the user adds) ----

fn reminder_exists() -> bool {
    cfg!(windows) && quiet("schtasks").args(["/Query", "/TN", loose_ends::TASK_NAME]).output().is_ok_and(|o| o.status.success())
}

fn set_reminder(on: bool, gb: u32, roots: &[PathBuf]) -> Result<(), String> {
    let args = if on {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        loose_ends::windows_reminder_args(&exe, gb, roots)?
    } else {
        ["/Delete", "/F", "/TN", loose_ends::TASK_NAME].map(String::from).to_vec()
    };
    let o = quiet("schtasks").args(&args).output().map_err(|e| e.to_string())?;
    if o.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&o.stderr).trim().to_string()) }
}

/// What a row's "More" menu asked for.
enum Action { Fetch, Tidy, Archive, Repair }

impl eframe::App for App {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, "roots", &self.roots);
        eframe::set_value(storage, "cache", &self.repos);
        eframe::set_value(storage, "scanned_at", &self.scanned_at);
        eframe::set_value(storage, "stale_days", &self.stale_days);
        eframe::set_value(storage, "sort", &self.sort);
        eframe::set_value(storage, "remind_gb", &self.remind_gb);
        eframe::set_value(storage, "archive_dir", &self.archive_dir);
        // [speed] save

        // [backup] save
        eframe::set_value(storage, "backup_dir", &self.backup_dir);

        // [settings] save

        // [navigation] save
        eframe::set_value(storage, "sort_reversed", &self.sort_reversed);

        // [stash] save

        // [remotes] save

        // [overview] save
        eframe::set_value(storage, "overview_history", &self.overview_history);

    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.receive();
        let idle = self.busy.is_none() && !self.scanning;
        if !idle {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
        }

        egui::CentralPanel::default().show(ui, |ui| {
            if let Some(total) = self.remind_total {
                ui.horizontal(|ui| {
                    ui.heading(format!("Weekly reminder: {} of build output has piled up.", fmt_bytes(total)));
                    if ui.button("Dismiss").clicked() { self.remind_total = None; }
                });
                ui.separator();
            }
            // Wrapped: with the feature buttons, a long status would run off the right edge.
            ui.horizontal_wrapped(|ui| {
                ui.label("Folders:");
                ui.add(egui::TextEdit::singleline(&mut self.roots).desired_width(420.0))
                    .on_hover_text(format!("Separate several folders with {SEP}"));
                if ui.add_enabled(idle, egui::Button::new("Scan")).clicked() {
                    self.start_scan();
                }
                let fetchable: Vec<PathBuf> = self.repos.iter().filter(|r| r.main_repo.is_none() && r.remotes > 0).map(|r| r.path.clone()).collect();
                if ui.add_enabled(idle && !fetchable.is_empty(), egui::Button::new("Fetch all"))
                    .on_hover_text("git fetch --all --prune in every repo, so 'behind' and 'not pushed' match the remotes. Uses the network.")
                    .clicked() { self.fetch_rows(fetchable); }
                // [backup] toolbar buttons
                if ui.add_enabled(self.busy.is_none(), egui::Button::new("Back up local files…"))
                    .on_hover_text("Pack the files that exist only on this disk (the Only here column) into a .tar.gz").clicked() {
                    self.open_backup(None);
                }

                // [settings] toolbar buttons
                self.settings_button(ui, idle);

                // [remotes] toolbar buttons
                let checkable: Vec<PathBuf> = self.repos.iter().filter(|r| r.main_repo.is_none() && r.remotes > 0).map(|r| r.path.clone()).collect();
                if ui.add_enabled(idle && !checkable.is_empty(), egui::Button::new("Check remotes"))
                    .on_hover_text("git ls-remote against every remote of every repo, in parallel, to find remotes that were deleted or moved. Never asks for a password. Uses the network.")
                    .clicked() { self.check_remotes(checkable); }

                // [overview] toolbar buttons
                // shortcut: code that edits the folders and starts a scan in one frame tags that scan with the old folders, capture them in start_scan if a feature does that.
                if !self.scanning { self.overview_roots = self.root_paths(); }
                if ui.button("Overview…").on_hover_text("Which repos hold the build output, and how the total changed over time").clicked() {
                    self.overview_open = true;
                }


                if self.scanning {
                    ui.spinner();
                    let old = self.repos.len().saturating_sub(self.fresh.len());
                    ui.label(format!("Scanning… {} read", self.fresh.len()));
                    if old > 0 && self.scanned_at > 0 {
                        ui.weak(format!("({old} rows still from {} min ago)", (now() - self.scanned_at) / 60));
                    }
                }
                if let Some(b) = &self.busy {
                    ui.spinner();
                    ui.label(b);
                }
                if idle { ui.label(&self.status); }
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.only_unfinished, "Only unfinished");
                ui.checkbox(&mut self.only_junk, "Only with junk");
                ui.checkbox(&mut self.only_clones, "Only duplicate clones");
                // [navigation] filter row
                self.search_box(ui);

                // [remotes] filter row
                ui.checkbox(&mut self.only_remote_problems, "Only remote problems")
                    .on_hover_text("Repos whose last remote check found a remote that is gone, refused the login or did not answer");


                ui.separator();
                ui.label("Stale after");
                ui.add(egui::DragValue::new(&mut self.stale_days).range(1..=3650).suffix(" days"));
                let cfg = loose_ends::config();
                let stale: Vec<&Repo> = self.repos.iter().filter(|r| r.stale(cfg.stale_days_for(&r.path, self.stale_days)) && r.junk_bytes() > 0).collect();
                let size: u64 = stale.iter().map(|r| r.junk_bytes()).sum();
                let label = format!("Clean all stale ({} repos, {})", stale.len(), fmt_bytes(size));
                let paths: Vec<PathBuf> = stale.iter().map(|r| r.path.clone()).collect();
                if ui.add_enabled(idle && !paths.is_empty(), egui::Button::new(label)).clicked() {
                    self.confirm_clean(paths);
                }
            });
            ui.separator();

            let mut clicked_clean = None;
            let mut clicked_push = None;
            let mut clicked_deps = None;
            let mut action: Option<(Action, PathBuf)> = None;
            let groups = self.groups();
            let shown = self.sorted();
            let mut nav = self.selection_bar(ui, &shown);
            egui::ScrollArea::vertical().max_height(ui.available_height() - 64.0).show(ui, |ui| {
                egui::Grid::new("repos").striped(true).num_columns(9).show(ui, |ui| {
                    self.header_row(ui, &shown, &mut nav);
                    ui.end_row();
                    for r in &shown {
                        let ready = self.ready(r);
                        self.select_cell(ui, r, &mut nav);
                        let label = if r.main_repo.is_some() { format!("   └ {}", r.name()) } else { r.name() };
                        let hover = match &r.main_repo {
                            Some(m) => format!("{}\nWorktree of {}", r.path.display(), m.display()),
                            None => r.path.display().to_string(),
                        };
                        if ready { ui.label(label) } else { ui.weak(label) }.on_hover_text(hover);
                        ui.label(&r.branch);
                        let st = r.state();
                        let state = if r.error.is_some() {
                            ui.colored_label(ui.visuals().error_fg_color, st)
                        } else if r.unfinished() {
                            ui.colored_label(ui.visuals().warn_fg_color, st)
                        } else {
                            ui.label(st)
                        };
                        if !r.clones.is_empty() {
                            let list = r.clones.iter().map(|c| c.display().to_string()).collect::<Vec<_>>().join("\n");
                            state.on_hover_text(format!("Also cloned from {} at:\n{list}", r.origin.as_deref().unwrap_or("")));
                        }

                        // Junk, with the group's total on a repo that has worktrees.
                        let (gsum, gcount) = groups.get(&r.path).copied().unwrap_or((0, 1));
                        let junk_text = if r.main_repo.is_none() && gcount > 1 {
                            format!("{}  (Σ {} with {} worktree(s))", fmt_bytes(r.junk_bytes()), fmt_bytes(gsum), gcount - 1)
                        } else {
                            fmt_bytes(r.junk_bytes())
                        };
                        let junk = ui.label(junk_text);
                        if !r.junk.is_empty() {
                            let list = r.junk.iter()
                                .map(|j| format!("{}  {}  — {}", j.path.strip_prefix(&r.path).unwrap_or(&j.path).display(), fmt_bytes(j.size), rebuild_hint(&j.path)))
                                .collect::<Vec<_>>().join("\n");
                            junk.on_hover_text(list);
                        }

                        // Files that exist only on this disk.
                        if r.local_files.is_empty() {
                            ui.weak("—");
                        } else {
                            let total: u64 = r.local_files.iter().map(|f| f.size).sum();
                            let list = r.local_files.iter()
                                .map(|f| format!("{}  {}", f.path.strip_prefix(&r.path).unwrap_or(&f.path).display(), fmt_bytes(f.size)))
                                .collect::<Vec<_>>().join("\n");
                            ui.label(format!("{} · {}", r.local_files.len(), fmt_bytes(total)))
                                .on_hover_text(format!("Ignored by git, not build output, so not in any remote. Back these up yourself:\n{list}"));
                        }

                        ui.label(r.idle_text());
                        match self.deps.get(&r.path) {
                            Some(t) => { ui.label(t.lines().next().unwrap_or("")).on_hover_text(t); }
                            None => {
                                if ui.add_enabled(ready, egui::Button::new("Check").small())
                                    .on_hover_text(format!("Looks for newer Cargo, npm and .NET packages in this repo and its subfolders. {DEPS_WARNING}"))
                                    .clicked() { clicked_deps = Some(r.path.clone()); }
                            }
                        }
                        ui.horizontal(|ui| {
                            if ui.button("Open").clicked() {
                                open_folder(&r.path);
                            }
                            let can = ready && !r.dirty() && r.error.is_none() && !r.junk.is_empty();
                            let why = if r.dirty() { "Commit, stash or remove changed and untracked files first" } else { "Choose build folders to move to the trash" };
                            if ui.add_enabled(can, egui::Button::new("Clean…")).on_hover_text(why).on_disabled_hover_text(why).clicked() {
                                clicked_clean = Some(r.path.clone());
                            }
                            if (r.unpushed > 0 || r.ahead > 0) && r.remotes > 0
                                && ui.add_enabled(ready, egui::Button::new("Push…")).on_hover_text("Choose branches to push (never forced)").clicked() {
                                clicked_push = Some(r.path.clone());
                            }
                            ui.add_enabled_ui(ready, |ui| {
                                ui.menu_button("More", |ui| {
                                    let main = r.main_repo.is_none();
                                    // [backup] row menu items
                                    if ui.add_enabled(!r.local_files.is_empty(), egui::Button::new("Back up local files…"))
                                        .on_hover_text("Pack this repo's files that exist only on this disk into a .tar.gz").clicked() {
                                        self.backup_row.set(Some(r.path.clone())); ui.close();
                                    }

                                    // [stash] row menu items
                                    if ui.add_enabled(r.stashes > 0, egui::Button::new("Stashes…"))
                                        .on_hover_text("See each stash as a patch, apply one, or drop one after saving a backup").clicked() {
                                        let _ = self.tx.send(Msg::Stash(gui::stash::StashMsg::Open(r.path.clone())));
                                        ui.ctx().request_repaint();
                                        ui.close();
                                    }

                                    // [remotes] row menu items
                                    let checked = r.remotes_checked_at.map_or("never checked".to_string(), |t| format!("last checked {} min ago", (now() - t) / 60));
                                    if ui.add_enabled(main && r.remotes > 0, egui::Button::new("Check remote"))
                                        .on_hover_text(format!("git ls-remote: does each remote of this repo still exist? Uses the network. ({checked})")).clicked() {
                                        let _ = self.tx.send(Msg::CheckRemotes(vec![r.path.clone()]));
                                        ui.ctx().request_repaint();
                                        ui.close();
                                    }


                                    if ui.add_enabled(main && r.remotes > 0, egui::Button::new("Fetch"))
                                        .on_hover_text("git fetch --all --prune. Uses the network.").clicked() {
                                        action = Some((Action::Fetch, r.path.clone())); ui.close();
                                    }
                                    if ui.add_enabled(main && r.error.is_none(), egui::Button::new("Tidy branches and worktrees…"))
                                        .on_hover_text("Delete merged branches and remove merged, unchanged worktrees, after a preview").clicked() {
                                        action = Some((Action::Tidy, r.path.clone())); ui.close();
                                    }
                                    if main {
                                        let blocker = archive_blocker(r);
                                        let why = blocker.map_or("Pack it into the archive folder, check the archive, then move the repo to the trash".to_string(), |b| format!("Can't archive: {b}"));
                                        if ui.add_enabled(blocker.is_none(), egui::Button::new("Archive…")).on_hover_text(&why).on_disabled_hover_text(&why).clicked() {
                                            action = Some((Action::Archive, r.path.clone())); ui.close();
                                        }
                                    }
                                    let slow = r.error.as_deref().is_some_and(|e| e.contains("took longer than"));
                                    if ui.add_enabled(slow, egui::Button::new("Repair slow status"))
                                        .on_hover_text("For a repo that times out: let git re-check file timestamps once and save the result, like a normal `git status` does. Can take minutes.")
                                        .clicked() {
                                        action = Some((Action::Repair, r.path.clone())); ui.close();
                                    }
                                });
                            });
                        });
                        ui.end_row();
                    }
                });
            });
            self.apply_clicks(nav);
            if let Some(p) = clicked_clean { self.confirm_clean(vec![p]); }
            if let Some(p) = clicked_push { self.job("Reading branches…", move || Msg::Branches(p.clone(), loose_ends::branches(&p))); }
            if let Some(p) = clicked_deps {
                self.job("Checking dependencies…", move || {
                    let res = outdated(&p);
                    let text = if res.is_empty() { "no Cargo, npm or .NET project found".to_string() } else {
                        res.into_iter().map(|(eco, r)| format!("{eco}: {}", r.unwrap_or_else(|e| format!("could not check: {e}")))).collect::<Vec<_>>().join("\n")
                    };
                    Msg::Outdated(p, text)
                });
            }
            match action {
                Some((Action::Fetch, p)) => self.fetch_rows(vec![p]),
                Some((Action::Tidy, p)) => self.job("Looking for merged branches…", move || Msg::Cleanup(p.clone(), cleanup_candidates(&p))),
                Some((Action::Archive, p)) => self.archiving = Some(p),
                Some((Action::Repair, p)) => self.job("Repairing (can take minutes)…", move || {
                    let e: Vec<String> = repair_index(&p).err().into_iter().collect();
                    Msg::Updated(vec![status(&p)], e, "Repaired. The next scans of this repo should be fast.".into())
                }),
                None => {}
            }

            ui.separator();
            ui.horizontal(|ui| {
                ui.label("Archive folder:");
                ui.add(egui::TextEdit::singleline(&mut self.archive_dir).desired_width(420.0));
                if ui.add_enabled(self.busy.is_none(), egui::Button::new("Restore…")).on_hover_text("Unpack an archived repo").clicked() {
                    let fallback = self.root_paths().first().cloned().unwrap_or_else(home);
                    let files = list_archives(Path::new(&self.archive_dir)).into_iter().map(|a| {
                        let dest = a.origin.as_ref().and_then(|o| o.parent().map(Path::to_path_buf)).unwrap_or_else(|| fallback.clone());
                        (a, dest.display().to_string())
                    }).collect();
                    self.restoring = Some(RestoreDialog { files });
                }
            });
            // [backup] bottom rows


            ui.horizontal(|ui| {
                ui.label("Weekly reminder (Mondays 10:00) when build output exceeds");
                ui.add(egui::DragValue::new(&mut self.remind_gb).range(1..=10_000).suffix(" GB"));
                if cfg!(windows) {
                    let (label, on) = if self.reminder_on { ("Turn off", false) } else { ("Turn on", true) };
                    if ui.button(label).on_hover_text("Adds or removes a task in Windows Task Scheduler").clicked() {
                        match set_reminder(on, self.remind_gb, &self.root_paths()) {
                            Ok(()) => { self.reminder_on = on; self.status = format!("Reminder turned {}.", if on { "on" } else { "off" }); }
                            Err(e) => self.status = format!("Reminder: {e}"),
                        }
                    }
                    if self.reminder_on { ui.weak("(on; turn off and on again to apply new settings)"); }
                } else {
                    let exe = std::env::current_exe().unwrap_or_default();
                    let mut line = loose_ends::cron_line(&exe, self.remind_gb, &self.root_paths());
                    ui.label("add to `crontab -e`:");
                    ui.add(egui::TextEdit::singleline(&mut line).desired_width(400.0));
                }
            });
        });

        self.clean_dialog(ui.ctx());
        self.push_dialog(ui.ctx());
        self.archive_dialog(ui.ctx());
        self.tidy_dialog(ui.ctx());
        self.restore_dialog(ui.ctx());
        // [speed] dialogs and windows

        // [backup] dialogs and windows
        self.backup_dialog(ui.ctx());

        // [settings] dialogs and windows
        self.settings_dialog(ui.ctx());

        // [navigation] dialogs and windows

        // [stash] dialogs and windows
        self.stash_dialog(ui.ctx());

        // [remotes] dialogs and windows

        // [overview] dialogs and windows
        self.overview_window(ui.ctx());

    }
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

impl App {
    fn clean_dialog(&mut self, ctx: &egui::Context) {
        if self.cleaning.is_empty() { return; }
        let modal = egui::Modal::new(egui::Id::unique("clean")).show(ctx, |ui| {
            ui.heading("Move build folders to the trash?");
            ui.label("You can restore them from the trash. The next build of these projects starts from scratch.");
            egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                for item in &mut self.cleaning {
                    ui.strong(file_name(&item.repo));
                    for (p, size, on) in &mut item.folders {
                        let rel = p.strip_prefix(&item.repo).unwrap_or(p).display().to_string();
                        ui.checkbox(on, format!("{rel}   {}   — {}", fmt_bytes(*size), rebuild_hint(p)));
                    }
                }
            });
            let chosen: u64 = self.cleaning.iter().flat_map(|i| &i.folders).filter(|f| f.2).map(|f| f.1).sum();
            ui.horizontal(|ui| (
                ui.add_enabled(chosen > 0, egui::Button::new(format!("Move {} to trash", fmt_bytes(chosen)))).clicked(),
                ui.button("Cancel").clicked(),
            )).inner
        });
        let (yes, no) = modal.inner;
        if yes {
            let items: Vec<(PathBuf, Vec<PathBuf>)> = std::mem::take(&mut self.cleaning).into_iter()
                .map(|i| (i.repo, i.folders.into_iter().filter(|f| f.2).map(|f| f.0).collect()))
                .filter(|(_, f): &(PathBuf, Vec<PathBuf>)| !f.is_empty()).collect();
            self.job("Moving to trash…", move || {
                let res: Vec<(Repo, Result<(), String>)> = items.iter().map(|(repo, folders)| clean(repo, folders)).collect();
                let errors = res.iter().filter_map(|(r, e)| e.as_ref().err().map(|e| format!("{}: {e}", r.name()))).collect();
                Msg::Updated(res.into_iter().map(|r| r.0).collect(), errors, "Done. The folders are in the trash.".into())
            });
        } else if no || modal.should_close() {
            self.cleaning.clear();
        }
    }

    fn push_dialog(&mut self, ctx: &egui::Context) {
        let Some(d) = &mut self.pushing else { return };
        let modal = egui::Modal::new(egui::Id::unique("push")).show(ctx, |ui| {
            ui.heading(format!("Push branches of {}?", file_name(&d.repo)));
            ui.label("Plain git push, never forced. Diverged branches are skipped.");
            if d.branches.is_empty() { ui.label("Nothing to push."); }
            egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                for (b, on) in &mut d.branches {
                    let text = format!("{}   {}", b.name, b.describe());
                    ui.add_enabled(b.pushable(), egui::Checkbox::new(on, text));
                }
            });
            let n = d.branches.iter().filter(|b| b.1).count();
            ui.horizontal(|ui| (
                ui.add_enabled(n > 0, egui::Button::new(format!("Push {n} branch(es)"))).clicked(),
                ui.button("Cancel").clicked(),
            )).inner
        });
        let (yes, no) = modal.inner;
        if yes {
            let d = self.pushing.take().unwrap();
            self.job("Pushing…", move || {
                let errors = d.branches.iter().filter(|b| b.1)
                    .filter_map(|(b, _)| push(&d.repo, b, d.default_remote.as_deref()).err()).collect();
                Msg::Updated(vec![status(&d.repo)], errors, format!("Pushed {}.", file_name(&d.repo)))
            });
        } else if no || modal.should_close() {
            self.pushing = None;
        }
    }

    fn tidy_dialog(&mut self, ctx: &egui::Context) {
        let Some(d) = &mut self.tidying else { return };
        let modal = egui::Modal::new(egui::Id::unique("tidy")).show(ctx, |ui| {
            ui.heading(format!("Tidy {}?", file_name(&d.repo)));
            ui.label(format!("Everything listed is fully merged into {}.", d.c.base));
            if d.c.branches.is_empty() && d.c.worktrees.is_empty() && d.c.stale == 0 {
                ui.label("Nothing to tidy.");
            }
            egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                if !d.c.branches.is_empty() {
                    ui.strong("Delete branches (git branch -d, refuses anything unmerged)");
                    for (b, on) in d.c.branches.iter().zip(&mut d.branches) { ui.checkbox(on, b); }
                }
                if !d.c.worktrees.is_empty() {
                    ui.strong("Remove worktrees: the folder goes to the trash, including build output and ignored files");
                    for ((dir, branch), on) in d.c.worktrees.iter().zip(&mut d.worktrees) {
                        let b = branch.as_deref().map_or("detached".to_string(), |b| format!("branch {b}, deleted too"));
                        ui.checkbox(on, format!("{}   ({b})", dir.display()));
                    }
                }
                if d.c.stale > 0 { ui.label(format!("{} worktree entr(ies) whose folder is gone will be pruned.", d.c.stale)); }
                if !d.c.kept.is_empty() {
                    ui.weak(format!("Kept: {} — their remote branch was deleted, but they have commits that are not merged.", d.c.kept.join(", ")));
                }
            });
            let n = d.branches.iter().chain(&d.worktrees).filter(|b| **b).count();
            ui.horizontal(|ui| (
                ui.add_enabled(n > 0 || d.c.stale > 0, egui::Button::new("Tidy")).clicked(),
                ui.button("Cancel").clicked(),
            )).inner
        });
        let (yes, no) = modal.inner;
        if yes {
            let d = self.tidying.take().unwrap();
            let branches: Vec<String> = d.c.branches.iter().zip(&d.branches).filter(|x| *x.1).map(|x| x.0.clone()).collect();
            let worktrees: Vec<PathBuf> = d.c.worktrees.iter().zip(&d.worktrees).filter(|x| *x.1).map(|x| x.0.0.clone()).collect();
            self.job("Tidying…", move || {
                let errors = apply_cleanup(&d.repo, &branches, &worktrees);
                Msg::Updated(vec![status(&d.repo)], errors, format!("Tidied {}.", file_name(&d.repo)))
            });
        } else if no || modal.should_close() {
            self.tidying = None;
        }
    }

    fn restore_dialog(&mut self, ctx: &egui::Context) {
        let Some(d) = &mut self.restoring else { return };
        let mut chosen = None;
        let modal = egui::Modal::new(egui::Id::unique("restore")).show(ctx, |ui| {
            ui.heading("Restore an archived repo");
            if d.files.is_empty() { ui.label(format!("No archives in {}.", self.archive_dir)); }
            egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                egui::Grid::new("archives").num_columns(4).show(ui, |ui| {
                    for (i, (a, dest)) in d.files.iter_mut().enumerate() {
                        ui.label(file_name(&a.path));
                        ui.label(fmt_bytes(a.size));
                        ui.add(egui::TextEdit::singleline(dest).desired_width(320.0)).on_hover_text("Unpacked into this folder");
                        if ui.button("Restore").clicked() { chosen = Some(i); }
                        ui.end_row();
                    }
                });
            });
            ui.button("Close").clicked()
        });
        if let Some(i) = chosen {
            let (a, dest) = d.files[i].clone();
            self.restoring = None;
            self.job("Restoring…", move || Msg::Restored(restore(&a.path, Path::new(&dest))));
        } else if modal.inner || modal.should_close() {
            self.restoring = None;
        }
    }

    fn archive_dialog(&mut self, ctx: &egui::Context) {
        let Some(repo) = self.archiving.clone() else { return };
        let Some(r) = self.repos.iter().find(|r| r.path == repo) else { self.archiving = None; return };
        let name = r.name();
        let target = PathBuf::from(&self.archive_dir).join(format!("{name}-<date>.tar.gz"));
        let modal = egui::Modal::new(egui::Id::unique("archive")).show(ctx, |ui| {
            ui.heading(format!("Archive {name}?"));
            ui.label(format!("1. Packs the repo with its history, but without build folders, into\n    {}", target.display()));
            ui.label("2. Checks that every tracked file and the git history are in the archive.");
            ui.label(format!("3. Moves the repo folder, including {} of build output, to the trash.", fmt_bytes(r.junk_bytes())));
            ui.weak("Everything in this repo is on a remote. Restore later with Restore… or tar -xzf <archive>.");
            ui.horizontal(|ui| (ui.button("Archive").clicked(), ui.button("Cancel").clicked())).inner
        });
        let (yes, no) = modal.inner;
        if yes {
            self.archiving = None;
            let dir = PathBuf::from(&self.archive_dir);
            let last_check = r.remote_health.clone();
            self.job("Archiving…", move || Msg::Archived(repo.clone(), archive(&repo, &dir, &last_check)));
        } else if no || modal.should_close() {
            self.archiving = None;
        }
    }
}
