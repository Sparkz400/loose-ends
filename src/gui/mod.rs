//! Window code for individual features. Each feature keeps its dialogs and panels in its own file,
//! as `impl crate::App { ... }` blocks.

pub(crate) mod backup;
mod settings;
pub(crate) mod navigation;
pub mod stash;
mod remotes;
pub(crate) mod overview;
