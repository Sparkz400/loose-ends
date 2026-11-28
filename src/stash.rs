//! Stashes: list, show as a patch, apply, and drop after writing a backup that can bring the stash back.
//! Everything but the drop itself goes by commit hash, since `stash@{n}` shifts when stashes come and go.

use crate::{civil, fmt_bytes, git, git_with_limit, now, quiet};
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// The preview stops here; the backup written on drop always holds the whole patch.
const PREVIEW_BYTES: usize = 256 * 1024;

/// A repo's config must not run a program (external diff, textconv) or change the patch's look.
const DIFF: &[&str] = &["--no-color", "--no-ext-diff", "--no-textconv"];

/// What cmd, PowerShell and sh all take literally inside double quotes. Anything else may end the string (`"`, and
/// in PowerShell also `“ ” „`) or expand in it (`$`, backtick, cmd's `%`, `!`); a backslash is a path separator on
/// Windows only, and before a closing quote it would escape it.
/// ASCII only: Windows PowerShell 5.1 reads a script saved without a BOM in the ANSI code page, where the bytes of
/// other letters can turn into quotes. No `&` or `;`: where git is a .bat shim, cmd sees the text without quotes.
fn literal(c: char) -> bool {
    c.is_ascii_alphanumeric() || " ._-/:+,@=~#()[]{}'".contains(c)
}

