//! Stashes: list, show as a patch, apply, and drop after writing a backup that can bring the stash back.
//! Everything but the drop itself goes by commit hash, since `stash@{n}` shifts when stashes come and go.

use crate::{civil, fmt_bytes, git, git_with_limit, main_repo_of, now, quiet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// The preview stops here; the backup written on drop always holds the whole patch.
const PREVIEW_BYTES: usize = 256 * 1024;

/// A repo's config must not run a program (external diff, textconv) or change the patch's look.
const DIFF: &[&str] = &["--no-color", "--no-ext-diff", "--no-textconv"];

#[derive(Clone, Debug, Default)]
pub struct Stash {
    /// The n in `stash@{n}` when listed.
    pub index: usize,
    pub hash: String,
    /// As git stores it, such as "On main: try the parser" or "WIP on main: 1a2b3c4 <last commit>".
    pub message: String,
    pub branch: String,
    pub time: i64,
    /// Changed files, untracked ones included.
    pub files: usize,
}

impl Stash {
    pub fn date(&self) -> String {
        let (y, m, d) = civil(self.time.div_euclid(86_400));
        format!("{y:04}-{m:02}-{d:02}")
    }
}

/// A worktree shares its main repo's stashes; apply and the backup's name go to the main repo.
fn main_of(path: &Path) -> PathBuf {
    main_repo_of(path).unwrap_or_else(|| path.to_path_buf())
}

fn list_raw(repo: &Path) -> Result<Vec<Stash>, String> {
    Ok(parse_stash_list(&git(repo, &["stash", "list", "--format=%H%x09%ct%x09%gs"])?))
}

/// `git stash list --format=%H%x09%ct%x09%gs`, newest (`stash@{0}`) first.
fn parse_stash_list(out: &str) -> Vec<Stash> {
    out.lines().filter_map(|l| {
        let mut f = l.splitn(3, '\t');
        let (hash, time, message) = (f.next()?, f.next()?.parse().ok()?, f.next()?);
        // Branch names cannot contain ':'.
        let branch = message.strip_prefix("WIP on ").or(message.strip_prefix("On ")).and_then(|m| m.split_once(':')).map_or("", |b| b.0);
        Some(Stash { hash: hash.into(), time, message: message.into(), branch: branch.into(), ..Default::default() })
    }).enumerate().map(|(index, s)| Stash { index, ..s }).collect()
}

/// The repo's stashes with their file counts.
pub fn stashes(path: &Path) -> Result<Vec<Stash>, String> {
    let repo = main_of(path);
    let mut list = list_raw(&repo)?;
    for s in &mut list {
        s.files = stash_diff(&repo, &s.hash, &["--name-only"]).map_or(0, |o| o.split(|&b| b == b'\n').filter(|l| !l.is_empty()).count());
    }
    Ok(list)
}

/// Like `git()`, but the output as raw bytes, so a text file that is not UTF-8 reaches the backup unchanged.
// shortcut: no time limit like run() has; add one if a huge stash ever keeps the window busy.
fn git_bytes(repo: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let o = quiet("git").arg("-C").arg(repo)
        // The same guards as git(); fixed a/ b/ prefixes so `git apply` takes the backup as it is.
        .args(["--no-optional-locks", "-c", "core.fsmonitor=false", "-c", "diff.noprefix=false", "-c", "diff.mnemonicPrefix=false"])
        .args(args).env("GIT_TERMINAL_PROMPT", "0").stdin(std::process::Stdio::null()).output()
        .map_err(|e| format!("git not runnable: {e}"))?;
    if o.status.success() { Ok(o.stdout) } else { Err(String::from_utf8_lossy(&o.stderr).trim().to_string()) }
}

/// What a stash changes, untracked files included: `git stash show <opts> --include-untracked`.
fn stash_diff(repo: &Path, hash: &str, opts: &[&str]) -> Result<Vec<u8>, String> {
    git_bytes(repo, &[&["stash", "show"][..], DIFF, opts, &["--include-untracked", hash]].concat())
        .or_else(|_| stash_diff_old_git(repo, hash, opts))
}

/// For git before 2.32, whose `stash show` has no --include-untracked: the tracked changes, then the
/// untracked files, which a stash keeps as a commit without parents in its third parent.
fn stash_diff_old_git(repo: &Path, hash: &str, opts: &[&str]) -> Result<Vec<u8>, String> {
    let mut out = git_bytes(repo, &[&["stash", "show"][..], DIFF, opts, &[hash]].concat())?;
    let untracked = format!("{hash}^3");
    if git(repo, &["rev-parse", "--verify", "-q", &untracked]).is_ok() {
        out.extend(git_bytes(repo, &[&["diff-tree", "-r", "--root", "--no-commit-id"][..], DIFF, opts, &[&untracked]].concat())?);
    }
    Ok(out)
}

/// One stash as a patch to read, cut after about 256 KB.
pub fn stash_patch(path: &Path, hash: &str) -> Result<String, String> {
    Ok(preview(&stash_diff(&main_of(path), hash, &["-p"])?, PREVIEW_BYTES))
}

/// The patch up to `max` bytes, cut at a line end, saying so when something was left out.
fn preview(patch: &[u8], max: usize) -> String {
    if patch.len() <= max {
        return String::from_utf8_lossy(patch).into_owned();
    }
    let end = patch[..max].iter().rposition(|&b| b == b'\n').map_or(max, |i| i + 1);
    format!("{}\n… cut here: the patch is {}, only the first {} are shown.", String::from_utf8_lossy(&patch[..end]), fmt_bytes(patch.len() as u64), fmt_bytes(end as u64))
}

/// `git stash apply`, only into a working tree with no changed or untracked files, so nothing of the
/// user's is mixed in or overwritten. The stash is kept. Conflicted files are named in the error.
pub fn apply_stash(path: &Path, hash: &str) -> Result<(), String> {
    let repo = main_of(path);
    if !git(&repo, &["status", "--porcelain", "-z"])?.is_empty() {
        return Err("not applied: the repo has changed or untracked files; commit or stash them first".into());
    }
    // A long limit: stopping git halfway would leave a half-applied tree (large LFS files can take minutes).
    let Err(e) = git_with_limit(&repo, &["stash", "apply", hash], 1800) else { return Ok(()) };
    // git prints CONFLICT lines on stdout, so ask for the conflicted files instead.
    let conflicts = git(&repo, &["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default();
    if conflicts.trim().is_empty() {
        Err(format!("git stash apply failed, the stash is kept: {e}"))
    } else {
        Err(format!("applied with conflicts in {}: resolve them, the stash is kept", conflicts.lines().collect::<Vec<_>>().join(", ")))
    }
}

/// Drop `stash@{index}`, but first write `<dir>/stashes/<repo>-stash-<YYYY-MM-DD-HHMM>-<index>.patch`
/// (UTC): the whole patch under a header with the command that brings the stash back.
/// Refuses unless `stash@{index}` is still `hash`. Returns the backup's path.
pub fn drop_stash(path: &Path, index: usize, hash: &str, dir: &Path) -> Result<PathBuf, String> {
    let repo = std::path::absolute(main_of(path)).map_err(|e| e.to_string())?;
    let at = format!("stash@{{{index}}}");
    let moved = || Err(format!("not dropped: {at} is no longer the stash you chose (the stash list changed); open the list again"));
    let list = list_raw(&repo)?;
    // By hash for the message; whether it still sits at `index` is checked right before the drop.
    let Some(s) = list.iter().find(|s| s.hash == hash) else { return moved() };
    let patch = stash_diff(&repo, hash, &["-p", "--binary"])?;

    let folder = std::path::absolute(dir).map_err(|e| e.to_string())?.join("stashes");
    fs::create_dir_all(&folder).map_err(|e| format!("not dropped: backup folder {}: {e}", folder.display()))?;
    let name = repo.file_name().map_or("repo".into(), |n| n.to_string_lossy().into_owned());
    let t = now();
    let (y, m, d) = civil(t.div_euclid(86_400));
    let stamp = format!("{y:04}-{m:02}-{d:02}-{:02}{:02}", t.rem_euclid(86_400) / 3600, t.rem_euclid(3600) / 60);
    // Never overwrite an earlier backup: dropping stash@{0} twice in a minute gives the same name.
    let mut k = 1;
    let (mut f, out) = loop {
        let suffix = if k == 1 { String::new() } else { format!("-{k}") };
        let p = folder.join(format!("{name}-stash-{stamp}-{index}{suffix}.patch"));
        match fs::OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(f) => break (f, p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => k += 1,
            Err(e) => return Err(format!("not dropped: could not write the backup {}: {e}", p.display())),
        }
    };
    // The message can hold someone else's commit subject; shells expand these inside double quotes.
    let quoted = s.message.replace(['"', '`', '$', '\\'], "'");
    let header = format!("# Backup of a stash that loose-ends dropped from {repo}\n# It was {at}: {msg}\n# Commit {hash}, made {date}\n#\n\
# Bring the stash back (works until git's garbage collection removes the commit, usually weeks):\n\
#   git -C \"{repo}\" stash store -m \"{quoted}\" {hash}\n# Or apply the changes below to the files:\n#   git -C \"{repo}\" apply \"{file}\"\n\n",
        repo = repo.display(), msg = s.message, date = s.date(), file = out.display());
    if let Err(e) = f.write_all(header.as_bytes()).and_then(|()| f.write_all(&patch)).and_then(|()| f.sync_all()) {
        let _ = fs::remove_file(&out);
        return Err(format!("not dropped: could not write the backup {}: {e}", out.display()));
    }
    // git drops by index only, and indices shift when stashes come and go: check right before.
    if !git(&repo, &["rev-parse", "--verify", "-q", &at]).is_ok_and(|h| h.trim() == hash) {
        let _ = fs::remove_file(&out);
        return moved();
    }
    git(&repo, &["stash", "drop", "-q", &at]).map_err(|e| format!("not dropped: {e} (the backup is in {})", out.display()))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn sh(dir: &Path, args: &[&str]) {
        let ok = Command::new("git").arg("-C").arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"])
            .args(args).output().unwrap().status.success();
        assert!(ok, "git {args:?}");
    }

    fn write(d: &Path, f: &str, text: &str) {
        fs::write(d.join(f), text).unwrap();
    }

    #[test]
    fn preview_cuts_at_a_line_end() {
        assert_eq!(preview(b"a\nb\n", 10), "a\nb\n");
        let p = preview("ä1\nää2\nä3\n".as_bytes(), 11);
        assert!(p.starts_with("ä1\nää2\n\n… cut here") && p.contains("is 14 B") && p.contains("first 10 B"), "{p}");
        assert!(preview(&[0xC3; 20], 5).contains("cut here")); // no line end, cut inside a character: no panic
        let l = parse_stash_list("abc\t100\tWIP on (no branch): 1a2b x: y\ngarbage\ndef\t200\tcustom\n");
        assert_eq!(l.iter().map(|s| (s.index, s.branch.as_str())).collect::<Vec<_>>(), [(0, "(no branch)"), (1, "")]);
    }

    #[test]
    fn list_show_apply_and_drop_with_backup() {
        let d = std::env::temp_dir().join(format!("loose-ends-stash-{}", std::process::id()));
        let out = d.with_extension("backups");
        for p in [&d, &out] { let _ = fs::remove_dir_all(p); }
        fs::create_dir_all(&d).unwrap();
        sh(&d, &["init", "-q"]);
        // The library's own git calls read this, so line endings don't depend on the machine's settings.
        sh(&d, &["config", "core.autocrlf", "false"]);
        write(&d, "a.txt", "x\n");
        write(&d, "b.txt", "x\n");
        sh(&d, &["add", "."]);
        sh(&d, &["commit", "-qm", "init"]);
        write(&d, "a.txt", "first change\n");
        sh(&d, &["stash", "push", "-q", "-m", "first"]);
        write(&d, "b.txt", "second change\n");
        write(&d, "new.txt", "untracked\n");
        sh(&d, &["stash", "push", "-q", "-u", "-m", "second"]);

        let l = stashes(&d).unwrap();
        let rows: Vec<_> = l.iter().map(|s| (s.index, s.message.as_str(), s.branch.as_str(), s.files)).collect();
        assert_eq!(rows, [(0, "On main: second", "main", 2), (1, "On main: first", "main", 1)]);
        assert!(l[0].time > 0 && l[0].date().starts_with("20"));
        let (second, first) = (l[0].hash.clone(), l[1].hash.clone());

        let p = stash_patch(&d, &second).unwrap();
        assert!(p.contains("+second change") && p.contains("new.txt") && p.contains("+untracked"), "{p}");
        // The path for old git lists the same files.
        let files = |b: Vec<u8>| { let mut v: Vec<String> = String::from_utf8(b).unwrap().lines().filter(|l| l.starts_with("diff --git")).map(String::from).collect(); v.sort(); v };
        assert_eq!(files(stash_diff_old_git(&d, &second, &["-p"]).unwrap()), files(stash_diff(&d, &second, &["-p"]).unwrap()));

        // Refused while anything is untracked or changed; nothing applied.
        write(&d, "mine.txt", "keep me");
        assert!(apply_stash(&d, &second).unwrap_err().contains("untracked"));
        assert!(!d.join("new.txt").exists());
        fs::remove_file(d.join("mine.txt")).unwrap();
        write(&d, "a.txt", "edited\n");
        assert!(apply_stash(&d, &second).unwrap_err().contains("changed"));
        assert_eq!(fs::read_to_string(d.join("b.txt")).unwrap(), "x\n");
        sh(&d, &["checkout", "-q", "--", "."]);

        // Clean: applied, untracked file included, the stash kept.
        apply_stash(&d, &second).unwrap();
        assert_eq!(fs::read_to_string(d.join("b.txt")).unwrap(), "second change\n");
        assert_eq!(fs::read_to_string(d.join("new.txt")).unwrap(), "untracked\n");
        assert_eq!(stashes(&d).unwrap().len(), 2);
        sh(&d, &["checkout", "-q", "--", "."]);
        fs::remove_file(d.join("new.txt")).unwrap();

        // A new stash shifts "first" from stash@{1} to stash@{2}: dropping stash@{1} by the old list is refused.
        write(&d, "a.txt", "third\n");
        sh(&d, &["stash", "push", "-q", "-m", "third"]);
        assert!(drop_stash(&d, 1, &first, &out).unwrap_err().contains("no longer"));
        assert_eq!(stashes(&d).unwrap().len(), 3);
        assert_eq!(fs::read_dir(out.join("stashes")).unwrap().count(), 0, "the refused drop's backup must be removed");

        let backup = drop_stash(&d, 2, &first, &out).unwrap();
        let left: Vec<String> = stashes(&d).unwrap().into_iter().map(|s| s.message).collect();
        assert_eq!(left, ["On main: third", "On main: second"]);
        let name = backup.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with(&format!("{}-stash-20", d.file_name().unwrap().to_string_lossy())) && name.ends_with("-2.patch"), "{name}");
        let text = fs::read_to_string(&backup).unwrap();
        assert!(text.contains(&format!("stash store -m \"On main: first\" {first}")) && text.contains("+first change"), "{text}");
        // The backup works both ways: the patch applies, and the command brings the stash back.
        sh(&d, &["apply", "--check", backup.to_str().unwrap()]);
        sh(&d, &["stash", "store", "-m", "On main: first", &first]);
        assert_eq!(stashes(&d).unwrap()[0].hash, first);

        // Two drops of stash@{0} within a minute keep both backups.
        let third = stashes(&d).unwrap()[1].hash.clone();
        let b1 = drop_stash(&d, 0, &first, &out).unwrap();
        let b2 = drop_stash(&d, 0, &third, &out).unwrap();
        assert!(b1 != b2 && b1.exists() && fs::read_to_string(&b2).unwrap().contains(&third));
        assert_eq!(fs::read_dir(out.join("stashes")).unwrap().count(), 3);

        // A conflict is reported by file name, and the stash stays.
        write(&d, "b.txt", "committed meanwhile\n");
        sh(&d, &["commit", "-qam", "meanwhile"]);
        let e = apply_stash(&d, &second).unwrap_err();
        assert!(e.contains("conflicts in b.txt") && e.contains("kept"), "{e}");
        assert_eq!(stashes(&d).unwrap().len(), 1);
        for p in [&d, &out] { let _ = fs::remove_dir_all(p); }
    }
}
