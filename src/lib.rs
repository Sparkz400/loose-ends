use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

mod config;
pub use config::{Config, config, set_config};

// ---- feature modules ----
mod speed;

mod backup;
pub use backup::{BACKUP_TASK, BACKUP_WARNING, Backup, backup_cron_line, backup_local_files, scheduled_backup, windows_backup_args};

mod stash;
pub use stash::{Stash, apply_stash, drop_stash, main_worktree, stash_patch, stashes};

mod remotes;
pub use remotes::{RemoteHealth, carry_remote_health, check_all_remotes};

/// Folder names that count as rebuildable build output. A folder is only offered for
/// cleaning when git also reports it as a whole ignored directory, so a tracked `bin/` is safe.
pub const JUNK: &[&str] = &[
    "target", "node_modules", "Library", "Temp", "obj", "bin", ".venv", "venv",
    "__pycache__", "dist", "build", ".gradle", ".next", ".pytest_cache",
];

/// Inside a folder git ignores as a whole there is no per-subfolder signal, so only names
/// that are build output in every ecosystem are taken there.
const NESTED_JUNK: &[&str] = &["target", "node_modules", "__pycache__", ".venv"];

/// Folders never descended into while looking for repos.
const SKIP: &[&str] = &["AppData", "$RECYCLE.BIN", "System Volume Information", "proc", "sys"];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Junk {
    pub path: PathBuf,
    pub size: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)] // results cached by an older version still load
pub struct Repo {
    pub path: PathBuf,
    /// Normalised URL of `origin` (or the first remote), used to find duplicate clones.
    pub origin: Option<String>,
    /// Other repos in the scan cloned from the same remote.
    pub clones: Vec<PathBuf>,
    pub branch: String,
    pub upstream: Option<String>,
    /// Tracked files with changes.
    pub changed: usize,
    pub untracked: usize,
    /// Of the current branch against its upstream.
    pub ahead: u32,
    pub behind: u32,
    pub stashes: u32,
    /// Commits on any local branch that are on no remote. Repo-wide: worktrees share it.
    pub unpushed: u32,
    pub remotes: u32,
    /// Set for a linked worktree: the repo it belongs to.
    pub main_repo: Option<PathBuf>,
    pub last_commit: Option<i64>,
    pub junk: Vec<Junk>,
    /// Ignored files and folders that are not build output (`.env`, local databases, notes):
    /// git does not back them up, so they exist only on this disk.
    pub local_files: Vec<Junk>,
    pub error: Option<String>,
    /// Hash of what `status` depends on, taken right before it ran (0: unknown). See `fingerprint_with`.
    pub fingerprint: u64,
    /// The last scan kept this row because its fingerprint was unchanged. Not saved.
    #[serde(skip)]
    pub reused: bool,

    /// Result of the last remote check, per remote name. Empty until the user asks (it needs the network).
    pub remote_health: Vec<(String, RemoteHealth)>,
    /// When that check ran, in seconds since 1970.
    pub remotes_checked_at: Option<i64>,
    /// The remotes' names, as `git remote` lists them, so a rescan drops the health of a removed one.
    pub remote_names: Vec<String>,
}

impl Repo {
    pub fn junk_bytes(&self) -> u64 {
        self.junk.iter().map(|j| j.size).sum()
    }
    /// Anything git would lose or show as a change. Untracked files count too, so Clean stays blocked.
    pub fn dirty(&self) -> bool {
        self.changed > 0 || self.untracked > 0
    }
    /// Work that exists only on this machine.
    pub fn local_only(&self) -> bool {
        self.stashes > 0 || (self.unpushed > 0 && self.remotes > 0) || (self.remotes == 0 && self.last_commit.is_some() && self.main_repo.is_none())
            || self.remote_gone()
    }
    pub fn unfinished(&self) -> bool {
        self.dirty() || self.local_only()
    }
    pub fn days_idle(&self) -> Option<i64> {
        self.last_commit.map(|t| (now() - t) / 86_400)
    }
    pub fn stale(&self, days: i64) -> bool {
        self.error.is_none() && !self.unfinished() && self.days_idle().is_some_and(|d| d >= days)
    }
    pub fn name(&self) -> String {
        self.path.file_name().map_or_else(|| self.path.display().to_string(), |n| n.to_string_lossy().into_owned())
    }
    /// Short description such as "3 changed, 2 not pushed, no upstream".
    pub fn state(&self) -> String {
        if let Some(e) = &self.error {
            return format!("error: {}", e.lines().next().unwrap_or(""));
        }
        let mut s = Vec::new();
        if self.changed > 0 { s.push(format!("{} changed", self.changed)); }
        if self.untracked > 0 { s.push(format!("{} untracked", self.untracked)); }
        if self.remotes == 0 && self.main_repo.is_none() && self.last_commit.is_some() {
            s.push("no remote".into());
        } else if self.unpushed > 0 {
            s.push(format!("{} not pushed", self.unpushed));
        }
        if self.behind > 0 { s.push(format!("{} behind", self.behind)); }
        if self.upstream.is_none() && self.last_commit.is_some() && self.remotes > 0 && self.branch != "(detached)" { s.push("no upstream".into()); }
        if self.stashes > 0 { s.push(format!("{} stash", self.stashes)); }
        if !self.clones.is_empty() { s.push(format!("{} other clone(s)", self.clones.len())); }
        s.extend(self.remote_health.iter().filter_map(|(n, h)| h.problem().map(|(what, _)| format!("remote '{n}' {what}"))));

        if s.is_empty() { "clean".into() } else { s.join(", ") }
    }
    pub fn idle_text(&self) -> String {
        self.days_idle().map_or_else(|| "no commits".into(), |d| format!("{d} d ago"))
    }
}

/// What rebuilding a junk folder costs, so the user knows what they trade for the space.
pub fn rebuild_hint(folder: &Path) -> &'static str {
    match folder.file_name().and_then(|n| n.to_str()).unwrap_or("") {
        "Library" | "Temp" => "Unity reimports all assets (slow)",
        "target" => "Rust recompiles everything (slow)",
        "node_modules" => "npm install (medium, needs network)",
        ".venv" | "venv" => "pip install (medium, needs network)",
        "bin" | "obj" => ".NET rebuild (medium)",
        ".gradle" => "Gradle re-downloads and rebuilds (medium)",
        "__pycache__" | ".pytest_cache" => "recreated automatically (fast)",
        _ => "next build recreates it",
    }
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Find every git repo (and linked worktree) below the roots.
pub fn find_repos(roots: &[PathBuf]) -> Vec<PathBuf> {
    find_repos_with(roots, &config())
}

/// [`find_repos`] with the given settings instead of the process-wide ones.
pub fn find_repos_with(roots: &[PathBuf], cfg: &Config) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for r in roots {
        walk(r, 0, cfg, &mut out);
    }
    out.sort();
    out.dedup();
    out
}

/// Folder levels below a scan root that are searched for repos; each level costs stack.
const SEARCH_DEPTH: u32 = 64;

fn walk(dir: &Path, depth: u32, cfg: &Config, out: &mut Vec<PathBuf>) {
    if cfg.ignores(dir) || depth > SEARCH_DEPTH {
        return;
    }
    // `.git` is a folder in normal repos and a file in worktrees and submodules.
    if dir.join(".git").exists() {
        out.push(dir.to_path_buf());
        // shortcut: repos nested inside another repo (non-submodule) are not found; recurse here if that matters.
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        // file_type() does not follow symlinks (or junctions on Windows), so no loops.
        if !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name = e.file_name();
        let name = name.to_string_lossy();
        // Only built-in names prune the search: a name the user added (`app`, `out`) may be a repo or hold some.
        if name.starts_with('.') || SKIP.contains(&name.as_ref()) || JUNK.contains(&name.as_ref()) {
            continue;
        }
        walk(&e.path(), depth + 1, cfg, out);
    }
}

/// For a linked worktree, `.git` is a file `gitdir: <main>/.git/worktrees/<name>`.
fn main_repo_of(path: &Path) -> Option<PathBuf> {
    let s = fs::read_to_string(path.join(".git")).ok()?;
    let gitdir = PathBuf::from(s.trim().strip_prefix("gitdir:")?.trim());
    let worktrees = gitdir.parent()?;
    (worktrees.file_name()? == "worktrees").then(|| worktrees.parent()?.parent().map(Path::to_path_buf))?
}

/// A command that opens no console window on Windows (the GUI has none, so each git call would flash one).
pub fn quiet(program: &str) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000); // CREATE_NO_WINDOW
    c
}

/// Local git calls; a repo slower than this (huge LFS files, network drive) shows as an error row.
const LOCAL_SECS: u64 = 30;
/// Calls that use the network: push, cargo, npm, dotnet.
const NETWORK_SECS: u64 = 300;

