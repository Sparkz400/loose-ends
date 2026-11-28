// The window app. Windows gets no console; the table version is the `loose-ends-cli` binary.
#![cfg_attr(windows, windows_subsystem = "windows")]

use eframe::egui;
use loose_ends::{Branch, DEPS_WARNING, Repo, archive, archive_blocker, clean, fmt_bytes, group_key, outdated, push, quiet, rebuild_hint, scan, status};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{SystemTime, UNIX_EPOCH};

fn main() -> eframe::Result {
    // `loose-ends [--remind GB] [PATHS...]`; --remind is what the weekly task runs.
    let mut remind = None;
    let mut roots = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--remind" {
            remind = args.next().and_then(|g| g.parse::<u64>().ok());
        } else if !a.starts_with('-') {
            // Other options (e.g. an old `--list`) are ignored rather than scanned as a folder; the table is loose-ends-cli.
            roots.push(PathBuf::from(a));
        }
    }
    if let Some(gb) = remind {
        let total: u64 = scan(&roots).iter().map(Repo::junk_bytes).sum();
        if total < gb << 30 {
            return Ok(()); // below the threshold: stay quiet
        }
        remind = Some(total);
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1150.0, 720.0]).with_app_id("loose-ends"),
        ..Default::default()
    };
    eframe::run_native("loose-ends", options, Box::new(move |cc| Ok(Box::new(App::new(cc, roots, remind)))))
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn open_folder(p: &Path) {
    let cmd = if cfg!(windows) { "explorer" } else { "xdg-open" };
    let _ = std::process::Command::new(cmd).arg(p).spawn();
}

enum Msg {
    Scanned(Vec<Repo>),
    Cleaned(Vec<(Repo, Result<(), String>)>),
    Branches(PathBuf, Result<(Vec<Branch>, Option<String>), String>),
    Pushed(Repo, Vec<String>),
    Outdated(PathBuf, String),
    Archived(PathBuf, Result<PathBuf, String>),
}

#[derive(PartialEq, Clone, Copy, serde::Serialize, serde::Deserialize)]
enum Sort { Junk, Idle, Name }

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

struct App {
    roots: String,
    repos: Vec<Repo>,
    scanned_at: i64,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    busy: Option<String>,
    only_unfinished: bool,
    only_junk: bool,
    only_clones: bool,
    stale_days: i64,
    sort: Sort,
    cleaning: Vec<CleanItem>,
    pushing: Option<PushDialog>,
    deps: HashMap<PathBuf, String>,
    status: String,
    remind_total: Option<u64>,
    remind_gb: u32,
    reminder_on: bool,
    archive_dir: String,
    archiving: Option<PathBuf>,
}

const SEP: &str = if cfg!(windows) { ";" } else { ":" };

impl App {
    fn new(cc: &eframe::CreationContext, roots: Vec<PathBuf>, remind_total: Option<u64>) -> Self {
        let get = |k: &str| cc.storage.and_then(|s| eframe::get_value::<String>(s, k));
        let saved_roots = get("roots").unwrap_or_else(|| {
            std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap_or_else(|_| ".".into())
        });
        let roots = if roots.is_empty() { saved_roots } else { roots.iter().map(|r| r.display().to_string()).collect::<Vec<_>>().join(SEP) };
        let storage = cc.storage;
        let (tx, rx) = channel();
        let mut app = App {
            repos: storage.and_then(|s| eframe::get_value(s, "cache")).unwrap_or_default(),
            scanned_at: storage.and_then(|s| eframe::get_value(s, "scanned_at")).unwrap_or(0),
            stale_days: storage.and_then(|s| eframe::get_value(s, "stale_days")).unwrap_or(30),
            sort: storage.and_then(|s| eframe::get_value(s, "sort")).unwrap_or(Sort::Junk),
            remind_gb: storage.and_then(|s| eframe::get_value(s, "remind_gb")).unwrap_or(20),
            archive_dir: get("archive_dir").unwrap_or_else(|| {
                let home = std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap_or_else(|_| ".".into());
                PathBuf::from(home).join("loose-ends-archive").display().to_string()
            }),
            only_clones: false, archiving: None,
            roots, tx, rx, busy: None, only_unfinished: false, only_junk: false,
            cleaning: vec![], pushing: None, deps: HashMap::new(), status: String::new(),
            remind_total, reminder_on: reminder_exists(),
        };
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
        self.job("Scanning…", move || Msg::Scanned(scan(&roots)));
    }

