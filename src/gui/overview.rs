//! "Disk overview" window: which repos hold the build output, and how the total changed over time.

use eframe::egui::text::{LayoutJob, TextWrapping};
use eframe::egui::{self, Align2, Color32, CornerRadius, Rect, Sense, Stroke, TextStyle, Ui, pos2, vec2};
use loose_ends::{Repo, fmt_bytes, group_key};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const TOP: usize = 15;
const MAX_HISTORY: usize = 365;
const DAY: i64 = 86_400;

/// Totals after one completed scan.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Snapshot {
    pub at: i64,
    pub junk: u64,
    pub only_here: u64,
    pub repos: usize,
    /// The folders that scan covered: totals of different folders don't belong on one line.
    #[serde(default)]
    pub roots: Vec<PathBuf>,
}

/// A repo plus its worktrees.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Group {
    pub path: PathBuf,
    pub junk: u64,
    pub only_here: u64,
    pub members: usize,
}

fn only_here(r: &Repo) -> u64 {
    r.local_files.iter().map(|f| f.size).sum()
}

/// The `n` groups with the most build output, largest first. Ties stay in path order, so bars don't swap between frames.
pub(crate) fn top_groups(repos: &[Repo], n: usize) -> Vec<Group> {
    let mut by: BTreeMap<&Path, Group> = BTreeMap::new();
    for r in repos {
        let key = group_key(r).0;
        let g = by.entry(key).or_insert_with(|| Group { path: key.to_path_buf(), ..Default::default() });
        g.junk += r.junk_bytes();
        g.only_here += only_here(r);
        g.members += 1;
    }
    let mut v: Vec<Group> = by.into_values().filter(|g| g.junk > 0).collect();
    v.sort_by_key(|g| std::cmp::Reverse(g.junk));
    v.truncate(n);
    v
}

pub(crate) fn snapshot(repos: &[Repo], roots: &[PathBuf], at: i64) -> Snapshot {
    Snapshot { at, junk: repos.iter().map(Repo::junk_bytes).sum(), only_here: repos.iter().map(only_here).sum(), repos: repos.len(), roots: roots.to_vec() }
}

/// At most one point per hour for the same folders (a newer scan replaces it, as does one after the clock went back), and at most `MAX_HISTORY` points.
/// The newest scan always ends up last, so `h.last()` is the last scan.
pub(crate) fn push_history(h: &mut Vec<Snapshot>, s: Snapshot) {
    // shortcut: after the clock went back the replaced point can sit before older ones and the line runs backwards, sort or drop future points if users report it.
    if let Some(i) = h.iter().rposition(|p| p.roots == s.roots).filter(|&i| s.at - h[i].at < 3600) {
        h.remove(i);
    }
    h.push(s);
    if h.len() > MAX_HISTORY {
        h.drain(..h.len() - MAX_HISTORY);
    }
}

/// The points of the same folders as the newest scan, oldest first.
pub(crate) fn latest_series(h: &[Snapshot]) -> Vec<Snapshot> {
    let Some(last) = h.last() else { return vec![] };
    h.iter().filter(|s| s.roots == last.roots).cloned().collect()
}

/// Axis ticks from 0 to at least `max` bytes, at most 5 intervals. Steps are 1, 2 or 5 × 10^k of the largest unit
/// that leaves `max` at 10 or more, so every label is a whole number in one unit (fmt_bytes would round 1500 MB to "1.5 GB").
pub(crate) fn byte_ticks(max: u64) -> Vec<(u64, String)> {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let i = (1..UNITS.len()).rev().find(|&i| max >= 10 << (10 * i)).unwrap_or(0);
    let unit = 1u64 << (10 * i);
    let m = max.div_ceil(unit).max(1);
    let step = (0..).map(|k| 10u64.pow(k)).flat_map(|p| [p, 2 * p, 5 * p]).find(|s| m.div_ceil(*s) <= 5).unwrap_or(1);
    (0..=m.div_ceil(step)).map(|k| (k * step * unit, format!("{} {}", k * step, UNITS[i]))).collect()
}