/// Run with a time limit, so one pathological repo cannot stall the whole scan.
fn run(cmd: &mut Command, secs: u64) -> Result<(bool, String, String), String> {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let name = cmd.get_program().to_string_lossy().into_owned();
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
        .map_err(|e| format!("{name} not runnable: {e}"))?;
    let reader = |mut p: Box<dyn Read + Send>| std::thread::spawn(move || { let mut b = Vec::new(); let _ = p.read_to_end(&mut b); b });
    let out = reader(Box::new(child.stdout.take().unwrap()));
    let err = reader(Box::new(child.stderr.take().unwrap()));
    let deadline = Instant::now() + Duration::from_secs(secs);
    let ok = loop {
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            break s.success();
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            // The reader threads end when any grandchild (e.g. git-lfs) lets go of the pipes.
            return Err(format!("{name} took longer than {secs} s and was stopped"));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let text = |h: std::thread::JoinHandle<Vec<u8>>| String::from_utf8_lossy(&h.join().unwrap_or_default()).into_owned();
    Ok((ok, text(out), text(err)))
}

fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    git_with_limit(repo, args, LOCAL_SECS)
}

fn git_with_limit(repo: &Path, args: &[&str], secs: u64) -> Result<String, String> {
    let (ok, out, err) = run(quiet("git")
        .arg("-C")
        .arg(repo)
        .arg("--no-optional-locks") // don't take index.lock while the user's IDE has the repo open
        // A repo's own config can name a program for git to run on status; never run it from a scan.
        .args(["-c", "core.fsmonitor=false"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0"), secs)?;
    if ok { Ok(out) } else { Err(err.trim().to_string()) }
}

/// Parsed `git status --porcelain=v2 --branch --show-stash --ignored -z`.
#[derive(Default, Debug)]
pub struct Status {
    pub repo: Repo,
    /// Ignored folders whose name is build output.
    pub junk: Vec<String>,
    /// Other folders ignored as a whole; build output may sit inside.
    pub ignored_dirs: Vec<String>,
    /// Single ignored files, such as `.env`.
    pub ignored_files: Vec<String>,
}

pub fn parse_status(out: &str) -> Status {
    parse_status_with(out, &config())
}

/// [`parse_status`] with the given settings instead of the process-wide ones.
pub fn parse_status_with(out: &str, cfg: &Config) -> Status {
    let mut s = Status::default();
    let r = &mut s.repo;
    let mut tokens = out.split('\0');
    while let Some(t) = tokens.next() {
        if let Some(h) = t.strip_prefix("# branch.head ") {
            r.branch = h.to_string();
        } else if let Some(u) = t.strip_prefix("# branch.upstream ") {
            r.upstream = Some(u.to_string());
        } else if let Some(ab) = t.strip_prefix("# branch.ab ") {
            let mut it = ab.split(' ');
            r.ahead = it.next().and_then(|a| a.trim_start_matches('+').parse().ok()).unwrap_or(0);
            r.behind = it.next().and_then(|b| b.trim_start_matches('-').parse().ok()).unwrap_or(0);
        } else if let Some(n) = t.strip_prefix("# stash ") {
            r.stashes = n.parse().unwrap_or(0);
        } else if let Some(p) = t.strip_prefix("! ") {
            // Only whole ignored directories (trailing '/') can be junk; single ignored files never are.
            if let Some(dir) = p.strip_suffix('/') {
                let last = dir.rsplit('/').next().unwrap_or(dir);
                if cfg.is_junk_name(last) { s.junk.push(dir.to_string()) } else { s.ignored_dirs.push(dir.to_string()) }
            } else {
                s.ignored_files.push(p.to_string());
            }
        } else if t.starts_with("? ") {
            r.untracked += 1;
        } else if t.starts_with("1 ") || t.starts_with("u ") {
            r.changed += 1;
        } else if t.starts_with("2 ") {
            r.changed += 1;
            tokens.next(); // renames carry the original path as an extra token
        }
    }
    s
}

/// Build output inside a folder git ignores as a whole (git reports `sub/`, not `sub/node_modules/`).
/// Stops at nested repos: their tracked files are not covered by our repo's ignore rules.
fn nested_junk(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    if depth == 0 || dir.join(".git").exists() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        if !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let p = e.path();
        if NESTED_JUNK.contains(&e.file_name().to_string_lossy().as_ref()) && !holds_repo(&p) {
            out.push(p);
        } else {
            nested_junk(&p, depth - 1, out);
        }
    }
}

/// `dir` is a repo or worktree, or holds one up to two folders down (`.venv/src/<pkg>`, `node_modules/@scope/<pkg>`).
// shortcut: two levels only, since the scan runs this on every build folder; go deeper if clones turn up further in.
pub(crate) fn holds_repo(dir: &Path) -> bool {
    fn within(dir: &Path, depth: u32) -> bool {
        // Linked children (npm link) are skipped: trashing the folder removes the link, not the repo behind it.
        dir.join(".git").exists() || (depth > 0 && fs::read_dir(dir).is_ok_and(|es| es.flatten().par_bridge()
            .any(|e| e.file_type().is_ok_and(|t| t.is_dir()) && within(&e.path(), depth - 1))))
    }
    within(dir, 2)
}

/// Size on disk of a folder, without following symlinks or junctions (pnpm node_modules use them).
pub fn dir_size(p: &Path) -> u64 {
    size_below(p, 0)
}

/// In parallel near the top. Below 32 levels one folder after another from a list, not by recursion: each level
/// of recursion costs stack, and an unpacked archive can nest thousands deep.
fn size_below(p: &Path, depth: u32) -> u64 {
    let Ok(m) = fs::symlink_metadata(p) else { return 0 };
    if !m.is_dir() {
        return if m.file_type().is_symlink() { 0 } else { m.len() };
    }
    if depth >= 32 {
        let (mut total, mut todo) = (0, vec![p.to_path_buf()]);
        while let Some(dir) = todo.pop() {
            for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
                // symlink_metadata, not the listing's copy, which NTFS updates late: a link or junction is neither
                // followed nor counted.
                let Ok(m) = fs::symlink_metadata(e.path()) else { continue };
                if m.is_dir() { todo.push(e.path()) } else if !m.file_type().is_symlink() { total += m.len() }
            }
        }
        return total;
    }
    fs::read_dir(p).map_or(0, |es| es.flatten().par_bridge().map(|e| size_below(&e.path(), depth + 1)).sum())
}

/// OS and IDE clutter that is not worth listing as "only on this disk".
const NOISE: &[&str] = &[".DS_Store", "Thumbs.db", "desktop.ini", ".vs"];

/// Ignored files, and ignored folders minus any build output inside them, with their sizes.
fn local_files(repo: &Path, files: &[String], dirs: &[String], junk: &[Junk]) -> Vec<Junk> {
    let keep = |rel: &&String| !NOISE.contains(&rel.rsplit('/').next().unwrap_or(rel));
    let mut out: Vec<Junk> = files.iter().filter(keep).map(|rel| {
        let p = repo.join(rel);
        Junk { size: fs::symlink_metadata(&p).map_or(0, |m| m.len()), path: p }
    }).collect();
    out.extend(dirs.par_iter().filter(keep).filter_map(|rel| {
        let p = repo.join(rel);
        let inner: u64 = junk.iter().filter(|j| j.path.starts_with(&p)).map(|j| j.size).sum();
        let size = dir_size(&p).saturating_sub(inner);
        (size > 0).then_some(Junk { path: p, size })
    }).collect::<Vec<_>>());
    out
}

pub fn status(path: &Path) -> Repo {
    let mut r = match git(path, &["status", "--porcelain=v2", "--branch", "--show-stash", "--ignored", "-z"]) {
        Ok(out) => {
            let mut s = parse_status(&out);
            // A build-named folder that is or holds another repo (a clone in `deps/`) may hold the only copy
            // of its commits: list it with the files only on this disk, never clean it or leave it out of an archive.
            let (clones, junk): (Vec<String>, Vec<String>) = std::mem::take(&mut s.junk).into_iter().partition(|rel| holds_repo(&path.join(rel)));
            s.ignored_dirs.extend(clones);
            let mut dirs: Vec<PathBuf> = junk.iter().map(|rel| path.join(rel)).collect();
            for d in &s.ignored_dirs {
                nested_junk(&path.join(d), 3, &mut dirs);
            }
            let mut r = s.repo;
            r.junk = dirs.into_par_iter().map(|p| Junk { size: dir_size(&p), path: p }).collect();
            r.local_files = local_files(path, &s.ignored_files, &s.ignored_dirs, &r.junk);
            r
        }
        Err(e) => Repo { error: Some(e), ..Default::default() },
    };
    r.path = path.to_path_buf();
    r.main_repo = main_repo_of(path);
    (r.last_commit, r.remote_names, r.origin, r.unpushed) = speed::history(path);
    r.remotes = r.remote_names.len() as u32;
    r
}

pub fn scan(roots: &[PathBuf]) -> Vec<Repo> {
    let rows = std::sync::Mutex::new(Vec::new());
    scan_each_cached(roots, &[], |r| rows.lock().unwrap().push(r));
    let mut repos = rows.into_inner().unwrap();
    repos.sort_by(|a, b| a.path.cmp(&b.path));
    link(&mut repos);
    repos
}

/// Like [`scan`], but hands over each repo as soon as it is read, so a slow repo doesn't hold
/// back the others, and may reuse rows of `previous` (the last scan's results) for repos that
/// did not change. Rows from here are for display only: every action re-checks git first.
/// Returns every repo path found. The caller runs [`link`] on its collection.
pub fn scan_each_cached(roots: &[PathBuf], previous: &[Repo], on_repo: impl Fn(Repo) + Sync + Send) -> Vec<PathBuf> {
    let paths = find_repos(roots);
    let cfg = config();
    paths.par_iter().for_each(|p| on_repo(speed::status_cached(p, previous, &paths, &cfg)));
    paths
}

/// Everything that depends on more than one row: worktree groups and duplicate clones.
pub fn link(repos: &mut [Repo]) {
    link_worktrees(repos);
    link_clones(repos);
}

/// `git remote -v` → (remote names, fetch URL of `origin` or else the first remote).
pub fn parse_remotes(out: &str) -> (Vec<String>, Option<String>) {
    let mut names: Vec<(&str, &str)> = Vec::new();
    for l in out.lines() {
        let mut f = l.split_whitespace();
        if let (Some(n), Some(u)) = (f.next(), f.next())
            && !names.iter().any(|x| x.0 == n) { names.push((n, u)) }
    }
    let url = names.iter().find(|x| x.0 == "origin").or(names.first()).map(|x| x.1.to_string());
    (names.iter().map(|x| x.0.to_string()).collect(), url)
}

/// The same remote spelled as https, ssh or scp-style (`git@host:owner/repo.git`) gives the same key.
pub fn normalize_url(u: &str) -> String {
    let mut s = u.trim().replace('\\', "/").to_lowercase();
    let scheme = s.find("://").map(|i| i + 3);
    if let Some(i) = scheme { s = s[i..].to_string(); }
    // Drop "user@" in front of the host.
    if let Some(at) = s.find('@').filter(|&at| !s[..at].contains('/')) { s = s[at + 1..].to_string(); }
    // scp-style host:path; a single letter before ':' is a Windows drive, not a host.
    if scheme.is_none() && let Some(c) = s.find(':').filter(|&c| c > 1 && !s[..c].contains('/')) {
        s.replace_range(c..=c, "/");
    }
    s.trim_end_matches('/').trim_end_matches(".git").trim_end_matches('/').to_string()
}

/// Mark repos (not worktrees) that were cloned from the same remote.
// shortcut: lowercases the whole URL, so two remotes differing only in path case count as one.
pub fn link_clones(repos: &mut [Repo]) {
    let mut by_origin: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for r in repos.iter().filter(|r| r.main_repo.is_none()) {
        if let Some(o) = &r.origin { by_origin.entry(o.clone()).or_default().push(r.path.clone()) }
    }
    for r in repos.iter_mut() {
        r.clones = match (&r.origin, r.main_repo.is_none()) {
            (Some(o), true) => by_origin[o].iter().filter(|p| **p != r.path).cloned().collect(),
            _ => vec![],
        };
    }
}

/// Point each worktree at its main repo's row (git stores the link as an absolute path, the
/// scan may use relative ones), and show the shared stashes and unpushed commits once, on that row.
pub fn link_worktrees(repos: &mut [Repo]) {
    let rows: HashMap<PathBuf, PathBuf> = repos.iter()
        .filter_map(|r| fs::canonicalize(&r.path).ok().map(|c| (c, r.path.clone()))).collect();
    for r in repos.iter_mut() {
        let Some(m) = &r.main_repo else { continue };
        if let Some(row) = fs::canonicalize(m).ok().and_then(|c| rows.get(&c)) {
            r.main_repo = Some(row.clone());
            r.stashes = 0;
            r.unpushed = 0;
        }
    }
}

/// Sort key that keeps each worktree right below its main repo.
pub fn group_key(r: &Repo) -> (&Path, bool) {
    (r.main_repo.as_deref().unwrap_or(&r.path), r.main_repo.is_some())
}

/// Move the chosen junk folders of a repo to the trash. Only folders that a fresh git check
/// still reports as junk are touched, and nothing at all when the repo has changes.
/// Always returns the repo as it is afterwards, so the caller never shows a stale row.
pub fn clean(path: &Path, chosen: &[PathBuf]) -> (Repo, Result<(), String>) {
    let fresh = status(path);
    if let Some(e) = &fresh.error {
        let e = e.clone();
        return (fresh, Err(e));
    }
    if fresh.dirty() {
        return (fresh, Err("repo has uncommitted or untracked files, not cleaning".into()));
    }
    let dirs: Vec<&PathBuf> = fresh.junk.iter().map(|j| &j.path).filter(|p| chosen.contains(p)).collect();
    if dirs.is_empty() {
        return (fresh, Ok(()));
    }
    // On Windows the trash crate refuses (and reports) items too big for the Recycle Bin instead of deleting them.
    match trash::delete_all(&dirs) {
        // Nothing else changed, so skip a second full status (about 1 s per repo on slow machines).
        Ok(()) => {
            let mut after = fresh.clone();
            after.junk.retain(|j| !dirs.contains(&&j.path));
            (after, Ok(()))
        }
        Err(e) => (status(path), Err(format!("some folders were not moved to the trash (too big for the Recycle Bin, or in use): {e}"))),
    }
}

// ---- pushing ----

#[derive(Clone, Debug, Default)]
pub struct Branch {
    pub name: String,
    pub upstream: Option<String>,
    pub remote: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub gone: bool,
    /// Commits on this branch that are on no remote (for branches without upstream).
    pub local_only: u32,
}

impl Branch {
    /// Pushing never forces: diverged or upstream-deleted branches are left to the user.
    pub fn pushable(&self) -> bool {
        if self.gone || self.behind > 0 { return false; }
        if self.upstream.is_some() { self.ahead > 0 } else { self.local_only > 0 }
    }
    pub fn describe(&self) -> String {
        match (&self.upstream, self.gone) {
            (_, true) => "upstream was deleted, skipped".into(),
            (Some(u), _) if self.behind > 0 => format!("{} ahead, {} behind {u}: pull first, skipped", self.ahead, self.behind),
            (Some(u), _) => format!("{} commit(s) to {u}", self.ahead),
            (None, _) => format!("{} commit(s), new branch on the remote", self.local_only),
        }
    }
}

/// Parse `for-each-ref --format=%(refname:short)%09%(upstream:short)%09%(upstream:remotename)%09%(upstream:track)`.
pub fn parse_branches(out: &str) -> Vec<Branch> {
    out.lines().filter(|l| !l.is_empty()).map(|l| {
        let mut f = l.split('\t');
        let mut b = Branch { name: f.next().unwrap_or("").into(), ..Default::default() };
        b.upstream = f.next().filter(|s| !s.is_empty()).map(String::from);
        b.remote = f.next().filter(|s| !s.is_empty()).map(String::from);
        let track = f.next().unwrap_or("").trim_matches(|c| c == '[' || c == ']');
        b.gone = track == "gone";
        for part in track.split(", ") {
            if let Some(n) = part.strip_prefix("ahead ") { b.ahead = n.parse().unwrap_or(0) }
            if let Some(n) = part.strip_prefix("behind ") { b.behind = n.parse().unwrap_or(0) }
        }
        b
    }).collect()
}

/// Local branches with work to push, plus the remote new branches go to.
pub fn branches(path: &Path) -> Result<(Vec<Branch>, Option<String>), String> {
    let out = git(path, &["for-each-ref", "--format=%(refname:short)%09%(upstream:short)%09%(upstream:remotename)%09%(upstream:track)", "refs/heads"])?;
    let remotes = git(path, &["remote"])?;
    let default_remote = remotes.lines().find(|r| *r == "origin").or(remotes.lines().next()).map(String::from);
    let mut bs = parse_branches(&out);
    for b in bs.iter_mut().filter(|b| b.upstream.is_none()) {
        b.local_only = git(path, &["rev-list", "--count", &b.name, "--not", "--remotes"])
            .ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    }
    bs.retain(|b| b.ahead > 0 || b.local_only > 0 || b.gone);
    Ok((bs, default_remote))
}

/// Plain `git push`, never forced. New branches get `-u` so they track the remote afterwards.
pub fn push(path: &Path, b: &Branch, default_remote: Option<&str>) -> Result<(), String> {
    if !b.pushable() {
        return Err(format!("{}: {}", b.name, b.describe()));
    }
    let remote = b.remote.as_deref().or(default_remote).ok_or("no remote to push to")?;
    let mut args = vec!["push"];
    if b.upstream.is_none() { args.push("-u") }
    args.extend([remote, &b.name]);
    git_with_limit(path, &args, NETWORK_SECS).map(|_| ()).map_err(|e| format!("{}: {e}", b.name))
}

// ---- outdated dependencies ----

/// Count updates in `cargo update --dry-run` output: (semver-compatible updates, newer major versions).
pub fn parse_cargo_dry_run(stderr: &str) -> (u32, u32) {
    let compatible = stderr.lines().filter(|l| { let l = l.trim_start(); (l.starts_with("Updating ") || l.starts_with("Upgrading ")) && l.contains(" -> ") }).count() as u32;
    // "note: pass `--verbose` to see 3 unchanged dependencies behind latest"
    let major = stderr.lines().find_map(|l| l.split("to see ").nth(1)?.split(' ').next()?.parse().ok()).unwrap_or(0);
    (compatible, major)
}

/// Each outdated package is one entry with a `"latest"` key in `npm outdated --json`.
// shortcut: counts keys instead of parsing JSON; add serde_json if more detail is needed.
pub fn count_key(json: &str, key: &str) -> u32 {
    json.matches(&format!("\"{key}\"")).count() as u32
}

fn tool(name: &str) -> Command {
    // rustup installs cargo to ~/.cargo/bin, which is often not on the PATH a desktop app gets.
    if name == "cargo" {
        let home = std::env::var_os("CARGO_HOME").map(PathBuf::from).or_else(|| {
            std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(|h| PathBuf::from(h).join(".cargo"))
        });
        let exe = home.map(|h| h.join("bin").join(if cfg!(windows) { "cargo.exe" } else { "cargo" }));
        let mut c = quiet(&exe.filter(|e| e.exists()).map_or("cargo".into(), |e| e.to_string_lossy().into_owned()));
        // Ignore a repo's rust-toolchain.toml, which could point rustup at a program inside the repo.
        c.env("RUSTUP_TOOLCHAIN", "stable");
        return c;
    }
    // npm is a .cmd script on Windows, which Command only finds with its extension.
    quiet(if cfg!(windows) && name == "npm" { "npm.cmd" } else { name })
}

/// Shown wherever a dependency check can be started.
pub const DEPS_WARNING: &str = "Needs the network. The .NET check restores packages and evaluates the project files, \
which can run build logic from the repo, and Cargo and npm read the repo's own config: only check repos you trust.";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Eco { Cargo, Npm, Dotnet }

/// Project folders in a repo, up to 4 levels deep, skipping build output, hidden folders and nested repos.
/// A Cargo or .NET folder inside another one of its kind is skipped: the outer workspace or solution covers it.
pub fn manifest_dirs(repo: &Path) -> Vec<(Eco, PathBuf)> {
    fn walk(dir: &Path, depth: u32, root: bool, out: &mut Vec<(Eco, PathBuf)>) {
        if !root && dir.join(".git").exists() { return; }
        let Ok(entries) = fs::read_dir(dir) else { return };
        let mut subdirs = Vec::new();
        let (mut cargo, mut npm, mut dotnet) = (false, false, false);
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                if !name.starts_with('.') && !JUNK.contains(&name.as_str()) { subdirs.push(e.path()) }
            } else {
                cargo |= name == "Cargo.toml";
                npm |= name == "package.json";
                dotnet |= [".sln", ".slnx", ".csproj"].iter().any(|x| name.ends_with(x));
            }
        }
        let inside = |eco: Eco, out: &Vec<(Eco, PathBuf)>| out.iter().any(|(e, p)| *e == eco && dir.starts_with(p));
        if cargo && !inside(Eco::Cargo, out) { out.push((Eco::Cargo, dir.to_path_buf())) }
        if dotnet && !inside(Eco::Dotnet, out) { out.push((Eco::Dotnet, dir.to_path_buf())) }
        if npm { out.push((Eco::Npm, dir.to_path_buf())) }
        if depth > 0 {
            subdirs.sort();
            for d in subdirs { walk(&d, depth - 1, false, out) }
        }
    }
    let mut out = Vec::new();
    walk(repo, 4, true, &mut out);
    out
}