    fn replace(&mut self, fresh: Repo) {
        if let Some(r) = self.repos.iter_mut().find(|r| r.path == fresh.path) {
            *r = fresh;
        }
        // Same rule as scan(): a worktree's shared stashes and unpushed commits show on its main repo's row.
        loose_ends::link(&mut self.repos);
    }

    fn receive(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            self.busy = None;
            match msg {
                Msg::Scanned(repos) => {
                    self.status = format!("{} repos", repos.len());
                    self.repos = repos;
                    self.scanned_at = now();
                }
                Msg::Cleaned(results) => {
                    let errors: Vec<String> = results.iter()
                        .filter_map(|(r, res)| res.as_ref().err().map(|e| format!("{}: {e}", r.name()))).collect();
                    for (r, _) in results { self.replace(r); }
                    self.status = if errors.is_empty() { "Done. The folders are in the trash.".into() } else { errors.join("  |  ") };
                }
                Msg::Branches(repo, Ok((bs, default_remote))) => {
                    // New branches start unticked: publishing a branch is a bigger step than updating one.
                    let branches = bs.into_iter().map(|b| { let on = b.pushable() && b.upstream.is_some(); (b, on) }).collect();
                    self.pushing = Some(PushDialog { repo, branches, default_remote });
                }
                Msg::Branches(_, Err(e)) => self.status = e,
                Msg::Pushed(repo, errors) => {
                    self.status = if errors.is_empty() { format!("Pushed {}.", repo.name()) } else { errors.join("  |  ") };
                    self.replace(repo);
                }
                Msg::Outdated(repo, text) => { self.deps.insert(repo, text); }
                Msg::Archived(repo, Ok(out)) => {
                    self.repos.retain(|r| r.path != repo);
                    loose_ends::link(&mut self.repos);
                    self.status = format!("Archived to {}. The repo folder is in the trash.", out.display());
                }
                Msg::Archived(_, Err(e)) => self.status = e,
            }
        }
    }

    fn confirm_clean(&mut self, repos: Vec<PathBuf>) {
        self.cleaning = self.repos.iter().filter(|r| repos.contains(&r.path)).map(|r| CleanItem {
            repo: r.path.clone(),
            folders: r.junk.iter().map(|j| (j.path.clone(), j.size, true)).collect(),
        }).collect();
    }

    fn sorted(&self) -> Vec<&Repo> {
        let mut shown: Vec<&Repo> = self.repos.iter()
            .filter(|r| (!self.only_unfinished || r.unfinished()) && (!self.only_junk || r.junk_bytes() > 0) && (!self.only_clones || !r.clones.is_empty()))
            .collect();
        // Rank groups (a repo plus its worktrees) by their combined value, keep worktrees under their repo.
        let mut group_junk: HashMap<&Path, u64> = HashMap::new();
        let mut group_last: HashMap<&Path, i64> = HashMap::new();
        for r in &self.repos {
            let g = group_key(r).0;
            *group_junk.entry(g).or_default() += r.junk_bytes();
            let l = group_last.entry(g).or_insert(i64::MIN);
            *l = (*l).max(r.last_commit.unwrap_or(i64::MIN));
        }
        let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        shown.sort_by(|a, b| {
            let (ga, gb) = (group_key(a).0, group_key(b).0);
            let primary = match self.sort {
                Sort::Junk => group_junk[gb].cmp(&group_junk[ga]),
                Sort::Idle => group_last[ga].cmp(&group_last[gb]),
                Sort::Name => name(ga).cmp(&name(gb)),
            };
            primary.then(ga.cmp(gb)).then(group_key(a).1.cmp(&group_key(b).1)).then(a.name().cmp(&b.name()))
        });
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

impl eframe::App for App {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, "roots", &self.roots);
        eframe::set_value(storage, "cache", &self.repos);
        eframe::set_value(storage, "scanned_at", &self.scanned_at);
        eframe::set_value(storage, "stale_days", &self.stale_days);
        eframe::set_value(storage, "sort", &self.sort);
        eframe::set_value(storage, "remind_gb", &self.remind_gb);
        eframe::set_value(storage, "archive_dir", &self.archive_dir);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.receive();
        let busy = self.busy.is_some();
        if busy {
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
            ui.horizontal(|ui| {
                ui.label("Folders:");
                ui.add(egui::TextEdit::singleline(&mut self.roots).desired_width(420.0))
                    .on_hover_text(format!("Separate several folders with {SEP}"));
                if ui.add_enabled(!busy, egui::Button::new("Scan")).clicked() {
                    self.start_scan();
                }
                if let Some(b) = &self.busy {
                    ui.spinner();
                    ui.label(b);
                }
                if self.busy.as_deref() == Some("Scanning…") && self.scanned_at > 0 && !self.repos.is_empty() {
                    ui.weak(format!("(showing results from {} min ago)", (now() - self.scanned_at) / 60));
                } else {
                    ui.label(&self.status);
                }
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.only_unfinished, "Only unfinished");
                ui.checkbox(&mut self.only_junk, "Only with junk");
                ui.checkbox(&mut self.only_clones, "Only duplicate clones");
                ui.separator();
                ui.label("Sort:");
                ui.radio_value(&mut self.sort, Sort::Junk, "junk size");
                ui.radio_value(&mut self.sort, Sort::Idle, "oldest commit");
                ui.radio_value(&mut self.sort, Sort::Name, "name");
                ui.separator();
                ui.label("Stale after");
                ui.add(egui::DragValue::new(&mut self.stale_days).range(1..=3650).suffix(" days"));
                let stale: Vec<&Repo> = self.repos.iter().filter(|r| r.stale(self.stale_days) && r.junk_bytes() > 0).collect();
                let size: u64 = stale.iter().map(|r| r.junk_bytes()).sum();
                let label = format!("Clean all stale ({} repos, {})", stale.len(), fmt_bytes(size));
                let paths: Vec<PathBuf> = stale.iter().map(|r| r.path.clone()).collect();
                if ui.add_enabled(!busy && !paths.is_empty(), egui::Button::new(label)).clicked() {
                    self.confirm_clean(paths);
                }
            });
            ui.separator();

            let mut clicked_clean = None;
            let mut clicked_push = None;
            let mut clicked_deps = None;
            let mut clicked_archive = None;
            let shown = self.sorted();
            egui::ScrollArea::vertical().max_height(ui.available_height() - 40.0).show(ui, |ui| {
                egui::Grid::new("repos").striped(true).num_columns(7).show(ui, |ui| {
                    for h in ["Repo", "Branch", "State", "Junk", "Last commit", "Dependencies", ""] {
                        ui.strong(h);
                    }
                    ui.end_row();
                    for r in &shown {
                        let label = if r.main_repo.is_some() { format!("   └ {}", r.name()) } else { r.name() };
                        let hover = match &r.main_repo {
                            Some(m) => format!("{}\nWorktree of {}", r.path.display(), m.display()),
                            None => r.path.display().to_string(),
                        };
                        ui.label(label).on_hover_text(hover);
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
                        let junk = ui.label(fmt_bytes(r.junk_bytes()));
                        if !r.junk.is_empty() {
                            let list = r.junk.iter()
                                .map(|j| format!("{}  {}  — {}", j.path.strip_prefix(&r.path).unwrap_or(&j.path).display(), fmt_bytes(j.size), rebuild_hint(&j.path)))
                                .collect::<Vec<_>>().join("\n");
                            junk.on_hover_text(list);
                        }
                        ui.label(r.idle_text());
                        match self.deps.get(&r.path) {
                            Some(t) => { ui.label(t.lines().next().unwrap_or("")).on_hover_text(t); }
                            None => {
                                if ui.add_enabled(!busy, egui::Button::new("Check").small())
                                    .on_hover_text(format!("Looks for newer Cargo, npm and .NET packages in this repo and its subfolders. {DEPS_WARNING}"))
                                    .clicked() { clicked_deps = Some(r.path.clone()); }
                            }
                        }
                        ui.horizontal(|ui| {
                            if ui.button("Open").clicked() {
                                open_folder(&r.path);
                            }
                            let can = !busy && !r.dirty() && r.error.is_none() && !r.junk.is_empty();
                            let why = if r.dirty() { "Commit, stash or remove changed and untracked files first" } else { "Choose build folders to move to the trash" };
                            if ui.add_enabled(can, egui::Button::new("Clean…")).on_hover_text(why).on_disabled_hover_text(why).clicked() {
                                clicked_clean = Some(r.path.clone());
                            }
                            if (r.unpushed > 0 || r.ahead > 0) && r.remotes > 0
                                && ui.add_enabled(!busy, egui::Button::new("Push…")).on_hover_text("Choose branches to push (never forced)").clicked() {
                                clicked_push = Some(r.path.clone());
                            }
                            if r.main_repo.is_none() {
                                let blocker = archive_blocker(r);
                                let why = blocker.map_or("Pack it into the archive folder, check the archive, then move the repo to the trash".to_string(), |b| format!("Can't archive: {b}"));
                                if ui.add_enabled(!busy && blocker.is_none(), egui::Button::new("Archive…")).on_hover_text(&why).on_disabled_hover_text(&why).clicked() {
                                    clicked_archive = Some(r.path.clone());
                                }
                            }
                        });
                        ui.end_row();
                    }
                });
            });
            if let Some(p) = clicked_clean { self.confirm_clean(vec![p]); }
            if clicked_archive.is_some() { self.archiving = clicked_archive; }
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

            ui.separator();
            ui.horizontal(|ui| {
                ui.label("Archive folder:");
                ui.add(egui::TextEdit::singleline(&mut self.archive_dir).desired_width(420.0));
            });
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
    }
}

