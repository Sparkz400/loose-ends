//! Remote health: does each remote of a repo still exist? A repo whose remote was deleted or moved
//! looks pushed, but the commits "on the remote" may be gone. Uses the network, so it only runs when
//! the user asks; scans never call it.

use crate::{Repo, now, quiet, run};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::path::{Component, Path};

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
/// A repo's own config (it may come from a zip or a shared drive) names no program for it to run.
pub fn check_remotes(path: &Path) -> Result<Vec<(String, RemoteHealth)>, String> {
    let names = crate::git(path, &["remote"])?;
    // The settings that name a program to run, as "<scope>\0<key>\n<value>\0" records: with -z a value's own
    // newlines can't pose as another setting from another scope.
    let set = crate::git(path, &["config", "-z", "--show-scope", "--get-regexp", r"^(core\.(sshcommand|gitproxy)|credential\..*helper)$"]).unwrap_or_default();
    let fields: Vec<&str> = set.split('\0').collect();
    // (scope, key, value); a key written without `=` has no value.
    let entries: Vec<(&str, &str, Option<&str>)> = fields.chunks_exact(2)
        .map(|r| r[1].split_once('\n').map_or((r[0], r[1], None), |(k, v)| (r[0], k, Some(v)))).collect();
    let repo_scope = |scope: &str| matches!(scope, "local" | "worktree");
    let is_helper = |key: &str| key.starts_with("credential.") && key.ends_with(".helper");
    // An empty credential.helper drops every helper read so far; then the user's own (system, global) are added back in order.
    let helpers: Vec<String> = if entries.iter().any(|(scope, key, _)| repo_scope(scope) && is_helper(key)) {
        std::iter::once("credential.helper=".to_string()).chain(entries.iter().filter(|(scope, key, _)| !repo_scope(scope) && is_helper(key))
            .map(|(_, key, value)| value.map_or(key.to_string(), |v| format!("{key}={v}")))).collect()
    } else { Vec::new() };
    let set_by = |name: &str, repo: bool| entries.iter().any(|(scope, key, _)| *key == name && repo == repo_scope(scope));
    let env = |v: &str| std::env::var_os(v).is_some();
    // A user's own ssh setup (plink, a wrapper) wins; BatchMode only replaces git's default `ssh`, or one the repo's config
    // names, which git would take even over GIT_SSH (GIT_SSH_COMMAND still beats the -c below).
    let own_ssh = !set_by("core.sshcommand", true) && (env("GIT_SSH_COMMAND") || env("GIT_SSH") || set_by("core.sshcommand", false));
    Ok(names.lines().filter(|n| !n.is_empty()).map(|name| {
        // Same flags as `git_with_limit`, which cannot set the extra variables.
        let mut cmd = quiet("git");
        // http.saveCookies: the repo's config could name any file as the cookie jar to write.
        cmd.arg("-C").arg(path).args(["--no-optional-locks", "-c", "core.fsmonitor=false", "-c", "protocol.ext.allow=never", "-c", "http.saveCookies=false"]);
        if !own_ssh { cmd.args(["-c", "core.sshCommand=ssh -o BatchMode=yes"]); }
        for h in &helpers { cmd.args(["-c", h]); }
        // A set GIT_PROXY_COMMAND, even empty, makes git skip every core.gitProxy (a program it runs for git:// remotes).
        if set_by("core.gitproxy", true) && !env("GIT_PROXY_COMMAND") { cmd.env("GIT_PROXY_COMMAND", ""); }
        // No prompt from git, its askpass helper or Git Credential Manager; English messages for `classify`.
        // --upload-pack: the repo's config cannot swap in another program (remote.<name>.uploadpack).
        cmd.args(["ls-remote", "--upload-pack=git-upload-pack", "--heads", "--", name])
            .env("GIT_TERMINAL_PROMPT", "0").env("GCM_INTERACTIVE", "never").env("GIT_ASKPASS", "").env("LC_ALL", "C");
        let health = match run(&mut cmd, REMOTE_SECS) {
            Ok((true, _, _)) => RemoteHealth::Ok,
            Ok((false, _, err)) => match classify(&err) {
                RemoteHealth::NotFound(m) if crate::git(path, &["remote", "get-url", name]).is_ok_and(|u| root_missing(u.trim())) => RemoteHealth::Unreachable(m),
                h => h,
            },
            Err(e) => RemoteHealth::Unreachable(e),
        };
        (name.to_string(), health)
    }).collect())
}