/// Check every Cargo, npm and .NET project in the repo. See [`DEPS_WARNING`].
pub fn outdated(path: &Path) -> Vec<(String, Result<String, String>)> {
    manifest_dirs(path).into_iter().map(|(eco, dir)| {
        let r = match eco {
            Eco::Cargo => run(tool("cargo").args(["update", "--dry-run"]).current_dir(&dir), NETWORK_SECS).and_then(|(ok, _, err)| {
                if !ok { return Err(err.lines().find(|l| l.starts_with("error")).unwrap_or("cargo failed").to_string()); }
                let (c, m) = parse_cargo_dry_run(&err);
                Ok(format!("{c} compatible update(s), {m} behind a newer major version"))
            }),
            // npm outdated exits 1 when something is outdated, so judge by the output.
            Eco::Npm => run(tool("npm").args(["outdated", "--json"]).current_dir(&dir), NETWORK_SECS).and_then(|(_, o, err)| {
                if o.trim_start().starts_with('{') { Ok(format!("{} outdated package(s)", count_key(&o, "latest"))) } else { Err(err.trim().lines().next().unwrap_or("npm failed").to_string()) }
            }),
            Eco::Dotnet => run(tool("dotnet").args(["list", "package", "--outdated", "--format", "json"]).current_dir(&dir), NETWORK_SECS).and_then(|(ok, o, err)| {
                if ok { Ok(format!("{} outdated package(s)", count_key(&o, "latestVersion"))) } else { Err(o.lines().chain(err.lines()).find(|l| l.contains("error")).unwrap_or("dotnet failed").trim().to_string()) }
            }),
        };
        let name = match eco { Eco::Cargo => "Cargo", Eco::Npm => "npm", Eco::Dotnet => ".NET" };
        let rel = dir.strip_prefix(path).unwrap_or(&dir).to_string_lossy().replace('\\', "/");
        (if rel.is_empty() { name.to_string() } else { format!("{name} ({rel})") }, r)
    }).collect()
}

