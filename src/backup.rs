//! Backup of the files no remote has: ignored files and folders that are not build output
//! (`Repo::local_files`, the "Only here" column).

use crate::{NESTED_JUNK, Repo, civil, find_repos, fmt_bytes, git, now, run, status, tar, tar_safe};
use rayon::prelude::*;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Shown wherever a backup can be started.
pub const BACKUP_WARNING: &str = "The backup holds secrets such as .env files, keys and local databases, unencrypted. \
Store it somewhere safe, such as an encrypted or offline drive, not in a shared or synced folder.";

pub const BACKUP_TASK: &str = "loose-ends-backup";

#[derive(Clone, Debug)]
pub struct Backup {
    pub archive: PathBuf,
    /// Files in the archive (folders not counted) and their total size.
    pub files: usize,
    pub bytes: u64,
    /// What was left out, and why.
    pub skipped: Vec<String>,
}

impl Backup {
    pub fn summary(&self) -> String {
        let mut s = format!("Backed up {} file(s), {}, to {}.", self.files, fmt_bytes(self.bytes), self.archive.display());
        if !self.skipped.is_empty() { s += &format!(" Not backed up: {}", self.skipped.join("; ")); }
        s
    }
}

/// Archive names use '/' on every system.
fn slash(rel: &Path) -> String {
    rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
}

/// A name tar takes literally: no option or `@archive` look-alike, no wildcard, and on Windows ASCII
/// only, since bsdtar there maps other letters to look-alikes (`ā.txt` packs `a.txt`) or crashes.
fn safe(name: &str) -> bool {
    tar_safe(name) && !name.starts_with('@') && (name.is_ascii() || !cfg!(windows))
}

/// Whether Windows' tar can pack a file of this name found inside a folder. It stores the name intact,
/// but crashes on a letter the ANSI code page has no stand-in for (`会议.md`, `ж.txt`; `ā.txt` is fine).
#[cfg(windows)]
fn tar_can_read(name: &OsStr) -> bool {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn WideCharToMultiByte(cp: u32, flags: u32, wide: *const u16, len: i32, out: *mut u8, size: i32, default: *const u8, used_default: *mut i32) -> i32;
    }
    if name.as_encoded_bytes().is_ascii() { return true }
    let w: Vec<u16> = name.encode_wide().collect();
    let mut used_default = 0;
    // SAFETY: `w` holds `w.len()` units; with no output buffer the call only measures the result.
    // A UTF-8 code page fails the call (it takes no `used_default`), which counts as unreadable.
    let n = unsafe { WideCharToMultiByte(0, 0, w.as_ptr(), w.len() as i32, std::ptr::null_mut(), 0, std::ptr::null(), &mut used_default) };
    n > 0 && used_default == 0
}

#[cfg(not(windows))]
fn tar_can_read(_: &OsStr) -> bool {
    true
}

/// Each repo's folder in the archive: its folder name, plus as many parent folders as it takes for
/// no repo's folder to equal, or sit inside, another's (ignoring case, as Windows does when unpacking).
/// `None` for repos that cannot be told apart that way, such as `C:\dev\app` and `D:\dev\app`.
fn labels(paths: &[PathBuf]) -> Vec<Option<String>> {
    let names: Vec<Vec<String>> = paths.iter().map(|p| p.components().filter_map(|c| match c {
        Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
        _ => None,
    }).collect()).collect();
    let label = |i: usize, k: &[usize]| names[i][names[i].len().saturating_sub(k[i])..].join("/");
    let clash = |a: &str, b: &str| a == b || (b.len() > a.len() && b.starts_with(a) && b.as_bytes()[a.len()] == b'/');
    let (mut k, mut keep) = (vec![1; paths.len()], vec![true; paths.len()]);
    loop {
        let l: Vec<String> = (0..paths.len()).map(|i| label(i, &k).to_lowercase()).collect();
        let grow: Vec<usize> = (0..l.len())
            .filter(|&i| keep[i] && (0..l.len()).any(|j| i != j && keep[j] && (clash(&l[i], &l[j]) || clash(&l[j], &l[i])))).collect();
        if grow.is_empty() { return (0..paths.len()).map(|i| keep[i].then(|| label(i, &k))).collect() }
        let before = k.clone();
        for &i in &grow {
            if k[i] < names[i].len() { k[i] += 1 }
        }
        // Out of parent folders: leave out only these repos, not the whole backup.
        if k == before { for i in grow { keep[i] = false } }
    }
}