/// Time-axis ticks for samples from `t0` to `t1`: back from `t1` in whole-day steps, at most 5 intervals.
pub(crate) fn day_ticks(t0: i64, t1: i64) -> Vec<i64> {
    let days = (t1 - t0).max(0) / DAY;
    let step = [1, 2, 7, 14, 30, 60, 91, 182, 365].into_iter().find(|s| days / s <= 5).unwrap_or(365 * (days / (5 * 365) + 1));
    (0..=days / step).map(|k| t1 - k * step * DAY).collect()
}

// shortcut: the time axis and hover show ages relative to now, not dates (the lib's date helper is private), show dates once the lib exposes one.
fn ago(secs: i64) -> String {
    let s = secs.max(0);
    if s < 3600 { format!("{} min ago", s / 60) } else if s < 2 * DAY { format!("{} h ago", s / 3600) } else { format!("{} d ago", s / DAY) }
}

/// "12.3 GB (13,212,312,312 bytes)": the rounded size plus the exact count.
fn exact(b: u64) -> String {
    if b < 1024 { return fmt_bytes(b); }
    let digits = b.to_string();
    let groups: Vec<&str> = digits.as_bytes().rchunks(3).rev().map(|c| std::str::from_utf8(c).unwrap_or("")).collect();
    format!("{} ({} bytes)", fmt_bytes(b), groups.join(","))
}

/// Primary series: the theme's accent, which has enough contrast on the window in both themes.
fn accent(ui: &Ui) -> Color32 {
    ui.visuals().hyperlink_color
}

/// One horizontal bar per group, name on the left, size at the tip and the "only here" size after it as a weaker figure.
pub(crate) fn bar_chart(ui: &mut Ui, groups: &[Group]) {
    let Some(first) = groups.first() else {
        ui.label("No build output in the last scan.");
        return;
    };
    let (color, text, weak, grid) = (accent(ui), ui.visuals().text_color(), ui.visuals().weak_text_color(), ui.visuals().widgets.noninteractive.bg_stroke.color);
    let (body, small) = (TextStyle::Body.resolve(ui.style()), TextStyle::Small.resolve(ui.style()));
    let row_h = 24.0;
    let (resp, painter) = ui.allocate_painter(vec2(ui.available_width(), row_h * groups.len() as f32), Sense::hover());
    let rect = resp.rect;
    let name_w = (rect.width() * 0.25).clamp(80.0, 200.0);
    let x0 = rect.left() + name_w + 8.0;
    // Leaves room after the longest bar for its size and the "only here" figure.
    let bar_max = (rect.right() - x0 - 200.0).max(20.0);
    let hovered = resp.hover_pos().map(|p| ((p.y - rect.top()) / row_h) as usize).filter(|i| *i < groups.len());
    painter.vline(x0, rect.y_range(), Stroke::new(1.0, grid));
    for (i, g) in groups.iter().enumerate() {
        let y = rect.top() + row_h * (i as f32 + 0.5);
        if hovered == Some(i) {
            painter.rect_filled(Rect::from_x_y_ranges(rect.x_range(), y - row_h / 2.0..=y + row_h / 2.0), 2.0, ui.visuals().faint_bg_color);
        }
        let mut job = LayoutJob::simple_singleline(crate::file_name(&g.path), body.clone(), text);
        job.wrap = TextWrapping::truncate_at_width(name_w);
        let name = painter.layout_job(job);
        painter.galley(pos2(x0 - 8.0 - name.size().x, y - name.size().y / 2.0), name, text);
        let w = (g.junk as f32 / first.junk as f32 * bar_max).max(2.0);
        let bar = Rect::from_min_size(pos2(x0, y - 7.0), vec2(w, 14.0));
        // Rounded at the data end, square at the baseline.
        painter.rect_filled(bar, CornerRadius { nw: 0, sw: 0, ne: 4, se: 4 }, color);
        let size = painter.text(pos2(bar.right() + 6.0, y), Align2::LEFT_CENTER, fmt_bytes(g.junk), body.clone(), text);
        if g.only_here > 0 {
            painter.text(pos2(size.right() + 8.0, y), Align2::LEFT_CENTER, format!("{} only here", fmt_bytes(g.only_here)), small.clone(), weak);
        }
    }
    if let Some(g) = hovered.map(|i| &groups[i]) {
        let mut tip = format!("{}\nBuild output: {}\nOnly here: {}", g.path.display(), exact(g.junk), exact(g.only_here));
        if g.members > 1 { tip += &format!("\nIncludes {} worktree(s)", g.members - 1); }
        resp.on_hover_text_at_pointer(tip);
    }
}