// ---- archiving ----

/// Why a repo cannot be archived, or None when everything in it is safe on a remote.
pub fn archive_blocker(r: &Repo) -> Option<&'static str> {
    if r.error.is_some() { return Some("git reported an error") }
    if r.main_repo.is_some() || r.path.join(".git").is_file() { return Some("worktrees and submodules are removed with git, not archived") }
    if r.dirty() { return Some("has changed or untracked files") }
    if r.stashes > 0 { return Some("has stashes") }
    if r.remotes == 0 { return Some("has no remote") }
    // shortcut: remote health comes only from the user's last check (`archive` gets it from the row), so a repo never checked archives as before; run check_remotes when Archive is confirmed if that matters.
    if r.remote_gone() { return Some("a remote no longer exists, so commits that look pushed may be gone") }
    if r.unpushed > 0 { return Some("has commits that are on no remote") }
    if r.last_commit.is_none() { return Some("has no commits") }
    None
}

fn tar() -> Command {
    // Windows ships bsdtar here; a Git-for-Windows `tar` earlier on PATH would read `C:\…` as a remote host.
    if cfg!(windows) {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        quiet(&format!(r"{root}\System32\tar.exe"))
    } else {
        quiet("tar")
    }
}

/// Days since 1970-01-01 → (year, month, day); Howard Hinnant's civil_from_days.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Names passed to tar must not look like options (a folder called `-x`) or contain glob characters,
/// which would make an `--exclude` match more than the one build folder.
fn tar_safe(name: &str) -> bool {
    !name.starts_with('-') && !name.contains(['*', '?', '[', ']', '\\'])
}

