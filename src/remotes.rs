//! Remote health: does each remote of a repo still exist? A repo whose remote was deleted or moved
//! looks pushed, but the commits "on the remote" may be gone. Uses the network, so it only runs when
//! the user asks; scans never call it.

use crate::{Repo, now, quiet, run};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Per remote. ls-remote only lists refs, so only a host that does not answer takes this long.
const REMOTE_SECS: u64 = 20;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum RemoteHealth {
    Ok,
    /// Deleted, moved, or hidden from these credentials (GitHub says "not found" for a private repo it won't show).
    NotFound(String),
    AuthFailed(String),
    /// DNS, connection refused, time-out: says nothing about whether the repo still exists.
    Unreachable(String),
}

impl RemoteHealth {
    /// Short text for the state column plus git's message, or None for a working remote.
    pub fn problem(&self) -> Option<(&'static str, &str)> {
        match self {
            Self::Ok => None,
            Self::NotFound(m) => Some(("not found", m)),
            Self::AuthFailed(m) => Some(("login failed", m)),
            Self::Unreachable(m) => Some(("unreachable", m)),
        }
    }
}

impl Repo {
    /// A remote git says does not exist. This counts as unfinished (see `local_only`): the commits
    /// that look pushed to it may now exist only on this machine. Login and network failures don't,
    /// since they say nothing about the repo being gone.
    pub fn remote_gone(&self) -> bool {
        self.remote_health.iter().any(|h| matches!(h.1, RemoteHealth::NotFound(_)))
    }
    /// Any remote that failed the last check.
    pub fn remote_problem(&self) -> bool {
        self.remote_health.iter().any(|h| h.1 != RemoteHealth::Ok)
    }
}

/// What git's error from a failed `ls-remote` means for the commits on that remote.
pub fn classify(stderr: &str) -> RemoteHealth {
    let l = stderr.to_lowercase();
    let has = |pats: &[&str]| pats.iter().any(|p| l.contains(p));
    let m = stderr.trim().to_string();
    // Never match git's "make sure you have the correct access rights and the repository exists":
    // it follows every ssh failure, including DNS errors.
    if has(&["repository not found", "does not appear to be a git repository", "could not be found", "error: 404"])
        || (l.contains("repository '") && l.contains("' not found")) {
        RemoteHealth::NotFound(m)
    } else if has(&["permission denied", "authentication failed", "could not read username", "could not read password",
        "terminal prompts disabled", "cannot prompt", "error: 401", "error: 403", "host key verification failed"]) {
        RemoteHealth::AuthFailed(m)
    } else {
        RemoteHealth::Unreachable(m)
    }
}

/// `git ls-remote --heads` against every remote of the repo, never asking for a password.
pub fn check_remotes(path: &Path) -> Vec<(String, RemoteHealth)> {
    let Ok(names) = crate::git(path, &["remote"]) else { return vec![] };
    // A user's own ssh setup (plink, a wrapper) wins; BatchMode only replaces git's default `ssh`.
    let own_ssh = ["GIT_SSH_COMMAND", "GIT_SSH"].iter().any(|v| std::env::var_os(v).is_some())
        || crate::git(path, &["config", "--get", "core.sshCommand"]).is_ok();
    names.lines().filter(|n| !n.is_empty()).map(|name| {
        // Same flags as `git_with_limit`, which cannot set the extra variables.
        let mut cmd = quiet("git");
        cmd.arg("-C").arg(path).args(["--no-optional-locks", "-c", "core.fsmonitor=false"]);
        if !own_ssh { cmd.args(["-c", "core.sshCommand=ssh -o BatchMode=yes"]); }
        // No prompt from git, its askpass helper or Git Credential Manager; English messages for `classify`.
        cmd.args(["ls-remote", "--heads", "--", name])
            .env("GIT_TERMINAL_PROMPT", "0").env("GCM_INTERACTIVE", "never").env("GIT_ASKPASS", "").env("LC_ALL", "C");
        let health = match run(&mut cmd, REMOTE_SECS) {
            Ok((true, _, _)) => RemoteHealth::Ok,
            Ok((false, _, err)) => classify(&err),
            Err(e) => RemoteHealth::Unreachable(e),
        };
        (name.to_string(), health)
    }).collect()
}

/// [`check_remotes`] for every main repo, in parallel. Worktrees share their repo's remotes.
pub fn check_all_remotes(repos: &mut [Repo]) {
    repos.par_iter_mut().filter(|r| r.main_repo.is_none() && r.remotes > 0).for_each(|r| {
        r.remote_health = check_remotes(&r.path);
        r.remotes_checked_at = Some(now());
    });
}