/// Total build output and total "only here" size per scan, on one byte axis, with a crosshair on hover.
pub(crate) fn line_chart(ui: &mut Ui, h: &[Snapshot], now: i64) {
    let Some(last) = h.last() else {
        ui.label("The history starts with the next completed scan.");
        return;
    };
    let (main, second) = (accent(ui), ui.visuals().weak_text_color());
    let (weak, grid, surface) = (ui.visuals().weak_text_color(), ui.visuals().widgets.noninteractive.bg_stroke.color, ui.visuals().window_fill);
    // "Only here" first, so the build-output line is drawn on top of it.
    let series = [(second, false), (main, true)];
    let value = |s: &Snapshot, junk: bool| if junk { s.junk } else { s.only_here };
    ui.horizontal(|ui| {
        for (color, name, bytes) in [(main, "Build output", last.junk), (second, "Only here", last.only_here)] {
            let (r, _) = ui.allocate_exact_size(vec2(16.0, 8.0), Sense::hover());
            ui.painter().hline(r.x_range(), r.center().y, Stroke::new(2.0, color));
            ui.label(format!("{name}  {}", fmt_bytes(bytes)));
            ui.add_space(12.0);
        }
    });
    if h.len() == 1 { ui.weak("One scan so far. Each later scan adds a point (at most one per hour)."); }

    let small = TextStyle::Small.resolve(ui.style());
    let (resp, painter) = ui.allocate_painter(vec2(ui.available_width(), 200.0), Sense::hover());
    let plot = Rect::from_min_max(resp.rect.min + vec2(72.0, 8.0), resp.rect.max - vec2(8.0, 20.0));
    let ticks = byte_ticks(h.iter().map(|s| s.junk.max(s.only_here)).max().unwrap_or(0));
    let top = ticks.last().map_or(1, |t| t.0).max(1) as f32;
    let (t0, t1) = (h.iter().map(|s| s.at).min().unwrap_or(0), h.iter().map(|s| s.at).max().unwrap_or(0));
    let x = |t: i64| if t1 > t0 { plot.left() + (t - t0) as f32 / (t1 - t0) as f32 * plot.width() } else { plot.center().x };
    let y = |b: u64| plot.bottom() - b as f32 / top * plot.height();
    for (b, label) in &ticks {
        painter.hline(plot.x_range(), y(*b), Stroke::new(1.0, grid));
        painter.text(pos2(plot.left() - 6.0, y(*b)), Align2::RIGHT_CENTER, label, small.clone(), weak);
    }
    for t in day_ticks(t0, t1) {
        // The newest tick sits on the right edge, so its label ends there instead of running out of the chart.
        let anchor = if t == t1 && t1 > t0 { Align2::RIGHT_TOP } else { Align2::CENTER_TOP };
        painter.text(pos2(x(t), plot.bottom() + 4.0), anchor, format!("{} d ago", (now - t).max(0) / DAY), small.clone(), weak);
    }
    for (color, junk) in series {
        let points: Vec<_> = h.iter().map(|s| pos2(x(s.at), y(value(s, junk)))).collect();
        if points.len() > 1 { painter.line(points, Stroke::new(2.0, color)); }
        painter.circle(pos2(x(last.at), y(value(last, junk))), 4.0, color, Stroke::new(2.0, surface));
    }
    if let Some(p) = resp.hover_pos() {
        let t = if t1 > t0 { t0 + ((p.x - plot.left()) / plot.width() * (t1 - t0) as f32) as i64 } else { t0 };
        let Some(s) = h.iter().min_by_key(|s| (s.at - t).abs()) else { return };
        painter.vline(x(s.at), plot.y_range(), Stroke::new(1.0, weak));
        for (color, junk) in series {
            painter.circle(pos2(x(s.at), y(value(s, junk))), 4.0, color, Stroke::new(2.0, surface));
        }
        resp.on_hover_text_at_pointer(format!("{}\nBuild output: {}\nOnly here: {}\n{} repos", ago(now - s.at), exact(s.junk), exact(s.only_here), s.repos));
    }
}