/// Pack the repo (history, tracked and ignored files, but no build output) into
/// `<dir>/<name>-<date>.tar.gz`, then check that every tracked file and the .git folder are in it.
/// Leaves the repo untouched. Refuses repos with anything that is not on a remote.
pub fn archive_to(path: &Path, dir: &Path) -> Result<PathBuf, String> {
    let fresh = status(path);
    if let Some(why) = archive_blocker(&fresh) { return Err(format!("not archived: {why}")) }
    let worktrees = git(path, &["worktree", "list", "--porcelain"])?;
    if worktrees.lines().filter(|l| l.starts_with("worktree ")).count() > 1 {
        return Err("not archived: the repo has linked worktrees; remove them first".into());
    }
    let name = path.file_name().ok_or("no folder name")?.to_string_lossy().into_owned();
    // Absolute paths: tar's -C would otherwise change what a relative archive path means.
    let parent = std::path::absolute(path).map_err(|e| e.to_string())?.parent().ok_or("no parent folder")?.to_path_buf();
    let (y, m, d) = civil(now().div_euclid(86_400));
    fs::create_dir_all(dir).map_err(|e| format!("archive folder: {e}"))?;
    let out = std::path::absolute(dir).map_err(|e| e.to_string())?.join(format!("{name}-{y:04}-{m:02}-{d:02}.tar.gz"));
    if out.exists() { return Err(format!("{} already exists", out.display())) }

    let excluded: Vec<String> = fresh.junk.iter()
        .filter_map(|j| j.path.strip_prefix(path).ok())
        .map(|rel| format!("{name}/{}", rel.to_string_lossy().replace('\\', "/"))).collect();
    if !tar_safe(&name) || !excluded.iter().all(|e| tar_safe(e)) {
        return Err(format!("not archived: '{name}' or one of its build folders has a name tar would read as an option or a wildcard (leading '-', or * ? [ ] \\)"));
    }
    let mut cmd = tar();
    cmd.arg("-C").arg(&parent).arg("-czf").arg(&out);
    for e in &excluded { cmd.args(["--exclude", e]); }
    cmd.arg(&name);
    let fail = |msg: String| { let _ = fs::remove_file(&out); Err(msg) };
    match run(&mut cmd, 3600) {
        Ok((true, _, _)) => {}
        Ok((false, _, err)) => return fail(format!("tar failed: {}", err.trim())),
        Err(e) => return fail(e),
    }

    // Check: every tracked file and the git history are in the archive, no build output is.
    let listing = match run(tar().arg("-tzf").arg(&out), 3600) {
        Ok((true, o, _)) => o,
        Ok((false, _, err)) => return fail(format!("could not read the archive back: {}", err.trim())),
        Err(e) => return fail(e),
    };
    let entries: std::collections::HashSet<&str> = listing.lines().map(|l| l.trim_end_matches('/')).collect();
    let tracked = git(path, &["ls-files", "-z"])?;
    let missing: Vec<&str> = tracked.split('\0').filter(|f| !f.is_empty())
        .filter(|f| !entries.contains(format!("{name}/{f}").as_str())).take(3).collect();
    if !missing.is_empty() { return fail(format!("archive check failed, missing: {}", missing.join(", "))) }
    if !entries.contains(format!("{name}/.git/HEAD").as_str()) { return fail("archive check failed: git history missing".into()) }
    if let Some(e) = excluded.iter().find(|e| entries.contains(e.as_str())) { return fail(format!("archive check failed: {e} was not excluded")) }
    // Remember where the repo lived, so Restore can put it back there.
    let _ = fs::write(origin_file(&out), std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()).to_string_lossy().as_bytes());
    Ok(out)
}

fn origin_file(archive: &Path) -> PathBuf {
    let mut s = archive.as_os_str().to_owned();
    s.push(".origin");
    PathBuf::from(s)
}

#[derive(Clone, Debug)]
pub struct ArchiveFile {
    pub path: PathBuf,
    pub size: u64,
    /// Where the repo was when it was archived, if recorded.
    pub origin: Option<PathBuf>,
}

/// The `.tar.gz` files in the archive folder, newest name first.
pub fn list_archives(dir: &Path) -> Vec<ArchiveFile> {
    let mut v: Vec<ArchiveFile> = fs::read_dir(dir).into_iter().flatten().flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tar.gz"))
        .map(|e| {
            let path = e.path();
            let origin = fs::read_to_string(origin_file(&path)).ok().map(|s| PathBuf::from(s.trim()));
            ArchiveFile { size: e.metadata().map_or(0, |m| m.len()), path, origin }
        }).collect();
    v.sort_by(|a, b| b.path.cmp(&a.path));
    v
}

/// The single top-level folder of an archive, if every entry sits inside it and none escapes
/// it (`..`, absolute paths). Anything else is not one of our archives and is not unpacked.
pub fn archive_root(listing: &str) -> Option<String> {
    let mut root: Option<&str> = None;
    for l in listing.lines().filter(|l| !l.is_empty()) {
        let l = l.trim_end_matches('/');
        if l.starts_with('/') || l.contains('\\') || l.contains(':') || l.split('/').any(|c| c == ".." || c.is_empty()) {
            return None;
        }
        let top = l.split('/').next()?;
        if *root.get_or_insert(top) != top { return None; }
    }
    root.filter(|r| tar_safe(r) && *r != ".").map(String::from)
}

/// Unpack an archive into `dest_parent`, as `<dest_parent>/<folder in the archive>`.
/// Refuses if that folder already exists or the archive has entries outside its one folder.
pub fn restore(archive: &Path, dest_parent: &Path) -> Result<PathBuf, String> {
    let listing = match run(tar().arg("-tzf").arg(archive), 3600)? {
        (true, o, _) => o,
        (false, _, e) => return Err(format!("could not read the archive: {}", e.trim())),
    };
    let root = archive_root(&listing).ok_or("not restored: the archive is not a single repo folder")?;
    let dest_parent = std::path::absolute(dest_parent).map_err(|e| e.to_string())?;
    let dest = dest_parent.join(&root);
    if dest.exists() { return Err(format!("not restored: {} already exists", dest.display())) }
    fs::create_dir_all(&dest_parent).map_err(|e| e.to_string())?;
    match run(tar().arg("-xzf").arg(archive).arg("-C").arg(&dest_parent), 3600)? {
        (true, _, _) => {}
        (false, _, e) => return Err(format!("tar failed: {}", e.trim())),
    }
    git(&dest, &["rev-parse", "--git-dir"]).map_err(|e| format!("unpacked to {}, but git does not see a repo there: {e}", dest.display()))?;
    Ok(dest)
}

// ---- fetch and repair ----

/// `git fetch --all --prune`: brings "behind", "not pushed" and deleted remote branches up to date.
pub fn fetch(path: &Path) -> Result<(), String> {
    git_with_limit(path, &["fetch", "--all", "--prune", "--quiet"], NETWORK_SECS).map(|_| ())
}

/// For a repo whose status times out: let git re-check file timestamps once and save the result
/// in the index (what a normal `git status` does, but a scan doesn't, to stay out of the IDE's way).
pub fn repair_index(path: &Path) -> Result<(), String> {
    git_with_limit(path, &["update-index", "-q", "--refresh"], 1800).map(|_| ())
}

// ---- branch and worktree cleanup ----

#[derive(Clone, Debug, Default)]
pub struct Cleanup {
    /// What "merged" is measured against, such as `origin/main`.
    pub base: String,
    /// Local branches fully merged into `base`, not checked out anywhere.
    pub branches: Vec<String>,
    /// Branches whose remote branch was deleted but which are not merged: kept, shown for information.
    pub kept: Vec<String>,
    /// Linked worktrees whose commit is merged into `base` and which have no changes: (folder, branch).
    pub worktrees: Vec<(PathBuf, Option<String>)>,
    /// Worktree entries whose folder is gone; `git worktree prune` removes them.
    pub stale: usize,
}

fn is_ancestor(repo: &Path, commit: &str, base: &str) -> bool {
    git(repo, &["merge-base", "--is-ancestor", commit, base]).is_ok()
}

/// What can safely go: merged branches and merged, unchanged worktrees.
pub fn cleanup_candidates(path: &Path) -> Result<Cleanup, String> {
    let base = git(path, &["symbolic-ref", "-q", "--short", "refs/remotes/origin/HEAD"]).ok()
        .map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
        .or_else(|| ["main", "master"].iter().find(|b| git(path, &["rev-parse", "--verify", "-q", &format!("refs/heads/{b}")]).is_ok()).map(|b| b.to_string()))
        .ok_or("no default branch found (no origin/HEAD, main or master)")?;
    let base_local = base.rsplit('/').next().unwrap_or(&base).to_string();
    let current = git(path, &["branch", "--show-current"])?.trim().to_string();

    // Worktrees: the first entry is this checkout; the others are linked worktrees.
    let mut c = Cleanup { base: base.clone(), ..Default::default() };
    let mut checked_out = vec![current.clone(), base_local.clone()];
    let list = git(path, &["worktree", "list", "--porcelain"])?;
    for (i, block) in list.split("\n\n").filter(|b| !b.trim().is_empty()).enumerate() {
        let field = |k: &str| block.lines().find_map(|l| l.strip_prefix(k)).map(str::to_string);
        let branch = field("branch refs/heads/");
        if let Some(b) = &branch { checked_out.push(b.clone()) }
        if i == 0 { continue }
        if block.lines().any(|l| l.starts_with("prunable")) { c.stale += 1; continue }
        let (Some(dir), Some(head)) = (field("worktree "), field("HEAD ")) else { continue };
        let dir = PathBuf::from(dir);
        let wt = status(&dir);
        if wt.error.is_none() && !wt.dirty() && is_ancestor(path, &head, &base) {
            c.worktrees.push((dir, branch));
        }
    }
    let merged: Vec<String> = git(path, &["branch", "--format=%(refname:short)", "--merged", &base])?
        .lines().map(str::to_string).collect();
    for l in git(path, &["for-each-ref", "--format=%(refname:short)%09%(upstream:track)", "refs/heads"])?.lines() {
        let (name, track) = l.split_once('\t').unwrap_or((l, ""));
        if checked_out.iter().any(|b| b == name) { continue }
        if merged.iter().any(|m| m == name) { c.branches.push(name.to_string()) }
        else if track == "[gone]" { c.kept.push(name.to_string()) }
    }
    Ok(c)
}

