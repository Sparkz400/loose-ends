//! Remote health in the window: the job behind "Check remotes" and a row's "Check remote".

use crate::{App, Msg};
use loose_ends::{Repo, check_all_remotes, status};
use rayon::prelude::*;
use std::path::PathBuf;

impl App {
    /// Re-read the repos, then ask each of their remotes whether it still exists. Uses the network.
    pub(crate) fn check_remotes(&mut self, repos: Vec<PathBuf>) {
        self.job("Checking remotes…", move || {
            let mut rows: Vec<Repo> = repos.par_iter().map(|p| status(p)).collect();
            check_all_remotes(&mut rows);
            // A repo whose remotes git could not list was not checked: say so instead of "all fine".
            let mut problems: Vec<String> = rows.iter().filter_map(|r| r.error.as_ref().map(|e| format!("{}: {}", r.name(), e.lines().next().unwrap_or("")))).collect();
            problems.extend(rows.iter().flat_map(|r| r.remote_health.iter().filter_map(move |(n, h)| {
                h.problem().map(|(what, msg)| format!("{}: remote '{n}' {what}: {}", r.name(), msg.lines().next().unwrap_or("")))
            })));
            Msg::Updated(rows, problems, format!("Checked the remotes of {} repo(s): all fine.", repos.len()))
        });
    }
}
