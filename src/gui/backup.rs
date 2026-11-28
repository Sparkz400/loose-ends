//! Back up local files: the dialog, and the weekly backup task (Windows: Task Scheduler; Linux: a crontab line).

use crate::{App, Msg};
use eframe::egui;
use loose_ends::{BACKUP_TASK, BACKUP_WARNING, backup_cron_line, backup_local_files, fmt_bytes, quiet, windows_backup_args};
use std::path::{Path, PathBuf};

pub(crate) struct BackupDialog {
    /// Repos with local files: (path, label, ticked).
    repos: Vec<(PathBuf, String, bool)>,
    weekly: bool,
    note: String,
}

fn backup_task_exists() -> bool {
    cfg!(windows) && quiet("schtasks").args(["/Query", "/TN", BACKUP_TASK]).output().is_ok_and(|o| o.status.success())
}

fn set_backup_task(on: bool, dir: &Path, roots: &[PathBuf]) -> Result<(), String> {
    let args = if on {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        windows_backup_args(&exe, dir, roots)?
    } else {
        ["/Delete", "/F", "/TN", BACKUP_TASK].map(String::from).to_vec()
    };
    let o = quiet("schtasks").args(&args).output().map_err(|e| e.to_string())?;
    if o.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&o.stderr).trim().to_string()) }
}

/// The task runs in another folder, so it needs absolute paths.
fn abs(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

impl App {
    /// The dialog lists every repo with local files; with `only`, just that one starts ticked.
    pub(crate) fn open_backup(&mut self, only: Option<&Path>) {
        let repos = self.repos.iter().filter(|r| !r.local_files.is_empty()).map(|r| {
            let size: u64 = r.local_files.iter().map(|f| f.size).sum();
            (r.path.clone(), format!("{}   {} item(s), {}", r.name(), r.local_files.len(), fmt_bytes(size)), only.is_none_or(|o| o == r.path))
        }).collect();
        self.backing_up = Some(BackupDialog { repos, weekly: backup_task_exists(), note: String::new() });
    }

    pub(crate) fn backup_dialog(&mut self, ctx: &egui::Context) {
        if let Some(p) = self.backup_row.take() { self.open_backup(Some(&p)); }
        let roots: Vec<PathBuf> = self.root_paths().iter().map(|r| abs(r)).collect();
        let Some(d) = &mut self.backing_up else { return };
        let modal = egui::Modal::new(egui::Id::unique("backup")).show(ctx, |ui| {
            ui.heading("Back up files that exist only on this disk");
            ui.label("Ignored files and folders that are not build output (.env, local databases, notes): no remote has them.\n\
Packs them into one .tar.gz, without build output, then reads it back to check it.");
            ui.colored_label(ui.visuals().warn_fg_color, BACKUP_WARNING);
            ui.horizontal(|ui| {
                ui.label("Backup folder:");
                ui.add(egui::TextEdit::singleline(&mut self.backup_dir).desired_width(420.0));
            });
            if d.repos.is_empty() { ui.label("No repo has files that exist only here."); }
            egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                for (p, label, on) in &mut d.repos {
                    ui.checkbox(on, label.as_str()).on_hover_text(p.display().to_string());
                }
            });
            ui.separator();
            let dir = abs(Path::new(&self.backup_dir));
            ui.horizontal(|ui| {
                ui.label("Weekly backup (Mondays 10:05) of every repo below the scanned folders, not just the ticked ones:");
                if cfg!(windows) {
                    let (label, on) = if d.weekly { ("Turn off", false) } else { ("Turn on", true) };
                    if ui.button(label).on_hover_text("Adds or removes a task in Windows Task Scheduler").clicked() {
                        d.note = match set_backup_task(on, &dir, &roots) {
                            Ok(()) => { d.weekly = on; format!("Weekly backup turned {}.", if on { "on" } else { "off" }) }
                            Err(e) => format!("Weekly backup: {e}"),
                        };
                    }
                } else {
                    let config_home = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
                    let mut line = backup_cron_line(&std::env::current_exe().unwrap_or_default(), &dir, &roots, config_home.as_deref());
                    ui.label("add to `crontab -e`:");
                    ui.add(egui::TextEdit::singleline(&mut line).desired_width(400.0));
                }
            });
            ui.weak("Problems of the weekly run are written to last-backup-error.txt in the backup folder.");
            if d.weekly { ui.weak("The weekly backup is on; turn it off and on again to apply a new folder."); }
            if !d.note.is_empty() { ui.label(&d.note); }
            let n = d.repos.iter().filter(|r| r.2).count();
            ui.horizontal(|ui| (
                ui.add_enabled(n > 0 && self.busy.is_none(), egui::Button::new(format!("Back up now ({n} repo(s))"))).clicked(),
                ui.button("Close").clicked(),
            )).inner
        });
        let (go, close) = modal.inner;
        if go {
            let d = self.backing_up.take().unwrap();
            let repos: Vec<PathBuf> = d.repos.into_iter().filter(|r| r.2).map(|r| r.0).collect();
            let dir = PathBuf::from(&self.backup_dir);
            self.job("Backing up local files…", move || Msg::BackedUp(backup_local_files(&repos, &dir)));
        } else if close || modal.should_close() {
            self.backing_up = None;
        }
    }
}