/// Remove the chosen worktrees and branches, but only those a fresh check still offers.
/// Worktree folders go to the trash (with any ignored files in them), then `git worktree prune`;
/// their branches and the chosen branches are deleted with `git branch -d`, which refuses unmerged ones.
pub fn apply_cleanup(path: &Path, branches: &[String], worktrees: &[PathBuf]) -> Vec<String> {
    let fresh = match cleanup_candidates(path) {
        Ok(c) => c,
        Err(e) => return vec![e],
    };
    let mut errors = Vec::new();
    let mut delete: Vec<String> = fresh.branches.iter().filter(|b| branches.contains(b)).cloned().collect();
    // git reports worktree paths in its own spelling (forward slashes, long names where the
    // caller may have an 8.3 short name), so compare resolved paths.
    let resolve = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let chosen: Vec<PathBuf> = worktrees.iter().map(|w| resolve(w)).collect();
    for (dir, branch) in fresh.worktrees.iter().filter(|(d, _)| chosen.contains(&resolve(d))) {
        match trash::delete(dir) {
            Ok(()) => delete.extend(branch.clone()),
            Err(e) => errors.push(format!("{}: not moved to the trash: {e}", dir.display())),
        }
    }
    if let Err(e) = git(path, &["worktree", "prune"]) { errors.push(format!("worktree prune: {e}")) }
    for b in delete {
        if let Err(e) = git(path, &["branch", "-d", &b]) { errors.push(format!("{b}: {e}")) }
    }
    errors
}

/// [`archive_to`], then move the repo folder to the trash. The archive stays if the move fails.
/// `last_check` is the window row's remote health: asking the remotes again would need the network,
/// and the old answer can only add a refusal, never lift one.
pub fn archive(path: &Path, dir: &Path, last_check: &[(String, RemoteHealth)]) -> Result<PathBuf, String> {
    if let Some((n, _)) = last_check.iter().find(|h| matches!(h.1, RemoteHealth::NotFound(_))) {
        return Err(format!("not archived: remote '{n}' no longer exists, so commits that look pushed may be gone"))
    }
    let out = archive_to(path, dir)?;
    trash::delete(path).map_err(|e| format!("archived to {}, but the repo folder was not moved to the trash \
(too big for the Recycle Bin, or in use; Clean it first or close programs using it): {e}", out.display()))?;
    Ok(out)
}

// ---- weekly reminder ----

pub const TASK_NAME: &str = "loose-ends-reminder";

/// A path quoted for a Task Scheduler command line. Backslashes before the closing quote would escape it
/// (`"D:\"` reaches the program as `D:"`), so they are doubled.
pub(crate) fn task_quote(p: &Path) -> String {
    let s = p.display().to_string();
    format!("\"{s}{}\"", "\\".repeat(s.len() - s.trim_end_matches('\\').len()))
}

/// `schtasks` arguments that run `exe --remind GB <roots>` every Monday at 10:00.
pub fn windows_reminder_args(exe: &Path, gb: u32, roots: &[PathBuf]) -> Result<Vec<String>, String> {
    let tr = std::iter::once(format!("{} --remind {gb}", task_quote(exe))).chain(roots.iter().map(|r| task_quote(r))).collect::<Vec<_>>().join(" ");
    if tr.encode_utf16().count() > 261 {
        return Err("path to the program plus folders is longer than Windows allows for a task (261 characters); move the program to a shorter path".into());
    }
    Ok(["/Create", "/F", "/SC", "WEEKLY", "/D", "MON", "/ST", "10:00", "/TN", TASK_NAME, "/TR", &tr].map(String::from).to_vec())
}

/// A crontab line for Linux; GUI apps from cron need the display variables.
pub fn cron_line(exe: &Path, gb: u32, roots: &[PathBuf]) -> String {
    let roots: Vec<String> = roots.iter().map(|r| format!("'{}'", r.display())).collect();
    format!("0 10 * * 1 DISPLAY=:0 '{}' --remind {gb} {}", exe.display(), roots.join(" "))
}

