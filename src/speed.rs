//! Faster rescans: a repo whose files and git state did not change since the last scan keeps its
//! row instead of running `git status` again, and history, remotes and unpushed commits are read
//! in-process with gitoxide instead of three git processes. Rows are for display only: every action
//! asks git again before it acts.

use crate::{Config, Junk, NESTED_JUNK, Repo, dir_size, git, normalize_url, parse_remotes, status};
use rayon::prelude::*;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::collections::HashSet;
use std::sync::Mutex;

type Error = Box<dyn std::error::Error + Send + Sync>;

/// Last commit time, remote names, normalised origin URL, commits on no remote.
type History = (Option<i64>, Vec<String>, Option<String>, u32);

fn hash(v: impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

fn stamp(p: &Path) -> Option<(Option<std::time::SystemTime>, u64)> {
    fs::metadata(p).ok().map(|m| (m.modified().ok(), m.len()))
}

/// Folder levels `tree` walks. Real trees stay far below; each level costs stack (a debug build overflowed near 250).
const MAX_DEPTH: u32 = 64;

/// One hash per entry below `dir` (path, and for files modified time and size), summed so the listing
/// order does not matter. Leaves out `.git` and the inside of build folders: those in `build`, or with
/// `None` every folder with a build-output name. `depth` is 0 for the folder the walk starts in. `refs`: a walk
/// of a git dir's refs/, which holds no repo, so a `.git` there is just a name (else such files could loop).
/// `seen`: git dirs whose refs/ this fingerprint has walked already.
fn tree(dir: &Path, depth: u32, cfg: &Config, build: Option<&[Junk]>, nested: bool, refs: bool, seen: &Mutex<HashSet<PathBuf>>) -> u64 {
    if depth > MAX_DEPTH {
        // Never the same twice, so such a repo is always read by git rather than reused.
        return hash(std::time::SystemTime::now());
    }
    let Ok(rd) = fs::read_dir(dir) else { return 0 };
    let entries: Vec<fs::DirEntry> = rd.flatten().collect();
    let (mut own, mut nested) = (0u64, nested);
    if depth > 0 && !refs && entries.iter().any(|e| e.file_name() == ".git") {
        // A submodule, or a nested clone with its own `.git` folder: if this repo tracks it as a gitlink, its changes and commits
        // show in this repo's status. Telling an untracked clone apart needs the index, so its changes just cost a re-read.
        // Its build folders are not in `build`, and its status is never read: only names that are build output everywhere
        // are left out there (its tracked bin/ counts, so a .NET rebuild in it costs a re-read).
        (own, nested) = (git_state(dir, cfg, depth, seen), true);
    }
    // In parallel: a serial walk took 13 s on a repo with 300k files.
    entries.par_iter().map(|e| {
        // Neither metadata() nor is_dir() follows symlinks or junctions, so no loops.
        let (name, Ok(m)) = (e.file_name(), e.metadata()) else { return 0 };
        if name == ".git" {
            return 0;
        }
        let p = e.path();
        if !m.is_dir() {
            // git also reports a changed executable bit, which leaves the modified time alone.
            #[cfg(unix)]
            let mode = std::os::unix::fs::PermissionsExt::mode(&m.permissions());
            #[cfg(not(unix))]
            let mode = 0;
            return hash((&p, m.modified().ok(), m.len(), mode));
        }
        // A folder counts by name only: its entries cover the rest, and NTFS updates a folder's time in its parent's listing late.
        let name = name.to_string_lossy();
        let build_output = if nested { NESTED_JUNK.contains(&name.as_ref()) }
            else { cfg.is_junk_name(&name) && build.is_none_or(|b| b.iter().any(|j| j.path == p)) };
        if build_output { hash((&p, crate::holds_repo(&p))) } else { hash(&p).wrapping_add(tree(&p, depth + 1, cfg, build, nested, refs, seen)) }
    }).reduce(|| 0, u64::wrapping_add).wrapping_add(own)
}

/// What git keeps about a worktree's state: HEAD, index, refs, stashes, config, excludes.
/// `depth` continues the walk's count: a `.git` file can point back at a folder the walk is already in.
fn git_state(dir: &Path, cfg: &Config, depth: u32, seen: &Mutex<HashSet<PathBuf>>) -> u64 {
    let dot = dir.join(".git");
    // In a linked worktree or submodule `.git` is a file naming the git dir, which shares refs and config via `commondir`.
    let link = fs::read_to_string(&dot).ok();
    let git_dir = link.as_deref().and_then(|s| s.trim().strip_prefix("gitdir:")).map_or(dot, |g| dir.join(g.trim()));
    let common = fs::read_to_string(git_dir.join("commondir")).map_or_else(|_| git_dir.clone(), |c| git_dir.join(c.trim()));
    // A repo with `--ref-format=reftable` keeps refs and their logs in reftable/, rewriting tables.list on each change.
    let own = ["HEAD", "index", "logs/HEAD", "FETCH_HEAD", "reftable/tables.list", "config.worktree"].map(|f| stamp(&git_dir.join(f)));
    // Dropping an older stash only rewrites its log, so that counts too.
    let shared = ["packed-refs", "config", "refs/stash", "logs/refs/stash", "info/exclude", "reftable/tables.list"].map(|f| stamp(&common.join(f)));
    // Each git dir's refs/ once: many .git files can name the same one (worktrees do; an unpacked archive can hold
    // thousands). Added, not hashed in, so the total doesn't depend on which of them got there first.
    // Nothing is left out of refs/: a branch may well be called `build`.
    // Walked under one spelling of the path, as the paths go into the hash.
    let common = fs::canonicalize(&common).unwrap_or(common);
    let first = seen.lock().is_ok_and(|mut s| s.insert(common.clone()));
    let refs = if first { tree(&common.join("refs"), depth + 1, cfg, Some(&[]), false, true, seen) } else { 0 };
    hash((link, own, shared)).wrapping_add(refs)
}

/// Hash of everything `status` depends on, never 0. `build`: the build folders git reported last
/// time, whose contents are left out; `None` leaves out every folder with a build-output name.
/// A tracked folder that only has such a name (Rust's `src/bin/`) is part of it once a row says so.
pub(crate) fn fingerprint_with(path: &Path, cfg: &Config, build: Option<&[Junk]>) -> u64 {
    // shortcut: of the global git settings only the default config and ignore files count; a core.excludesFile elsewhere does not.
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    let global = home.map(|h| [".gitconfig", ".config/git/config", ".config/git/ignore"].map(|f| stamp(&h.join(f))));
    let seen = Mutex::new(HashSet::new());
    // shortcut: change is seen through modified times and sizes; an edit that keeps both (within the clock's resolution
    // on FAT drives, or a file still held open on NTFS) shows once anything else in the repo changes.
    hash((env!("CARGO_PKG_VERSION"), &cfg.extra_junk, global, git_state(path, cfg, 0, &seen), tree(path, 0, cfg, build, false, false, &seen))).max(1)
}

/// The row for `path`: the one from `previous` if its fingerprint is unchanged, else a fresh [`status`].
/// The fingerprint is taken before git runs, so a change during the scan is seen by the next one.
pub(crate) fn status_cached(path: &Path, previous: &[Repo], found: &[PathBuf], cfg: &Config) -> Repo {
    let prev = previous.iter().find(|r| r.path == path);
    let fp = fingerprint_with(path, cfg, prev.filter(|r| r.error.is_none()).map(|r| r.junk.as_slice()));
    match prev.filter(|r| r.fingerprint == fp && reusable(r, found)) {
        Some(r) => reuse(r),
        None => Repo { fingerprint: fp, ..status(path) },
    }
}

fn reusable(r: &Repo, found: &[PathBuf]) -> bool {
    // Other errors (git missing, dubious ownership) are cheap and may be gone without the repo changing.
    r.error.as_deref().is_none_or(|e| e.contains("took longer than"))
        // A worktree row lost its shared stash and unpushed counts to its main repo's row; without that row they must be read again.
        && r.main_repo.as_ref().is_none_or(|m| found.contains(m))
}

fn reuse(prev: &Repo) -> Repo {
    let mut r = Repo { reused: true, ..prev.clone() };
    if r.error.is_some() {
        // Still says "took longer than", which is what enables Repair slow status.
        r.error = Some(format!("git took longer than {} s at an earlier scan and nothing changed since, so it was not tried again. \
More > Repair slow status fixes it.", crate::LOCAL_SECS));
    }
    // Build output is the one part the fingerprint leaves out, and a rebuild changes nothing else, so its sizes (shown, sorted by
    // and kept as history) are read again. Measured on 12 repos with 182 GB of it: rescan 0.4 s kept, 2.9 s re-sized; full scan 5 s.
    r.junk.par_iter_mut().for_each(|j| j.size = dir_size(&j.path));
    r
}

/// History, remotes and unpushed commits, read in-process (as git processes they cost about 0.65 s
/// per repo). Falls back to git when gitoxide can't open or read the repo.
pub(crate) fn history(path: &Path) -> History {
    from_gix(path).unwrap_or_else(|_| from_git(path))
}

fn from_gix(path: &Path) -> Result<History, Error> {
    // Read-only. Like git, refuse a repo owned by someone else (dubious ownership): git then reports it.
    let repo = gix::open::Options::default().bail_if_untrusted(true).open(path)?.to_thread_local();
    let last = match repo.head()?.id() {
        Some(id) => Some(id.object()?.peel_to_commit()?.time()?.seconds),
        None => None, // no commits yet
    };
    // As `git remote -v`: sorted by name, only remotes with a URL, origin or else the first one.
    let (mut remotes, mut origin, mut first) = (Vec::new(), None, None);
    for name in repo.remote_names() {
        let name: &gix::bstr::BStr = name.as_ref();
        let Some(remote) = repo.try_find_remote(name) else { continue };
        let remote = remote?;
        let Some(url) = remote.url(gix::remote::Direction::Fetch).or(remote.url(gix::remote::Direction::Push)) else { continue };
        remotes.push(name.to_string());
        let url = url.to_bstring().to_string();
        if name == "origin" { origin = Some(url) } else { first.get_or_insert(url); }
    }
    let unpushed = if remotes.is_empty() { 0 } else {
        // `git rev-list --count --branches --not --remotes`
        let refs = repo.references()?;
        let ids = |it: gix::reference::iter::Iter<'_, '_>| -> Result<Vec<gix::ObjectId>, Error> {
            it.map(|r| Ok(r?.peel_to_id()?.detach())).collect()
        };
        let walk = repo.rev_walk(ids(refs.local_branches()?)?).with_hidden(ids(refs.remote_branches()?)?).all()?;
        walk.map(|c| c.map(|_| 1)).sum::<Result<u32, _>>()?
    };
    Ok((last, remotes, origin.or(first).map(|u| normalize_url(&u)), unpushed))
}

fn from_git(path: &Path) -> History {
    // Fails on a repo with no commits yet, which leaves last_commit empty.
    let last = git(path, &["log", "-1", "--format=%ct"]).ok().and_then(|s| s.trim().parse().ok());
    let (remotes, origin) = git(path, &["remote", "-v"]).map_or((Vec::new(), None), |out| {
        let (n, url) = parse_remotes(&out);
        (n, url.map(|u| normalize_url(&u)))
    });
    let unpushed = if remotes.is_empty() { 0 } else {
        git(path, &["rev-list", "--count", "--branches", "--not", "--remotes"]).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
    };
    (last, remotes, origin, unpushed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn sh(dir: &Path, args: &[&str]) {
        let ok = Command::new("git").arg("-C").arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "core.autocrlf=false", "-c", "init.defaultBranch=main"])
            .args(args).output().unwrap().status.success();
        assert!(ok, "git {args:?}");
    }

    fn write(d: &Path, f: &str, text: &str) {
        let p = d.join(f);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    /// A committed repo with a build folder (`target/`) and a tracked folder that only has a build-output name (`bin/`).
    fn fixture(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("loose-ends-speed-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        for f in ["a.txt", "src/b.txt", "bin/tool", "target/out"] { write(&d, f, "x"); }
        write(&d, ".gitignore", "target/\n");
        sh(&d, &["init", "-q"]);
        sh(&d, &["add", "."]);
        sh(&d, &["commit", "-qm", "init"]);
        d
    }

    fn bare_remote(d: &Path) -> PathBuf {
        let remote = d.with_extension("remote.git");
        let _ = fs::remove_dir_all(&remote);
        sh(d, &["init", "-q", "--bare", remote.to_str().unwrap()]);
        sh(d, &["remote", "add", "origin", remote.to_str().unwrap()]);
        sh(d, &["push", "-q", "-u", "origin", "main"]);
        remote
    }

    #[test]
    fn fingerprint_sees_every_change_but_build_output() {
        let d = fixture("fp");
        let remote = bare_remote(&d);
        let other = d.with_extension("other");
        let _ = fs::remove_dir_all(&other);
        sh(&d, &["clone", "-q", remote.to_str().unwrap(), other.to_str().unwrap()]);
        // A nested clone the parent tracks as a gitlink though it keeps its own `.git` folder: its changes show in the parent's status.
        let sub = d.join("sub");
        write(&d, "sub/s.txt", "s");
        write(&d, "sub/bin/run.sh", "r");
        sh(&sub, &["init", "-q"]);
        sh(&sub, &["add", "."]);
        sh(&sub, &["commit", "-qm", "s"]);
        sh(&d, &["-c", "advice.addEmbeddedRepo=false", "add", "sub"]);
        sh(&d, &["commit", "-qm", "gitlink"]);
        let cfg = Config::default();
        let row = status(&d);
        assert_eq!(row.junk.len(), 1, "only target/ is build output");
        let fp = || fingerprint_with(&d, &cfg, Some(&row.junk));
        let build_only = || { write(&d, "target/out", "rebuilt, bigger"); write(&d, "target/debug/new", "y"); };
        let steps: &[(&str, &dyn Fn())] = &[
            ("modify a tracked file", &(|| write(&d, "a.txt", "changed"))),
            ("add a file", &(|| write(&d, "new.txt", "n"))),
            ("delete a file", &(|| fs::remove_file(d.join("src/b.txt")).unwrap())),
            ("edit in a tracked bin/", &(|| write(&d, "bin/tool", "edited"))),
            ("edit in a tracked nested clone", &(|| write(&d, "sub/s.txt", "edited"))),
            ("commit in a tracked nested clone", &(|| sh(&sub, &["commit", "-qam", "s2"]))),
            // Only names that are build output everywhere are left out inside a nested repo: its own status is never read.
            ("edit in a tracked bin/ of a nested clone", &(|| write(&d, "sub/bin/run.sh", "edited"))),
            ("new file in a nested clone's build/", &(|| write(&d, "sub/build/new.txt", "n"))),
            ("commit", &(|| { sh(&d, &["add", "-A"]); sh(&d, &["commit", "-qm", "c"]); })),
            ("new branch", &(|| sh(&d, &["branch", "feature"]))),
            ("stash", &(|| { write(&d, "a.txt", "wip"); sh(&d, &["stash", "-q"]); })),
            ("second stash", &(|| { write(&d, "a.txt", "wip2"); sh(&d, &["stash", "-q"]); })),
            ("drop the older stash", &(|| sh(&d, &["stash", "drop", "-q", "stash@{1}"]))),
            ("fetch", &(|| {
                sh(&other, &["commit", "-q", "--allow-empty", "-m", "elsewhere"]);
                sh(&other, &["push", "-q"]);
                sh(&d, &["fetch", "-q"]);
            })),
            ("config", &(|| sh(&d, &["config", "user.name", "someone"]))),
            ("enable per-worktree config", &(|| sh(&d, &["config", "extensions.worktreeConfig", "true"]))),
            ("per-worktree config", &(|| sh(&d, &["config", "--worktree", "status.showUntrackedFiles", "no"]))),
            // Such a folder is no longer build output, though the last row still lists it.
            ("build folder made a repo", &(|| sh(&d, &["init", "-q", "target"]))),
            ("build folder no longer a repo", &(|| fs::remove_dir_all(d.join("target/.git")).unwrap())),
            ("a repo inside a build folder", &(|| sh(&d, &["init", "-q", "target/dep"]))),
            ("build folder removed", &(|| fs::remove_dir_all(d.join("target")).unwrap())),
        ];
        let before = fp();
        status(&d);
        assert_eq!(fp(), before, "the scan's own git status, which looks into the nested clone, must not count");
        build_only();
        assert_eq!(fp(), before, "build output alone must not count");
        for (what, step) in steps {
            let before = fp();
            step();
            assert_ne!(fp(), before, "{what}");
        }
        build_only();
        let before = fp();
        build_only();
        assert_eq!(fp(), before, "build output alone must not count");
        // Without a row, every folder with a build-output name is left out, so the first scan is not slowed by them.
        let none = fingerprint_with(&d, &cfg, None);
        write(&d, "bin/tool", "again");
        assert_eq!(fingerprint_with(&d, &cfg, None), none);
        for p in [&d, &remote, &other] { let _ = fs::remove_dir_all(p); }
    }

    /// Deeper than any real tree (a crafted zip): the walk used to recurse until the stack overflowed, which
    /// aborted every scan. Now it stops, and such a repo is read by git on every scan.
    #[test]
    fn a_very_deep_folder_never_overflows_and_is_never_reused() {
        let d = fixture("deep");
        let cfg = Config::default();
        for top in [d.join("deep"), d.join(".git").join("refs").join("heads").join("deep")] {
            let leaf = (0..1000).fold(top.clone(), |p, _| p.join("d"));
            fs::create_dir_all(&leaf).unwrap();
            fs::write(leaf.join("f"), "x").unwrap();
            assert_ne!(fingerprint_with(&d, &cfg, Some(&[])), fingerprint_with(&d, &cfg, Some(&[])), "{}", top.display());
            // Level by level: remove_dir_all may keep a handle open per level, past Linux's default limit of 1024.
            fs::remove_file(leaf.join("f")).unwrap();
            for p in leaf.ancestors().take_while(|p| p.starts_with(&top)) { fs::remove_dir(p).unwrap(); }
        }
        let _ = fs::remove_dir_all(&d);
    }

    /// `.git` files that point back at a folder the walk is in (an unpacked archive can hold them; a clone cannot).
    #[test]
    fn git_files_that_loop_end_at_once() {
        let d = fixture("loop");
        fs::create_dir_all(d.join("a")).unwrap();
        fs::write(d.join("a").join(".git"), "gitdir: ../evil\n").unwrap();
        // Two of them: each pass through refs/ would walk refs/ twice more, so a depth limit alone took hours.
        for x in ["x0", "x1"] {
            fs::create_dir_all(d.join("evil").join("refs").join(x)).unwrap();
            fs::write(d.join("evil").join("refs").join(x).join(".git"), "gitdir: ../..\n").unwrap();
        }
        // Many of them in one refs/: each would walk all the others again (2000 x 2000 folders).
        for i in 0..2000 {
            fs::create_dir_all(d.join("evil").join("refs").join(format!("y{i}"))).unwrap();
            fs::write(d.join("evil").join("refs").join(format!("y{i}")).join(".git"), "gitdir: ../..\n").unwrap();
        }
        let cfg = Config::default();
        let t = std::time::Instant::now();
        assert_eq!(fingerprint_with(&d, &cfg, Some(&[])), fingerprint_with(&d, &cfg, Some(&[])), "nothing changed");
        assert!(t.elapsed().as_secs() < 15, "{:?}", t.elapsed());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn unchanged_rows_are_reused_and_changed_ones_read_again() {
        let d = fixture("reuse");
        let cfg = Config::default();
        let found = [d.clone()];
        let first = status_cached(&d, &[], &found, &cfg);
        assert!(!first.reused && first.fingerprint != 0 && first.error.is_none());
        // Without a row, the tracked bin/ was left out by its name; now that git said it is no build output it counts.
        let second = status_cached(&d, std::slice::from_ref(&first), &found, &cfg);
        assert!(!second.reused && second.fingerprint != first.fingerprint);
        // Marked, so a reused row can be told from a fresh one.
        let prev = Repo { changed: 7, ..second };
        let again = status_cached(&d, std::slice::from_ref(&prev), &found, &cfg);
        assert!(again.reused && again.changed == 7);
        // A rebuild changes nothing but build output, so a reused row sizes it again.
        write(&d, "target/out", "rebuilt, bigger");
        let rebuilt = status_cached(&d, std::slice::from_ref(&prev), &found, &cfg);
        assert!(rebuilt.reused && rebuilt.junk_bytes() == 15, "{:?}", rebuilt.junk);

        // A worktree row is kept only while its main repo's row is in the scan.
        let wt = Repo { main_repo: Some(d.clone()), ..prev.clone() };
        assert!(status_cached(&d, std::slice::from_ref(&wt), &found, &cfg).reused);
        assert!(!status_cached(&d, std::slice::from_ref(&wt), &[], &cfg).reused);

        // A timeout stays an error, now saying why it was not tried again; other errors are tried again.
        let none = fingerprint_with(&d, &cfg, None);
        let timeout = Repo { error: Some("git took longer than 30 s and was stopped".into()), junk: vec![], fingerprint: none, ..prev.clone() };
        let kept = status_cached(&d, std::slice::from_ref(&timeout), &found, &cfg);
        assert!(kept.reused && kept.state().contains("took longer than") && kept.state().contains("not tried again"));
        let other = Repo { error: Some("fatal: detected dubious ownership".into()), ..timeout };
        let fresh = status_cached(&d, std::slice::from_ref(&other), &found, &cfg);
        assert!(!fresh.reused && fresh.error.is_none());

        write(&d, "a.txt", "changed");
        let fresh = status_cached(&d, std::slice::from_ref(&prev), &found, &cfg);
        assert!(!fresh.reused && fresh.changed == 1 && fresh.fingerprint != prev.fingerprint);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn gix_reads_what_git_reports() {
        let d = fixture("gix");
        let remote = bare_remote(&d);
        let backup = d.with_extension("backup.git");
        let other = d.with_extension("other");
        let wt = d.with_extension("wt");
        let empty = d.with_extension("empty");
        for p in [&backup, &other, &wt, &empty] { let _ = fs::remove_dir_all(p); }
        // Two remotes (backup sorts first), branches pushed, merged, unpushed, and history only the remote has.
        sh(&d, &["init", "-q", "--bare", backup.to_str().unwrap()]);
        sh(&d, &["remote", "add", "backup", backup.to_str().unwrap()]);
        sh(&d, &["branch", "merged"]);
        sh(&d, &["switch", "-q", "-c", "feature"]);
        for m in ["f1", "f2"] { sh(&d, &["commit", "-q", "--allow-empty", "-m", m]); }
        sh(&d, &["switch", "-q", "main"]);
        sh(&d, &["clone", "-q", remote.to_str().unwrap(), other.to_str().unwrap()]);
        sh(&other, &["commit", "-q", "--allow-empty", "-m", "remote only"]);
        sh(&other, &["push", "-q"]);
        sh(&d, &["fetch", "-q", "origin"]);
        sh(&d, &["worktree", "add", "-q", "-b", "side", wt.to_str().unwrap()]);
        sh(&wt, &["commit", "-q", "--allow-empty", "-m", "in worktree"]);
        // No commits yet, but a remote.
        sh(&d, &["init", "-q", empty.to_str().unwrap()]);
        sh(&empty, &["remote", "add", "origin", remote.to_str().unwrap()]);
        // No remote at all.
        let lonely = fixture("gix-lonely");

        for p in [&d, &wt, &other, &empty, &lonely] {
            assert_eq!(from_gix(p).unwrap(), from_git(p), "{}", p.display());
        }
        let (last, remotes, origin, unpushed) = from_gix(&d).unwrap();
        assert!(last.is_some() && remotes == ["backup", "origin"] && unpushed == 3);
        assert_eq!(origin, Some(normalize_url(remote.to_str().unwrap())));
        assert_eq!(from_gix(&empty).unwrap(), (None, vec!["origin".into()], Some(normalize_url(remote.to_str().unwrap())), 0));
        assert!(from_gix(&lonely).unwrap().1.is_empty());
        for p in [&d, &remote, &backup, &other, &wt, &empty, &lonely] { let _ = fs::remove_dir_all(p); }
    }

    /// Refs in reftable files and sha256 objects: read like git does (gitoxide or the git fallback), and seen by the fingerprint.
    #[test]
    fn other_repo_formats_read_like_git() {
        for (tag, format) in [("reftable", "--ref-format=reftable"), ("sha256", "--object-format=sha256")] {
            let d = std::env::temp_dir().join(format!("loose-ends-speed-{tag}-{}", std::process::id()));
            let remote = d.with_extension("remote.git");
            for p in [&d, &remote] { let _ = fs::remove_dir_all(p); }
            fs::create_dir_all(&d).unwrap();
            sh(&d, &["init", "-q", format]);
            sh(&d, &["init", "-q", "--bare", format, remote.to_str().unwrap()]);
            sh(&d, &["commit", "-q", "--allow-empty", "-m", "a"]);
            sh(&d, &["remote", "add", "origin", remote.to_str().unwrap()]);
            sh(&d, &["push", "-q", "-u", "origin", "main"]);
            sh(&d, &["commit", "-q", "--allow-empty", "-m", "b"]);
            let h = history(&d);
            assert_eq!(h, from_git(&d), "{tag}");
            assert!(h.0.is_some() && h.1.len() == 1 && h.3 == 1, "{tag}: {h:?}");
            let cfg = Config::default();
            let fp = || fingerprint_with(&d, &cfg, Some(&[]));
            for args in [&["branch", "x"][..], &["commit", "-q", "--allow-empty", "-m", "c"]] {
                let before = fp();
                sh(&d, args);
                assert_ne!(fp(), before, "{tag}: {args:?}");
            }
            for p in [&d, &remote] { let _ = fs::remove_dir_all(p); }
        }
    }
}
