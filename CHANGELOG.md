# Changelog

All notable changes are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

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

[Unreleased]: https://github.com/Sparkz400/loose-ends/compare/v0.4.1...HEAD
[0.4.1]: https://github.com/Sparkz400/loose-ends/releases/tag/v0.4.1
[0.4.0]: https://github.com/Sparkz400/loose-ends/releases/tag/v0.4.0
[0.3.0]: https://github.com/Sparkz400/loose-ends/commit/93c85b5