pub fn fmt_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{b} B") } else { format!("{v:.1} {}", U[i]) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_porcelain() {
        let out = "# branch.oid abc\0# branch.head main\0# branch.upstream origin/main\0# branch.ab +2 -1\0# stash 3\0\
                   1 .M N... 100644 100644 100644 a b src/x.rs\0\
                   2 R. N... 100644 100644 100644 a b R100 new.rs\0old.rs\0\
                   ? notes.txt\0? a.txt\0! .env\0! target/\0! web/node_modules/\0! sub/\0! bin/x.exe\0";
        let s = parse_status(out);
        let r = &s.repo;
        assert_eq!((r.branch.as_str(), r.upstream.as_deref()), ("main", Some("origin/main")));
        assert_eq!((r.ahead, r.behind, r.stashes, r.changed, r.untracked), (2, 1, 3, 2, 2));
        assert_eq!(s.junk, ["target", "web/node_modules"]);
        assert_eq!(s.ignored_dirs, ["sub"]);
    }

    #[test]
    fn parses_branches_and_tool_output() {
        // Captured from real git, cargo, npm and dotnet runs.
        let bs = parse_branches("feat\t\t\t\nmaster\torigin/master\torigin\t[ahead 1]\nold\torigin/old\torigin\t[gone]\nx\torigin/x\torigin\t[ahead 2, behind 3]\n");
        assert_eq!(bs.len(), 4);
        assert!(bs[0].upstream.is_none() && !bs[0].pushable()); // local_only not filled in yet
        assert!(bs[1].pushable() && bs[1].ahead == 1);
        assert!(bs[2].gone && !bs[2].pushable());
        assert!((bs[3].ahead, bs[3].behind) == (2, 3) && !bs[3].pushable());

        let cargo = "    Updating crates.io index\n     Locking 2 packages to latest compatible versions\n    Updating itoa v1.0.0 -> v1.0.19\n    Updating ryu v1.0.0 -> v1.0.23\nnote: pass `--verbose` to see 3 unchanged dependencies behind latest\nwarning: not updating lockfile due to dry run\n";
        assert_eq!(parse_cargo_dry_run(cargo), (2, 3));
        let npm = r#"{ "is-odd": { "current": "2.0.0", "wanted": "2.0.0", "latest": "3.0.1" }, "left-pad": { "current": "1.0.0", "latest": "1.3.0" } }"#;
        assert_eq!(count_key(npm, "latest"), 2);
        let dotnet = r#"{"topLevelPackages": [{"id": "Newtonsoft.Json", "requestedVersion": "12.0.1", "latestVersion": "13.0.4"}]}"#;
        assert_eq!(count_key(dotnet, "latestVersion"), 1);
    }

    #[test]
    fn reminder_commands() {
        let a = windows_reminder_args(Path::new(r"C:\Tools\loose-ends.exe"), 20, &[PathBuf::from(r"D:\Dev")]).unwrap();
        assert_eq!(a.last().unwrap(), r#""C:\Tools\loose-ends.exe" --remind 20 "D:\Dev""#);
        // A drive root must reach the program as `D:\`, not `D:"`.
        let a = windows_reminder_args(Path::new(r"C:\Tools\loose-ends.exe"), 20, &[PathBuf::from(r"D:\"), PathBuf::from(r"E:\code")]).unwrap();
        assert_eq!(a.last().unwrap(), r#""C:\Tools\loose-ends.exe" --remind 20 "D:\\" "E:\code""#);
        assert!(windows_reminder_args(Path::new(&"x".repeat(300)), 20, &[]).is_err());
        assert_eq!(cron_line(Path::new("/opt/le"), 5, &[PathBuf::from("/home/u/dev")]), "0 10 * * 1 DISPLAY=:0 '/opt/le' --remind 5 '/home/u/dev'");
    }

    #[test]
    fn remote_urls_and_dates() {
        let same = ["https://github.com/Sparkz400/Gemward.git", "git@github.com:Sparkz400/Gemward.git",
            "ssh://git@github.com/Sparkz400/Gemward", "https://GitHub.com/Sparkz400/Gemward/"];
        for u in same { assert_eq!(normalize_url(u), "github.com/sparkz400/gemward", "{u}"); }
        assert_eq!(normalize_url(r"C:\repos\x.git"), "c:/repos/x");
        assert_eq!(normalize_url("/srv/git/x.git/"), "/srv/git/x");
        let (n, url) = parse_remotes("backup\t/b.git (fetch)\nbackup\t/b.git (push)\norigin\tgit@h:o/r.git (fetch)\norigin\tgit@h:o/r.git (push)\n");
        assert_eq!((n, url.as_deref()), (vec!["backup".to_string(), "origin".into()], Some("git@h:o/r.git")));
        assert_eq!(parse_remotes(""), (vec![], None));
        assert_eq!((civil(0), civil(20_000), civil(-1)), ((1970, 1, 1), (2024, 10, 4), (1969, 12, 31)));
        assert!(tar_safe("my repo") && tar_safe("my repo/web/node_modules"));
        for bad in ["-rf", "--to-command=x", "a*b", "a?", "[ab]", r"a\b"] { assert!(!tar_safe(bad), "{bad}"); }
    }

    #[test]
    fn finds_projects_in_subfolders() {
        let d = std::env::temp_dir().join(format!("loose-ends-manifests-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        for f in ["Cargo.toml", "crates/a/Cargo.toml", "web/package.json", "web/node_modules/x/package.json",
            "tools/app/app.sln", "tools/app/proj/proj.csproj", "vendor/clone/.git/HEAD", "vendor/clone/Cargo.toml",
            "target/debug/Cargo.toml", ".hidden/package.json"] {
            let p = d.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "x").unwrap();
        }
        let found: Vec<(Eco, String)> = manifest_dirs(&d).into_iter()
            .map(|(e, p)| (e, p.strip_prefix(&d).unwrap().to_string_lossy().replace('\\', "/"))).collect();
        assert_eq!(found, [(Eco::Cargo, "".into()), (Eco::Dotnet, "tools/app".into()), (Eco::Npm, "web".into())]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn duplicate_clones_and_archive() {
        let d = fixture("arch", &["a.txt", "src/b.rs", "target/debug/big"], "target/\n.env\n");
        fs::write(d.join(".env"), "SECRET=1").unwrap();
        let remote = d.with_extension("remote.git");
        let other = d.with_extension("clone");
        let out_dir = d.with_extension("archives");
        for p in [&remote, &other, &out_dir] { let _ = fs::remove_dir_all(p); }
        sh(&d, &["init", "-q", "--bare", remote.to_str().unwrap()]);
        sh(&d, &["remote", "add", "origin", remote.to_str().unwrap()]);

        // Not pushed yet: refused, nothing written.
        assert!(archive_to(&d, &out_dir).unwrap_err().contains("on no remote"));
        sh(&d, &["push", "-q", "-u", "origin", "main"]);
        sh(&d, &["clone", "-q", remote.to_str().unwrap(), other.to_str().unwrap()]);

        let repos = scan(&[d.clone(), other.clone()]);
        let a = repos.iter().find(|r| r.path == d).unwrap();
        assert_eq!(a.clones, std::slice::from_ref(&other));
        assert!(a.state().contains("1 other clone"));

        // A linked worktree blocks archiving, since moving the repo would break it.
        let wt = d.with_extension("wt");
        let _ = fs::remove_dir_all(&wt);
        sh(&d, &["worktree", "add", "-q", "-b", "side", wt.to_str().unwrap()]);
        assert!(archive_to(&d, &out_dir).unwrap_err().contains("worktrees"));
        sh(&d, &["worktree", "remove", wt.to_str().unwrap()]);
        sh(&d, &["branch", "-q", "-D", "side"]);

        let out = archive_to(&d, &out_dir).unwrap();
        let (_, listing, _) = run(tar().arg("-tzf").arg(&out), 60).unwrap();
        let name = d.file_name().unwrap().to_string_lossy().into_owned();
        for f in ["a.txt", "src/b.rs", ".env", ".git/HEAD"] {
            assert!(listing.lines().any(|l| l == format!("{name}/{f}")), "{f} missing from archive");
        }
        assert!(!listing.contains(&format!("{name}/target")), "build output was archived");
        assert!(d.exists(), "archive_to must leave the repo in place");
        assert!(archive_to(&d, &out_dir).unwrap_err().contains("already exists"));
        for p in [&d, &remote, &other, &out_dir] { let _ = fs::remove_dir_all(p); }
    }

    #[test]
    fn archive_listing_must_be_one_safe_folder() {
        assert_eq!(archive_root("repo/\nrepo/a.txt\nrepo/.git/HEAD\n").as_deref(), Some("repo"));
        for bad in ["repo/a\nother/b", "../x", "repo/../../x", "/etc/passwd", "repo/a\nC:/x", "-rf/a", "repo//a"] {
            assert_eq!(archive_root(bad), None, "{bad}");
        }
    }

    #[test]
    fn archive_restore_fetch_and_repair() {
        let d = fixture("restore", &["a.txt", "target/x"], "target/\n.env\n");
        fs::write(d.join(".env"), "S=1").unwrap();
        let remote = d.with_extension("remote.git");
        let other = d.with_extension("other");
        let out_dir = d.with_extension("archives");
        let back = d.with_extension("back");
        for p in [&remote, &other, &out_dir, &back] { let _ = fs::remove_dir_all(p); }
        sh(&d, &["init", "-q", "--bare", remote.to_str().unwrap()]);
        sh(&d, &["remote", "add", "origin", remote.to_str().unwrap()]);
        sh(&d, &["push", "-q", "-u", "origin", "main"]);

        // Fetch: a commit pushed from another clone shows up as "behind" only after fetching.
        sh(&d, &["clone", "-q", remote.to_str().unwrap(), other.to_str().unwrap()]);
        sh(&other, &["commit", "-q", "--allow-empty", "-m", "from elsewhere"]);
        sh(&other, &["push", "-q"]);
        assert_eq!(status(&d).behind, 0);
        fetch(&d).unwrap();
        assert_eq!(status(&d).behind, 1);
        repair_index(&d).unwrap();

        // Archive, then restore into another folder: same files, history and .env, no build output.
        let arc = archive_to(&d, &out_dir).unwrap();
        let listed = list_archives(&out_dir);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].origin.as_deref().map(|o| o.ends_with(d.file_name().unwrap())), Some(true));
        let restored = restore(&arc, &back).unwrap();
        assert_eq!(restored, std::path::absolute(&back).unwrap().join(d.file_name().unwrap()));
        assert_eq!(fs::read_to_string(restored.join(".env")).unwrap(), "S=1");
        assert!(restored.join("a.txt").exists() && !restored.join("target").exists());
        assert_eq!(status(&restored).branch, "main");
        assert!(restore(&arc, &back).unwrap_err().contains("already exists"));
        for p in [&d, &remote, &other, &out_dir, &back] { let _ = fs::remove_dir_all(p); }
    }

    #[test]
    fn cleanup_offers_only_merged_and_unchanged() {
        let d = fixture("cleanup", &["a.txt"], "");
        let remote = d.with_extension("remote.git");
        let _ = fs::remove_dir_all(&remote);
        sh(&d, &["init", "-q", "--bare", remote.to_str().unwrap()]);
        sh(&d, &["remote", "add", "origin", remote.to_str().unwrap()]);
        sh(&d, &["push", "-q", "-u", "origin", "main"]);
        sh(&d, &["remote", "set-head", "origin", "main"]);
        sh(&d, &["branch", "merged-one"]);                       // same commit as main: merged
        sh(&d, &["switch", "-q", "-c", "work-in-progress"]);
        sh(&d, &["commit", "-q", "--allow-empty", "-m", "wip"]);  // not merged: must stay
        sh(&d, &["switch", "-q", "main"]);
        let wt_done = d.with_extension("wt-done");
        let wt_dirty = d.with_extension("wt-dirty");
        for p in [&wt_done, &wt_dirty] { let _ = fs::remove_dir_all(p); }
        sh(&d, &["worktree", "add", "-q", "-b", "done", wt_done.to_str().unwrap()]);
        sh(&d, &["worktree", "add", "-q", "-b", "busy", wt_dirty.to_str().unwrap()]);
        fs::write(wt_dirty.join("new.txt"), "x").unwrap();        // untracked file: must stay

        let c = cleanup_candidates(&d).unwrap();
        assert_eq!(c.base, "origin/main");
        assert_eq!(c.branches, ["merged-one"]);
        assert_eq!(c.worktrees.iter().map(|w| w.1.as_deref()).collect::<Vec<_>>(), [Some("done")]);

        // Asking for more than offered changes nothing beyond the fresh candidates.
        // The worktree is named in another spelling than git's (as with 8.3 short names on Windows).
        let errors = apply_cleanup(&d, &["merged-one".into(), "work-in-progress".into(), "main".into()], &[d.join("..").join(wt_done.file_name().unwrap()), wt_dirty.clone()]);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(!wt_done.exists() && wt_dirty.exists());
        let left = git(&d, &["branch", "--format=%(refname:short)"]).unwrap();
        let mut left: Vec<&str> = left.lines().collect();
        left.sort();
        assert_eq!(left, ["busy", "main", "work-in-progress"]);
        for p in [&d, &remote, &wt_dirty] { let _ = fs::remove_dir_all(p); }
    }

    #[test]
    fn slow_commands_are_stopped() {
        let mut slow = if cfg!(windows) { let mut c = quiet("ping"); c.args(["-n", "6", "127.0.0.1"]); c } else { let mut c = quiet("sleep"); c.arg("5"); c };
        let t = std::time::Instant::now();
        assert!(run(&mut slow, 1).unwrap_err().contains("longer than 1 s"));
        assert!(t.elapsed().as_secs() < 4);
        assert!(run(quiet("git").arg("--version"), 10).unwrap().1.starts_with("git version"));
    }

    fn sh(dir: &Path, args: &[&str]) {
        let ok = Command::new("git").arg("-C").arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "core.autocrlf=false", "-c", "init.defaultBranch=main"])
            .args(args).output().unwrap().status.success();
        assert!(ok, "git {args:?}");
    }

    fn fixture(tag: &str, files: &[&str], gitignore: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("loose-ends-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        for f in files {
            let p = d.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "x").unwrap();
        }
        fs::write(d.join(".gitignore"), gitignore).unwrap();
        sh(&d, &["init", "-q"]);
        sh(&d, &["add", "."]);
        sh(&d, &["commit", "-qm", "init"]);
        d
    }

    fn rel(r: &Repo) -> Vec<String> {
        let mut v: Vec<_> = r.junk.iter().map(|j| j.path.strip_prefix(&r.path).unwrap().to_string_lossy().replace('\\', "/")).collect();
        v.sort();
        v
    }

    /// The safety-critical part: only ignored build folders are offered, never secrets,
    /// tracked folders, or folders inside a nested repo.
    #[test]
    fn only_ignored_build_output_is_junk_and_dirty_repos_are_refused() {
        let d = fixture("safety", &["bin/tool", "target/debug/app", "web/node_modules/m/index.js", "web/index.js"],
            "target/\n.env\nnode_modules/\nlocal/\nvendor/\n");
        fs::write(d.join(".env"), "SECRET=1").unwrap();
        // A folder ignored as a whole, holding build output and an ignored nested clone with a tracked bin/ and target/.
        for f in ["local/tool/node_modules/x/i.js", "local/notes.txt", "vendor/clone/bin/keep.exe", "vendor/clone/target/keep"] {
            let p = d.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "x").unwrap();
        }
        sh(&d.join("vendor/clone"), &["init", "-q"]);

        let r = status(&d);
        assert_eq!(rel(&r), ["local/tool/node_modules", "target", "web/node_modules"]);
        // .env and local/ (minus its node_modules) exist only on this disk; vendor/ holds a nested clone.
        let mut local: Vec<(String, u64)> = r.local_files.iter()
            .map(|j| (j.path.strip_prefix(&d).unwrap().to_string_lossy().replace('\\', "/"), j.size)).collect();
        local.sort();
        let names: Vec<&str> = local.iter().map(|l| l.0.as_str()).collect();
        assert_eq!(names, [".env", "local", "vendor"]);
        assert_eq!((local[0].1, local[1].1), (8, 1)); // local/ counts notes.txt, not its node_modules
        assert!(local[2].1 > 2); // vendor/ includes the nested clone's own .git
        assert!(r.junk_bytes() > 0 && !r.dirty());

        fs::write(d.join("new.txt"), "untracked").unwrap();
        let (after, res) = clean(&d, &r.junk.iter().map(|j| j.path.clone()).collect::<Vec<_>>());
        assert!(res.unwrap_err().contains("untracked") && after.untracked == 1);
        assert!(d.join("target").exists());
        let _ = fs::remove_dir_all(&d);
    }

    /// An unpacked archive can nest thousands of folders; sizes and the repo search must neither overflow nor miss.
    #[test]
    fn very_deep_folders_are_measured_and_searched() {
        let d = std::env::temp_dir().join(format!("loose-ends-deep-size-{}", std::process::id()));
        // Deep enough that recursion overflowed here; a Linux path stops at 4096 bytes.
        let leaf = (0..if cfg!(windows) { 4000 } else { 1800 }).fold(d.clone(), |p, _| p.join("d"));
        fs::create_dir_all(&leaf).unwrap();
        fs::write(leaf.join("f"), "12345").unwrap();
        fs::write(d.join("g"), "123").unwrap();
        assert_eq!(dir_size(&d), 8);
        assert!(find_repos_with(std::slice::from_ref(&d), &Config::default()).is_empty());
        // Level by level: remove_dir_all may keep a handle open per level, past Linux's default limit of 1024.
        fs::remove_file(leaf.join("f")).unwrap();
        fs::remove_file(d.join("g")).unwrap();
        for p in leaf.ancestors().take_while(|p| p.starts_with(&d)) { fs::remove_dir(p).unwrap(); }
    }

    /// A build-folder name on a folder that is, or holds, a clone: Clean would trash its commits and
    /// Archive would leave them out before trashing the repo.
    #[test]
    fn ignored_clones_are_never_junk() {
        // .venv/src/<name> is where `pip install -e git+URL` clones into a venv.
        let d = fixture("clones", &["a.txt", "build/x.rs", "dist/dep/x.rs", "local/node_modules/dep/x.rs", ".venv/src/mylib/x.py"],
            "build/\ndist/\nlocal/\n.venv/\n");
        for repo in ["build", "dist/dep", "local/node_modules/dep", ".venv/src/mylib"] { sh(&d.join(repo), &["init", "-q"]) }
        let r = status(&d);
        assert!(r.junk.is_empty(), "{:?}", rel(&r));
        let mut local: Vec<String> = r.local_files.iter().map(|j| j.path.strip_prefix(&d).unwrap().to_string_lossy().replace('\\', "/")).collect();
        local.sort();
        assert_eq!(local, [".venv", "build", "dist", "local"]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn worktrees_and_push_against_a_local_remote() {
        let d = fixture("push", &["a.txt"], "");
        let remote = d.with_extension("remote.git");
        let _ = fs::remove_dir_all(&remote);
        sh(&d, &["init", "-q", "--bare", remote.to_str().unwrap()]);
        sh(&d, &["remote", "add", "origin", remote.to_str().unwrap()]);
        sh(&d, &["push", "-q", "-u", "origin", "main"]);
        sh(&d, &["commit", "-q", "--allow-empty", "-m", "ahead"]);
        let wt = d.with_extension("wt");
        let _ = fs::remove_dir_all(&wt);
        sh(&d, &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()]);
        sh(&wt, &["commit", "-q", "--allow-empty", "-m", "feat work"]);

        let repos = scan(&[d.clone(), wt.clone()]);
        let main = repos.iter().find(|r| r.path == d).unwrap();
        let w = repos.iter().find(|r| r.path == wt).unwrap();
        assert_eq!(w.main_repo.as_ref(), Some(&d)); // pointed at the row's own spelling of the path
        assert_eq!((main.unpushed, w.unpushed), (2, 0)); // repo-wide count shown once, on the main row
        // The link from git is absolute; a scan given another spelling of the folder must still match it.
        let mut v = vec![main.clone(), Repo { main_repo: Some(d.join(".")), unpushed: 5, ..w.clone() }];
        link_worktrees(&mut v);
        assert_eq!((v[1].main_repo.as_ref(), v[1].unpushed), (Some(&d), 0));

        let (bs, default_remote) = branches(&d).unwrap();
        assert_eq!(bs.iter().map(|b| (b.name.as_str(), b.pushable())).collect::<Vec<_>>(), [("feat", true), ("main", true)]);
        for b in &bs {
            push(&d, b, default_remote.as_deref()).unwrap();
        }
        assert_eq!(status(&d).unpushed, 0);
        assert!(branches(&d).unwrap().0.is_empty());
        for p in [&d, &wt, &remote] {
            let _ = fs::remove_dir_all(p);
        }
    }

    /// Moves a tiny fixture repo to the real trash, so it is opt-in: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn archive_moves_repo_to_trash() {
        let d = fixture("arch-trash", &["a.txt"], "");
        let remote = d.with_extension("remote.git");
        let out_dir = d.with_extension("archives");
        for p in [&remote, &out_dir] { let _ = fs::remove_dir_all(p); }
        sh(&d, &["init", "-q", "--bare", remote.to_str().unwrap()]);
        sh(&d, &["remote", "add", "origin", remote.to_str().unwrap()]);
        sh(&d, &["push", "-q", "-u", "origin", "main"]);
        let out = archive(&d, &out_dir, &[]).unwrap();
        assert!(out.exists() && !d.exists());
        for p in [&remote, &out_dir] { let _ = fs::remove_dir_all(p); }
    }

    /// Moves a tiny fixture folder to the real trash, so it is opt-in: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn clean_moves_chosen_junk_to_trash() {
        let d = fixture("trash", &["target/a", "node_modules/b"], "target/\nnode_modules/\n");
        let (after, res) = clean(&d, &[d.join("target")]);
        res.unwrap();
        assert!(!d.join("target").exists() && d.join("node_modules").exists());
        assert_eq!(rel(&after), ["node_modules"]);
        let _ = fs::remove_dir_all(&d);
    }
}