/// One included file or folder, as `walk` finds it.
#[derive(Default)]
struct Entry {
    /// Archive names, as tar will list them.
    names: Vec<String>,
    /// Build output found inside, for tar to leave out.
    excludes: Vec<String>,
    /// Also left out, and reported with why: symlinks and junctions (Windows' tar follows a junction out of the
    /// repo) and sockets (GNU tar skips them, so the read-back check would miss them).
    left_out: Vec<(String, &'static str)>,
    /// Why tar cannot pack this entry: something inside it cannot be read, or has a name Windows' tar cannot
    /// read. tar would fail and so stop the backup of every repo; an exclude does not help, since Windows'
    /// tar still stats what it excludes.
    unreadable: Option<String>,
    files: usize,
    bytes: u64,
}

/// Collect `path` and everything below it into `e`, except the repo's build output (`skip`) and,
/// at any depth, folders named like build output in every ecosystem. The repo's own list stops at
/// a worktree or clone inside the folder, and misses build output that one does not ignore.
// shortcut: inside such a nested repo only those names count (its .NET bin/obj are backed up), and one it
// tracks is left out too; read nested repos with status() if that matters.
fn walk(path: &Path, name: String, skip: &[String], e: &mut Entry) {
    // Another user's files (a Docker volume, a root-owned key) or a locked one.
    let unreadable = |e: &mut Entry, name: String| { e.unreadable.get_or_insert(format!("{name} cannot be read")); };
    let Ok(m) = fs::symlink_metadata(path) else { return unreadable(e, name) };
    if m.file_type().is_symlink() {
        return e.left_out.push((name, "a link; what it points to is not backed up"));
    }
    #[cfg(unix)]
    if std::os::unix::fs::FileTypeExt::is_socket(&m.file_type()) {
        return e.left_out.push((name, "a socket"));
    }
    if !m.is_dir() {
        // Only regular files are opened: opening a named pipe waits for a writer.
        if m.is_file() && fs::File::open(path).is_err() { return unreadable(e, name) }
        e.names.push(name);
        (e.files, e.bytes) = (e.files + 1, e.bytes + m.len());
        return;
    }
    // Each level costs stack (a debug build overflowed a 1 MB stack before 128), and an unpacked archive can nest
    // thousands deep: such a folder is left out whole, as one exclude.
    if name.matches('/').count() >= 64 { return e.left_out.push((name, "more than 64 folders deep")) }
    let Ok(rd) = fs::read_dir(path) else { return unreadable(e, name) };
    for d in rd.flatten() {
        let file = d.file_name();
        let n = format!("{name}/{}", file.to_string_lossy());
        if !tar_can_read(&file) { e.unreadable.get_or_insert(format!("Windows' tar cannot read the name {n}")); continue }
        if skip.contains(&n) { continue }
        let p = d.path();
        // The same test as status(), so a clone the row counts as only here is in the backup.
        if NESTED_JUNK.contains(&file.to_string_lossy().as_ref()) && d.file_type().is_ok_and(|t| t.is_dir()) && !crate::holds_repo(&p) {
            e.excludes.push(n);
            continue;
        }
        walk(&p, n, skip, e);
    }
    e.names.push(name);
}

/// The archive as read back holds every expected entry, nothing else and no build output. Names tar may
/// print differently (non-ASCII: Windows' bsdtar prints them in the ANSI code page, GNU tar escapes them
/// in a C locale) are checked by count only.
fn check_listing(listing: &str, expected: &[String], excluded: &[String]) -> Result<(), String> {
    let entries: Vec<&str> = listing.lines().map(|l| l.trim_end_matches('/')).filter(|l| !l.is_empty()).collect();
    let set: HashSet<&str> = entries.iter().copied().collect();
    let plain = |n: &str| n.bytes().all(|b| (b' '..=b'~').contains(&b) && b != b'\\');
    if let Some(m) = expected.iter().find(|e| plain(e) && !set.contains(e.as_str())) {
        return Err(format!("backup check failed, missing: {m}"));
    }
    if let Some(e) = entries.iter().find(|e| excluded.iter().any(|x| e.strip_prefix(x.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('/')))) {
        return Err(format!("backup check failed: build output {e} is in it"));
    }
    // More entries than expected: tar followed a link, or files appeared while it ran.
    if entries.len() != expected.len() {
        return Err(format!("backup check failed: {} entries, expected {}", entries.len(), expected.len()));
    }
    Ok(())
}

/// Windows' absolute() also resolves `..`; on Linux only canonicalize() does.
fn normal(p: &Path) -> Result<PathBuf, String> {
    if cfg!(windows) { std::path::absolute(p) } else { fs::canonicalize(p) }.map_err(|e| format!("{}: {e}", p.display()))
}

/// Pack the ignored files and folders of `repos` that are not build output into a new
/// `<dir>/loose-ends-backup-YYYY-MM-DD-HHMM.tar.gz` (UTC), as `<repo folder>/<path in the repo>`.
/// Each repo is read fresh. The archive is read back and checked, and deleted if the check fails.
/// Leaves the repos untouched.
pub fn backup_local_files(repos: &[PathBuf], dir: &Path) -> Result<Backup, String> {
    let mut skipped = Vec::new();
    let mut paths: Vec<PathBuf> = repos.iter().filter_map(|p| normal(p).map_err(|e| skipped.push(e)).ok()).collect();
    // On Windows `C:\Code\app` and `c:\code\APP` are one repo.
    let key = |p: &PathBuf| -> OsString { if cfg!(windows) { p.to_string_lossy().to_lowercase().into() } else { p.clone().into() } };
    paths.sort_by_key(key);
    paths.dedup_by_key(|p| key(p));
    let fresh: Vec<Repo> = paths.par_iter().map(|p| status(p)).collect();
    let mut with_files = Vec::new();
    for r in fresh {
        match &r.error {
            Some(e) => skipped.push(format!("{}: {}", r.path.display(), e.lines().next().unwrap_or(""))),
            None if r.path.file_name().is_none() => skipped.push(format!("{}: a repo at a drive root", r.path.display())),
            None if r.local_files.is_empty() => {}
            // Windows' tar gets its arguments in the ANSI code page, which turns `ā` into `a`: it would pack another folder.
            // shortcut: such repos are skipped; pass tar relative -C paths from a shared ASCII-named folder if users need them.
            None if cfg!(windows) && !r.path.to_string_lossy().is_ascii() =>
                skipped.push(format!("{}: Windows' tar cannot reach a folder with non-ASCII letters in its path", r.path.display())),
            None => with_files.push(r),
        }
    }
    let labels = labels(&with_files.iter().map(|r| r.path.clone()).collect::<Vec<_>>());

    // Per repo: the folder tar changes into and the names below it.
    let mut groups: Vec<(PathBuf, Vec<String>)> = Vec::new();
    let (mut excludes, mut expected, mut files, mut bytes) = (Vec::new(), Vec::new(), 0, 0);
    for (r, label) in with_files.iter().zip(&labels) {
        let Some(label) = label else {
            skipped.push(format!("{}: cannot be told apart from another repo in the backup (same folders on another drive?)", r.path.display()));
            continue;
        };
        let name = |p: &Path| format!("{label}/{}", slash(p.strip_prefix(&r.path).unwrap_or(p)));
        let mut names = Vec::new();
        for f in &r.local_files {
            let n = name(&f.path);
            let junk: Vec<String> = r.junk.iter().filter(|j| j.path.starts_with(&f.path)).map(|j| name(&j.path)).collect();
            let mut e = Entry::default();
            walk(&f.path, n.clone(), &junk, &mut e);
            let excl: Vec<String> = junk.into_iter().chain(e.excludes).chain(e.left_out.iter().map(|l| l.0.clone())).collect();
            if let Some(bad) = std::iter::once(&n).chain(&excl).find(|s| !safe(s)) {
                skipped.push(format!("{n} (tar would misread the name {bad})"));
                continue;
            }
            if let Some(why) = e.unreadable {
                skipped.push(format!("{n} (all of it: {why})"));
                continue;
            }
            skipped.extend(e.left_out.iter().map(|(l, why)| format!("{l} ({why})")));
            if e.names.is_empty() { continue } // the entry itself is left out
            (files, bytes) = (files + e.files, bytes + e.bytes);
            expected.extend(e.names);
            names.push(n);
            excludes.extend(excl);
        }
        if !names.is_empty() {
            let parent = r.path.ancestors().nth(label.split('/').count()).expect("a label is a suffix of the path");
            groups.push((parent.to_path_buf(), names));
        }
    }
    if groups.is_empty() {
        let why = if skipped.is_empty() { String::new() } else { format!(" (not backed up: {})", skipped.join("; ")) };
        return Err(format!("nothing to back up: no repo has files that exist only here{why}"));
    }

    fs::create_dir_all(dir).map_err(|e| format!("backup folder: {e}"))?;
    let dir = std::path::absolute(dir).map_err(|e| e.to_string())?;
    // Secrets in a work tree would go out with the next `git add .` and push.
    if git(&dir, &["rev-parse", "--is-inside-work-tree"]).is_ok_and(|o| o.trim() == "true") {
        return Err(format!("{} is inside a git repo, where the backup could be committed and pushed; choose a folder outside any repo", dir.display()));
    }
    let t = now();
    let (y, m, d) = civil(t.div_euclid(86_400));
    let mins = t.rem_euclid(86_400) / 60;
    // shortcut: the time in the name is UTC (std has no time zones); switch to local time if it confuses users.
    let stem = format!("loose-ends-backup-{y:04}-{m:02}-{d:02}-{:02}{:02}", mins / 60, mins % 60);
    // Claiming the name with create_new never overwrites, even with the weekly task running at the same time.
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600); // never readable by others, not even while tar writes
    let mut n = 1;
    let out = loop {
        let p = dir.join(if n == 1 { format!("{stem}.tar.gz") } else { format!("{stem}-{n}.tar.gz") });
        match opts.open(&p) {
            Ok(_) => break p,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(format!("{}: {e}", p.display())),
        }
    };