impl crate::App {
    /// Adds the totals of the scan that just finished to the history.
    pub(crate) fn record_overview(&mut self) {
        push_history(&mut self.overview_history, snapshot(&self.repos, &self.overview_roots, self.scanned_at));
    }

    pub(crate) fn overview_window(&mut self, ctx: &egui::Context) {
        let mut open = self.overview_open;
        egui::Window::new("Disk overview").open(&mut open).default_width(760.0).default_height(640.0).vscroll(true).show(ctx, |ui| {
            ui.heading("Largest build output");
            ui.weak(format!("The {TOP} repos with the most, worktrees counted with their repo. Hover a bar for details."));
            bar_chart(ui, &top_groups(&self.repos, TOP));
            ui.add_space(16.0);
            ui.heading("Over time");
            let h = latest_series(&self.overview_history);
            if let Some(s) = h.last().filter(|s| !s.roots.is_empty()) {
                ui.weak(format!("Scans of {}", s.roots.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")));
            }
            line_chart(ui, &h, crate::now());
        });
        self.overview_open = open;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loose_ends::Junk;

    fn repo(path: &str, main: Option<&str>, junk: u64, here: u64) -> Repo {
        Repo {
            path: path.into(),
            main_repo: main.map(PathBuf::from),
            junk: vec![Junk { path: format!("{path}/target").into(), size: junk }],
            local_files: vec![Junk { path: format!("{path}/.env").into(), size: here }],
            ..Default::default()
        }
    }

    fn snap(at: i64) -> Snapshot {
        Snapshot { at, junk: at as u64, only_here: 1, repos: 1, roots: vec!["/code".into()] }
    }

    fn snap_of(root: &str, at: i64) -> Snapshot {
        Snapshot { roots: vec![root.into()], ..snap(at) }
    }

    #[test]
    fn groups_add_worktrees_to_their_repo() {
        let repos = [
            repo("/b", None, 5, 1),
            repo("/a", None, 3, 0),
            repo("/a-wt", Some("/a"), 4, 2),
            repo("/c", None, 7, 0),
            repo("/z", None, 0, 9),
        ];
        let g = top_groups(&repos, 15);
        let got: Vec<(&str, u64, u64, usize)> = g.iter().map(|g| (g.path.to_str().unwrap(), g.junk, g.only_here, g.members)).collect();
        // /a and /c tie at 7 and stay in path order; /z has no build output.
        assert_eq!(got, [("/a", 7, 2, 2), ("/c", 7, 0, 1), ("/b", 5, 1, 1)]);
        assert_eq!(top_groups(&repos, 2).len(), 2);
        let roots = [PathBuf::from("/")];
        assert_eq!(snapshot(&repos, &roots, 9), Snapshot { at: 9, junk: 19, only_here: 12, repos: 5, roots: roots.to_vec() });
        assert_eq!(snapshot(&[], &roots, 9), Snapshot { at: 9, junk: 0, only_here: 0, repos: 0, roots: roots.to_vec() }, "a scan that finds nothing is a zero point");
    }

    #[test]
    fn history_keeps_one_point_per_hour_and_a_year_at_most() {
        let mut h = vec![];
        push_history(&mut h, snap(0));
        push_history(&mut h, snap(3599));
        assert_eq!(h, [snap(3599)], "a scan within the hour replaces the last point");
        push_history(&mut h, snap(3599 + 3600));
        assert_eq!(h.len(), 2, "an hour later it is a new point");
        push_history(&mut h, snap(100));
        assert_eq!(h, [snap(3599), snap(100)], "after the clock went back the history does not grow");
        let mut h: Vec<Snapshot> = (0..MAX_HISTORY as i64).map(|i| snap(i * DAY)).collect();
        push_history(&mut h, snap(400 * DAY));
        assert_eq!((h.len(), &h[0], h.last()), (MAX_HISTORY, &snap(DAY), Some(&snap(400 * DAY))), "the oldest point goes");
    }

    #[test]
    fn history_keeps_different_folders_apart() {
        let mut h = vec![];
        push_history(&mut h, snap_of("/code", 0));
        push_history(&mut h, snap_of("/code/one", 10));
        assert_eq!(h, [snap_of("/code", 0), snap_of("/code/one", 10)], "a scan of other folders does not replace the last point");
        push_history(&mut h, snap_of("/code", 20));
        assert_eq!(h, [snap_of("/code/one", 10), snap_of("/code", 20)], "the same folders within the hour replace their point, which moves to the end");

        let old = Snapshot { roots: vec![], ..snap(5) };
        let h = [old, snap_of("/code", 30), snap_of("/code/one", 40), snap_of("/code", 50)];
        assert_eq!(latest_series(&h), [snap_of("/code", 30), snap_of("/code", 50)], "the line shows only the folders of the newest scan");
        assert_eq!(latest_series(&h[..3]), [snap_of("/code/one", 40)]);
        assert!(latest_series(&[]).is_empty());
    }

    #[test]
    fn ticks_are_round_and_cover_the_maximum() {
        let labels = |max| byte_ticks(max).into_iter().map(|t| t.1).collect::<Vec<_>>();
        assert_eq!(labels(37 << 30), ["0 GB", "10 GB", "20 GB", "30 GB", "40 GB"]);
        assert_eq!(labels(1536 << 20), ["0 MB", "500 MB", "1000 MB", "1500 MB", "2000 MB"]);
        assert_eq!(labels(10 << 30), ["0 GB", "2 GB", "4 GB", "6 GB", "8 GB", "10 GB"]);
        assert_eq!(labels(0), ["0 B", "1 B"]);
        assert_eq!(labels(3), ["0 B", "1 B", "2 B", "3 B"]);
        for max in [1, 999, 12_345_678, 5 << 40, 123 << 40] {
            let t = byte_ticks(max);
            assert!(t.len() <= 6 && t.last().unwrap().0 >= max && t[0].0 == 0, "{max}: {t:?}");
        }

        assert_eq!(day_ticks(100, 100), [100]);
        assert_eq!(day_ticks(0, 6 * DAY), [6 * DAY, 4 * DAY, 2 * DAY, 0]);
        assert_eq!(day_ticks(0, 40 * DAY + 5).len(), 6);
        for span in [0, 1, 3 * DAY, 400 * DAY, 4000 * DAY] {
            let t = day_ticks(1000, 1000 + span);
            assert!(t.len() <= 6 && t.iter().all(|t| (1000..=1000 + span).contains(t)), "{span}: {t:?}");
        }
        assert_eq!(exact(13_212_312_312), "12.3 GB (13,212,312,312 bytes)");
    }

    #[test]
    fn charts_draw_empty_single_and_full_data_without_panicking() {
        let ctx = egui::Context::default();
        let groups = top_groups(&[repo("/a", None, 5 << 30, 1 << 20), repo("/b", None, 1, 0)], TOP);
        let zeros = vec![Snapshot { junk: 0, only_here: 0, repos: 0, ..snap(0) }, Snapshot { junk: 0, only_here: 0, repos: 0, ..snap(DAY) }];
        let histories = [vec![], vec![snap(1000)], zeros, (0..40).map(|i| snap(i * DAY)).collect()];
        let none: &[Group] = &[];
        for h in &histories {
            for g in [&groups[..], none] {
                // Hover needs two frames: the first lays the charts out, the second finds them under the pointer.
                for y in [None, Some(30.0), Some(150.0), Some(250.0)] {
                    for _ in 0..2 {
                        let mut input = egui::RawInput { screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))), ..Default::default() };
                        if let Some(y) = y { input.events.push(egui::Event::PointerMoved(pos2(400.0, y))); }
                        let mut out = ctx.run_ui(input, |ui| {
                            bar_chart(ui, g);
                            line_chart(ui, h, 40 * DAY);
                        });
                        // No renderer takes the font atlas here; epaint's debug check panics on a delta dropped unapplied.
                        out.textures_delta.clear();
                    }
                }
            }
        }
    }
}
