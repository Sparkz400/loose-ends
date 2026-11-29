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

/// A git setting: key and value.
type Setting = (String, Option<String>);

/// The user's own git settings as they apply to the repo at `path`: system, global, what those include (an
/// `includeIf "gitdir:…"` section that matches this repo too) and `git -c` from the environment, in git's order.
/// Nothing from the repo's own config. A key written without `=` has no value. Also says whether the repo's own config
/// picks an account or a way in (credential.*, http.*, core.sshCommand, a proxy): a check without it may find a private
/// repo "not found".
fn own_settings(path: &Path) -> Result<(Vec<Setting>, bool), String> {
    // "<scope>\0<key>\n<value>\0" records: with -z a value's own newlines can't pose as another setting.
    let list = crate::git(path, &["config", "-z", "--show-scope", "--list"])?;
    let fields: Vec<&str> = list.split('\0').collect();
    let records: Vec<(&str, &str, Option<&str>)> = fields.as_chunks::<2>().0.iter()
        .map(|[scope, kv]| kv.split_once('\n').map_or((*scope, *kv, None), |(k, v)| (*scope, k, Some(v)))).collect();
    let repo = |scope: &str| matches!(scope, "local" | "worktree");
    let login = records.iter().any(|(scope, k, _)| repo(scope) && (k.starts_with("credential.") || k.starts_with("http.")
        || *k == "core.sshcommand" || (k.starts_with("remote.") && k.ends_with(".proxy"))));
    // Include lines are left out: what they include is listed already. insteadOf is too: get-url has applied it, and git
    // rewrites a URL only once.
    let own = records.iter().filter(|(scope, k, _)| !repo(scope) && !k.starts_with("include") && !(k.starts_with("url.") && k.ends_with("insteadof")))
        .map(|(_, k, v)| (k.to_string(), v.map(str::to_string))).collect();
    Ok((own, login))
}

/// A remote URL as git would use it from inside `repo`: a relative local path is relative to the repo.
fn from_repo(url: &str, repo: &Path) -> String {
    // git's rule: a local path has no ':' before its first '/' (on Windows also '\'), or starts with a drive letter.
    let slash = url.find(|c| c == '/' || (cfg!(windows) && c == '\\'));
    let local = match url.find(':') {
        None => true,
        Some(c) => slash.is_some_and(|s| s < c) || (cfg!(windows) && c == 1 && url.as_bytes()[0].is_ascii_alphabetic()),
    };
    // `~/x` git expands itself. The scan root may be relative (the CLI's `.`), and git runs elsewhere.
    if local && Path::new(url).is_relative() && !url.starts_with('~') {
        std::path::absolute(repo).unwrap_or_else(|_| repo.to_path_buf()).join(url).display().to_string()
    } else {
        url.to_string()
    }
}

/// A path on another computer (`\\host\share`, `//host/x`, `file://host/x`). Opening one makes Windows log in to that
/// host with the user's account, so a URL from a repo's config is never opened just to check it.
fn network_share(url: &str) -> bool {
    let u = url.replace('\\', "/");
    // file://host/x names a host; file:///x and file://localhost/x name this computer, and what follows may be //host/x.
    let path = match u.strip_prefix("file://") {
        // git decodes %xx in a file URL, so %2F%2Fhost would become //host: any escape counts as a share.
        Some(rest) if rest.contains('%') => return cfg!(windows),
        Some(rest) => match rest.split_once('/') {
            Some((host, p)) if host.is_empty() || host.eq_ignore_ascii_case("localhost") => format!("/{p}"),
            _ => return cfg!(windows) && !rest.is_empty(),
        },
        None => u,
    };
    // `//host/x`, also `\\?\UNC\host\x`.
    cfg!(windows) && path.starts_with("//")
}

