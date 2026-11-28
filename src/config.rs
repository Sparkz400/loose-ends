//! User settings that change what a scan finds. One process-wide copy, set by the window or the CLI
//! at start and whenever the user changes it, read by the scan.

use crate::JUNK;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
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

/// A scan of `.` (the CLI default) yields relative paths, while the settings hold full ones.
// shortcut: on Linux `absolute` keeps `..`, so a root like `../code` never matches path settings; canonicalize roots once if users hit it.
fn norm_path(p: &Path) -> String {
    let full = if p.has_root() { None } else { std::path::absolute(p).ok() };
    norm(&full.as_deref().unwrap_or(p).to_string_lossy())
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
        let d = norm_path(dir);
        let name = dir.file_name().map(|n| norm(&n.to_string_lossy())).unwrap_or_default();
        self.ignore.iter().any(|i| {
            if i.contains('/') || i.contains('\\') { under(&d, &norm(i)) } else { !i.is_empty() && norm(i) == name }
        })
    }

    /// The stale threshold for a repo: the override with the longest matching path, else `default`.
    pub fn stale_days_for(&self, repo: &Path, default: i64) -> i64 {
        let r = norm_path(repo);
        self.stale_overrides.iter()
            .filter(|(p, _)| under(&r, &norm(p)))
            .max_by_key(|(p, _)| norm(p).len())
            .map_or(default, |(_, d)| *d)
    }

    // [settings] more methods (load, save, validate)
    /// `%APPDATA%\loose-ends\config.ron` on Windows, `$XDG_CONFIG_HOME/loose-ends/config.ron`
    /// or `~/.config/loose-ends/config.ron` on Linux. None when the environment names no folder.
    pub fn path() -> Option<PathBuf> {
        let var = |k| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        Self::dir(cfg!(windows), var("APPDATA"), var("XDG_CONFIG_HOME"), var("HOME")).map(|d| d.join("loose-ends").join("config.ron"))
    }

    /// The settings folder from the environment values, apart from [`Config::path`] so it can be tested.
    fn dir(windows: bool, appdata: Option<PathBuf>, xdg: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
        if windows {
            return appdata;
        }
        // The XDG spec says to ignore a relative XDG_CONFIG_HOME.
        xdg.filter(|x| x.has_root()).or_else(|| home.map(|h| h.join(".config")))
    }

    /// The saved settings. A missing file gives the defaults; a file that can't be read, parsed
    /// or validated gives the defaults plus a message to show.
    pub fn load() -> (Config, Option<String>) {
        Self::path().map_or_else(|| (Config::default(), None), |p| Self::load_from(&p))
    }

    pub fn load_from(path: &Path) -> (Config, Option<String>) {
        let fail = |why: String| (Config::default(), Some(format!("Settings in {} not used, using defaults: {why}", path.display())));
        let text = match fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Config::default(), None),
            Err(e) => return fail(e.to_string()),
        };
        match ron::from_str::<Config>(&text) {
            Err(e) => fail(e.to_string()),
            // A hand-edited file never reaches the dialog's checks, so check it here.
            Ok(c) => match c.validate() {
                errors if errors.is_empty() => (c, None),
                errors => fail(errors.join("; ")),
            },
        }
    }

    pub fn save(&self) -> Result<(), String> {
        self.save_to(&Self::path().ok_or("no folder for the settings file (APPDATA or HOME is not set)")?)
    }

    /// Writes beside the file and renames over it, so a crash never leaves half a file.
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        let text = ron::ser::to_string_pretty(self, ron::ser::PrettyConfig::new()).map_err(|e| e.to_string())?;
        let err = |e: std::io::Error| format!("could not save {}: {e}", path.display());
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(err)?;
        }
        let tmp = path.with_extension("ron.tmp");
        let mut f = fs::File::create(&tmp).map_err(err)?;
        f.write_all(text.as_bytes()).and_then(|()| f.sync_all()).map_err(err)?;
        drop(f);
        fs::rename(&tmp, path).map_err(|e| { let _ = fs::remove_file(&tmp); err(e) })
    }

    /// What makes these settings unusable; empty when they can be saved.
    pub fn validate(&self) -> Vec<String> {
        let mut errors = Vec::new();
        for n in &self.extra_junk {
            if n.trim().is_empty() {
                errors.push("A build-folder name is empty.".to_string());
            } else if n.contains(['/', '\\']) || [".", "..", ".git"].contains(&n.as_str()) || n.starts_with('-') {
                errors.push(format!("Build-folder name {n:?}: use one folder name, not a path, \".\", \"..\", \".git\" or a name starting with '-'."));
            }
        }
        for i in &self.ignore {
            if i.trim().is_empty() {
                errors.push("An ignored folder is empty.".to_string());
            } else if i.contains(['/', '\\']) && !Path::new(i).is_absolute() {
                errors.push(format!("Ignored folder {i:?}: use a full path or a plain folder name."));
            }
        }
        for (p, d) in &self.stale_overrides {
            // An empty path would match every folder on Linux.
            if !Path::new(p).is_absolute() {
                errors.push(format!("Stale threshold folder {p:?}: use a full path."));
            }
            if !(1..=3650).contains(d) {
                errors.push(format!("Stale threshold for {p:?}: {d} days is not between 1 and 3650."));
            }
        }
        errors
    }

    /// Allowed but probably a mistake: extra build-folder names that usually hold source code.
    pub fn warnings(&self) -> Vec<String> {
        const SOURCE: &[&str] = &["src", "lib", "docs", "include", "app"];
        self.extra_junk.iter().filter(|n| SOURCE.iter().any(|s| s.eq_ignore_ascii_case(n))).map(|n| {
            format!("{n:?} usually holds source code. A repo that ignores a whole {n}/ folder gets it offered for cleaning and left out of archives.")
        }).collect()
    }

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

    #[test]
    fn relative_scan_paths_match_full_setting_paths() {
        let cwd = std::env::current_dir().unwrap();
        let c = Config {
            ignore: vec![cwd.join("old").display().to_string(), "Vendor".into()],
            stale_overrides: vec![(cwd.join("work").display().to_string(), 7)],
            ..Default::default()
        };
        // `loose-ends-cli` scans `.` by default, so its paths are relative.
        assert!(c.ignores(Path::new("./old/x")) && c.ignores(Path::new("old")));
        assert_eq!(c.stale_days_for(Path::new("./work/a"), 30), 7);
        assert_eq!(c.ignores(Path::new("/x/vendor")), cfg!(windows)); // folder names ignore case where paths do
    }

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("loose-ends-config-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn saves_and_loads_settings() {
        let d = temp("roundtrip");
        let file = d.join("sub").join("config.ron");
        assert_eq!(Config::load_from(&file), (Config::default(), None)); // no file yet: defaults, no message
        let full = std::env::current_dir().unwrap().display().to_string();
        let c = Config { ignore: vec!["vendor".into(), full.clone()], extra_junk: vec!["out".into()], stale_overrides: vec![(full, 90)] };
        c.save_to(&file).unwrap();
        Config { ignore: vec!["first".into()], ..c.clone() }.save_to(&file).unwrap();
        c.save_to(&file).unwrap(); // replaces an existing file
        assert_eq!(Config::load_from(&file), (c, None));
        assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 1, "temp file left behind");

        for bad in ["(ignore: [\"a\"", "(extra_junk: [\"..\"])", "(stale_overrides: [(\"\", 7)])"] {
            fs::write(&file, bad).unwrap();
            let (got, err) = Config::load_from(&file);
            assert_eq!(got, Config::default(), "{bad}");
            assert!(err.is_some_and(|e| e.contains("using defaults")), "{bad}");
        }
        // A folder where the file should be: unreadable, not "missing".
        assert!(Config::load_from(file.parent().unwrap()).1.is_some());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn validates_settings() {
        let full = std::env::current_dir().unwrap().display().to_string();
        let ok = Config { ignore: vec!["vendor".into(), full.clone()], extra_junk: vec!["out".into(), ".cache".into()], stale_overrides: vec![(full.clone(), 1), (full.clone(), 3650)] };
        assert!(ok.validate().is_empty() && ok.warnings().is_empty(), "{:?}", ok.validate());
        for name in ["", " ", "a/b", r"a\b", ".", "..", ".git", "-rf"] {
            assert_eq!(Config { extra_junk: vec![name.into()], ..Default::default() }.validate().len(), 1, "{name:?}");
        }
        for i in ["", "some/relative"] {
            assert_eq!(Config { ignore: vec![i.into()], ..Default::default() }.validate().len(), 1, "{i:?}");
        }
        for (p, d) in [("", 7), ("relative", 7), (full.as_str(), 0), (full.as_str(), 3651), (full.as_str(), -1)] {
            assert_eq!(Config { stale_overrides: vec![(p.into(), d)], ..Default::default() }.validate().len(), 1, "{p:?} {d}");
        }
        let src = Config { extra_junk: vec!["src".into(), "Docs".into(), "out".into()], ..Default::default() };
        assert!(src.validate().is_empty() && src.warnings().len() == 2);
    }

    #[test]
    fn scan_honours_ignore_rules_and_extra_junk() {
        let d = temp("scan");
        for f in ["keep/.git/HEAD", "vendor/a/.git/HEAD", "old/b/.git/HEAD", "out/c/.git/HEAD"] {
            let p = d.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "x").unwrap();
        }
        let c = Config { ignore: vec!["vendor".into(), d.join("old").display().to_string()], extra_junk: vec!["out".into()], ..Default::default() };
        let found = |cfg: &Config| crate::find_repos_with(std::slice::from_ref(&d), cfg).iter()
            .map(|p| p.strip_prefix(&d).unwrap().to_string_lossy().replace('\\', "/")).collect::<Vec<_>>();
        assert_eq!(found(&Config::default()), ["keep", "old/b", "out/c", "vendor/a"]);
        // An extra build-folder name never hides repos: only built-in names stop the search.
        assert_eq!(found(&c), ["keep", "out/c"]);

        // An extra name is build output only where git ignores the whole folder, like the built-in names.
        let out = "? out/new.txt\0! out/\0! gen/\0! target/\0! out.log\0";
        let s = crate::parse_status_with(out, &c);
        assert_eq!((s.junk, s.ignored_dirs), (vec!["out".to_string(), "target".into()], vec!["gen".to_string()]));
        let s = crate::parse_status_with(out, &Config::default());
        assert_eq!((s.junk, s.ignored_dirs), (vec!["target".to_string()], vec!["out".to_string(), "gen".into()]));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn settings_file_location() {
        let p = |s: &str| Some(PathBuf::from(s));
        assert_eq!(Config::dir(true, p(r"C:\Users\u\AppData\Roaming"), None, p("/h")), p(r"C:\Users\u\AppData\Roaming"));
        assert_eq!(Config::dir(false, None, p("/x"), p("/h")), p("/x"));
        assert_eq!(Config::dir(false, None, p("rel"), p("/h")), Some(Path::new("/h").join(".config")));
        assert_eq!(Config::dir(false, None, None, None), None);
        assert!(Config::path().is_none_or(|p| p.ends_with("loose-ends/config.ron")));
    }
}
