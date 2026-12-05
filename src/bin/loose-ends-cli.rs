use loose_ends::{Repo, fmt_bytes, group_key, outdated, scan};
use std::path::PathBuf;

const USAGE: &str = "loose-ends-cli: unfinished git work and reclaimable build junk across your repos

  loose-ends-cli [--unfinished] [--stale DAYS] [--duplicates] [--no-config] [--check-remotes]
                 [--local] [--stashes] [--outdated] [--backup DIR] [PATHS...]   (default path: current folder)

  --unfinished   only repos with changes, untracked files, unpushed commits, stashes,
                 or a remote --check-remotes found deleted
  --stale DAYS   only repos with nothing unfinished and no commit for DAYS days
                 (or the folder's own threshold from the settings)
  --no-config    ignore the settings file (%APPDATA%\\loose-ends\\config.ron on Windows,
                 $XDG_CONFIG_HOME/loose-ends/config.ron, usually ~/.config/..., on Linux),
                 which the window's Settings… edits
  --duplicates   only repos cloned from the same remote as another repo, with where
  --check-remotes
                 ask every remote whether it still exists (git ls-remote), so a repo whose
                 remote was deleted or moved stops looking pushed. Needs the network.
  --local        list ignored files that are not build output (.env, local databases):
                 git doesn't back them up, so they exist only on this disk
  --stashes      list each repo's stashes (index, date, message)
  --outdated     also check Cargo, npm and .NET projects in each repo and its subfolders.
                 Slow and needs the network. The .NET check evaluates project files, which
                 can run build logic from the repo: only use it on folders of repos you trust.
  --backup DIR   pack the files that exist only on this disk (see --local), without build output,
                 into DIR/loose-ends-backup-<date>.tar.gz, instead of printing the table. Takes the
                 repos --unfinished, --stale and --duplicates leave. It holds secrets: store it safely.

The window version is `loose-ends`. This tool only reads (--backup only writes its archive); cleaning, pushing and archiving happen in the window.";

fn main() {
    let (mut unfinished, mut stale, mut deps, mut dupes, mut local, mut roots) = (false, None::<i64>, false, false, false, Vec::new());
    let (mut backup, mut no_config, mut show_stashes, mut check_remotes) = (None::<PathBuf>, false, false, false);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--unfinished" => unfinished = true,
            "--outdated" => deps = true,
            "--duplicates" => dupes = true,
            "--local" => local = true,
            "--backup" => match args.next() {
                Some(d) => backup = Some(d.into()),
                None => exit_usage("--backup needs a folder"),
            },
            "--no-config" => no_config = true,
            "--stashes" => show_stashes = true,
            "--check-remotes" => check_remotes = true,
            "--stale" => match args.next().and_then(|d| d.parse().ok()) {
                Some(d) => stale = Some(d),
                None => exit_usage("--stale needs a number of days"),
            },
            "-h" | "--help" => exit_usage(""),
            s if s.starts_with('-') => exit_usage(&format!("unknown option {s}")),
            _ => roots.push(PathBuf::from(a)),
        }
    }
    if roots.is_empty() {
        roots.push(".".into());
    }

    if !no_config {
        let (cfg, err) = loose_ends::Config::load();
        if let Some(e) = err { eprintln!("{e}"); }
        loose_ends::set_config(cfg);
    }

    let mut repos = scan(&roots);

    // Before filtering, so --unfinished includes repos whose remote is gone.
    if check_remotes { loose_ends::check_all_remotes(&mut repos) }

    repos.retain(|r| (!unfinished || r.unfinished()) && stale.is_none_or(|d| r.stale(loose_ends::config().stale_days_for(&r.path, d))) && (!dupes || !r.clones.is_empty()));
    // Backup after the filters, which choose the repos.
    if let Some(dir) = backup {
        let paths: Vec<PathBuf> = repos.iter().map(|r| r.path.clone()).collect();
        match loose_ends::backup_local_files(&paths, &dir) {
            Ok(b) => { println!("{}\n{}", b.summary(), loose_ends::BACKUP_WARNING); return; }
            Err(e) => { eprintln!("backup failed: {e}"); std::process::exit(1); }
        }
    }
    repos.sort_by(|a, b| group_key(a).cmp(&group_key(b)));
    println!("{:<30} {:<20} {:<40} {:>10} {:>11}", "REPO", "BRANCH", "STATE", "JUNK", "LAST COMMIT");
    for r in &repos {
        let name = if r.main_repo.is_some() { format!("  └ {}", r.name()) } else { r.name() };
        println!("{:<30} {:<20} {:<40} {:>10} {:>11}", name, r.branch, r.state(), fmt_bytes(r.junk_bytes()), r.idle_text());
        if dupes {
            for c in &r.clones { println!("    also cloned at {}", c.display()); }
        }
        if local {
            for f in &r.local_files {
                println!("    only here: {}  {}", f.path.strip_prefix(&r.path).unwrap_or(&f.path).display(), fmt_bytes(f.size));
            }
        }
        if r.stashes > 0 && show_stashes {
            match loose_ends::stashes(&r.path) {
                Ok(list) => for s in list { println!("    stash@{{{}}}  {}  {}  ({} file(s))", s.index, s.date(), s.message, s.files) },
                Err(e) => println!("    stashes: could not list: {e}"),
            }
        }

        for (name, h) in &r.remote_health {
            if let Some((what, msg)) = h.problem() { println!("    remote {name} {what}: {}", msg.lines().next().unwrap_or("")); }
        }

        if deps {
            for (eco, res) in outdated(&r.path) {
                println!("    {eco}: {}", res.unwrap_or_else(|e| format!("could not check: {e}")));
            }
        }
    }
    let total: u64 = repos.iter().map(Repo::junk_bytes).sum();
    println!("\n{} repos, {} reclaimable", repos.len(), fmt_bytes(total));
}

fn exit_usage(err: &str) -> ! {
    if err.is_empty() {
        println!("{USAGE}");
        std::process::exit(0);
    }
    eprintln!("{err}\n\n{USAGE}");
    std::process::exit(2);
}