    // tar runs in the backup folder and gets ASCII file names only: Windows' tar would turn letters
    // outside the ANSI code page in a full path (`ā`) into look-alikes, and write somewhere else.
    let file = |p: &Path| p.file_name().expect("named above").to_owned();
    // Names go to tar in list files, not on the command line, which holds about 32,000 characters on Windows and
    // about 2 MB on Linux: too few for a repo with thousands of ignored files. Removed again after tar ran.
    let mut lists = Vec::new();
    let mut cmd = tar();
    cmd.current_dir(&dir).arg("-czf").arg(file(&out));
    let fail = |msg: String| { let _ = fs::remove_file(&out); Err(msg) };
    // Like the archive: never through a link someone planted in the backup folder, and (on Linux) readable only by
    // the user, since the names of secret files are in them.
    let write = |p: &Path, text: String| std::io::Write::write_all(&mut opts.open(p)?, text.as_bytes());
    let written = if cfg!(windows) {
        lists = vec![out.with_extension("files"), out.with_extension("exclude")];
        let names: String = groups.iter().map(|(parent, names)| format!("-C\n{}\n{}\n", parent.display(), names.join("\n"))).collect();
        cmd.arg("-X").arg(file(&lists[1])).arg("-T").arg(file(&lists[0]));
        write(&lists[0], names).and_then(|_| write(&lists[1], excludes.join("\n")))
    } else {
        for e in &excludes { cmd.args(["--exclude", e]); }
        // GNU tar splits a `-C dir` line in a list at spaces, so each repo folder gets its own NUL-separated list
        // (names may hold line breaks), and `-C` on the command line applies to the list after it.
        cmd.args(["--null", "--verbatim-files-from"]);
        groups.iter().enumerate().try_for_each(|(i, (parent, names))| {
            let list = out.with_extension(format!("{i}.files"));
            cmd.arg("-C").arg(parent).arg("-T").arg(&list);
            lists.push(list.clone());
            write(&list, names.iter().map(|n| format!("{n}\0")).collect::<String>())
        })
    };
    if let Err(e) = written {
        for l in &lists { let _ = fs::remove_file(l); }
        return fail(format!("backup folder: {e}"));
    }
    let res = run(&mut cmd, 3600);
    for l in &lists { let _ = fs::remove_file(l); }
    match res {
        Ok((true, _, _)) => {}
        Ok((false, _, err)) if err.trim().is_empty() => return fail("tar stopped without a message".into()),
        Ok((false, _, err)) => return fail(format!("tar failed: {}", err.trim())),
        Err(e) => return fail(e),
    }
    if !fs::metadata(&out).is_ok_and(|m| m.len() > 0) { return fail("tar wrote nothing into the backup file".into()) }
    #[cfg(unix)]
    let _ = fs::set_permissions(&out, std::os::unix::fs::PermissionsExt::from_mode(0o600));
    let listing = match run(tar().current_dir(&dir).arg("-tzf").arg(file(&out)), 3600) {
        Ok((true, o, _)) => o,
        Ok((false, _, err)) => return fail(format!("could not read the backup back: {}", err.trim())),
        Err(e) => return fail(e),
    };
    if let Err(e) = check_listing(&listing, &expected, &excludes) { return fail(e) }
    Ok(Backup { archive: out, files, bytes, skipped })
}

