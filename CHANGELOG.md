# Changelog

All notable changes are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.6.0] - 2026-12-05

### Added
- The Linux release ships `loose-ends.desktop` and the icon, so the app can be started from the menu and shows its own icon in the dock under Wayland (see Install in the README).

### Fixed
- The weekly reminder never opened the window when a scan folder ended in a backslash, such as a drive root (`D:\`): Windows handed the program `D:"`.
- The window no longer stalls while a scan of many repos comes in; the rows are added once per frame instead of once per row.
- A backup on Linux of more than about 30,000 single ignored files no longer fails with "Argument list too long".

### Changed
- gitoxide (gix) 0.91.
- CI runs with a read-only token; only attaching binaries to a release, on tags, can write. Third-party actions are pinned to a commit. The tests that move folders to the real trash now run in CI too.
- The README no longer offers `cargo install`: the crate is not on crates.io. Build from a clone instead.

## [0.5.0] - 2026-11-28

### Added
- **Back up local files**: packs the **Only here** files of chosen repos (`.env`, local databases, notes) into one dated `.tar.gz`, without build output, and reads it back to check it. Optional weekly run (Task Scheduler on Windows, a crontab line on Linux). CLI: `--backup DIR`.
- **Settings**: folders to ignore, your own build-folder names, and a stale threshold per folder, stored in `config.ron`. CLI: `--no-config`.
- **Search, sorting and selection**: a search box (Ctrl+F), sorting by clicking a column header (click again to reverse), and checkboxes for running Clean, Fetch or Check dependencies on several repos at once.
- **Stash viewer**: list a repo's stashes, preview each one as a patch, apply one, or drop one after a patch backup is saved. CLI: `--stashes`.
- **Remote health**: **Check remotes** asks every remote whether it still exists (`git ls-remote`). A repo whose remote was deleted counts as unfinished and can't be archived. CLI: `--check-remotes`.
- **Disk overview**: which repos hold the build output, and how the total and the Only here size changed over time.
- An app icon for the window and the Windows executables.

### Changed
- Rescans are much faster: a repo whose files and git state haven't changed since the last scan keeps its row instead of running `git status` again. On 12 real repos a rescan went from about 33 s to about 3 s.
- History, remotes and unpushed commits are read in-process with gitoxide instead of three `git` processes per repo.
- A folder with a build-output name that holds a repo up to two levels down (a clone inside `build/`, an editable package in `.venv/src/`) is never treated as build output, so Clean leaves it alone and Archive and Backup keep it.

## [0.4.1] - 2026-11-28

### Fixed
- Tidy skipped a chosen worktree when its path was spelled differently from git's (for example a Windows 8.3 short name). Nothing wrong was removed; the worktree just stayed.

## [0.4.0] - 2026-11-28

### Added
- Rows appear as each repo is read, and can be acted on right away; one slow repo no longer holds back the list.
- A repo with worktrees shows the group's total build output.
- **Only here** column and `--local`: ignored files that aren't build output, which no remote backs up.
- **Fetch** per repo and **Fetch all** (`git fetch --all --prune`).
- **Tidy branches and worktrees**: merged branches (`git branch -d`) and merged, unchanged worktrees (folder to the trash, then `git worktree prune`), after a preview.
- **Restore** archived repos, with a check that the archive holds exactly one repo folder.
- **Repair slow status** for repos that time out.
- CI runs clippy with warnings as errors; Dependabot keeps dependencies current.

### Changed
- Clean no longer re-reads the whole repo after moving folders, saving about a second per repo.

### Fixed
- Release packaging in CI built no binaries.

## [0.3.0] - 2026-11-28 (not released separately)

### Added
- **Archive** a repo whose work is all on a remote: packed to `<name>-<date>.tar.gz` without build output, read back and checked, then the repo folder goes to the trash.
- **Duplicate clones**: repos cloned from the same remote are marked; `--duplicates` in the CLI, a filter in the window.
- Dependency checks find Cargo, npm and .NET projects up to 4 folder levels below the repo root.

### Security
- `core.fsmonitor` is switched off on every git call, so a repo's config cannot make a scan run a program.
- Cargo runs on the `stable` toolchain, ignoring a repo's `rust-toolchain.toml`.
- Folder names that tar would read as an option or a wildcard are refused for archiving.

## 0.2.0 - 2026-11-28 (not released separately)

### Added
- Separate window app (no console on Windows) and `loose-ends-cli`.
- Remembers folders and shows the last results instantly while it rescans.
- Untracked files counted separately; worktrees grouped under their repo.
- Choose build folders per repo before cleaning, with a rebuild hint for each.
- Push preview (never forced), dependency checks, weekly reminder.
- Each git call has a time limit, so one slow repo can't stall a scan.

## 0.1.0 - 2026-11-26 (not released separately)

### Added
- First version: per-repo git state and reclaimable build output, clean to the trash.

[Unreleased]: https://github.com/Sparkz400/loose-ends/compare/v0.6.0...HEAD
[0.6.0]: https://github.com/Sparkz400/loose-ends/releases/tag/v0.6.0
[0.5.0]: https://github.com/Sparkz400/loose-ends/releases/tag/v0.5.0
[0.4.1]: https://github.com/Sparkz400/loose-ends/releases/tag/v0.4.1
[0.4.0]: https://github.com/Sparkz400/loose-ends/releases/tag/v0.4.0
[0.3.0]: https://github.com/Sparkz400/loose-ends/commit/93c85b5
