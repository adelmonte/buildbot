//! What buildbot remembers between runs: what it built, what failed, what is held.
//! Stored as one JSON file so it is easy to read and fix by hand.

use crate::config::Config;
use crate::util;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Failure {
    /// The version that failed (tree version for builds, upstream for bumps).
    pub version: String,
    pub reason: String,
    pub log: String,
    pub at: u64,
    /// The build file at the time (util::pkgbuild_id): editing it is a reason to retry.
    #[serde(default)]
    pub pkgbuild: String,
    /// Retry anyway after this time (0 = only when something changes).
    /// Used for failures that may fix themselves, like a release tag that
    /// appears before its tarball does.
    #[serde(default)]
    pub retry_at: u64,
}

impl Failure {
    /// Is this failure still in force (not yet due for an automatic retry)?
    pub fn blocks(&self) -> bool {
        self.retry_at == 0 || util::now() < self.retry_at
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Held {
    /// The upstream major version waiting to go through staging.
    pub upstream: String,
    /// Packages that failed in the last staging attempt.
    pub failed: Vec<String>,
    pub reason: String,
    pub at: u64,
    #[serde(default)]
    pub pkgbuild: String,
    /// Why each of `failed` failed, for `buildbot status`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub why: BTreeMap<String, String>,
    /// The build files `failed` had then: one that changed is reason enough
    /// to try again.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ids: BTreeMap<String, String>,
    /// Those of `failed` that don't build without the new version either.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub already: Vec<String>,
}

impl Held {
    /// Was the build file of a package that failed changed since (`now` has
    /// the tree's, by package), or the package dropped?
    pub fn failed_edited(&self, now: impl Fn(&str) -> Option<String>) -> bool {
        self.ids.iter().any(|(b, id)| now(b).as_ref() != Some(id))
    }
}

/// A release check that fails, check after check.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CheckFailure {
    /// When it first failed without an answer since.
    pub since: u64,
    /// What the latest check said.
    pub error: String,
    /// Checks in a row that failed.
    pub checks: u32,
    /// Its fallback answers meanwhile, so new releases are still seen.
    #[serde(default)]
    pub fallback: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PkgState {
    /// Full version currently published in the repo.
    #[serde(default)]
    pub built: Option<String>,
    /// Last build of the tree's current version failed.
    #[serde(default)]
    pub build_failed: Option<Failure>,
    /// Last automatic bump failed (and was rolled back).
    #[serde(default)]
    pub bump_failed: Option<Failure>,
    /// A major upstream release waiting for (or failing) staging.
    #[serde(default)]
    pub held_major: Option<Held>,
    /// Built without running its test suite.
    #[serde(default)]
    pub untested: bool,
    /// Last upstream version the release check reported.
    #[serde(default)]
    pub upstream: Option<String>,
    /// Its release check keeps failing (see `release_check_alert_days`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_failing: Option<CheckFailure>,
    /// The page of a hub submission with a newer revision (`hub_updates`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_newer: Option<String>,
    /// An official change to it that wasn't taken, and why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official: Option<crate::follow::Waiting>,
    /// The last official change it took.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub followed: Option<crate::follow::Taken>,
    /// Network failures in a row (retried quietly until this reaches 5).
    #[serde(default)]
    pub transient: u32,
    /// policy hold-majors kept a major release back for `buildbot bump`.
    #[serde(default)]
    pub held_back: bool,
    /// When it first failed or was held without a success since (0: isn't).
    #[serde(default)]
    pub stuck_since: u64,
    /// When the daemon last took a release of it (see `update_days`).
    #[serde(default)]
    pub updated_at: u64,
    /// The published versions of its `rebuild_with` packages it was last
    /// rebuilt for.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub built_with: BTreeMap<String, String>,
    /// The flags the published build was made with, as clients are shown them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub flags: BTreeMap<String, String>,
    /// Libraries the published build links from tree packages it doesn't
    /// depend on ("libell.so.0 from ell").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub undeclared: Vec<String>,
    /// The runtime dependency cycle it is part of ("tzdata -> glibc -> tzdata").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle: Option<String>,
    /// The version in the host repo (see `host_repo`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_built: Option<String>,
    /// The published build at this version has no machine code (scripts,
    /// data, fonts): every CPU gets the same files, so it's built once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portable: Option<String>,
    /// Its host build failed at this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_failed: Option<Failure>,
    /// For each further target (`[[target]]`) by name: the version in its
    /// repo, and its build's failure at the published version.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub targets: BTreeMap<String, TargetState>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TargetState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub built: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<Failure>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub pkgs: BTreeMap<String, PkgState>,
    #[serde(default)]
    pub last_check: u64,
    /// Why the last release check got nothing at all.
    #[serde(default)]
    pub check_failed: Option<String>,
    #[serde(default)]
    pub last_cycle: u64,
    /// The daemon's last cycle left builds unstarted because of `build_hours`
    /// or `on_battery`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub builds_held: bool,
    /// The official tree (`tree_upstream`) as it was last seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official: Option<crate::official::Seen>,
    /// Packages a build fixed automatically: what it did, and when.
    #[serde(default)]
    pub autofixed: BTreeMap<String, (String, u64)>,
    /// Loops of packages that need each other (their names, with spaces
    /// between): what was said of them and what became of them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub loops: BTreeMap<String, LoopNote>,
}

/// Each holds a fingerprint of the loop's build files at the time, so an
/// edit starts over; empty: never.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LoopNote {
    /// It was said that nothing opens it.
    #[serde(default)]
    pub told: String,
    /// What would open it: `bootstrap_without` for each of these.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub advice: Vec<(String, Vec<String>)>,
    /// Its run failed.
    #[serde(default)]
    pub failed: String,
}

impl State {
    pub fn load(cfg: &Config) -> Result<State> {
        let p = cfg.state_file();
        if !p.exists() {
            return Ok(State::default());
        }
        let text = std::fs::read_to_string(&p)?;
        serde_json::from_str(&text).with_context(|| format!("reading {}", p.display()))
    }

