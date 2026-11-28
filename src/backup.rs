//! Backup of the files no remote has: ignored files and folders that are not build output
//! (`Repo::local_files`, the "Only here" column).

use crate::{Repo, civil, find_repos, fmt_bytes, git, now, run, status, tar, tar_safe};
use rayon::prelude::*;
use std::collections::HashSet;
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

/// Each repo's folder in the archive: its folder name, plus as many parent folders as it takes for
/// no repo's folder to equal, or sit inside, another's (ignoring case, as Windows does when unpacking).
fn labels(paths: &[PathBuf]) -> Result<Vec<String>, String> {
    let names: Vec<Vec<String>> = paths.iter().map(|p| p.components().filter_map(|c| match c {
        Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
        _ => None,
    }).collect()).collect();
    let label = |i: usize, k: &[usize]| names[i][names[i].len().saturating_sub(k[i])..].join("/");
    let clash = |a: &str, b: &str| a == b || (b.len() > a.len() && b.starts_with(a) && b.as_bytes()[a.len()] == b'/');
    let mut k = vec![1; paths.len()];
    loop {
        let l: Vec<String> = (0..paths.len()).map(|i| label(i, &k).to_lowercase()).collect();
        let grow: Vec<usize> = (0..l.len())
            .filter(|&i| (0..l.len()).any(|j| i != j && (clash(&l[i], &l[j]) || clash(&l[j], &l[i])))).collect();
        let Some(&first) = grow.first() else { return Ok((0..paths.len()).map(|i| label(i, &k)).collect()) };
        let before = k.clone();
        for i in grow {
            if k[i] < names[i].len() { k[i] += 1 }
        }
        if k == before { return Err(format!("{} cannot be told apart from another repo in the backup", paths[first].display())) }
    }
}

/// Archive names of `path` and of everything below it except the `skip` folders, into `out`;
/// returns the number and size of the files. Symlinks are not followed, as tar does not follow them.
fn walk(path: &Path, name: String, skip: &[String], out: &mut Vec<String>) -> (usize, u64) {
    let m = fs::symlink_metadata(path);
    if !m.as_ref().is_ok_and(|m| m.is_dir()) {
        out.push(name);
        return (1, m.map_or(0, |m| if m.file_type().is_symlink() { 0 } else { m.len() }));
    }
    let mut total = (0, 0);
    for e in fs::read_dir(path).into_iter().flatten().flatten() {
        let n = format!("{name}/{}", e.file_name().to_string_lossy());
        if skip.contains(&n) { continue }
        let (f, b) = walk(&e.path(), n, skip, out);
        total = (total.0 + f, total.1 + b);
    }
    out.push(name);
    total
}

