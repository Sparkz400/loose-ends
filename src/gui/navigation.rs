//! Finding rows in the repo table: search, sorting by a column header, and acting on several
//! selected rows at once.

use crate::{App, Msg, Sort};
use eframe::egui;
use loose_ends::{DEPS_WARNING, Repo, group_key, outdated};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Sortable column titles, in table order.
const COLUMNS: [(&str, Sort); 6] = [
    ("Repo", Sort::Name), ("Branch", Sort::Branch), ("State", Sort::State),
    ("Junk", Sort::Junk), ("Only here", Sort::OnlyHere), ("Last commit", Sort::Idle),
];

/// Case-insensitive substring of the repo's name, path, branch or state text. An empty query matches all.
pub(crate) fn matches_search(r: &Repo, query: &str) -> bool {
    let q = query.trim().to_lowercase();
    q.is_empty() || [r.name(), r.path.display().to_string(), r.branch.clone(), r.state()].iter().any(|s| s.to_lowercase().contains(&q))
}

/// The direction of a column's first click: biggest, worst or oldest first, names A to Z.
fn first_desc(col: Sort) -> bool {
    matches!(col, Sort::Junk | Sort::OnlyHere | Sort::State)
}

/// A row's value in a column: a number, then text.
fn key(r: &Repo, col: Sort) -> (i64, String) {
    match col {
        Sort::Name => (0, group_key(r).0.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default()),
        Sort::Branch => (0, r.branch.to_lowercase()),
        Sort::State => (if r.error.is_some() { 2 } else { i64::from(r.unfinished()) }, r.state().to_lowercase()),
        Sort::Junk => (r.junk_bytes() as i64, String::new()),
        Sort::OnlyHere => (r.local_files.iter().map(|f| f.size).sum::<u64>() as i64, String::new()),
        Sort::Idle => (r.last_commit.unwrap_or(i64::MIN), String::new()),
    }
}

/// A group's value from its rows' values: total size, newest commit, worst state, first branch name.
fn fold(col: Sort, a: (i64, String), b: (i64, String)) -> (i64, String) {
    match col {
        Sort::Junk | Sort::OnlyHere => (a.0 + b.0, a.1),
        Sort::Branch => a.min(b),
        Sort::Name | Sort::State | Sort::Idle => a.max(b),
    }
}

/// Sort `rows` (taken from `all`) by a column. Groups, a repo with its worktrees counted over
/// `all`, rank by the group's value; a worktree stays right below its repo in both directions.
pub(crate) fn sort_rows(rows: &mut [&Repo], all: &[Repo], col: Sort, desc: bool) {
    let mut group: HashMap<&Path, (i64, String)> = HashMap::new();
    for r in all {
        let g = group_key(r).0;
        let v = match group.remove(g) { Some(a) => fold(col, a, key(r, col)), None => key(r, col) };
        group.insert(g, v);
    }
    rows.sort_by(|a, b| {
        let (ga, gb) = (group_key(a), group_key(b));
        let by_value = group[ga.0].cmp(&group[gb.0]);
        // Only the value flips; the tie-breaks keep groups whole and the repo above its worktrees.
        let by_value = if desc { by_value.reverse() } else { by_value };
        by_value.then(ga.0.cmp(gb.0)).then(ga.1.cmp(&gb.1)).then(a.name().cmp(&b.name()))
    });
}

/// Header checkbox: select every shown row, or unselect them when all are selected already.
/// Rows hidden by the filters keep their state.
pub(crate) fn toggle_all(selected: &mut HashSet<PathBuf>, shown: &[PathBuf]) {
    if shown.iter().all(|p| selected.contains(p)) {
        for p in shown { selected.remove(p); }
    } else {
        selected.extend(shown.iter().cloned());
    }
}

/// What an action on the selection works on: selected rows that are shown and pass `ok`.
fn targets(shown: &[&Repo], selected: &HashSet<PathBuf>, ok: impl Fn(&Repo) -> bool) -> Vec<PathBuf> {
    shown.iter().filter(|r| selected.contains(&r.path) && ok(r)).map(|r| r.path.clone()).collect()
}