/// A remote path on a drive or network share that is not there (an unplugged disk, a NAS that is off), where git
/// reports "does not appear to be a git repository" as for a deleted one. Linux keeps a mount point as an empty
/// folder, so a missing mount looks like a deleted repo there.
fn root_missing(url: &str) -> bool {
    let root: std::path::PathBuf = Path::new(url.strip_prefix("file://").unwrap_or(url)).components()
        .take_while(|c| matches!(c, Component::Prefix(_) | Component::RootDir)).collect();
    root.components().any(|c| matches!(c, Component::Prefix(_))) && !root.exists()
}

/// [`check_remotes`] for every main repo, in parallel. Worktrees share their repo's remotes.
pub fn check_all_remotes(repos: &mut [Repo]) {
    repos.par_iter_mut().filter(|r| r.main_repo.is_none() && r.remotes > 0).for_each(|r| match check_remotes(&r.path) {
        Ok(h) => (r.remote_health, r.remotes_checked_at) = (h, Some(now())),
        // Not stamped as checked, so the window keeps the last real check (see `carry_remote_health`).
        Err(e) => { r.error.get_or_insert(format!("could not list the remotes: {e}")); }
    });
}

/// The row that replaces `old` (same repo) with `fresh`. A fresh scan row has no remote health, so it
/// keeps the old row's, for the remotes it still has. A newer check wins, except that a login or network
/// failure never clears a remote found gone: only Ok, a changed origin URL or removing that remote does.
// shortcut: compares only origin's URL, so another remote whose URL changed keeps its old health until the next check; store every remote URL on Repo if that matters.
pub fn carry_remote_health(old: &Repo, mut fresh: Repo) -> Repo {
    // No remotes left: nothing could ever re-check the old entries.
    if old.origin != fresh.origin || fresh.remotes == 0 { return fresh }
    if fresh.remotes_checked_at <= old.remotes_checked_at {
        // A row without names comes from an older version's cache: keep everything rather than lift a refusal.
        let kept = old.remote_health.iter().filter(|h| fresh.remote_names.is_empty() || fresh.remote_names.contains(&h.0)).cloned().collect();
        (fresh.remote_health, fresh.remotes_checked_at) = (kept, old.remotes_checked_at);
    } else {
        for (name, h) in &mut fresh.remote_health {
            let was_gone = old.remote_health.iter().find(|o| &o.0 == name).filter(|o| matches!(o.1, RemoteHealth::NotFound(_)));
            if let (RemoteHealth::AuthFailed(_) | RemoteHealth::Unreachable(_), Some(o)) = (&h, was_gone) { *h = o.1.clone() }
        }
    }
    fresh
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

        // git itself failing is not a check: no stamp, and an error instead of "all fine".
        let mut rows = vec![Repo { path: d.join("missing"), remotes: 1, ..Default::default() }];
        check_all_remotes(&mut rows);
        assert!(rows[0].remotes_checked_at.is_none() && rows[0].error.as_deref().is_some_and(|e| e.contains("could not list the remotes")));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A .git/config from someone else (a zip, a shared drive) can name programs for ls-remote to run.
    #[test]
    fn a_repos_own_config_starts_no_program() {
        let d = std::env::temp_dir().join(format!("loose-ends-remotes-hostile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let (repo, ok) = (d.join("repo"), d.join("ok.git"));
        sh(&d, &["init", "-q", "--bare", ok.to_str().unwrap()]);
        sh(&d, &["init", "-q", repo.to_str().unwrap()]);
        // An HTTP server that asks every request for a login, so git asks the credential helpers.
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let http = server.local_addr().unwrap();
        std::thread::spawn(move || for s in server.incoming().take(8).flatten() {
            use std::io::{Read, Write};
            let mut s = s;
            let _ = s.read(&mut [0; 4096]);
            let _ = s.write_all(b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"x\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        });
        let h_url = format!("http://{http}/x.git");
        // git runs a gitProxy without a shell (Git for Windows reads the #! line itself).
        let proxy = d.join("proxy.sh");
        std::fs::write(&proxy, "#!/bin/sh\nmkdir ran-proxy\n").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&proxy, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        // Each makes a folder in the repo if git runs it; `#` ends the arguments git appends.
        for (k, v) in [("protocol.ext.allow", "always"), ("remote.e.url", "ext::git init -q ran-ext"),
            ("remote.l.url", ok.to_str().unwrap()), ("remote.l.uploadpack", "git init -q ran-uploadpack #"),
            ("remote.s.url", "ssh://nonexistent.invalid/x.git"), ("core.sshCommand", "git init -q ran-ssh #"),
            ("remote.g.url", "git://127.0.0.1:1/x"), ("core.gitProxy", proxy.to_str().unwrap()),
            ("remote.h.url", h_url.as_str()), ("credential.helper", "!git init -q ran-helper #")] {
            sh(&repo, &["config", k, v]);
        }
        // A value with a newline must not pass for a helper from the user's own (global) config.
        sh(&repo, &["config", "--add", "credential.helper", "x\nglobal\tcredential.helper !git init -q ran-forged #"]);
        let h = check_remotes(&repo).unwrap();
        for ran in ["ran-ext", "ran-uploadpack", "ran-ssh", "ran-proxy", "ran-helper", "ran-forged"] { assert!(!repo.join(ran).exists(), "{ran}: {h:?}"); }
        assert_eq!(h.iter().find(|r| r.0 == "l").unwrap().1, RemoteHealth::Ok, "a local remote still works");
        let _ = std::fs::remove_dir_all(&d);
        // Again with GIT_SSH set (plink users): git takes the repo's core.sshCommand over it. A child process, as the
        // environment is process-wide.
        if std::env::var_os("GIT_SSH").is_none() {
            let o = Command::new(std::env::current_exe().unwrap()).args(["--exact", "remotes::tests::a_repos_own_config_starts_no_program"])
                .env("GIT_SSH", "ssh").output().unwrap();
            let out = String::from_utf8_lossy(&o.stdout);
            assert!(o.status.success() && out.contains("1 passed"), "with GIT_SSH: {out}");
        }
    }

    /// An unplugged disk says nothing about whether the repo on it still exists.
    #[cfg(windows)]
    #[test]
    fn a_remote_on_a_missing_drive_is_unreachable_not_gone() {
        let d = std::env::temp_dir().join(format!("loose-ends-remotes-drive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let free = ('D'..='Z').rev().find(|c| !Path::new(&format!("{c}:\\")).exists()).unwrap();
        sh(&std::env::temp_dir(), &["init", "-q", d.to_str().unwrap()]);
        sh(&d, &["remote", "add", "usb", &format!("{free}:/backup/repo.git")]);
        let h = check_remotes(&d).unwrap();
        assert!(matches!(h[..], [(_, RemoteHealth::Unreachable(_))]), "{h:?}");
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
        // archive's own re-check reads git, which knows nothing about remote health: the row's last check must refuse.
        // A missing folder, so a broken check fails on git's error instead of moving anything to the trash.
        let res = crate::archive(&gone.path, &std::env::temp_dir(), &gone.remote_health);
        assert!(res.as_ref().is_err_and(|e| e.contains("remote 'origin' no longer exists")), "{res:?}");

        // A fresh scan row keeps the old health, also after a remote was added.
        let carried = |fresh: Repo| carry_remote_health(&gone, fresh);
        assert!(carried(ok.clone()).remote_gone() && carried(ok.clone()).remotes_checked_at == Some(5));
        assert!(carried(Repo { remotes: 2, ..ok.clone() }).remote_gone(), "adding a remote keeps the known result");
        assert!(carried(Repo { remote_health: health(RemoteHealth::Ok), remotes_checked_at: Some(4), ..ok.clone() }).remote_gone(), "an older check loses");
        // A moved origin or no remotes at all: the old result is about something else.
        assert!(!carried(Repo { origin: Some("h/o/moved".into()), ..ok.clone() }).remote_gone());
        assert!(!carried(Repo { remotes: 0, ..ok.clone() }).remote_gone());
        // A newer check: only a conclusive answer clears "not found".
        let checked = |h: Vec<(String, RemoteHealth)>| carried(Repo { remote_health: h, remotes_checked_at: Some(9), ..ok.clone() });
        for inconclusive in [RemoteHealth::Unreachable("offline".into()), RemoteHealth::AuthFailed("token expired".into())] {
            let r = checked(health(inconclusive));
            assert!(r.remote_gone() && crate::archive_blocker(&r).is_some() && r.remotes_checked_at == Some(9));
        }
        assert!(!checked(health(RemoteHealth::Ok)).remote_gone());
        let other = checked(vec![("upstream".into(), RemoteHealth::Unreachable("x".into()))]);
        assert!(!other.remote_gone() && other.remote_health.len() == 1, "a removed remote's entry goes");
        // Also without a new check: `git remote remove old`, the obvious fix, clears it on the next scan.
        let two = Repo { remote_health: vec![("old".into(), RemoteHealth::NotFound("x".into())), ("origin".into(), RemoteHealth::Ok)], ..gone.clone() };
        let removed = carry_remote_health(&two, Repo { remote_names: vec!["origin".into()], ..ok.clone() });
        assert!(!removed.remote_gone() && removed.remote_health.len() == 1 && removed.remotes_checked_at == Some(5));
        // A row without names (cached by an older version) keeps every entry: dropping one could lift a refusal.
        assert!(carry_remote_health(&two, ok.clone()).remote_gone());
    }
}
