# Changelog

All notable changes are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.3.0] - 2026-11-28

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

[Unreleased]: https://github.com/Sparkz400/loose-ends/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/Sparkz400/loose-ends/releases/tag/v0.3.0