/// What the weekly task runs (`loose-ends --backup DIR ROOTS...`): back up every repo below `roots`.
/// There is no window, so problems go to `<dir>/last-backup-error.txt`, which a clean run removes.
/// `settings_error`: why the settings file was not used ([`crate::Config::load`]), reported the same way.
pub fn scheduled_backup(dir: &Path, roots: &[PathBuf], settings_error: Option<&str>) -> Result<Backup, String> {
    let res = backup_local_files(&find_repos(roots), dir);
    let file = dir.join("last-backup-error.txt");
    let err = match &res { Ok(b) => b.skipped.join("\n"), Err(e) => e.clone() };
    let err = settings_error.into_iter().chain([err.as_str()]).filter(|e| !e.is_empty()).collect::<Vec<_>>().join("\n");
    if err.is_empty() {
        let _ = fs::remove_file(&file);
    } else {
        let _ = fs::create_dir_all(dir);
        let _ = fs::write(&file, err);
    }
    res
}

/// `schtasks` arguments that run `exe --backup DIR ROOTS` every Monday at 10:05.
pub fn windows_backup_args(exe: &Path, dir: &Path, roots: &[PathBuf]) -> Result<Vec<String>, String> {
    let q = crate::task_quote;
    let tr = std::iter::once(format!("{} --backup {}", q(exe), q(dir))).chain(roots.iter().map(|r| q(r))).collect::<Vec<_>>().join(" ");
    if tr.encode_utf16().count() > 261 {
        return Err("path to the program plus folders is longer than Windows allows for a task (261 characters); move the program or the backup folder to a shorter path".into());
    }
    Ok(["/Create", "/F", "/SC", "WEEKLY", "/D", "MON", "/ST", "10:05", "/TN", BACKUP_TASK, "/TR", &tr].map(String::from).to_vec())
}