    /// Write atomically (temp file + rename), so a crash never leaves half a file.
    pub fn save(&mut self, cfg: &Config) -> Result<()> {
        let now = util::now();
        for st in self.pkgs.values_mut() {
            let stuck = st.build_failed.is_some() || st.bump_failed.is_some() || st.held_major.is_some();
            st.stuck_since = match (stuck, st.stuck_since) {
                (false, _) => 0,
                (true, 0) => [st.build_failed.as_ref().map(|f| f.at), st.bump_failed.as_ref().map(|f| f.at), st.held_major.as_ref().map(|h| h.at)]
                    .into_iter()
                    .flatten()
                    .min()
                    .unwrap_or(now),
                (true, t) => t,
            };
        }
        let p = cfg.state_file();
        std::fs::create_dir_all(p.parent().unwrap())?;
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(tmp, p)?;
        Ok(())
    }

    pub fn pkg(&mut self, base: &str) -> &mut PkgState {
        self.pkgs.entry(base.to_string()).or_default()
    }
}

/// A lock so the daemon and a manual command never build at the same time.
/// Released when dropped. A lock left by a dead process is taken over.
pub struct Lock {
    path: PathBuf,
    /// The tree, when its history is kept: committed on release.
    history: Option<PathBuf>,
    /// For starting what was queued meanwhile, on release.
    cfg: Option<Config>,
    /// The lock is the buildbot's that started this one (a queued request run
    /// between its builds): nothing to take, nothing to release.
    borrowed: bool,
}

impl Lock {
    /// Like `acquire`, but wait for the daemon to finish instead of failing.
    pub fn acquire_wait(cfg: &Config) -> Result<Lock> {
        let mut said = false;
        loop {
            match Lock::acquire(cfg) {
                Ok(l) => return Ok(l),
                Err(e) if e.to_string().contains("busy") => {
                    if !said {
                        println!("{e:#}\nwaiting...");
                        said = true;
                    }
                    std::thread::sleep(std::time::Duration::from_secs(15));
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub fn acquire(cfg: &Config) -> Result<Lock> {
        let p = cfg.lock_file();
        std::fs::create_dir_all(p.parent().unwrap())?;
        if let Some(holder) = std::env::var_os(crate::queue::LOCK_HELD)
            && std::fs::read_to_string(&p).is_ok_and(|pid| *pid.trim() == *holder)
        {
            return Ok(Lock { path: p, history: cfg.tree_history.then(|| cfg.tree()), cfg: None, borrowed: true });
        }
        for _ in 0..2 {
            match OpenOptions::new().write(true).create_new(true).open(&p) {
                Ok(mut f) => {
                    write!(f, "{}", std::process::id())?;
                    let lock = Lock { path: p, history: cfg.tree_history.then(|| cfg.tree()), cfg: Some(cfg.clone()), borrowed: false };
                    // Whoever held it before may have died mid-change.
                    crate::ops::recover(cfg)?;
                    if let Some(t) = &lock.history
                        && let Err(e) = crate::treegit::commit(t, true)
                    {
                        println!("warning: tree history: {e:#}");
                    }
                    return Ok(lock);
                }
                Err(_) => {
                    let pid = std::fs::read_to_string(&p).unwrap_or_default();
                    let pid = pid.trim();
                    // A lock from before the last boot is stale even if its pid
                    // now belongs to some other process.
                    if !pid.is_empty() && PathBuf::from(format!("/proc/{pid}")).exists() && !from_before_boot(&p) {
                        bail!(
                            "buildbot is busy (pid {pid} holds {}). Try again when it finishes (`buildbot log` shows what it does).",
                            p.display()
                        );
                    }
                    let _ = std::fs::remove_file(&p); // stale lock
                }
            }
        }
        bail!("could not take lock {}", p.display())
    }
}

fn from_before_boot(p: &std::path::Path) -> bool {
    let btime = std::fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("btime ")?.trim().parse::<u64>().ok()));
    let mtime = std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    matches!((btime, mtime), (Some(b), Some(m)) if m < b)
}

impl Drop for Lock {
    fn drop(&mut self) {
        if let Some(t) = &self.history
            && let Err(e) = crate::treegit::commit(t, false)
        {
            println!("warning: tree history: {e:#}");
        }
        if self.borrowed {
            return;
        }
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::remove_file(dir.join("phase"));
        }
        let _ = std::fs::remove_file(&self.path);
        if let Some(cfg) = &self.cfg {
            crate::queue::kick(cfg);
        }
    }
}

/// What the process holding the lock is busy with, for `buildbot status`
/// (builds say so themselves). Gone with the lock.
pub fn phase(cfg: &Config, what: &str) {
    let _ = std::fs::write(cfg.data_dir.join("state/phase"), what);
}

pub fn current_phase(cfg: &Config) -> Option<String> {
    std::fs::read_to_string(cfg.data_dir.join("state/phase")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Small helper used in status output.
pub fn ago(at: u64) -> String {
    if at == 0 {
        return "never".into();
    }
    let s = util::now().saturating_sub(at);
    match s {
        0..=119 => format!("{s}s ago"),
        120..=7199 => format!("{}m ago", s / 60),
        7200..=172799 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86400),
    }
}

#[cfg(test)]
mod held_tests {
    use super::*;

    #[test]
    fn a_failed_packages_edit_ends_the_hold() {
        let h = Held { ids: [("nodejs".to_string(), "a1".to_string())].into(), ..Default::default() };
        assert!(!h.failed_edited(|_| Some("a1".into())));
        assert!(h.failed_edited(|_| Some("b2".into())));
        assert!(h.failed_edited(|_| None));
        // A hold from before this was kept says nothing.
        assert!(!Held::default().failed_edited(|_| None));
    }
}