/// A value for a comment line of the header: a line break in it could start a line that looks like a command.
fn shown(s: &str) -> String {
    s.chars().map(|c| if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') { '?' } else { c }).collect()
}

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

/// All worktrees of a repo share its stashes (git keeps them in the common dir, so list, show and drop
/// run in the row itself). Apply writes into the main worktree: this returns it when `path` is a linked
/// worktree. A bare repo has no main worktree, so a worktree of one applies into itself (None).
/// git resolves the link, which may be relative or point into a bare repo.
pub fn main_worktree(path: &Path) -> Result<Option<PathBuf>, String> {
    let out = git(path, &["worktree", "list", "--porcelain"])?;
    let mut first = out.split("\n\n").next().unwrap_or_default().lines();
    let main = first.next().and_then(|l| l.strip_prefix("worktree ")).map(PathBuf::from);
    if first.any(|l| l == "bare") { return Ok(None) }
    // Without a `<tree>/.git` (submodule, --separate-git-dir) git names the git dir here: no main tree known.
    Ok(main.filter(|m| m.join(".git").exists() && fs::canonicalize(m).ok() != fs::canonicalize(path).ok()))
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
    let mut list = list_raw(path)?;
    let names = |o: Result<Vec<u8>, String>| o.unwrap_or_default().split(|&b| b == b'\n').filter(|l| !l.is_empty()).map(<[u8]>::to_vec).collect::<HashSet<_>>();
    for s in &mut list {
        s.files = names(stash_diff(path, &s.hash, &["--name-only"])).union(&names(staged_only(path, &s.hash, &["--name-only"]))).count();
    }
    Ok(list)
}

/// Paths changed between two commits, renames as both paths.
fn changed(repo: &Path, from: &str, to: &str) -> Result<HashSet<String>, String> {
    Ok(git(repo, &["diff", "--name-only", "-z", "--no-renames", from, to])?.split('\0').filter(|n| !n.is_empty()).map(String::from).collect())
}

/// The stash's staged changes (`<hash>^2`, the index) against its base, but only when its working-tree part lacks
/// some of them (staged, then changed again or undone before stashing): `stash show` diffs only the working
/// tree, so these would be in no preview, count or backup. Empty otherwise.
fn staged_only(repo: &Path, hash: &str, opts: &[&str]) -> Result<Vec<u8>, String> {
    let (base, index) = (format!("{hash}^1"), format!("{hash}^2"));
    let staged = changed(repo, &base, &index)?;
    if staged.is_empty() || staged.is_disjoint(&changed(repo, hash, &index)?) { return Ok(Vec::new()) }
    git_bytes(repo, &[&["diff"][..], DIFF, opts, &[&base, &index]].concat())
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
    let mut patch = stash_diff(path, hash, &["-p"])?;
    let staged = staged_only(path, hash, &["-p"])?;
    if !staged.is_empty() {
        patch.extend_from_slice(b"\n# Staged when stashed, then changed again in the working tree. Apply restores the working tree above, `git stash apply --index` this too:\n\n");
        patch.extend(staged);
    }
    Ok(preview(&patch, PREVIEW_BYTES))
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
/// For a linked worktree it applies into the main worktree (see `main_worktree`).
pub fn apply_stash(path: &Path, hash: &str) -> Result<(), String> {
    let repo = main_worktree(path)?.unwrap_or_else(|| path.to_path_buf());
    // Fixed options: the repo's config may hide untracked files (status.showUntrackedFiles=no) or submodules.
    if !git(&repo, &["status", "--porcelain", "-z", "--untracked-files=normal", "--ignore-submodules=none"])?.is_empty() {
        return Err("not applied: the repo has changed or untracked files; commit or stash them first".into());
    }
    let theirs = |f: &str| Err(format!("not applied: {f} exists where the stash puts its own files; move yours away first"));
    // git's merge overwrites an ignored file in place where the stash adds or edits a file that HEAD no longer tracks
    // (an ignored notes.md, a config.json untracked since), and deletes one where the stash needs a folder. Status
    // shows no ignored files. The tree is clean, so the index is HEAD.
    let tracked = git(&repo, &["ls-files", "-z"])?;
    let tracked: HashSet<&str> = tracked.split('\0').collect();
    // What is in the way of the stash's file `f`: an untracked file or folder at `f` (with `any`, a tracked one too),
    // or an untracked file where `f` needs a folder.
    let in_the_way = |f: &str, any: bool| Path::new(f).ancestors().filter_map(Path::to_str).filter(|a| !a.is_empty()).enumerate()
        .find(|&(i, a)| fs::symlink_metadata(repo.join(a)).is_ok_and(|m| (!tracked.contains(a) && (i == 0 || !m.is_dir())) || (i == 0 && any)))
        .map(|(_, a)| a.to_string());
    if let Some(f) = changed(&repo, &format!("{hash}^1"), hash)?.iter().find_map(|f| in_the_way(f, false)) {
        return theirs(&f);
    }
    // git restores the stash's untracked (or ignored) files after the tracked changes and stops at one that
    // exists, such as an ignored .env made since: the tree would be half applied.
    let untracked = format!("{hash}^3");
    if git(&repo, &["rev-parse", "--verify", "-q", &untracked]).is_ok() {
        let names = git(&repo, &["ls-tree", "-r", "--name-only", "-z", &untracked])?;
        if let Some(f) = names.split('\0').filter(|f| !f.is_empty()).find_map(|f| in_the_way(f, true)) {
            return theirs(&f);
        }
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
/// (UTC): the whole patch under a header with the command that brings the stash back, plus
/// `….staged.patch` when the staged changes differ (see `staged_only`).
/// Refuses unless `stash@{index}` is still `hash`. Returns the backup's path.
pub fn drop_stash(path: &Path, index: usize, hash: &str, dir: &Path) -> Result<PathBuf, String> {
    // Named after the main worktree, which outlives a linked one that Tidy may remove; a bare repo's stash
    // commands only run in a worktree.
    let repo = std::path::absolute(main_worktree(path)?.unwrap_or_else(|| path.to_path_buf())).map_err(|e| e.to_string())?;
    let at = format!("stash@{{{index}}}");
    let moved = || Err(format!("not dropped: {at} is no longer the stash you chose (the stash list changed); open the list again"));
    let list = list_raw(&repo)?;
    // By hash for the message; whether it still sits at `index` is checked right before the drop.
    let Some(s) = list.iter().find(|s| s.hash == hash) else { return moved() };
    let patch = stash_diff(&repo, hash, &["-p", "--binary"])?;
    let staged = staged_only(&repo, hash, &["-p", "--binary"])?;

    let folder = std::path::absolute(dir).map_err(|e| e.to_string())?.join("stashes");
    fs::create_dir_all(&folder).map_err(|e| format!("not dropped: backup folder {}: {e}", folder.display()))?;
    let name = repo.file_name().map_or("repo".into(), |n| n.to_string_lossy().into_owned());
    let t = now();
    let (y, m, d) = civil(t.div_euclid(86_400));
    let stamp = format!("{y:04}-{m:02}-{d:02}-{:02}{:02}", t.rem_euclid(86_400) / 3600, t.rem_euclid(3600) / 60);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600); // it can hold stashed .env files and keys
    // Never overwrite an earlier backup: dropping stash@{0} twice in a minute gives the same name.
    let mut k = 1;
    let (mut f, out) = loop {
        let suffix = if k == 1 { String::new() } else { format!("-{k}") };
        let p = folder.join(format!("{name}-stash-{stamp}-{index}{suffix}.patch"));
        match opts.open(&p) {
            Ok(f) => break (f, p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => k += 1,
            Err(e) => return Err(format!("not dropped: could not write the backup {}: {e}", p.display())),
        }
    };
    let staged_file = out.with_extension("staged.patch");
    // Removed again when the stash is not dropped: only what this call made, never an earlier backup.
    let mut written = vec![&out];
    // The message can hold someone else's commit subject; shells expand these inside double quotes.
    // No `/`: Git Bash turns `/x`, `a=/x` and `-I/x` into Windows paths. PowerShell 5.1 drops an empty argument.
    let mut quoted: String = s.message.chars().map(|c| if literal(c) && c != '/' { c } else { '\'' }).collect();
    if quoted.trim().is_empty() { quoted = "(no message)".into() }
    // Double quotes work in cmd, PowerShell and sh, but PowerShell and sh still expand $ and ` in them (sh also \ before those).
    let paste = |p: &Path, what: &str| Some(p.display().to_string())
        // A share's leading \\ becomes \ in Git Bash.
        .filter(|s| s.chars().all(|c| literal(c) || (cfg!(windows) && c == '\\')) && !s.ends_with('\\') && !s.starts_with("\\\\"))
        .unwrap_or_else(|| format!("<{what}>"));
    let (repo_q, file_q, staged_q) = (paste(&repo, "the repo folder"), paste(&out, "this file"), paste(&staged_file, "that file"));
    let also = if staged.is_empty() { String::new() } else {
        format!("# Its staged changes differ from these; they are in {}, to apply with\n#   git -C \"{repo_q}\" apply --index \"{staged_q}\"\n", shown(&staged_file.display().to_string()))
    };
    let header = format!("# Backup of a stash that loose-ends dropped from {repo}\n# It was {at}: {msg}\n# Commit {hash}, made {date}\n#\n\
# Bring the stash back (works until git's garbage collection removes the commit, usually weeks):\n\
#   git -C \"{repo_q}\" stash store -m \"{quoted}\" {hash}\n# Or apply the changes below to the files:\n#   git -C \"{repo_q}\" apply \"{file_q}\"\n{also}\n",
        repo = shown(&repo.display().to_string()), msg = shown(&s.message), date = s.date());
    let res = f.write_all(header.as_bytes()).and_then(|()| f.write_all(&patch)).and_then(|()| f.sync_all()).and_then(|()| {
        if staged.is_empty() { return Ok(()) }
        let mut f = opts.open(&staged_file)?;
        written.push(&staged_file);
        let head = format!("# The staged changes of the stash backed up in {}, against the commit it was made on.\n\n", shown(&out.display().to_string()));
        f.write_all(head.as_bytes()).and_then(|()| f.write_all(&staged)).and_then(|()| f.sync_all())
    });
    if let Err(e) = res {
        for p in written { let _ = fs::remove_file(p); }
        return Err(format!("not dropped: could not write the backup {}: {e}", out.display()));
    }
    // git drops by index only, and indices shift when stashes come and go: check right before.
    if !git(&repo, &["rev-parse", "--verify", "-q", &at]).is_ok_and(|h| h.trim() == hash) {
        for p in written { let _ = fs::remove_file(p); }
        return moved();
    }
    drop_at(&repo, &at, hash).map_err(|e| format!("not dropped: {e} (the backup is in {})", out.display()))?;
    Ok(out)
}

/// `git stash drop <at>`. A stash made between the check above and here would have been dropped instead:
/// git names the commit it dropped, so that one is put back.
fn drop_at(repo: &Path, at: &str, hash: &str) -> Result<(), String> {
    // "Dropped refs/stash@{0} (<hash>)", in the user's language: only the hash is read.
    let out = git(repo, &["stash", "drop", at])?;
    let Some(other) = out.split(|c: char| !c.is_ascii_hexdigit()).find(|w| w.len() >= 40 && *w != hash) else { return Ok(()) };
    let msg = git(repo, &["log", "-1", "--format=%s", other]).unwrap_or_default();
    match git(repo, &["stash", "store", "-m", msg.trim(), other]) {
        Ok(_) => Err(format!("{at} became another stash just now (a stash was made meanwhile); that one was put back as stash@{{0}}")),
        Err(e) => Err(format!("{at} became another stash just now, which was dropped and could not be put back ({e}); bring it back with git stash store {other}")),
    }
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

        // Refused while anything is untracked or changed, even when the repo's config hides untracked files.
        sh(&d, &["config", "status.showUntrackedFiles", "no"]);
        write(&d, "mine.txt", "keep me");
        assert!(apply_stash(&d, &second).unwrap_err().contains("untracked"));
        assert!(!d.join("new.txt").exists());
        fs::remove_file(d.join("mine.txt")).unwrap();
        write(&d, "a.txt", "edited\n");
        assert!(apply_stash(&d, &second).unwrap_err().contains("changed"));
        assert_eq!(fs::read_to_string(d.join("b.txt")).unwrap(), "x\n");
        sh(&d, &["checkout", "-q", "--", "."]);
        // An ignored file where the stash has an untracked one: git would apply b.txt, then stop at new.txt.
        write(&d, "new.txt", "mine\n");
        write(&d, ".git/info/exclude", "new.txt\n");
        assert!(apply_stash(&d, &second).unwrap_err().contains("new.txt exists"));
        assert_eq!(fs::read_to_string(d.join("b.txt")).unwrap(), "x\n");
        fs::remove_file(d.join("new.txt")).unwrap();
        write(&d, ".git/info/exclude", "");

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

    /// Repo with one commit of a.txt = "x\n".
    fn repo(d: &Path) {
        fs::create_dir_all(d).unwrap();
        sh(d, &["init", "-q"]);
        sh(d, &["config", "core.autocrlf", "false"]);
        write(d, "a.txt", "x\n");
        sh(d, &["add", "."]);
        sh(d, &["commit", "-qm", "init"]);
    }

    fn read(p: PathBuf) -> String {
        fs::read_to_string(p).unwrap()
    }

    fn fixture(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("loose-ends-stash-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    /// git's merge overwrites ignored files in place, and status shows none: Apply must refuse.
    #[test]
    fn apply_never_overwrites_an_ignored_file() {
        let d = fixture("ignored");
        repo(&d);
        // A file the stash adds, which is ignored now and which the user made again.
        write(&d, "notes.md", "stashed\n");
        sh(&d, &["add", "notes.md"]);
        sh(&d, &["stash", "push", "-q", "-m", "new file"]);
        write(&d, ".git/info/exclude", "notes.md\n");
        write(&d, "notes.md", "mine\n");
        let new = stashes(&d).unwrap()[0].hash.clone();
        assert!(apply_stash(&d, &new).unwrap_err().contains("notes.md exists"));
        assert_eq!(read(d.join("notes.md")), "mine\n");
        // A tracked file the stash edits, untracked and ignored since, the user keeping a local copy.
        write(&d, "config.json", "shared\n");
        sh(&d, &["add", "config.json"]);
        sh(&d, &["commit", "-qm", "config"]);
        write(&d, "config.json", "stash edit\n");
        sh(&d, &["stash", "push", "-q", "-m", "edit"]);
        sh(&d, &["rm", "-q", "--cached", "config.json"]);
        write(&d, ".gitignore", "config.json\n");
        sh(&d, &["add", ".gitignore"]);
        sh(&d, &["commit", "-qm", "untrack config"]);
        write(&d, "config.json", "mine\n");
        let edit = stashes(&d).unwrap()[0].hash.clone();
        assert!(apply_stash(&d, &edit).unwrap_err().contains("config.json exists"));
        assert_eq!(read(d.join("config.json")), "mine\n");
        // An ignored file where the stash needs a folder: git deletes it to make the folder.
        fs::create_dir_all(d.join("dir")).unwrap();
        write(&d, "dir/file.txt", "stashed\n");
        sh(&d, &["add", "dir/file.txt"]);
        sh(&d, &["stash", "push", "-q", "-m", "folder"]);
        let _ = fs::remove_dir(d.join("dir"));
        write(&d, ".git/info/exclude", "notes.md\ndir\n");
        write(&d, "dir", "mine\n");
        let folder = stashes(&d).unwrap()[0].hash.clone();
        assert!(apply_stash(&d, &folder).unwrap_err().contains("dir exists"));
        assert_eq!(read(d.join("dir")), "mine\n");
        let _ = fs::remove_dir_all(&d);
    }

    /// Staged, then undone in the working tree before stashing: `stash show` leaves it out.
    #[test]
    fn staged_only_changes_are_counted_shown_and_backed_up() {
        let d = fixture("staged");
        repo(&d);
        write(&d, "a.txt", "STAGED VERSION\n");
        sh(&d, &["add", "a.txt"]);
        write(&d, "a.txt", "x\n");
        sh(&d, &["stash", "push", "-q", "-m", "staged only"]);
        let l = stashes(&d).unwrap();
        assert_eq!(l[0].files, 1);
        assert!(stash_patch(&d, &l[0].hash).unwrap().contains("+STAGED VERSION"));
        let backup = drop_stash(&d, 0, &l[0].hash, &d.with_extension("backups")).unwrap();
        let staged = backup.with_extension("staged.patch");
        assert!(read(backup).contains(&*staged.file_name().unwrap().to_string_lossy()));
        assert!(read(staged.clone()).contains("+STAGED VERSION"));
        sh(&d, &["apply", "--check", "--cached", staged.to_str().unwrap()]);
        for p in [d.clone(), d.with_extension("backups")] { let _ = fs::remove_dir_all(p); }
    }

    /// A folder named like a shell command: the commands in the backup must not run it when pasted.
    #[test]
    fn backup_commands_never_carry_a_path_a_shell_would_expand() {
        // The second ends the quotes in PowerShell, which then runs calc.
        for (i, name) in ["x$(touch PWNED)", "x\u{201D}; calc; \u{201D}", "x%PATH%!"].into_iter().enumerate() {
            let d = fixture(&format!("shell{i}")).join(name);
            repo(&d);
            write(&d, "a.txt", "y\n");
            sh(&d, &["stash", "push", "-q", "-m", "m\u{201D}"]);
            let hash = stashes(&d).unwrap()[0].hash.clone();
            let text = read(drop_stash(&d, 0, &hash, &d.join("..").join("backups")).unwrap());
            let commands: Vec<&str> = text.lines().filter(|l| l.starts_with("#   git ")).collect();
            assert!(commands.len() == 2 && commands.iter().all(|l| !l.contains(['$', '\u{201D}', '%', '!'])), "{text}");
            assert!(text.contains(&format!("stash store -m \"On main: m'\" {hash}")), "{text}");
            let _ = fs::remove_dir_all(d.parent().unwrap());
        }
    }

    #[test]
    fn header_values_start_no_line_and_odd_messages_still_restore() {
        // A line break in a message (a hand-made reflog) could start a line that reads like a command.
        assert_eq!(shown("a\r#   git x\nb\u{2028}c"), "a?#   git x?b?c");
        // Non-ASCII can turn into quotes in PowerShell 5.1's ANSI reading; & and ; end the command behind a .bat shim.
        assert!(literal('a') && !literal('\u{fc}') && !literal('\u{201D}') && !literal('&') && !literal(';') && !literal('%'));
        for (i, msg) in ["/usr/x", ""].into_iter().enumerate() {
            let d = fixture(&format!("odd{i}")).join("r");
            repo(&d);
            write(&d, "a.txt", "y\n");
            sh(&d, &["stash", "push", "-q"]);
            let hash = stashes(&d).unwrap()[0].hash.clone();
            sh(&d, &["stash", "drop", "-q"]);
            sh(&d, &["stash", "store", "-m", msg, &hash]);
            let text = read(drop_stash(&d, 0, &hash, &d.join("..").join("backups")).unwrap());
            // Git Bash would turn "/usr/x" into a Windows path; PowerShell 5.1 drops an empty "".
            let store = text.lines().find(|l| l.contains("stash store")).unwrap();
            assert!(!store.contains("-m \"/") && !store.contains("-m \"\""), "{store}");
            let _ = fs::remove_dir_all(d.parent().unwrap());
        }
    }

    #[test]
    fn a_stash_made_right_before_the_drop_is_put_back() {
        let d = fixture("race");
        repo(&d);
        for m in ["one", "two"] {
            write(&d, "a.txt", &format!("{m}\n"));
            sh(&d, &["stash", "push", "-q", "-m", m]);
        }
        let hashes = || stashes(&d).unwrap().into_iter().map(|s| (s.hash, s.message)).collect::<Vec<_>>();
        let before = hashes();
        // As if "two" was pushed after drop_stash had checked that stash@{0} was "one".
        assert!(drop_at(&d, "stash@{0}", &before[1].0).unwrap_err().contains("put back"));
        assert_eq!(hashes(), before);
        drop_at(&d, "stash@{1}", &before[1].0).unwrap();
        assert_eq!(hashes(), &before[..1]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn worktree_of_a_bare_repo_inside_another_repo() {
        let d = fixture("bare");
        let outer = d.join("outer");
        repo(&outer);
        write(&outer, "a.txt", "outer\n");
        sh(&outer, &["stash", "push", "-q", "-m", "outer"]);
        sh(&d, &["clone", "-q", "--bare", "outer", "outer/sub/proj.git"]);
        sh(&outer.join("sub/proj.git"), &["config", "core.autocrlf", "false"]);
        sh(&outer.join("sub/proj.git"), &["worktree", "add", "-q", "../wt", "main"]);
        let wt = outer.join("sub/wt");
        write(&wt, "a.txt", "in wt\n");
        sh(&wt, &["stash", "push", "-q", "-m", "wt"]);
        let l = stashes(&wt).unwrap();
        assert_eq!(l.iter().map(|s| s.message.as_str()).collect::<Vec<_>>(), ["On main: wt"]);
        assert_eq!(main_worktree(&wt).unwrap(), None, "a bare repo has no main worktree");
        apply_stash(&wt, &l[0].hash).unwrap();
        assert_eq!((read(wt.join("a.txt")), read(outer.join("a.txt"))), ("in wt\n".into(), "x\n".into()));
        let b = drop_stash(&wt, 0, &l[0].hash, &d.join("backups")).unwrap();
        assert!(b.file_name().unwrap().to_string_lossy().starts_with("wt-stash-"));
        assert!(stashes(&wt).unwrap().is_empty());
        assert_eq!(stashes(&outer).unwrap()[0].message, "On main: outer");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn worktree_linked_by_a_relative_path() {
        // git 2.48+; older git links it by an absolute path.
        let d = fixture("rel");
        let main = d.join("main");
        repo(&main);
        sh(&main, &["-c", "worktree.useRelativePaths=true", "worktree", "add", "-q", "../rel"]);
        let rel = d.join("rel");
        write(&rel, "a.txt", "in rel\n");
        sh(&rel, &["stash", "push", "-q", "-m", "rel"]);
        let l = stashes(&rel).unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(main_worktree(&main).unwrap(), None);
        apply_stash(&rel, &l[0].hash).unwrap();
        assert_eq!((read(main.join("a.txt")), read(rel.join("a.txt"))), ("in rel\n".into(), "x\n".into()), "applied into the main worktree");

        // A git dir kept elsewhere: git reports that dir as the main worktree, so Apply stays in the row.
        let sep = d.join("sep");
        sh(&d, &["init", "-q", "--separate-git-dir", "sep.git", "sep"]);
        sh(&sep, &["commit", "-q", "--allow-empty", "-m", "init"]);
        sh(&sep, &["worktree", "add", "-q", "../sepwt"]);
        assert_eq!((main_worktree(&sep).unwrap(), main_worktree(&d.join("sepwt")).unwrap()), (None, None));
        let _ = fs::remove_dir_all(&d);
    }
}