/// A fresh scan row has no remote health: keep the old row's while the remotes look the same.
// shortcut: compares only origin's URL and the number of remotes, so a changed URL of another remote keeps its old health; store every remote URL on Repo if that matters.
pub fn keeps_remote_health(old: &Repo, fresh: &Repo) -> bool {
    fresh.remotes_checked_at.is_none() && old.origin == fresh.origin && old.remotes == fresh.remotes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    fn sh(dir: &Path, args: &[&str]) {
        let ok = Command::new("git").arg("-C").arg(dir).args(["-c", "init.defaultBranch=main"]).args(args).output().unwrap().status.success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn checks_local_deleted_and_unresolvable_remotes() {
        let d = std::env::temp_dir().join(format!("loose-ends-remotes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let (repo, ok, gone) = (d.join("repo"), d.join("ok.git"), d.join("gone.git"));
        for p in [&ok, &gone] { sh(&d, &["init", "-q", "--bare", p.to_str().unwrap()]); }
        sh(&d, &["init", "-q", repo.to_str().unwrap()]);
        sh(&repo, &["remote", "add", "ok", ok.to_str().unwrap()]);
        sh(&repo, &["remote", "add", "gone", gone.to_str().unwrap()]);
        sh(&repo, &["remote", "add", "web", "https://nonexistent.invalid/x.git"]); // .invalid never resolves
        std::fs::remove_dir_all(&gone).unwrap();

        let mut rows = vec![crate::status(&repo)];
        check_all_remotes(&mut rows);
        let r = &rows[0];
        let h: Vec<(&str, &RemoteHealth)> = r.remote_health.iter().map(|(n, h)| (n.as_str(), h)).collect();
        assert!(matches!(h[..], [("gone", RemoteHealth::NotFound(_)), ("ok", RemoteHealth::Ok), ("web", RemoteHealth::Unreachable(_))]), "{h:?}");
        assert!(r.remotes_checked_at.is_some());
        let st = r.state();
        assert!(st.contains("remote 'gone' not found") && st.contains("remote 'web' unreachable") && !st.contains("'ok'"), "{st}");
        assert!(r.remote_gone() && r.unfinished());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn classifies_captured_errors() {
        // GitHub, GitLab and OpenSSH messages written down as they print them, not captured here:
        // the tests never contact a real host. The DNS one is from this machine.
        let not_found = [
            "remote: Repository not found.\nfatal: repository 'https://github.com/someone/deleted.git/' not found",
            "ERROR: Repository not found.\nfatal: Could not read from remote repository.\n\nPlease make sure you have the correct access rights\nand the repository exists.",
            "fatal: repository 'https://git.example/x.git/' not found",
            "remote: The project you were looking for could not be found or you don't have permission to view it.",
        ];
        let auth = [
            "remote: Invalid username or password.\nfatal: Authentication failed for 'https://github.com/someone/private.git/'",
            "git@github.com: Permission denied (publickey).\r\nfatal: Could not read from remote repository.\n\nPlease make sure you have the correct access rights\nand the repository exists.",
            "fatal: could not read Username for 'https://github.com': terminal prompts disabled",
            "Host key verification failed.\nfatal: Could not read from remote repository.",
        ];
        let unreachable = [
            "fatal: unable to access 'https://nonexistent.invalid/x.git/': Could not resolve host: nonexistent.invalid",
            "ssh: Could not resolve hostname gone.example: Name or service not known\r\nfatal: Could not read from remote repository.\n\nPlease make sure you have the correct access rights\nand the repository exists.",
            "ssh: connect to host 10.0.0.1 port 22: Connection timed out",
            "git took longer than 20 s and was stopped",
        ];
        for m in not_found { assert!(matches!(classify(m), RemoteHealth::NotFound(_)), "{m}"); }
        for m in auth { assert!(matches!(classify(m), RemoteHealth::AuthFailed(_)), "{m}"); }
        for m in unreachable { assert!(matches!(classify(m), RemoteHealth::Unreachable(_)), "{m}"); }
    }

    #[test]
    fn a_deleted_remote_blocks_archiving_and_survives_a_rescan() {
        let health = |h: RemoteHealth| vec![("origin".to_string(), h)];
        let ok = Repo { path: PathBuf::from("/nonexistent/loose-ends"), remotes: 1, last_commit: Some(1), origin: Some("h/o/r".into()), ..Default::default() };
        assert_eq!(crate::archive_blocker(&ok), None);
        assert!(!ok.unfinished());
        let gone = Repo { remote_health: health(RemoteHealth::NotFound("x".into())), remotes_checked_at: Some(5), ..ok.clone() };
        assert!(crate::archive_blocker(&gone).is_some() && gone.unfinished());
        assert!(gone.state().contains("remote 'origin' not found"));
        let offline = Repo { remote_health: health(RemoteHealth::Unreachable("x".into())), ..ok.clone() };
        assert!(crate::archive_blocker(&offline).is_none() && !offline.unfinished() && offline.remote_problem());

        // A fresh scan row keeps the old health only while the remotes are the same.
        assert!(keeps_remote_health(&gone, &ok));
        assert!(!keeps_remote_health(&gone, &Repo { origin: Some("h/o/moved".into()), ..ok.clone() }));
        assert!(!keeps_remote_health(&gone, &Repo { remotes: 2, ..ok.clone() }));
        assert!(!keeps_remote_health(&gone, &Repo { remotes_checked_at: Some(9), ..ok.clone() }), "a newer check wins");
    }
}
