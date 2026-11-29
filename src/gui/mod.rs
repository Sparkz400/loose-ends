//! Window code for individual features. Each feature adds `mod <feature>;` under its marker and keeps
//! its dialogs and panels in its own file, as `impl crate::App { ... }` blocks.

// [backup] module
pub(crate) mod backup;

// [settings] module
mod settings;

// [navigation] module
pub(crate) mod navigation;

// [stash] module
pub mod stash;

// [remotes] module
mod remotes;

// [overview] module
pub(crate) mod overview;

