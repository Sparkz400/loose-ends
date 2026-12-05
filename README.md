<img src="https://raw.githubusercontent.com/Sparkz400/loose-ends/main/assets/icon.png" alt="loose-ends icon: a loose thread with frayed ends" width="96" align="right">

# loose-ends

[![CI](https://github.com/Sparkz400/loose-ends/actions/workflows/ci.yml/badge.svg)](https://github.com/Sparkz400/loose-ends/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Sparkz400/loose-ends)](https://github.com/Sparkz400/loose-ends/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/Sparkz400/loose-ends/blob/main/LICENSE)

Find the loose ends across all your git repos: uncommitted changes, commits that were never pushed, forgotten stashes, and the gigabytes of build output (`target/`, `node_modules/`, Unity `Library/`, …) sitting in projects you haven't touched in months.

![loose-ends on nine demo repos: search, selecting rows, a deleted remote, the stash viewer, the backup dialog, sorting and the disk overview](https://raw.githubusercontent.com/Sparkz400/loose-ends/main/docs/demo.gif)

For Windows and Linux. One window app, one command-line tool, no installer.

## What it shows

For every repo below the folders you choose:

- branch, changed and untracked files, commits not on any remote, stashes, and whether the branch is behind
- how much space its build output takes, and what rebuilding it costs
- linked **worktrees** grouped under their repo, with shared stashes and unpushed commits counted once, and the group's total build output on the repo's row
- **files that exist only on this disk**: ignored files that aren't build output (`.env`, local databases, notes). git doesn't back them up, so they're the real loss if the disk dies
- **duplicate clones**: repos cloned from the same remote (https, ssh and `git@host:` spellings count as the same)
- on request, outdated **Cargo**, **npm** and **.NET** dependencies, in the repo and up to 4 folder levels below it

## What it can do

- **Clean**: move chosen build folders to the trash (never a permanent delete). One repo at a time, or **Clean all stale** for repos with nothing unfinished and no commit for N days.
- **Push**: push branches that are ahead, after a preview. Plain `git push`, never forced. Branches that diverged or whose upstream was deleted are skipped. Branches that don't exist on the remote yet start unticked.
- **Find and sort**: a search box (Ctrl+F) filters by repo name, path, branch or state. Click a column header to sort by it, and again to reverse. Tick rows to run **Clean…**, **Fetch** or **Check dependencies** on all of them at once.
- **Check remotes**: `git ls-remote` against every remote of every repo (toolbar, a row's **Check remote**, or `loose-ends-cli --check-remotes`), never asking for a password. A remote that no longer exists counts as unfinished and blocks Archive, since commits that look pushed to it may be gone. **Only remote problems** lists the repos affected. It uses the network, so it runs only when you ask.
- **Disk overview** (**Overview…**): which repo groups hold the build output and the files that exist only here, and a chart of how the totals changed over past scans.
- **Archive**: for a repo whose work is all on a remote (no changes, untracked files, stashes, unpushed commits, linked worktrees, or a remote that Check remotes found deleted), pack it into `<name>-<date>.tar.gz` in an archive folder, then move the repo folder to the trash. The archive holds the git history and every file except build output, including ignored files like `.env`. Before anything moves, the archive is read back and must contain every tracked file and the history.
- **Restore**: unpack an archive back to where the repo was, or to a folder you pick. The archive is checked first: every entry must sit inside its one repo folder, and the target folder must not exist yet.
- **Tidy branches and worktrees**: delete local branches already merged into the default branch (`git branch -d`, which refuses anything unmerged), and remove merged worktrees that have no changes. The worktree folder goes to the trash, then `git worktree prune` runs. Branches whose remote branch was deleted but that still have unmerged commits are listed and kept.
- **Stashes**: list a repo's stashes, read each one as a patch (untracked files included), apply one into a working tree without changes or untracked files (the stash is kept, conflicts are named, and a file git ignores is never overwritten), or drop one. Before a drop, the whole patch is saved in a `stashes` folder inside the archive folder, as `<repo>-stash-<date>-<n>.patch` (plus `.staged.patch` when the staged changes differ), with the `git stash store` command that brings the stash back until git's garbage collection removes it. A drop is refused when `stash@{n}` is no longer the stash you picked. All worktrees of a repo share its stashes; Apply on a linked worktree writes into the main worktree (for a worktree of a bare repo, into itself).
- **Fetch**: per repo or for all, `git fetch --all --prune`, so "behind" and "not pushed" match the remotes. Scans themselves never touch the network.
- **Repair slow status**: a repo whose status times out (often large Git LFS files with outdated index entries) can let git re-check its files once and save the result, so later scans are fast.
- **Weekly reminder**: on Windows, a Task Scheduler task opens the window on Mondays if build output exceeds a threshold. On Linux the window shows a crontab line to add.

![Push dialog listing a new branch, unticked by default](https://raw.githubusercontent.com/Sparkz400/loose-ends/main/docs/push-dialog.png)

## How cleaning stays safe

A folder is offered only when **both** are true:

1. git reports it as an ignored directory, so a committed `bin/` or `build/` is never touched, and
2. its name is on a build-output list (`target`, `node_modules`, `Library`, `Temp`, `obj`, `bin`, `.venv`, `venv`, `__pycache__`, `dist`, `build`, `.gradle`, `.next`, `.pytest_cache`) or is an extra name you added in [Settings](#settings).

Additional guards:

- Ignored files that aren't build output, such as `.env`, keys and local databases, are never offered.
- Repos with changed or untracked files can't be cleaned.
- Right before anything moves, git is asked again: the folder must still be ignored and the repo still clean. Nothing from the cache or the screen is trusted.
- Inside a folder git ignores as a whole, only `target`, `node_modules`, `__pycache__` and `.venv` are taken. Nested repos are skipped.
- A build-named folder that is a repo or worktree, or holds one up to two folders down (a clone in an ignored `build/`, `pip install -e` clones in `.venv/src/`), is never offered, and archives and backups keep it: its commits may exist nowhere else.
- Symlinks and junctions are not followed when sizing (pnpm-style `node_modules`).
- On Windows, a folder too big for the Recycle Bin is refused and reported, not deleted. This is the behaviour of the `trash` crate, not something tested here with a real oversized folder.

loose-ends never fetches, and it doesn't take git's index lock, so it doesn't interfere with an open IDE. It switches off `core.fsmonitor` on every git call, so a repo's own config can't make a scan start a file watcher (a clean filter it names can still run when git reads a changed file). Each git call has a time limit: a repo that takes longer than 30 s (for example huge Git LFS files with a stale index) shows as an error row instead of stalling the scan. Rows appear as each repo is read, and a row can be acted on as soon as it is fresh; rows still waiting show the previous scan's results. A rescan keeps the row of a repo whose files and git state did not change, instead of running `git status` again, and reads history, remotes and unpushed commits with gitoxide instead of git processes. Only the sizes of its build output are read again.

## Install

Download the archive for your system from the [releases](https://github.com/Sparkz400/loose-ends/releases), unpack it, and run `loose-ends` (window) or `loose-ends-cli` (table).

On Linux, to start it from the app menu and see its icon in the dock (Wayland takes both from a `.desktop` file), run this in the unpacked folder:

```sh
mkdir -p ~/.local/bin ~/.local/share/applications ~/.local/share/icons/hicolor/256x256/apps
cp loose-ends loose-ends-cli ~/.local/bin/
cp loose-ends.desktop ~/.local/share/applications/
cp loose-ends.png ~/.local/share/icons/hicolor/256x256/apps/
```

The menu entry starts `loose-ends` from your `PATH`, so `~/.local/bin` must be on it (it is on most distributions).

To build from a clone instead, use a current stable Rust and run `cargo build --release`. On Linux, install the windowing libraries first:

```sh
sudo apt-get install libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libxkbcommon-dev libssl-dev
```

## Usage

```sh
loose-ends                      # window; remembers its folders, shows the last results instantly, refreshes in the background
loose-ends ~/code ~/work        # window on these folders

loose-ends-cli ~/code           # table
loose-ends-cli --unfinished     # only repos with work that exists only here
loose-ends-cli --stale 60       # only repos with nothing unfinished and no commit for 60 days
loose-ends-cli --duplicates     # only repos cloned from the same remote as another, with where
loose-ends-cli --local          # list files that exist only on this disk (.env, local databases)
loose-ends-cli --stashes        # list each repo's stashes with date and message
loose-ends-cli --check-remotes  # also ask every remote whether it still exists (needs the network)
loose-ends-cli --outdated       # also check dependencies (slow, needs the network; see below)
loose-ends-cli --backup ~/backups ~/code   # back up the files that exist only on this disk (see below)
loose-ends-cli --unfinished --backup ~/backups ~/code   # the same, for the unfinished repos only
```

Separate several folders in the window with `;` on Windows and `:` on Linux.

### Settings

**Settings…** in the window edits three lists. The window and `loose-ends-cli` both use them:

- **Ignored folders** are never scanned. A full path skips that folder and everything below it. A plain name such as `vendor` skips every folder with that name.
- **Extra build-folder names** count as build output on top of the built-in list, for example `out`. Like the built-in names, such a folder is offered for cleaning only when git ignores it as a whole, and archives leave it out. Unlike them, it doesn't stop the search for repos. Names that usually hold source code (`src`, `lib`, `docs`, `include`, `app`) are allowed, with a warning.
- **Stale thresholds per folder**: repos below a folder count as stale after that many days (1 to 3650), instead of the window's "Stale after" setting or the CLI's `--stale DAYS`. The longest matching path wins.

They are stored in `%APPDATA%\loose-ends\config.ron` on Windows, and in `$XDG_CONFIG_HOME/loose-ends/config.ron` (usually `~/.config/loose-ends/config.ron`) on Linux. You can also edit the file by hand. In RON a backslash must be doubled, so write Windows paths with forward slashes:

```ron
(
    ignore: [
        "vendor",
        "C:/Users/me/old-projects",
    ],
    extra_junk: [
        "out",
    ],
    stale_overrides: [
        ("C:/Users/me/work", 7),
        ("C:/Users/me/work/archive", 365),
    ],
)
```

If the file can't be read or has an invalid entry, both tools use the defaults and say why. Saving from the window then replaces the file. `loose-ends-cli --no-config` ignores the file.

### Dependency checks run project tooling

Checking dependencies runs `cargo update --dry-run`, `npm outdated` and `dotnet list package --outdated` inside the repo.
- The .NET check restores packages and evaluates the project files, which can run build logic from the repo.
- Cargo and npm read the repo's own configuration. Cargo is pinned to the `stable` toolchain, so a repo's `rust-toolchain.toml` is ignored.

Only check repos you trust. In the window it runs one repo at a time, when you click **Check**.

### Backing up files that exist only here

**Back up local files…** (toolbar, or a row's **More** menu) and `loose-ends-cli --backup DIR` pack the **Only here** files of the chosen repos into `DIR/loose-ends-backup-YYYY-MM-DD-HHMM.tar.gz`. The default folder is `~/loose-ends-backups`, and the time in the name is UTC. The CLI backs up every scanned repo, or with `--unfinished`, `--stale` or `--duplicates` the repos those leave.
- Inside the archive, each repo is a folder with its folder name. Repos that share a name get their parent folders too, such as `work/app/` and `old/app/`.
- Each repo is read fresh. Build output inside an included folder (`local/tool/node_modules`, also inside a worktree or clone there) is left out. The archive is read back, and it is deleted if an entry is missing or one nobody expected is in it.
- An existing backup is never overwritten. The backup folder must not be inside a git repo, where the archive could be committed.
- These are left out and reported, not dropped silently: names tar would misread (leading `-` or `@`, wildcard characters, and on Windows non-ASCII), links (symlinks and junctions, which Windows' `tar` would follow out of the repo), sockets, and repos that cannot be told apart in the archive (the same folders on two drives). An included file or folder holding something that cannot be read (another user's files, such as a Docker volume) is left out as a whole, so the other repos are still backed up.
- **The archive holds secrets** such as `.env` files and keys, unencrypted. Keep it on an encrypted or offline drive. On Linux it is readable only by you (`0600`).

A weekly backup can run on Mondays at 10:05 and covers every repo below the scanned folders. On Windows, a Task Scheduler task `loose-ends-backup` runs `loose-ends --backup DIR FOLDERS…`, which opens no window. On Linux the dialog shows a crontab line. Problems of the weekly run, a settings file it could not use among them, go to `last-backup-error.txt` in the backup folder.

## Known limits

- **Very deep folders:** the repo search stops 64 folder levels below a scan folder.
- **Repos inside repos:** repos nested inside another repo's folder (other than worktrees and submodules) are not found.
- **Dependency checks:** projects deeper than 4 folder levels are not found. npm workspaces may be reported once per package. The .NET check runs a restore, which writes to `obj/`.
- **Archive:** a repo folder too big for the Recycle Bin is not moved. The archive stays, and the message says to Clean the repo first.
- **Linux reminder:** the reminder is a crontab line you add yourself. Cron needs `DISPLAY` to open a window.
- **Backup on Windows:** Windows' own `tar` reads paths in the system code page. Repos whose folder path has non-ASCII letters are skipped. So is an included file or folder holding a name with letters that code page has no stand-in for, such as `会议.md`. Both are reported.
- **Backup of nested repos:** inside a worktree or clone in an ignored folder, only `target`, `node_modules`, `__pycache__` and `.venv` count as build output.
- **Clones deep inside build folders:** a repo more than two folders below a build-named folder (`target/a/b/clone`) is not seen, so that folder counts as build output.
- **Faster rescans:** a change is seen through modified times and sizes. An edit that keeps both (within the clock's resolution on FAT drives, or a file still held open on NTFS) shows once anything else in the repo changes. A repo with folders more than 64 levels deep is read by git on every scan.
- **Check remotes:** Archive goes by the last check, so a remote deleted since then is not noticed until you check again. On Linux a remote on a drive that is not mounted looks deleted. The check uses only your own git settings (system, global, and `includeIf` sections that match the repo); from a repo's own `.git/config` it takes nothing but the remote URLs, so no program named there runs. A repo set up with its own ssh key or login in `.git/config` may therefore show a login failure; set it from your global config with an `includeIf` section instead. On Windows, remotes on a network share (`\\server\share`) are not checked: opening one logs in to that computer with your account. Fetch and Push run plain git in the repo, so like git itself they follow the repo's own config: use them on repos you trust.
- **Window icon on Linux:** under Wayland the dock shows a generic icon until the `.desktop` file is installed (see [Install](#install)).
- **No macOS support.**

## Contributing

Issues and pull requests are welcome; see [CONTRIBUTING.md](https://github.com/Sparkz400/loose-ends/blob/main/CONTRIBUTING.md). Report security problems privately as described in [SECURITY.md](https://github.com/Sparkz400/loose-ends/blob/main/SECURITY.md). Changes are listed in the [CHANGELOG](https://github.com/Sparkz400/loose-ends/blob/main/CHANGELOG.md).

## License

MIT, see [LICENSE](https://github.com/Sparkz400/loose-ends/blob/main/LICENSE).
