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
            let problems: Vec<String> = rows.iter().flat_map(|r| r.remote_health.iter().filter_map(move |(n, h)| {
                h.problem().map(|(what, msg)| format!("{}: remote '{n}' {what}: {}", r.name(), msg.lines().next().unwrap_or("")))
            })).collect();
            Msg::Updated(rows, problems, format!("Checked the remotes of {} repo(s): all fine.", repos.len()))
        });
    }
}