/// The archive as read back holds every expected entry and no build output. Names tar may print
/// differently (non-ASCII: Windows' bsdtar prints them in the ANSI code page, GNU tar escapes them
/// in a C locale) are checked by count only.
fn check_listing(listing: &str, expected: &[String], excluded: &[String]) -> Result<(), String> {
    let entries: Vec<&str> = listing.lines().map(|l| l.trim_end_matches('/')).filter(|l| !l.is_empty()).collect();
    let set: HashSet<&str> = entries.iter().copied().collect();
    let plain = |n: &str| n.bytes().all(|b| (b' '..=b'~').contains(&b) && b != b'\\');
    if let Some(m) = expected.iter().find(|e| plain(e) && !set.contains(e.as_str())) {
        return Err(format!("backup check failed, missing: {m}"));
    }
    if entries.len() < expected.len() {
        return Err(format!("backup check failed: {} entries, expected {}", entries.len(), expected.len()));
    }
    if let Some(e) = entries.iter().find(|e| excluded.iter().any(|x| e.strip_prefix(x.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('/')))) {
        return Err(format!("backup check failed: build output {e} is in it"));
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
    paths.sort();
    paths.dedup();
    let fresh: Vec<Repo> = paths.par_iter().map(|p| status(p)).collect();
    let mut with_files = Vec::new();
    for r in fresh {
        match &r.error {
            Some(e) => skipped.push(format!("{}: {}", r.path.display(), e.lines().next().unwrap_or(""))),
            None if r.path.file_name().is_none() => skipped.push(format!("{}: a repo at a drive root", r.path.display())),
            None if !r.local_files.is_empty() => with_files.push(r),
            None => {}
        }
    }
    let labels = labels(&with_files.iter().map(|r| r.path.clone()).collect::<Vec<_>>())?;

    // Per repo: the folder tar changes into and the names below it.
    let mut groups: Vec<(PathBuf, Vec<String>)> = Vec::new();
    let (mut excludes, mut expected, mut files, mut bytes) = (Vec::new(), Vec::new(), 0, 0);
    for (r, label) in with_files.iter().zip(&labels) {
        let name = |p: &Path| format!("{label}/{}", slash(p.strip_prefix(&r.path).unwrap_or(p)));
        let mut names = Vec::new();
        for f in &r.local_files {
            let n = name(&f.path);
            let junk: Vec<String> = r.junk.iter().filter(|j| j.path.starts_with(&f.path)).map(|j| name(&j.path)).collect();
            if let Some(bad) = std::iter::once(&n).chain(&junk).find(|s| !safe(s)) {
                skipped.push(format!("{n} (tar would misread the name {bad})"));
                continue;
            }
            let (nf, nb) = walk(&f.path, n.clone(), &junk, &mut expected);
            (files, bytes) = (files + nf, bytes + nb);
            names.push(n);
            excludes.extend(junk);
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

    let mut cmd = tar();
    cmd.arg("-czf").arg(&out);
    for e in &excludes { cmd.args(["--exclude", e]); }
    // shortcut: every name goes on the command line (about 32,000 characters on Windows); pass a list file if a repo has thousands of ignored files.
    for (parent, names) in &groups { cmd.arg("-C").arg(parent).args(names); }
    let fail = |msg: String| { let _ = fs::remove_file(&out); Err(msg) };
    match run(&mut cmd, 3600) {
        Ok((true, _, _)) => {}
        Ok((false, _, err)) if err.trim().is_empty() => return fail("tar stopped without a message (Windows' tar does this on some non-ASCII file names)".into()),
        Ok((false, _, err)) => return fail(format!("tar failed: {}", err.trim())),
        Err(e) => return fail(e),
    }
    #[cfg(unix)]
    let _ = fs::set_permissions(&out, std::os::unix::fs::PermissionsExt::from_mode(0o600));
    let listing = match run(tar().arg("-tzf").arg(&out), 3600) {
        Ok((true, o, _)) => o,
        Ok((false, _, err)) => return fail(format!("could not read the backup back: {}", err.trim())),
        Err(e) => return fail(e),
    };
    if let Err(e) = check_listing(&listing, &expected, &excludes) { return fail(e) }
    Ok(Backup { archive: out, files, bytes, skipped })
}

/// What the weekly task runs (`loose-ends --backup DIR ROOTS...`): back up every repo below `roots`.
/// There is no window, so problems go to `<dir>/last-backup-error.txt`, which a clean run removes.
pub fn scheduled_backup(dir: &Path, roots: &[PathBuf]) -> Result<Backup, String> {
    let res = backup_local_files(&find_repos(roots), dir);
    let file = dir.join("last-backup-error.txt");
    let err = match &res { Ok(b) => b.skipped.join("\n"), Err(e) => e.clone() };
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
    // Backslashes before a closing quote would escape it (`"E:\"`), so they are doubled.
    let q = |p: &Path| {
        let s = p.display().to_string();
        format!("\"{s}{}\"", "\\".repeat(s.len() - s.trim_end_matches('\\').len()))
    };
    let tr = std::iter::once(format!("{} --backup {}", q(exe), q(dir))).chain(roots.iter().map(|r| q(r))).collect::<Vec<_>>().join(" ");
    if tr.encode_utf16().count() > 261 {
        return Err("path to the program plus folders is longer than Windows allows for a task (261 characters); move the program or the backup folder to a shorter path".into());
    }
    Ok(["/Create", "/F", "/SC", "WEEKLY", "/D", "MON", "/ST", "10:05", "/TN", BACKUP_TASK, "/TR", &tr].map(String::from).to_vec())
}

/// A crontab line for Linux. No DISPLAY: the backup opens no window.
pub fn backup_cron_line(exe: &Path, dir: &Path, roots: &[PathBuf]) -> String {
    // Single quotes for the shell; cron itself would turn a bare % into a newline.
    let q = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', r"'\''").replace('%', r"\%"));
    let args = [q(exe), "--backup".into(), q(dir)].into_iter().chain(roots.iter().map(|r| q(r))).collect::<Vec<_>>();
    format!("5 10 * * 1 {}", args.join(" "))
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
        run(tar().arg("-tzf").arg(archive), 60).unwrap().1
    }

    #[test]
    fn backs_up_only_local_files_of_same_named_repos() {
        let root = std::env::temp_dir().join(format!("loose-ends-backup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (one, two, out) = (root.join("one").join("app"), root.join("two").join("app"), root.join("out"));
        repo(&one, &[("a.txt", "x"), (".env", "SECRET=1"), ("local/notes.txt", "n"), ("local/über.txt", "u"),
            ("local/tool/node_modules/x/i.js", "j"), ("target/debug/big", "b"), ("notes[old].txt", "z")], ".env\nlocal/\ntarget/\nnotes*.txt\n");
        repo(&two, &[("b.txt", "x"), (".env", "OTHER=2")], ".env\n");

        let b = backup_local_files(&[one.clone(), two.clone(), one.clone()], &out).unwrap();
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
        assert!(scheduled_backup(&weekly, &[root.join("out")]).unwrap_err().contains("nothing to back up"));
        assert!(fs::read_to_string(&err_file).unwrap().contains("nothing to back up"));
        let w = scheduled_backup(&weekly, &[root.join("two")]).unwrap();
        assert!(w.archive.starts_with(std::path::absolute(&weekly).unwrap()) && !err_file.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn same_folder_names_get_parent_folders() {
        let l = |ps: &[&str]| labels(&ps.iter().map(PathBuf::from).collect::<Vec<_>>());
        assert_eq!(l(&["/x/one/app", "/x/two/app", "/y/lib"]).unwrap(), ["one/app", "two/app", "lib"]);
        // A repo named like another repo's parent folder must not end up holding that repo.
        assert_eq!(l(&["/c/work/app", "/d/app", "/e/work"]).unwrap(), ["c/work/app", "d/app", "e/work"]);
        // Folders differing only in case would merge when unpacked on Windows.
        assert_eq!(l(&["/a/App", "/b/app"]).unwrap(), ["a/App", "b/app"]);
        // Cannot be told apart: refused rather than mixed into one folder.
        assert!(l(&["/x", "/x/x"]).is_err());
    }

    #[test]
    fn names_tar_would_misread_are_refused() {
        assert!(safe("app/.env") && safe("my app/local/notes.txt"));
        for bad in ["-rf/x", "@other.tar", "app/a*", "app/[x]", r"app\x"] { assert!(!safe(bad), "{bad}"); }
        assert_eq!(safe("app/ā.txt"), !cfg!(windows));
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
        assert!(check_listing(&format!("{good}app/local/node_modules_notes\n"), &expected, &excluded).is_ok());
    }

    #[test]
    fn weekly_backup_commands() {
        let a = windows_backup_args(Path::new(r"C:\Tools\loose-ends.exe"), Path::new(r"E:\"), &[PathBuf::from(r"D:\Dev")]).unwrap();
        assert_eq!(a.last().unwrap(), r#""C:\Tools\loose-ends.exe" --backup "E:\\" "D:\Dev""#);
        assert!(a.iter().any(|x| x == "10:05") && a.iter().any(|x| x == BACKUP_TASK));
        assert!(windows_backup_args(Path::new(&"x".repeat(250)), Path::new("b"), &[]).is_err());
        assert_eq!(backup_cron_line(Path::new("/opt/le"), Path::new("/b"), &[PathBuf::from("/home/u/it's 100%")]),
            r"5 10 * * 1 '/opt/le' --backup '/b' '/home/u/it'\''s 100\%'");
    }
}