/// Same text as a row's Check button.
// shortcut: copies the formatting of the row's Check button in main.rs; make that button use this once main.rs is not shared by parallel branches.
fn deps_text(p: &Path) -> String {
    let res = outdated(p);
    if res.is_empty() { return "no Cargo, npm or .NET project found".into(); }
    res.into_iter().map(|(eco, r)| format!("{eco}: {}", r.unwrap_or_else(|e| format!("could not check: {e}")))).collect::<Vec<_>>().join("\n")
}

enum Bulk { Clean(Vec<PathBuf>), Fetch(Vec<PathBuf>), Deps(Vec<PathBuf>), Clear }

/// What was clicked in the table this frame, applied once the table is drawn (drawing borrows the rows).
#[derive(Default)]
pub(crate) struct Clicks {
    sort: Option<Sort>,
    row: Option<PathBuf>,
    all: Option<Vec<PathBuf>>,
    bulk: Option<Bulk>,
}

impl App {
    pub(crate) fn sort_desc(&self) -> bool {
        first_desc(self.sort) != self.sort_reversed
    }

    /// The search field in the filter row: Ctrl+F focuses it, Esc or ✕ clears it.
    pub(crate) fn search_box(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        let edit = ui.add(egui::TextEdit::singleline(&mut self.search).hint_text("Search (Ctrl+F)").desired_width(180.0))
            .on_hover_text("Repo name, path, branch or state");
        if ui.input_mut(|i| i.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::F))) {
            edit.request_focus();
        }
        // egui drops the focus on Esc before the field sees the key.
        let esc = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape));
        if esc || (!self.search.is_empty() && ui.small_button("✕").on_hover_text("Clear the search").clicked()) {
            self.search.clear();
        }
        // shortcut: filters and sorts the rows a second time per frame just to count them; pass the count in if big scans make the window slow.
        ui.label(format!("{} of {}", self.sorted().len(), self.repos.len()));
    }

    /// The bar above the table while shown rows are selected. Each action takes the selected,
    /// shown rows that are ready and that its button on a row would allow.
    pub(crate) fn selection_bar(&self, ui: &mut egui::Ui, shown: &[&Repo]) -> Clicks {
        let mut nav = Clicks::default();
        let n = targets(shown, &self.selected, |_| true).len();
        if n == 0 { return nav; }
        let pick = |ok: fn(&Repo) -> bool| targets(shown, &self.selected, |r| self.ready(r) && ok(r));
        let clean = pick(|r| !r.dirty() && r.error.is_none() && !r.junk.is_empty());
        let fetch = pick(|r| r.main_repo.is_none() && r.remotes > 0);
        let deps = pick(|_| true);
        let button = |ui: &mut egui::Ui, label: &str, paths: &[PathBuf], hover: String| {
            ui.add_enabled(!paths.is_empty(), egui::Button::new(label)).on_hover_text(&hover).on_disabled_hover_text(&hover).clicked()
        };
        ui.horizontal(|ui| {
            ui.strong(format!("{n} selected —"));
            if button(ui, "Clean…", &clean, format!("Choose build folders to move to the trash, in the {} selected repo(s) with build output and no changes", clean.len())) {
                nav.bulk = Some(Bulk::Clean(clean));
            }
            if button(ui, "Fetch", &fetch, format!("git fetch --all --prune in the {} selected repo(s) with a remote. Uses the network.", fetch.len())) {
                nav.bulk = Some(Bulk::Fetch(fetch));
            }
            if button(ui, "Check dependencies", &deps, format!("Looks for newer Cargo, npm and .NET packages in {} repo(s), one after the other. {DEPS_WARNING}", deps.len())) {
                nav.bulk = Some(Bulk::Deps(deps));
            }
            if ui.button("Clear selection").clicked() { nav.bulk = Some(Bulk::Clear); }
        });
        nav
    }

    /// First table row: a checkbox for all shown rows, then the titles; a click sorts by that column.
    pub(crate) fn header_row(&self, ui: &mut egui::Ui, shown: &[&Repo], nav: &mut Clicks) {
        let n = targets(shown, &self.selected, |_| true).len();
        let mut all = n > 0 && n == shown.len();
        if ui.add(egui::Checkbox::without_text(&mut all).indeterminate(n > 0 && n < shown.len())).on_hover_text("Select all shown rows").clicked() {
            nav.all = Some(shown.iter().map(|r| r.path.clone()).collect());
        }
        for (title, col) in COLUMNS {
            let text = if col == self.sort { format!("{title} {}", if self.sort_desc() { "▼" } else { "▲" }) } else { title.to_string() };
            if ui.add(egui::Button::new(egui::RichText::new(text).strong()).frame(false)).on_hover_text("Sort by this column; click again to reverse").clicked() {
                nav.sort = Some(col);
            }
        }
        ui.strong("Dependencies");
        ui.strong("");
    }

    pub(crate) fn select_cell(&self, ui: &mut egui::Ui, r: &Repo, nav: &mut Clicks) {
        let mut on = self.selected.contains(&r.path);
        if ui.add(egui::Checkbox::without_text(&mut on)).clicked() { nav.row = Some(r.path.clone()); }
    }

    pub(crate) fn apply_clicks(&mut self, nav: Clicks) {
        if let Some(col) = nav.sort {
            // A new column starts in its usual direction; the same column again reverses it.
            self.sort_reversed = col == self.sort && !self.sort_reversed;
            self.sort = col;
        }
        if let Some(p) = nav.row && !self.selected.remove(&p) { self.selected.insert(p); }
        if let Some(shown) = nav.all { toggle_all(&mut self.selected, &shown); }
        match nav.bulk {
            Some(Bulk::Clean(p)) => self.confirm_clean(p),
            Some(Bulk::Fetch(p)) => self.fetch_rows(p),
            Some(Bulk::Deps(p)) => self.job("Checking dependencies…", move || {
                // One job, one repo after the other: each check runs project tooling and uses the network.
                Msg::DepsChecked(p.into_iter().map(|p| { let t = deps_text(&p); (p, t) }).collect())
            }),
            Some(Bulk::Clear) => self.selected.clear(),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loose_ends::Junk;

    fn repo(path: &str, main: Option<&str>, junk: u64, last: i64) -> Repo {
        let junk = vec![Junk { path: PathBuf::from(path).join("target"), size: junk }];
        Repo { path: path.into(), main_repo: main.map(PathBuf::from), junk, last_commit: Some(last), branch: "main".into(), ..Default::default() }
    }

    #[test]
    fn search_matches_name_path_branch_and_state() {
        let mut r = repo("/code/Alpha", None, 0, 0);
        r.branch = "Feature/Login".into();
        r.changed = 2;
        for q in ["alpha", "CODE/al", "feature/LOGIN", "2 changed", " alpha ", ""] {
            assert!(matches_search(&r, q), "{q:?}");
        }
        assert!(!matches_search(&r, "beta"));
        assert!(!matches_search(&r, "clean"), "state text is '2 changed', not 'clean'");
    }

    fn order(all: &[Repo], col: Sort, desc: bool) -> Vec<String> {
        let mut rows: Vec<&Repo> = all.iter().collect();
        sort_rows(&mut rows, all, col, desc);
        rows.iter().map(|r| r.name()).collect()
    }

    #[test]
    fn sorts_groups_both_ways_with_worktrees_under_their_repo() {
        let all = vec![
            repo("/r/zz-wt", Some("/r/a"), 100, 50),
            repo("/r/c", None, 110, 200),
            repo("/r/a", None, 10, 100),
            repo("/r/b", None, 50, 300),
            repo("/r/a-x", Some("/r/a"), 0, 0),
            // A worktree whose repo is not in the scan is a group of its own, named after that repo.
            repo("/r/d-wt", Some("/r/d"), 0, 400),
        ];
        // Group a holds 110 like c: the tie goes by path in both directions, and the group stays whole.
        assert_eq!(order(&all, Sort::Junk, true), ["a", "a-x", "zz-wt", "c", "b", "d-wt"]);
        assert_eq!(order(&all, Sort::Junk, false), ["d-wt", "b", "a", "a-x", "zz-wt", "c"]);
        // A group's last commit is its newest one (a: 100, not the worktree's 0).
        assert_eq!(order(&all, Sort::Idle, false), ["a", "a-x", "zz-wt", "c", "b", "d-wt"]);
        assert_eq!(order(&all, Sort::Idle, true), ["d-wt", "b", "c", "a", "a-x", "zz-wt"]);
        assert_eq!(order(&all, Sort::Name, false), ["a", "a-x", "zz-wt", "b", "c", "d-wt"]);
        assert_eq!(order(&all, Sort::Name, true), ["d-wt", "c", "b", "a", "a-x", "zz-wt"]);
    }

    #[test]
    fn branch_state_and_only_here_rank_by_the_whole_group() {
        let file = |size| vec![Junk { path: ".env".into(), size }];
        let mut all = vec![repo("/r/p", None, 0, 0), repo("/r/p-wt", Some("/r/p"), 0, 0), repo("/r/q", None, 0, 0)];
        for r in &mut all { r.remotes = 1; }
        // Each time the worktree puts group p ahead of q: first branch name, worst state, total size.
        (all[1].branch, all[2].branch) = ("aaa".into(), "beta".into());
        all[1].error = Some("slow".into());
        all[2].changed = 1;
        (all[0].local_files, all[1].local_files, all[2].local_files) = (file(10), file(100), file(50));
        assert_eq!(order(&all, Sort::Branch, false), ["p", "p-wt", "q"]);
        assert_eq!(order(&all, Sort::Branch, true), ["q", "p", "p-wt"]);
        assert_eq!(order(&all, Sort::State, true), ["p", "p-wt", "q"]);
        assert_eq!(order(&all, Sort::State, false), ["q", "p", "p-wt"]);
        assert_eq!(order(&all, Sort::OnlyHere, true), ["p", "p-wt", "q"]);
        assert_eq!(order(&all, Sort::OnlyHere, false), ["q", "p", "p-wt"]);
    }

    #[test]
    fn select_all_and_actions_cover_shown_rows_only() {
        let (x, y) = (repo("/r/x", None, 1, 0), repo("/r/y", None, 1, 0));
        let hidden = PathBuf::from("/r/hidden");
        let shown = [x.path.clone(), y.path.clone()];
        let mut sel = HashSet::from([hidden.clone(), x.path.clone()]);
        toggle_all(&mut sel, &shown); // partly selected: select all shown
        assert_eq!(sel, HashSet::from([hidden.clone(), x.path.clone(), y.path.clone()]));
        toggle_all(&mut sel, &shown); // all shown selected: unselect them, the hidden row keeps its tick
        assert_eq!(sel, HashSet::from([hidden.clone()]));

        // A selected row that search or a rescan hides is never acted on, nor one its gate refuses.
        sel.insert(x.path.clone());
        sel.insert(y.path.clone());
        assert_eq!(targets(&[&x, &y], &sel, |r| r.path != y.path), std::slice::from_ref(&x.path));
    }

    #[derive(Default)]
    struct Mem(HashMap<String, String>);
    impl eframe::Storage for Mem {
        fn get_string(&self, key: &str) -> Option<String> { self.0.get(key).cloned() }
        fn set_string(&mut self, key: &str, value: String) { self.0.insert(key.into(), value); }
        fn remove_string(&mut self, key: &str) { self.0.remove(key); }
        fn flush(&mut self) {}
    }

    #[test]
    fn old_saved_sort_loads_with_its_old_direction() {
        let mut s = Mem::default();
        // Saves from before column sorting have no "sort_reversed", so these directions apply.
        for (saved, col, desc) in [("Junk", Sort::Junk, true), ("Idle", Sort::Idle, false), ("Name", Sort::Name, false)] {
            s.0.insert("sort".into(), saved.into());
            assert_eq!(eframe::get_value::<Sort>(&s, "sort"), Some(col));
            assert_eq!(first_desc(col), desc);
        }
        eframe::set_value(&mut s, "sort", &Sort::OnlyHere);
        assert_eq!(eframe::get_value::<Sort>(&s, "sort"), Some(Sort::OnlyHere));
    }
}
