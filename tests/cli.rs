use std::path::Path;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git").arg("-C").arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"])
        .args(args).output().unwrap().status.success();
    assert!(ok, "git {args:?}");
}

/// `--stale DAYS` takes the folder's own threshold from the settings file; `--no-config` skips the file.
#[test]
fn stale_uses_per_folder_thresholds() {
    let d = std::env::temp_dir().join(format!("loose-ends-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    let (work, repo) = (d.join("work"), d.join("work").join("a"));
    std::fs::create_dir_all(&repo).unwrap();
    git(&d, &["init", "-q", "--bare", "remote.git"]);
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("a.txt"), "x").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    git(&repo, &["remote", "add", "origin", &d.join("remote.git").to_string_lossy()]);
    git(&repo, &["push", "-q", "origin", "main"]);
    // The settings file lives in a temp folder, never the user's real one.
    let cfg = d.join("cfg");
    loose_ends::Config { stale_overrides: vec![(work.display().to_string(), 3650)], ..Default::default() }
        .save_to(&cfg.join("loose-ends").join("config.ron")).unwrap();

    let run = |extra: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_loose-ends-cli")).args(["--stale", "0"]).args(extra).arg(&work)
            .env("APPDATA", &cfg).env("XDG_CONFIG_HOME", &cfg).output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    // Committed today: stale after 0 days, but not after the folder's 3650.
    assert!(run(&["--no-config"]).contains("\n1 repos,"));
    assert!(run(&[]).contains("\n0 repos,"));
    let _ = std::fs::remove_dir_all(&d);
}

/// `--backup` packs only the repos the filters leave, like the table would list them.
#[test]
fn backup_takes_only_the_filtered_repos() {
    let d = std::env::temp_dir().join(format!("loose-ends-cli-backup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    let work = d.join("work");
    git(&std::env::temp_dir(), &["init", "-q", "--bare", &d.join("remote.git").to_string_lossy()]);
    for name in ["pushed", "local"] {
        let repo = work.join(name);
        std::fs::create_dir_all(&repo).unwrap();
        for (f, text) in [(".gitignore", ".env\n"), (".env", "S=1"), ("a.txt", "x")] { std::fs::write(repo.join(f), text).unwrap(); }
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "init"]);
    }
    // "local" has no remote, so it is unfinished; "pushed" is not.
    git(&work.join("pushed"), &["remote", "add", "origin", &d.join("remote.git").to_string_lossy()]);
    git(&work.join("pushed"), &["push", "-q", "origin", "main"]);
    let out = Command::new(env!("CARGO_BIN_EXE_loose-ends-cli")).args(["--no-config", "--unfinished", "--backup"]).arg(d.join("out")).arg(&work).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("Backed up 1 file(s)"), "{text}{}", String::from_utf8_lossy(&out.stderr));
    let _ = std::fs::remove_dir_all(&d);
}