impl App {
    fn clean_dialog(&mut self, ctx: &egui::Context) {
        if self.cleaning.is_empty() { return; }
        let modal = egui::Modal::new(egui::Id::unique("clean")).show(ctx, |ui| {
            ui.heading("Move build folders to the trash?");
            ui.label("You can restore them from the trash. The next build of these projects starts from scratch.");
            egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                for item in &mut self.cleaning {
                    ui.strong(item.repo.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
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
            self.job("Moving to trash…", move || Msg::Cleaned(items.iter().map(|(repo, folders)| clean(repo, folders)).collect()));
        } else if no || modal.should_close() {
            self.cleaning.clear();
        }
    }

    fn push_dialog(&mut self, ctx: &egui::Context) {
        let Some(d) = &mut self.pushing else { return };
        let modal = egui::Modal::new(egui::Id::unique("push")).show(ctx, |ui| {
            ui.heading(format!("Push branches of {}?", d.repo.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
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
                Msg::Pushed(status(&d.repo), errors)
            });
        } else if no || modal.should_close() {
            self.pushing = None;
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
            ui.weak("Everything in this repo is on a remote. Restore later with: tar -xzf <archive>");
            ui.horizontal(|ui| (ui.button("Archive").clicked(), ui.button("Cancel").clicked())).inner
        });
        let (yes, no) = modal.inner;
        if yes {
            self.archiving = None;
            let dir = PathBuf::from(&self.archive_dir);
            self.job("Archiving…", move || Msg::Archived(repo.clone(), archive(&repo, &dir)));
        } else if no || modal.should_close() {
            self.archiving = None;
        }
    }
}