/// `git ls-remote --heads` against every remote of the repo, never asking for a password.
/// The repo's own config (it may come from a zip or a shared drive) has no say beyond the URLs: git runs outside
/// the repo with only the user's own settings, so no ssh command, proxy, credential helper, alias or other program
/// named there runs, and no setting there can send the user's credentials elsewhere.
pub fn check_remotes(path: &Path) -> Result<Vec<(String, RemoteHealth)>, String> {
    let names = crate::git(path, &["remote"])?;
    let (mut own, repo_login) = own_settings(path)?;
    // A user's own ssh setup (plink, a wrapper) wins; otherwise ssh must fail instead of asking.
    let env = |v: &str| std::env::var_os(v).is_some();
    if !(env("GIT_SSH_COMMAND") || env("GIT_SSH") || own.iter().any(|(k, _)| k == "core.sshcommand")) {
        own.push(("core.sshCommand".into(), Some("ssh -o BatchMode=yes".into())));
    }
    // Last, so it wins even where the user allowed it: the URL may come from the repo, and ext:: runs a program.
    own.push(("protocol.ext.allow".into(), Some("never".into())));
    // A path below a file: nobody can ever create it, unlike a name in a shared /tmp. As the git dir it means no repo
    // is looked for (/tmp may hold someone's .git); as the global config it reads as empty.
    let nowhere = std::env::current_exe().map_err(|e| e.to_string())?.join("no-such-path");
    // A remote with only a push URL has nothing to fetch from (get-url would answer with its name).
    Ok(names.lines().filter(|n| !n.is_empty() && crate::git(path, &["config", "--get-all", &format!("remote.{n}.url")]).is_ok()).map(|name| {
        let health = match crate::git(path, &["remote", "get-url", "--", name]) {
            Err(e) => RemoteHealth::Unreachable(e),
            Ok(url) if network_share(url.trim()) => RemoteHealth::Unreachable(format!(
                "{} is on a network share; not checked, as opening it logs in to that computer with your account", url.trim())),
            Ok(url) => {
                let url = from_repo(url.trim(), path);
                let mut cmd = quiet("git");
                cmd.current_dir(std::env::temp_dir()).args(["ls-remote", "--heads", "--", &url]).env("GIT_DIR", &nowhere);
                // The settings go in as `git -c` would (GIT_CONFIG_COUNT takes any key, '=' and all), so system and
                // global config are not read again.
                cmd.env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", &nowhere).env("GIT_CONFIG_COUNT", own.len().to_string());
                for v in ["GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_CONFIG_PARAMETERS"] { cmd.env_remove(v); }
                for (i, (k, v)) in own.iter().enumerate() {
                    cmd.env(format!("GIT_CONFIG_KEY_{i}"), k);
                    // A key without `=` means true, as in a config file.
                    cmd.env(format!("GIT_CONFIG_VALUE_{i}"), v.as_deref().unwrap_or("true"));
                }
                // No prompt from git, its askpass helper or Git Credential Manager; English messages for `classify`.
                cmd.env("GIT_TERMINAL_PROMPT", "0").env("GCM_INTERACTIVE", "never").env("GIT_ASKPASS", "").env("LC_ALL", "C");
                match run(&mut cmd, REMOTE_SECS) {
                    Ok((true, _, _)) => RemoteHealth::Ok,
                    Ok((false, _, err)) => match classify(&err) {
                        RemoteHealth::NotFound(m) if root_missing(&url) => RemoteHealth::Unreachable(m),
                        // Without the repo's own account settings a private repo looks deleted.
                        RemoteHealth::NotFound(m) if repo_login => RemoteHealth::AuthFailed(format!("checked without this repo's own login settings: {m}")),
                        h => h,
                    },
                    Err(e) => RemoteHealth::Unreachable(e),
                }
            }
        };
        (name.to_string(), health)
    }).collect())
}

