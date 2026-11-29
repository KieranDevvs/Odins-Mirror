//! Which applications' audio gets streamed.
//!
//! Apps are matched by executable name, case-insensitively and with or
//! without an `.exe` suffix. A process also matches if any *ancestor* does,
//! so excluding `Discord.exe` covers all of Discord's helper processes.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum FilterMode {
    /// Stream every app except the listed ones.
    #[default]
    Exclude,
    /// Stream only the listed apps.
    Include,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioFilter {
    pub mode: FilterMode,
    pub apps: Vec<String>,
}

impl Default for AudioFilter {
    /// Starting point for new installs; fully editable in the host GUI.
    fn default() -> Self {
        Self { mode: FilterMode::Exclude, apps: vec!["Discord.exe".into()] }
    }
}

/// Lowercase, without a trailing ".exe".
pub fn normalise(name: &str) -> String {
    let n = name.trim().to_ascii_lowercase();
    n.strip_suffix(".exe").map(str::to_string).unwrap_or(n)
}

impl AudioFilter {
    pub fn contains(&self, name: &str) -> bool {
        let n = normalise(name);
        self.apps.iter().any(|a| normalise(a) == n)
    }

    /// True if any of `names` is listed.
    pub fn contains_any(&self, names: &[String]) -> bool {
        names.iter().any(|n| self.contains(n))
    }

    pub fn add(&mut self, name: &str) {
        if !name.trim().is_empty() && !self.contains(name) {
            self.apps.push(name.trim().to_string());
        }
    }

    pub fn remove(&mut self, name: &str) {
        let n = normalise(name);
        self.apps.retain(|a| normalise(a) != n);
    }

    /// `chain` = the process's own name followed by its ancestors' names.
    pub fn allows<'a>(&self, chain: impl IntoIterator<Item = &'a str>) -> bool {
        let listed = chain.into_iter().any(|n| self.contains(n));
        match self.mode {
            FilterMode::Exclude => !listed,
            FilterMode::Include => listed,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProcInfo {
    pub pid: u32,
    pub parent: u32,
    pub name: String,
}

/// Ancestor PIDs of `pid`, nearest first. Guards against PID-reuse loops.
pub fn ancestors(pid: u32, procs: &HashMap<u32, ProcInfo>) -> Vec<u32> {
    let mut out = Vec::new();
    let mut seen = HashSet::from([pid]);
    let mut cur = pid;
    while let Some(p) = procs.get(&cur) {
        if p.parent == 0 || !seen.insert(p.parent) || out.len() > 64 {
            break;
        }
        out.push(p.parent);
        cur = p.parent;
    }
    out
}

fn chain_names<'a>(pid: u32, procs: &'a HashMap<u32, ProcInfo>) -> Vec<&'a str> {
    std::iter::once(pid)
        .chain(ancestors(pid, procs))
        .filter_map(|p| procs.get(&p).map(|i| i.name.as_str()))
        .collect()
}

#[derive(Debug, Default, PartialEq)]
pub struct Selection {
    /// Process trees to capture.
    pub targets: Vec<u32>,
    /// Allowed processes we can't capture without also capturing an excluded
    /// child (per-process capture always includes the whole tree).
    pub blocked: Vec<u32>,
}

/// Decide which process trees to capture, given the processes that currently
/// have audio sessions. Our own process, and any other process running the same
/// executable (e.g. a viewer on the same machine), is never captured: that would
/// feed the stream back into itself.
pub fn select_targets(
    filter: &AudioFilter,
    session_pids: &[u32],
    procs: &HashMap<u32, ProcInfo>,
    self_pid: u32,
) -> Selection {
    let sessions: HashSet<u32> = session_pids.iter().copied().filter(|&p| p != 0).collect();
    let self_name = procs.get(&self_pid).map(|p| normalise(&p.name));
    let is_self = |pid: u32| {
        pid == self_pid
            || ancestors(pid, procs).contains(&self_pid)
            || self_name.as_ref().is_some_and(|me| chain_names(pid, procs).iter().any(|n| normalise(n) == *me))
    };
    let (allowed, excluded): (Vec<u32>, Vec<u32>) =
        sessions.iter().copied().partition(|&p| !is_self(p) && filter.allows(chain_names(p, procs)));

    let mut sel = Selection::default();
    // Capturing a tree also captures every descendant; refuse trees that
    // contain an excluded session.
    let roots: HashSet<u32> = allowed
        .iter()
        .copied()
        .filter(|&p| {
            let leaks = excluded.iter().any(|&e| ancestors(e, procs).contains(&p));
            if leaks {
                sel.blocked.push(p);
            }
            !leaks
        })
        .collect();
    // Skip processes already covered by an ancestor's tree.
    sel.targets = roots
        .iter()
        .copied()
        .filter(|&p| !ancestors(p, procs).iter().any(|a| roots.contains(a)))
        .collect();
    sel.targets.sort_unstable();
    sel.blocked.sort_unstable();
    sel
}

