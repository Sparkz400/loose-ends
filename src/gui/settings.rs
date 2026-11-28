//! The Settings dialog: ignored folders, extra build-folder names, per-folder stale thresholds.

use eframe::egui;
use loose_ends::{Config, config, set_config};

/// One editable row per entry, each with a Remove button, and an Add button below.
fn rows(ui: &mut egui::Ui, items: &mut Vec<String>, hint: &str) {
    let mut gone = None;
    for (i, s) in items.iter_mut().enumerate() {
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(s).desired_width(420.0).hint_text(hint));
            if ui.button("Remove").clicked() { gone = Some(i); }
        });
    }
    if let Some(i) = gone { items.remove(i); }
    if ui.button("Add").clicked() { items.push(String::new()); }
}

impl crate::App {
    pub(crate) fn settings_button(&mut self, ui: &mut egui::Ui, idle: bool) {
        let file = Config::path().map_or_else(|| "nowhere: APPDATA or HOME is not set".into(), |p| p.display().to_string());
        // Only when idle: Save rescans, which must not run beside another scan or action.
        if ui.add_enabled(idle, egui::Button::new("Settings…"))
            .on_hover_text(format!("Ignored folders, extra build-folder names and per-folder stale thresholds. Saved in {file}"))
            .clicked() {
            self.settings = Some((config(), vec![]));
        }
        // Short, since toolbar labels don't wrap and a long one would push the status off-screen.
        if let Some(e) = &self.config_error {
            ui.colored_label(ui.visuals().error_fg_color, "Settings file problem").on_hover_text(e);
        }
    }

    pub(crate) fn settings_dialog(&mut self, ctx: &egui::Context) {
        let Some((draft, errors)) = &mut self.settings else { return };
        let modal = egui::Modal::new(egui::Id::unique("settings")).show(ctx, |ui| {
            ui.heading("Settings");
            if let Some(e) = &self.config_error {
                ui.colored_label(ui.visuals().error_fg_color, format!("{e}\nSave replaces that file."));
            }
            egui::ScrollArea::vertical().max_height(480.0).show(ui, |ui| {
                ui.strong("Ignored folders");
                ui.weak("Never scanned. A full path skips that folder and everything below it; a plain name skips every folder with that name.");
                rows(ui, &mut draft.ignore, "full path or folder name");
                ui.separator();
                ui.strong("Extra build-folder names");
                ui.weak("Counted as build output like target or node_modules: offered for cleaning only where git ignores the whole folder.");
                rows(ui, &mut draft.extra_junk, "folder name, e.g. out");
                ui.separator();
                ui.strong("Stale thresholds per folder");
                ui.weak("Repos below the folder are stale after this many days instead of the main setting. The longest matching path wins.");
                let mut gone = None;
                for (i, (p, d)) in draft.stale_overrides.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(p).desired_width(320.0).hint_text("full path"));
                        ui.add(egui::DragValue::new(d).range(1..=3650).suffix(" days"));
                        if ui.button("Remove").clicked() { gone = Some(i); }
                    });
                }
                if let Some(i) = gone { draft.stale_overrides.remove(i); }
                if ui.button("Add").clicked() { draft.stale_overrides.push((String::new(), 30)); }
            });
            for w in draft.warnings() { ui.colored_label(ui.visuals().warn_fg_color, w); }
            for e in errors.iter() { ui.colored_label(ui.visuals().error_fg_color, e); }
            ui.horizontal(|ui| (ui.button("Save").clicked(), ui.button("Cancel").clicked())).inner
        });
        let (save, cancel) = modal.inner;
        if save {
            *errors = draft.validate();
            if !errors.is_empty() { return; }
            let c = std::mem::take(draft);
            self.settings = None;
            self.config_error = c.save().err().map(|e| format!("Settings apply now but were not saved: {e}"));
            set_config(c);
            // Old rows were read with the old settings; a scan that reuses rows must not keep them.
            self.repos.clear();
            self.start_scan();
        } else if cancel || modal.should_close() {
            self.settings = None;
        }
    }
}