/// A remote path on a drive or network share that is not there (an unplugged disk, a NAS that is off), where git
/// reports "does not appear to be a git repository" as for a deleted one. Linux keeps a mount point as an empty
/// folder, so a missing mount looks like a deleted repo there.
fn root_missing(url: &str) -> bool {
    // file:///X:/… names drive X: on Windows.
    let path = url.strip_prefix("file:///").filter(|r| r.as_bytes().get(1) == Some(&b':')).or_else(|| url.strip_prefix("file://")).unwrap_or(url);
    let root: std::path::PathBuf = Path::new(path).components()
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
    /// The check runs in child processes with a global config of their own: an HTTP login prompt makes Git
    /// Credential Manager (Git for Windows' system helper) write to the global config.
    #[test]
    fn a_repos_own_config_starts_no_program() {
        const MARKERS: [&str; 9] = ["ran-ext", "ran-uploadpack", "ran-ssh", "ran-proxy", "ran-helper", "ran-forged", "ran-alias", "ran-vcs", "ran-spaced"];
        if let Some(d) = std::env::var_os("LOOSE_ENDS_HOSTILE") {
            let d = std::path::PathBuf::from(d);
            let h = check_remotes(&d.join("repo")).unwrap();
            for ran in MARKERS { assert!(!d.join(ran).exists(), "{ran}: {h:?}"); }
            let get = |n: &str| &h.iter().find(|r| r.0 == n).unwrap().1;
            assert_eq!((get("l"), get("r")), (&RemoteHealth::Ok, &RemoteHealth::Ok), "local remotes, also a relative one");
            assert_ne!(get("i"), &RemoteHealth::Ok, "insteadOf applied twice: {h:?}");
            assert!(d.join("user-ran").exists(), "the user's own helper, from an includeIf section, still runs: {h:?}");
            return;
        }
        let d = std::env::temp_dir().join(format!("loose-ends-remotes-hostile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let (repo, ok) = (d.join("repo"), d.join("ok.git"));
        sh(&d, &["init", "-q", "--bare", ok.to_str().unwrap()]);
        sh(&d, &["init", "-q", repo.to_str().unwrap()]);
        // Programs run outside the repo now, so each leaves its folder at a full path.
        let at = |name: &str| d.join(name).to_string_lossy().replace('\\', "/");
        // An HTTP server that asks every request for a login, so git asks the credential helpers.
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let http = server.local_addr().unwrap();
        std::thread::spawn(move || for s in server.incoming().take(64).flatten() {
            use std::io::{Read, Write};
            let mut s = s;
            let _ = s.read(&mut [0; 4096]);
            let _ = s.write_all(b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"x\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        });
        // git runs a gitProxy without a shell (Git for Windows reads the #! line itself).
        let proxy = d.join("proxy.sh");
        std::fs::write(&proxy, format!("#!/bin/sh\nmkdir '{}'\n", at("ran-proxy"))).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&proxy, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        // Each makes its folder if git runs it; `#` ends the arguments git appends.
        // Through a shell, so plain mkdir: a `git init` there would also follow the GIT_DIR the check sets.
        let run = |name: &str| format!("mkdir '{}' #", at(name));
        let spaced = format!("credential.http://a b@{http}.helper");
        let settings = [
            ("protocol.ext.allow", "always".to_string()), ("remote.e.url", format!("ext::git init -q {}", at("ran-ext"))),
            ("remote.l.url", ok.to_string_lossy().into_owned()), ("remote.l.uploadpack", run("ran-uploadpack")),
            ("remote.r.url", "../ok.git".to_string()),
            ("remote.s.url", "ssh://nonexistent.invalid/x.git".to_string()), ("core.sshCommand", run("ran-ssh")),
            ("remote.g.url", "git://127.0.0.1:1/x".to_string()), ("core.gitProxy", proxy.to_string_lossy().into_owned()),
            ("remote.h.url", format!("http://{http}/x.git")), ("credential.helper", format!("!{}", run("ran-helper"))),
            // A remote helper git cannot find falls back to an alias of that name.
            ("remote.t.url", "zz::x".to_string()), ("alias.remote-zz", format!("!{}", run("ran-alias"))),
            ("remote.v.url", format!("http://{http}/v.git")), ("remote.v.vcs", "yy".to_string()), ("alias.remote-yy", format!("!{}", run("ran-vcs"))),
            // A space in the URL cut the key short when it was read by words.
            ("remote.w.url", format!("http://a%20b@{http}/w.git")), (spaced.as_str(), format!("!{}", run("ran-spaced"))),
        ];
        for (k, v) in &settings { sh(&repo, &["config", k, v]); }
        // A value with a newline must not pass for a helper from the user's own (global) config.
        sh(&repo, &["config", "--add", "credential.helper", &format!("x\nglobal\tcredential.helper !{}", run("ran-forged"))]);
        // The user's own setting for this folder, as one keeps a per-repo login in the global config.
        let (global, work) = (d.join("global.gitconfig"), d.join("work.gitconfig"));
        std::fs::write(&work, format!("[credential]\n\thelper = \"!{}\"\n", run("user-ran"))).unwrap();
        // The user allows ext:: for their own use; a URL from the repo still must not get it.
        // By the folder's own name: a temp path may be spelled short (RUNNER~1) in one place and long in another.
        // Two insteadOf rules in a chain: git rewrites once, so remote i goes to second.invalid, never on to ok.git.
        std::fs::write(&global, format!("[includeIf \"gitdir/i:**/{}/repo/\"]\n\tpath = {}\n[protocol \"ext\"]\n\tallow = always\n\
            [url \"https://second.invalid/\"]\n\tinsteadOf = first:\n[url \"{}\"]\n\tinsteadOf = https://second.invalid/\n",
            d.file_name().unwrap().to_string_lossy(), work.to_string_lossy().replace('\\', "/"), ok.to_string_lossy().replace('\\', "/"))).unwrap();
        sh(&repo, &["config", "remote.i.url", "first:"]);
        // Again with GIT_SSH set (plink users), which git ranks below a core.sshCommand.
        for ssh in [None, Some("ssh")] {
            let _ = std::fs::remove_dir_all(d.join("user-ran"));
            let mut c = Command::new(std::env::current_exe().unwrap());
            c.args(["--exact", "remotes::tests::a_repos_own_config_starts_no_program"])
                .env("LOOSE_ENDS_HOSTILE", &d).env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", &global);
            if let Some(s) = ssh { c.env("GIT_SSH", s); }
            let o = c.output().unwrap();
            let out = String::from_utf8_lossy(&o.stdout);
            assert!(o.status.success() && out.contains("1 passed"), "GIT_SSH {ssh:?}: {out}");
        }
        let _ = std::fs::remove_dir_all(&d);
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
        sh(&d, &["remote", "add", "url", &format!("file:///{free}:/backup/repo.git")]);
        let h = check_remotes(&d).unwrap();
        assert!(matches!(h[..], [(_, RemoteHealth::Unreachable(_)), (_, RemoteHealth::Unreachable(_))]), "{h:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A relative scan root (the CLI's `.`), `~/` URLs, push-only remotes, network shares and per-repo logins.
    #[test]
    fn urls_are_read_as_git_reads_them() {
        let abs = std::path::absolute("x").unwrap();
        assert_eq!(from_repo("../ok.git", Path::new("x")), abs.join("../ok.git").display().to_string());
        assert_eq!(from_repo("~/ok.git", Path::new("x")), "~/ok.git");
        assert_eq!(from_repo("git@host:x.git", Path::new("x")), "git@host:x.git");
        for share in [r"\\host\share\x.git", "//host/x", "file://host/x", "file:////host/x", "file://localhost//host/x", r"\\?\UNC\host\x", "file:///%2F%2Fhost/x", "file:///%5c%5chost/x"] {
            assert_eq!(network_share(share), cfg!(windows), "{share}");
        }
        for local in ["file:///C:/x", "file://localhost/C:/x", r"C:\x", "../x.git", "https://host/x", "git@host:x"] {
            assert!(!network_share(local), "{local}");
        }

        let d = std::env::temp_dir().join(format!("loose-ends-remotes-urls-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        sh(&std::env::temp_dir(), &["init", "-q", d.to_str().unwrap()]);
        sh(&d, &["config", "remote.p.pushurl", "../ok.git"]);
        sh(&d, &["remote", "add", "gone", "../no-such.git"]);
        let h = check_remotes(&d).unwrap();
        assert!(matches!(&h[..], [(n, RemoteHealth::NotFound(_))] if n == "gone"), "push-only remote left out: {h:?}");
        // An account chosen in the repo's own config, which the check leaves out: "not found" may just mean "not yours".
        sh(&d, &["config", "credential.username", "work-account"]);
        let h = check_remotes(&d).unwrap();
        assert!(matches!(&h[..], [(_, RemoteHealth::AuthFailed(m))] if m.contains("own login settings")), "{h:?}");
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
