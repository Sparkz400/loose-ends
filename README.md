# loose-ends

Find the loose ends across all your git repos: uncommitted changes, commits that were never pushed, forgotten stashes, and the gigabytes of build output (`target/`, `node_modules/`, Unity `Library/`, …) sitting in projects you haven't touched in months.

![loose-ends showing six repos with their state and reclaimable build output](docs/screenshot.png)

For Windows and Linux. One window app, one command-line tool, no installer.

## What it shows

For every repo below the folders you choose:

- branch, changed and untracked files, commits not on any remote, stashes, and whether the branch is behind
- how much space its build output takes, and what rebuilding it costs
- linked **worktrees** grouped under their repo, with shared stashes and unpushed commits counted once
- on request, outdated **Cargo**, **npm** and **.NET** dependencies

## What it can do

- **Clean**: move chosen build folders to the trash (never a permanent delete). One repo at a time, or **Clean all stale** for repos with nothing unfinished and no commit for N days.
- **Push**: push branches that are ahead, after a preview. Plain `git push`, never forced. Branches that diverged or whose upstream was deleted are skipped. Branches that don't exist on the remote yet start unticked.
- **Weekly reminder**: on Windows, a Task Scheduler task opens the window on Mondays if build output exceeds a threshold. On Linux the window shows a crontab line to add.

![Push dialog listing a new branch, unticked by default](docs/push-dialog.png)

## How cleaning stays safe

A folder is offered only when **both** are true:

1. git reports it as an ignored directory, so a committed `bin/` or `build/` is never touched, and
2. its name is on a build-output list (`target`, `node_modules`, `Library`, `Temp`, `obj`, `bin`, `.venv`, `venv`, `__pycache__`, `dist`, `build`, `.gradle`, `.next`, `.pytest_cache`).

Additional guards:

- Ignored files that aren't build output, such as `.env`, keys and local databases, are never offered.
- Repos with changed or untracked files can't be cleaned.
- Right before anything moves, git is asked again: the folder must still be ignored and the repo still clean. Nothing from the cache or the screen is trusted.
- Inside a folder git ignores as a whole, only `target`, `node_modules`, `__pycache__` and `.venv` are taken. Nested repos are skipped.
- Symlinks and junctions are not followed when sizing (pnpm-style `node_modules`).
- On Windows, a folder too big for the Recycle Bin is refused and reported, not deleted. This is the behaviour of the `trash` crate, not something tested here with a real oversized folder.

loose-ends never fetches, and it doesn't take git's index lock, so it doesn't interfere with an open IDE. Each git call has a time limit: a repo that takes longer than 30 s (for example huge Git LFS files with a stale index) shows as an error row instead of stalling the scan.

## Install

Download the archive for your system from the [releases](../../releases), unpack it, and run `loose-ends` (window) or `loose-ends-cli` (table).

Or build it yourself with a current stable Rust. On Linux, install the windowing libraries first:

```sh
sudo apt-get install libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libxkbcommon-dev libssl-dev
cargo build --release
```

## Usage

```sh
loose-ends                      # window; remembers its folders, shows the last results instantly, refreshes in the background
loose-ends ~/code ~/work        # window on these folders

loose-ends-cli ~/code           # table
loose-ends-cli --unfinished     # only repos with work that exists only here
loose-ends-cli --stale 60       # only repos with nothing unfinished and no commit for 60 days
loose-ends-cli --outdated       # also check dependencies (slow, needs the network)
```

Separate several folders in the window with `;` on Windows and `:` on Linux.

## Known limits

- **Repos inside repos:** repos nested inside another repo's folder (other than worktrees and submodules) are not found.
- **Dependency checks:** only manifests at the repo root are checked. The .NET check runs a restore, which writes to `obj/`.
- **Linux reminder:** the reminder is a crontab line you add yourself. Cron needs `DISPLAY` to open a window.
- **No macOS support.**

## License

MIT, see [LICENSE](LICENSE).