#[cfg(test)]
mod tests {
    use super::*;

    fn procs(list: &[(u32, u32, &str)]) -> HashMap<u32, ProcInfo> {
        list.iter().map(|&(pid, parent, name)| (pid, ProcInfo { pid, parent, name: name.into() })).collect()
    }

    // explorer(1) -> discord(10) -> discord child(11)
    //             -> game(20)
    //             -> chrome(30) -> chrome utility(31)
    //             -> odins-mirror(40)
    fn world() -> HashMap<u32, ProcInfo> {
        procs(&[
            (1, 0, "explorer.exe"),
            (10, 1, "Discord.exe"),
            (11, 10, "Discord.exe"),
            (20, 1, "game.exe"),
            (30, 1, "chrome.exe"),
            (31, 30, "chrome.exe"),
            (40, 1, "odins-mirror.exe"),
        ])
    }

    #[test]
    fn name_matching_ignores_case_and_exe() {
        let f = AudioFilter { mode: FilterMode::Exclude, apps: vec!["discord".into()] };
        assert!(f.contains("Discord.exe"));
        assert!(f.contains("DISCORD"));
        assert!(!f.contains("discordia.exe"));
    }

    #[test]
    fn exclude_mode_skips_discord_tree() {
        let f = AudioFilter::default();
        let s = select_targets(&f, &[11, 20, 31], &world(), 40);
        assert_eq!(s.targets, vec![20, 31]);
    }

    #[test]
    fn include_mode_only_listed() {
        let f = AudioFilter { mode: FilterMode::Include, apps: vec!["game.exe".into()] };
        let s = select_targets(&f, &[11, 20, 31], &world(), 40);
        assert_eq!(s.targets, vec![20]);
    }

    #[test]
    fn include_matches_by_ancestor() {
        let f = AudioFilter { mode: FilterMode::Include, apps: vec!["chrome".into()] };
        let s = select_targets(&f, &[31, 20], &world(), 40);
        assert_eq!(s.targets, vec![31]);
    }

    #[test]
    fn never_captures_ourselves() {
        let f = AudioFilter { mode: FilterMode::Exclude, apps: vec![] };
        let s = select_targets(&f, &[40, 20], &world(), 40);
        assert_eq!(s.targets, vec![20]);
    }

    #[test]
    fn never_captures_other_instances_of_ourselves() {
        let mut w = world();
        w.insert(41, ProcInfo { pid: 41, parent: 1, name: "odins-mirror.exe".into() });
        let f = AudioFilter { mode: FilterMode::Exclude, apps: vec![] };
        let s = select_targets(&f, &[41, 20], &w, 40);
        assert_eq!(s.targets, vec![20]);
    }

    #[test]
    fn parent_tree_covers_child_sessions() {
        let f = AudioFilter { mode: FilterMode::Exclude, apps: vec![] };
        let s = select_targets(&f, &[30, 31], &world(), 40);
        assert_eq!(s.targets, vec![30]);
    }

    #[test]
    fn tree_with_excluded_child_is_blocked() {
        // Exclude the chrome helper by a different name: capturing chrome's tree would leak it.
        let p = procs(&[(1, 0, "explorer.exe"), (30, 1, "app.exe"), (31, 30, "voicechat.exe")]);
        let f = AudioFilter { mode: FilterMode::Exclude, apps: vec!["voicechat".into()] };
        let s = select_targets(&f, &[30, 31], &p, 99);
        assert!(s.targets.is_empty());
        assert_eq!(s.blocked, vec![30]);
    }

    #[test]
    fn ancestor_loop_terminates() {
        let p = procs(&[(5, 6, "a.exe"), (6, 5, "b.exe")]);
        assert_eq!(ancestors(5, &p), vec![6]);
    }
}
