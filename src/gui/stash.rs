//! The stash dialog: the repo's stashes on the left, the chosen one as a patch on the right, Apply and Drop….

use crate::{App, Msg, file_name};
use eframe::egui;
use loose_ends::{Stash, apply_stash, drop_stash, main_worktree, stash_patch, stashes, status};
use std::path::{Path, PathBuf};

pub enum StashMsg {
    /// From the row menu, which only holds `&self` and so cannot start a job itself.
    Open(PathBuf),
    /// The stashes, and the main worktree Apply writes into when the row is a linked worktree.
    List(PathBuf, Result<(Vec<Stash>, Option<PathBuf>), String>),
    /// The preview of the stash with this hash.
    Patch(String, Result<String, String>),
}

pub struct StashDialog {
    /// The row it was opened from; for a worktree, the stashes and Apply are its main repo's.
    row: PathBuf,
    main: Option<PathBuf>,
    list: Vec<Stash>,
    chosen: usize,
    patch: String,
    confirm_drop: bool,
}

impl App {
    pub(crate) fn stash_message(&mut self, m: StashMsg) {
        match m {
            StashMsg::Open(row) => self.job("Reading stashes…", move || match stashes(&row).and_then(|l| Ok((l, main_worktree(&row)?))) {
                // The row was out of date: refresh it instead of showing an empty dialog.
                Ok((l, _)) if l.is_empty() => Msg::Updated(vec![status(&row)], vec![], format!("{} has no stashes.", file_name(&row))),
                res => Msg::Stash(StashMsg::List(row, res)),
            }),
            StashMsg::List(row, Ok((list, main))) => {
                self.busy = None;
                self.stash_view = Some(StashDialog { row, main, list, chosen: 0, patch: String::new(), confirm_drop: false });
                self.load_stash_patch();
            }
            StashMsg::List(_, Err(e)) => { self.busy = None; self.status = e; }
            StashMsg::Patch(hash, res) => {
                self.busy = None;
                if let Some(d) = &mut self.stash_view && d.list[d.chosen].hash == hash {
                    d.patch = res.unwrap_or_else(|e| format!("Could not show this stash: {e}"));
                }
            }
        }
    }

    fn load_stash_patch(&mut self) {
        let Some(d) = &self.stash_view else { return };
        let (row, hash) = (d.row.clone(), d.list[d.chosen].hash.clone());
        self.job("Reading stash…", move || { let p = stash_patch(&row, &hash); Msg::Stash(StashMsg::Patch(hash, p)) });
    }

    pub(crate) fn stash_dialog(&mut self, ctx: &egui::Context) {
        let Some(d) = &mut self.stash_view else { return };
        let idle = self.busy.is_none();
        let backups = Path::new(&self.archive_dir).join("stashes");
        let (mut pick, mut apply, mut drop) = (None, false, false);
        let modal = egui::Modal::new(egui::Id::unique("stashes")).show(ctx, |ui| {
            // Each frame: the modal keeps its last size, which may no longer fit a window made smaller.
            ui.set_max_width(ctx.content_rect().width() - 40.0);
            ui.heading(format!("Stashes of {}", file_name(&d.row)));
            if let Some(m) = &d.main {
                ui.weak(format!("Shared with the main repo {}; Apply changes the files there.", m.display()));
            }
            // Each column in its own vertical ui: a scroll area's content takes its parent's layout.
            ui.horizontal_top(|ui| {
                // Else the separator between the columns takes the screen's height and the dialog outgrows the window.
                ui.set_max_height(440.0);
                ui.vertical(|ui| egui::ScrollArea::vertical().id_salt("stash list").max_height(440.0).show(ui, |ui| {
                    ui.set_width(300.0);
                    for (i, s) in d.list.iter().enumerate() {
                        let text = format!("stash@{{{}}}   {}   {} file(s)\n{}", s.index, s.date(), s.files, s.message);
                        if ui.add_enabled(idle, egui::Button::selectable(i == d.chosen, text).wrap()).clicked() && i != d.chosen {
                            pick = Some(i);
                        }
                    }
                }));
                ui.separator();
                // Only the visible lines are laid out, so a long patch stays smooth.
                let lines: Vec<&str> = d.patch.lines().collect();
                let row_height = ui.text_style_height(&egui::TextStyle::Monospace);
                ui.vertical(|ui| egui::ScrollArea::both().id_salt("stash patch").min_scrolled_width((ctx.content_rect().width() - 380.0).clamp(200.0, 620.0)).max_width(720.0).max_height(440.0).auto_shrink(false)
                    .show_rows(ui, row_height, lines.len(), |ui, rows| {
                        for l in &lines[rows] {
                            ui.add(egui::Label::new(egui::RichText::new(*l).monospace()).extend());
                        }
                    }));
            });
            ui.separator();
            let s = &d.list[d.chosen];
            if d.confirm_drop {
                ui.label(format!("Drop stash@{{{}}} ({})?", s.index, s.message));
                ui.label(format!("First the whole patch and the command that brings the stash back are saved in\n    {}", backups.display()));
                ui.horizontal(|ui| {
                    drop = ui.add_enabled(idle, egui::Button::new("Drop")).clicked();
                    if ui.button("Cancel").clicked() { d.confirm_drop = false; }
                });
                false
            } else {
                ui.horizontal(|ui| {
                    apply = ui.add_enabled(idle, egui::Button::new("Apply"))
                        .on_hover_text("git stash apply. Needs a working tree without changed or untracked files, and never overwrites a file git ignores. The stash is kept.").clicked();
                    if ui.add_enabled(idle, egui::Button::new("Drop…")).on_hover_text("Delete the stash, after saving a backup").clicked() {
                        d.confirm_drop = true;
                    }
                    ui.button("Close").clicked()
                }).inner
            }
        });
        let close = modal.inner || modal.should_close();
        if let Some(i) = pick {
            (d.chosen, d.confirm_drop) = (i, false);
            d.patch.clear();
        }
        let (row, s) = (d.row.clone(), d.list[d.chosen].clone());
        if pick.is_some() {
            self.load_stash_patch();
        } else if apply {
            self.stash_view = None;
            self.job("Applying stash…", move || {
                let errors = apply_stash(&row, &s.hash).err().into_iter().collect();
                Msg::Updated(vec![status(&row)], errors, format!("Applied stash@{{{}}}. The stash is kept.", s.index))
            });
        } else if drop {
            self.stash_view = None;
            let dir = PathBuf::from(&self.archive_dir);
            self.job("Dropping stash…", move || match drop_stash(&row, s.index, &s.hash, &dir) {
                Ok(f) => Msg::Updated(vec![status(&row)], vec![], format!("Dropped stash@{{{}}}. Backup: {}", s.index, f.display())),
                Err(e) => Msg::Updated(vec![status(&row)], vec![e], String::new()),
            });
        } else if close {
            self.stash_view = None;
        }
    }
}
