# Contributing

Thanks for helping. Bug reports, ideas and pull requests are all welcome.

## Before you start

For anything bigger than a small fix, open an issue first. That way we can agree on the approach before you spend time on it.

## Build and test

```sh
cargo build --release
cargo test --release
```

On Linux, install the windowing libraries first; the list is in the [README](README.md#install).

Two tests move tiny folders to your real trash or Recycle Bin, so they only run when asked:

```sh
cargo test --release -- --include-ignored
```

The tests create throwaway git repos in your temp folder and need `git` on the PATH. Some also need `tar`, which ships with Windows 10+ and every Linux distribution.

## Ground rules for changes

loose-ends deletes things on people's disks, so these rules are not up for trade-offs:

- **Nothing is permanently deleted.** Folders go to the trash.
- **Re-check before acting.** Anything that moves or deletes asks git again right before it acts. Never act on cached results or on what the window shows.
- **Never touch tracked files.** A folder is only offered when git reports it as ignored *and* its name is on the build-output list.
- **No network unless the user asks.** Scans never fetch. Push, fetch and dependency checks run only on a click or an explicit CLI flag.
- **Safety changes come with a test.** A new safety check comes with a test that fails without it.

Keep changes small and in the style of the surrounding code. Run `cargo clippy --all-targets` before you open a pull request.

## Releases

Maintainers tag `vX.Y.Z` on `main`. CI then builds Windows and Linux archives and attaches them to the release.
