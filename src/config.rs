//! User settings that change what a scan finds. One process-wide copy, set by the window or the CLI
//! at start and whenever the user changes it, read by the scan.

use crate::JUNK;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::RwLock;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Folders never scanned: an absolute path (that folder and everything below it),
    /// or a plain folder name, which matches a folder of that name anywhere.
    pub ignore: Vec<String>,
    /// Extra build-output folder names on top of [`JUNK`]. They are still only offered for
    /// cleaning when git reports the folder as ignored, like the built-in names.
    pub extra_junk: Vec<String>,
    /// Per-folder stale thresholds in days: a repo below the path uses that threshold.
    /// The longest matching path wins.
    pub stale_overrides: Vec<(String, i64)>,
    // [settings] more fields

}

/// Windows paths compare case-insensitively; Linux paths don't.
fn norm(p: &str) -> String {
    let p = p.replace('\\', "/");
    let p = p.trim_end_matches('/');
    if cfg!(windows) { p.to_lowercase() } else { p.to_string() }
}

/// `prefix` contains `path` (or equals it), compared component-wise.
fn under(path: &str, prefix: &str) -> bool {
    path == prefix || path.strip_prefix(prefix).is_some_and(|rest| rest.starts_with('/'))
}

impl Config {
    pub fn is_junk_name(&self, name: &str) -> bool {
        JUNK.contains(&name) || self.extra_junk.iter().any(|j| j == name)
    }

    /// The scan does not look into this folder.
    pub fn ignores(&self, dir: &Path) -> bool {
        let d = norm(&dir.to_string_lossy());
        let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.ignore.iter().any(|i| {
            if i.contains('/') || i.contains('\\') { under(&d, &norm(i)) } else { !i.is_empty() && *i == name }
        })
    }

    /// The stale threshold for a repo: the override with the longest matching path, else `default`.
    pub fn stale_days_for(&self, repo: &Path, default: i64) -> i64 {
        let r = norm(&repo.to_string_lossy());
        self.stale_overrides.iter()
            .filter(|(p, _)| under(&r, &norm(p)))
            .max_by_key(|(p, _)| norm(p).len())
            .map_or(default, |(_, d)| *d)
    }

    // [settings] more methods (load, save, validate)

}

static CONFIG: RwLock<Option<Config>> = RwLock::new(None);

/// The settings the scan uses now (defaults until [`set_config`] is called).
pub fn config() -> Config {
    CONFIG.read().ok().and_then(|c| c.clone()).unwrap_or_default()
}

pub fn set_config(c: Config) {
    if let Ok(mut g) = CONFIG.write() { *g = Some(c) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignore_junk_and_stale_rules() {
        let c = Config {
            ignore: vec!["vendor".into(), "/home/u/archive".into(), r"C:\Old".into()],
            extra_junk: vec!["out".into()],
            stale_overrides: vec![("/home/u/work".into(), 7), ("/home/u/work/slow".into(), 90)],
        };
        assert!(c.is_junk_name("target") && c.is_junk_name("out") && !c.is_junk_name("src"));
        assert!(c.ignores(Path::new("/x/vendor")) && !c.ignores(Path::new("/x/vendors")));
        assert!(c.ignores(Path::new("/home/u/archive")) && c.ignores(Path::new("/home/u/archive/a")));
        assert!(!c.ignores(Path::new("/home/u/archived")));
        assert_eq!(c.ignores(Path::new(r"c:\old\x")), cfg!(windows));
        assert_eq!(c.stale_days_for(Path::new("/home/u/work/a"), 30), 7);
        assert_eq!(c.stale_days_for(Path::new("/home/u/work/slow/b"), 30), 90);
        assert_eq!(c.stale_days_for(Path::new("/home/u/workshop"), 30), 30);
    }
}