/// A crontab line for Linux. No DISPLAY: the backup opens no window. `config_home` is the window's
/// `XDG_CONFIG_HOME`, which cron does not set: without it the weekly run would read other settings.
pub fn backup_cron_line(exe: &Path, dir: &Path, roots: &[PathBuf], config_home: Option<&Path>) -> String {
    // Single quotes for the shell; cron itself would turn a bare % into a newline.
    let q = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', r"'\''").replace('%', r"\%"));
    // Like Config::path, which ignores a relative one.
    let env = config_home.filter(|c| c.has_root()).map(|c| format!("XDG_CONFIG_HOME={} ", q(c))).unwrap_or_default();
    let args = [q(exe), "--backup".into(), q(dir)].into_iter().chain(roots.iter().map(|r| q(r))).collect::<Vec<_>>();
    format!("5 10 * * 1 {env}{}", args.join(" "))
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

    fn repo(d: &Path, files: &[(&str, &str)], gitignore: &str) {
        for (f, text) in files {
            let p = d.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
        fs::write(d.join(".gitignore"), gitignore).unwrap();
        sh(d, &["init", "-q"]);
        sh(d, &["add", "."]);
        sh(d, &["commit", "-qm", "init"]);
    }

    fn listing(archive: &Path) -> String {
        run(tar().current_dir(archive.parent().unwrap()).arg("-tzf").arg(archive.file_name().unwrap()), 60).unwrap().1
    }

    fn fixture_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("loose-ends-backup-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        root
    }

    #[test]
    fn backs_up_only_local_files_of_same_named_repos() {
        let root = fixture_root("same");
        let (one, two, out) = (root.join("one").join("app"), root.join("two").join("app"), root.join("out"));
        repo(&one, &[("a.txt", "x"), (".env", "SECRET=1"), ("local/notes.txt", "n"), ("local/über.txt", "u"),
            ("local/tool/node_modules/x/i.js", "j"), ("target/debug/big", "b"), ("notes[old].txt", "z")], ".env\nlocal/\ntarget/\nnotes*.txt\n");
        repo(&two, &[("b.txt", "x"), (".env", "OTHER=2")], ".env\n");

        // The same repo twice, and on Windows also spelled in other case: backed up once.
        let mut repos = vec![one.clone(), two.clone(), one.clone()];
        if cfg!(windows) { repos.push(one.to_string_lossy().to_uppercase().into()) }
        let b = backup_local_files(&repos, &out).unwrap();
        let name = b.archive.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("loose-ends-backup-") && name.ends_with(".tar.gz") && name.len() == "loose-ends-backup-2026-11-28-1405.tar.gz".len(), "{name}");
        let list = listing(&b.archive);
        let entries: Vec<&str> = list.lines().map(|l| l.trim_end_matches('/')).collect();
        for e in ["one/app/.env", "one/app/local", "one/app/local/notes.txt", "two/app/.env"] {
            assert!(entries.contains(&e), "{e} missing from {list}");
        }
        for bad in ["node_modules", "target", "a.txt", "b.txt", "/.git", "notes["] {
            assert!(!list.contains(bad), "{bad} is in {list}");
        }
        // .env twice, notes.txt, über.txt; notes[old].txt is reported, not silently dropped.
        assert_eq!((b.files, b.bytes), (4, 8 + 7 + 1 + 1));
        assert!(b.skipped.iter().any(|s| s.contains("notes[old].txt")), "{:?}", b.skipped);
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&b.archive).unwrap().permissions()) & 0o777, 0o600);

        // A second backup in the same minute gets its own file.
        let again = backup_local_files(std::slice::from_ref(&two), &out).unwrap();
        assert!(again.archive != b.archive && b.archive.exists());

        // Never into a work tree, where it could be committed.
        assert!(backup_local_files(std::slice::from_ref(&two), &one.join("backups")).unwrap_err().contains("inside a git repo"));

        // The weekly run: problems go to a file, a clean run removes it.
        let weekly = root.join("weekly");
        let err_file = weekly.join("last-backup-error.txt");
        assert!(scheduled_backup(&weekly, &[root.join("out")], None).unwrap_err().contains("nothing to back up"));
        assert!(fs::read_to_string(&err_file).unwrap().contains("nothing to back up"));
        // A broken settings file falls back to the defaults; nobody sees this run, so the file says why.
        scheduled_backup(&weekly, &[root.join("two")], Some("Settings in x not used")).unwrap();
        assert_eq!(fs::read_to_string(&err_file).unwrap(), "Settings in x not used");
        let w = scheduled_backup(&weekly, &[root.join("two")], None).unwrap();
        assert!(w.archive.starts_with(std::path::absolute(&weekly).unwrap()) && !err_file.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn leaves_out_links_and_build_output_of_nested_repos() {
        let root = fixture_root("nested");
        let (app, out) = (root.join("app"), root.join("out"));
        repo(&app, &[("a.txt", "x"), (".env", "S=1"), ("local/notes.txt", "n"), ("local/tool/keep.txt", "k"),
            ("local/tool/node_modules/x/i.js", "j")], ".env\nlocal/\n.worktrees/\n");
        // A clone in an ignored folder, and a worktree in one, with build output git does not ignore there.
        sh(&app.join("local").join("tool"), &["init", "-q"]);
        sh(&app, &["worktree", "add", "-q", ".worktrees/feat"]);
        for f in ["target/debug/big.bin", "node_modules/y.js"] {
            let p = app.join(".worktrees").join("feat").join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "b").unwrap();
        }
        // A link to a folder outside the repo: Windows' tar would pack what it points to.
        let outside = root.join("outside");
        fs::create_dir_all(outside.join("deep")).unwrap();
        fs::write(outside.join("deep").join("secret.txt"), "s").unwrap();
        let link = app.join("local").join("j");
        #[cfg(windows)]
        assert!(Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&link).arg(&outside).output().unwrap().status.success());
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        let b = backup_local_files(std::slice::from_ref(&app), &out).unwrap();
        let list = listing(&b.archive);
        let entries: Vec<&str> = list.lines().map(|l| l.trim_end_matches('/')).collect();
        for e in ["app/.env", "app/local/notes.txt", "app/local/tool/keep.txt", "app/.worktrees/feat/a.txt"] {
            assert!(entries.contains(&e), "{e} missing from {list}");
        }
        for bad in ["node_modules", "target", "secret", "local/j"] {
            assert!(!list.contains(bad), "{bad} is in {list}");
        }
        assert!(b.skipped.iter().any(|s| s.starts_with("app/local/j ")), "{:?}", b.skipped);
        let _ = fs::remove_dir_all(&root);
    }

    /// A Docker volume owned by another user, a root-owned key: tar fails on what it cannot read, which stopped
    /// the backup of every repo, every week. Now the included folder or file holding it is left out, and reported.
    #[test]
    fn what_cannot_be_read_is_left_out_not_the_whole_backup() {
        let root = fixture_root("denied");
        let (app, other, out) = (root.join("app"), root.join("other"), root.join("out"));
        repo(&app, &[("a.txt", "x"), ("volumes/uploads/a.png", "p"), ("volumes/db/pgfile", "d"), ("key.pem", "k"), ("local/n.txt", "n")],
            "volumes/\nkey.pem\nlocal/\n");
        repo(&other, &[("b.txt", "x"), (".env", "S=1")], ".env\n");
        let denied = [app.join("volumes/db"), app.join("key.pem")];
        let deny = |on: bool| for p in &denied {
            #[cfg(windows)]
            assert!(Command::new("icacls").arg(p).args(if on { ["/deny", "*S-1-1-0:(R)"] } else { ["/remove:d", "*S-1-1-0"] }).output().unwrap().status.success());
            #[cfg(unix)]
            fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(if on { 0 } else { 0o755 })).unwrap();
        };
        deny(true);
        // Root reads everything: then there is nothing to test.
        if fs::read_dir(&denied[0]).is_err() {
            let b = backup_local_files(&[app.clone(), other.clone()], &out);
            deny(false);
            let b = b.unwrap();
            let list = listing(&b.archive);
            assert!(list.lines().any(|l| l == "app/local/n.txt") && list.lines().any(|l| l == "other/.env"), "{list}");
            assert!(!list.contains("volumes") && !list.contains("key.pem"), "{list}");
            for s in ["app/volumes (all of it: app/volumes/db cannot be read)", "app/key.pem (all of it: app/key.pem cannot be read)"] {
                assert!(b.skipped.iter().any(|x| x == s), "{:?}", b.skipped);
            }
        }
        deny(false);
        let _ = fs::remove_dir_all(&root);
    }

    /// GNU tar skips a socket (a dev database's, in an ignored folder) with a warning, so the read-back check
    /// found it missing and threw away the whole backup.
    #[cfg(unix)]
    #[test]
    fn a_socket_is_left_out() {
        let root = fixture_root("sock");
        let (app, out) = (root.join("app"), root.join("out"));
        repo(&app, &[("a.txt", "x"), (".pgdata/PG_VERSION", "17")], ".pgdata/\n");
        let _listener = std::os::unix::net::UnixListener::bind(app.join(".pgdata/.s.PGSQL.5432")).unwrap();
        let b = backup_local_files(std::slice::from_ref(&app), &out).unwrap();
        assert!(listing(&b.archive).lines().any(|l| l == "app/.pgdata/PG_VERSION"));
        assert!(b.skipped.iter().any(|s| s.starts_with("app/.pgdata/.s.PGSQL.5432 (a socket")), "{:?}", b.skipped);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_very_deep_folder_is_left_out_whole() {
        let root = fixture_root("deep");
        let (app, out) = (root.join("app"), root.join("out"));
        repo(&app, &[("a.txt", "x"), ("local/notes.txt", "n")], "local/\n");
        let leaf = (0..200).fold(app.join("local"), |p, _| p.join("d"));
        fs::create_dir_all(&leaf).unwrap();
        fs::write(leaf.join("deep.txt"), "x").unwrap();
        let b = backup_local_files(std::slice::from_ref(&app), &out).unwrap();
        assert!(listing(&b.archive).lines().any(|l| l == "app/local/notes.txt"));
        let deep: Vec<&String> = b.skipped.iter().filter(|s| s.contains("folders deep")).collect();
        assert_eq!(deep.len(), 1, "{:?}", b.skipped);
        fs::remove_file(leaf.join("deep.txt")).unwrap();
        for p in leaf.ancestors().take_while(|p| p.starts_with(app.join("local"))) { let _ = fs::remove_dir(p); }
        let _ = fs::remove_dir_all(&root);
    }

    /// status() keeps a build-named folder that holds a clone out of the build output; so must the backup.
    #[test]
    fn backs_up_a_clone_inside_a_build_named_folder() {
        let root = fixture_root("clone");
        let (app, out) = (root.join("app"), root.join("out"));
        repo(&app, &[("a.txt", "x"), ("local/notes.txt", "n"), ("local/node_modules/dep/only-copy.rs", "c")], "local/\n");
        sh(&app.join("local/node_modules/dep"), &["init", "-q"]);
        assert!(status(&app).junk.is_empty());
        let b = backup_local_files(std::slice::from_ref(&app), &out).unwrap();
        let list = listing(&b.archive);
        for e in ["app/local/notes.txt", "app/local/node_modules/dep/only-copy.rs", "app/local/node_modules/dep/.git/HEAD"] {
            assert!(list.lines().any(|l| l == e), "{e} missing from {list}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_name_tar_cannot_handle_leaves_the_other_repos_backed_up() {
        let root = fixture_root("names");
        let (plain, cjk, odd, out) = (root.join("plain"), root.join("cjk"), root.join("ā").join("app"), root.join("out").join("ā"));
        // Thousands of ignored files: more names than Windows' command line holds.
        let objs: Vec<String> = (0..2000).map(|i| format!("src/module_number_{i}.o")).collect();
        let mut files: Vec<(&str, &str)> = objs.iter().map(|f| (f.as_str(), "")).collect();
        files.extend([("src/main.c", "int main;"), (".env", "S=1")]);
        repo(&plain, &files, ".env\n*.o\n");
        repo(&cjk, &[("notes/会议.md", "m")], "notes/\n");
        // Windows' tar reads `ā` as `a`, so it would pack the decoy, and write the archive into out/a.
        repo(&odd, &[(".env", "REAL")], ".env\n");
        repo(&root.join("a").join("app"), &[(".env", "DECOY")], ".env\n");
        fs::create_dir_all(root.join("out").join("a")).unwrap();

        let b = backup_local_files(&[plain.clone(), cjk.clone(), odd.clone()], &out).unwrap();
        assert!(b.archive.starts_with(std::path::absolute(&out).unwrap()) && fs::metadata(&b.archive).unwrap().len() > 0);
        assert!(fs::read_dir(root.join("out").join("a")).unwrap().next().is_none());
        assert!(listing(&b.archive).lines().any(|l| l == "plain/.env"));
        let cjk_ok = tar_can_read(OsStr::new("会议.md"));
        assert_eq!(b.skipped.iter().any(|s| s.starts_with("cjk/notes ")), !cjk_ok, "{:?}", b.skipped);
        assert_eq!(b.skipped.iter().any(|s| s.contains("non-ASCII")), cfg!(windows), "{:?}", b.skipped);
        assert_eq!(b.files, 2001 + usize::from(cjk_ok) + usize::from(!cfg!(windows)));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn same_folder_names_get_parent_folders() {
        let l = |ps: &[&str]| labels(&ps.iter().map(PathBuf::from).collect::<Vec<_>>()).into_iter()
            .map(|o| o.unwrap_or_else(|| "-".into())).collect::<Vec<_>>();
        assert_eq!(l(&["/x/one/app", "/x/two/app", "/y/lib"]), ["one/app", "two/app", "lib"]);
        // A repo named like another repo's parent folder must not end up holding that repo.
        assert_eq!(l(&["/c/work/app", "/d/app", "/e/work"]), ["c/work/app", "d/app", "e/work"]);
        // Folders differing only in case would merge when unpacked on Windows.
        assert_eq!(l(&["/a/App", "/b/app"]), ["a/App", "b/app"]);
        // Cannot be told apart: left out rather than mixed into one folder, and the others are still backed up.
        assert_eq!(l(&["/x", "/x/x", "/y/lib"]), ["-", "-", "lib"]);
        #[cfg(windows)]
        assert_eq!(l(&[r"C:\dev\app", r"D:\dev\app", r"C:\lib"]), ["-", "-", "lib"]);
    }

    #[test]
    fn names_tar_would_misread_are_refused() {
        assert!(safe("app/.env") && safe("my app/local/notes.txt"));
        for bad in ["-rf/x", "@other.tar", "app/a*", "app/[x]", r"app\x"] { assert!(!safe(bad), "{bad}"); }
        assert_eq!(safe("app/ā.txt"), !cfg!(windows));
        assert!(tar_can_read(OsStr::new("ok.txt")));
    }

    #[test]
    fn read_back_check_catches_missing_and_build_output() {
        let expected: Vec<String> = ["app/.env", "app/local", "app/local/über.txt"].map(String::from).to_vec();
        let excluded = vec!["app/local/node_modules".to_string()];
        let good = "app/.env\r\napp/local/\r\napp/local/\u{FFFD}ber.txt\r\n";
        assert!(check_listing(good, &expected, &excluded).is_ok());
        assert!(check_listing("app/local/\napp/x\napp/y\n", &expected, &excluded).unwrap_err().contains("missing: app/.env"));
        assert!(check_listing("app/.env\napp/local/\n", &expected, &excluded).unwrap_err().contains("2 entries, expected 3"));
        assert!(check_listing(&format!("{good}app/local/node_modules/x.js\n"), &expected, &excluded).unwrap_err().contains("build output"));
        // Entries nobody expected, such as what a junction points to.
        assert!(check_listing(&format!("{good}app/local/j/secret.txt\n"), &expected, &excluded).unwrap_err().contains("4 entries, expected 3"));
        let notes = [expected.clone(), vec!["app/local/node_modules_notes".into()]].concat();
        assert!(check_listing(&format!("{good}app/local/node_modules_notes\n"), &notes, &excluded).is_ok());
    }

    #[test]
    fn weekly_backup_commands() {
        let a = windows_backup_args(Path::new(r"C:\Tools\loose-ends.exe"), Path::new(r"E:\"), &[PathBuf::from(r"D:\Dev")]).unwrap();
        assert_eq!(a.last().unwrap(), r#""C:\Tools\loose-ends.exe" --backup "E:\\" "D:\Dev""#);
        assert!(a.iter().any(|x| x == "10:05") && a.iter().any(|x| x == BACKUP_TASK));
        assert!(windows_backup_args(Path::new(&"x".repeat(250)), Path::new("b"), &[]).is_err());
        let cron = |config_home: Option<&str>| backup_cron_line(Path::new("/opt/le"), Path::new("/b"), &[PathBuf::from("/home/u/it's 100%")], config_home.map(Path::new));
        assert_eq!(cron(None), r"5 10 * * 1 '/opt/le' --backup '/b' '/home/u/it'\''s 100\%'");
        assert_eq!(cron(Some("rel")), cron(None));
        assert_eq!(cron(Some("/home/u/my dots")), r"5 10 * * 1 XDG_CONFIG_HOME='/home/u/my dots' '/opt/le' --backup '/b' '/home/u/it'\''s 100\%'");
    }

    /// More single ignored files than fit on Linux's command line (about 2 MB): the names go to tar in a list.
    #[cfg(unix)]
    #[test]
    fn backs_up_more_files_than_fit_on_a_command_line() {
        let root = fixture_root("many");
        let (d, out) = (root.join("app"), root.join("out"));
        repo(&d, &[("a.txt", "x")], "*.log\n");
        let pad = "x".repeat(70);
        for i in 0..40_000 { fs::write(d.join(format!("{i:05}-{pad}.log")), "").unwrap(); }
        let b = backup_local_files(std::slice::from_ref(&d), &out).unwrap();
        assert_eq!(b.files, 40_000);
        assert_eq!(fs::read_dir(&out).unwrap().count(), 1, "the name lists are removed");
        let _ = fs::remove_dir_all(&root);
    }
}
