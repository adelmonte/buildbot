//! Packages taken from the official tree (`tree_upstream`) take its later
//! changes too. Each one's SETTINGS says where it is from (`origin`) and
//! which commit of it this copy has everything of (`origin_commit`); one
//! without them is never touched, nor is anything without `tree_upstream`.
//!
//! official.rs fetches the tree and says which commit can be trusted,
//! merge.rs works out what a change comes to beside this server's own. Here
//! is what happens to it: it goes into the tree under its own commit, waits
//! for a person or a policy, or, when it doesn't build, comes out again.
//!
//! The changes only edit the tree. What they call for is built with
//! everything else that is pending, under the same limits.

use crate::config::Config;
use crate::merge::{self, Outcome};
use crate::official::{self, Change, Copy, Repo, short};
use crate::releases::{self, Kind, Status};
use crate::settings::Settings;
use crate::state::{Failure, Held, State};
use crate::tree::{Pkg, Tree};
use crate::{hub, loops, ops, srcinfo, treegit, ui, util};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

/// How many commits of a package are looked through for the one a copy is of.
const HISTORY: usize = 200;

/// Why an official change isn't in this server's copy.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Why {
    /// It and this server's changes touch the same lines.
    Conflict,
    /// It has something buildbot doesn't take from anyone.
    Refused,
    /// It needs a package this tree lacks.
    Missing,
    /// The package's policy leaves it to a person.
    Policy,
    /// It was taken and didn't build.
    Failed,
    /// Something around it went wrong (a download): tried again.
    Later,
    /// The official tree has the package no more.
    Removed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Waiting {
    pub why: Why,
    pub commit: String,
    pub subject: String,
    #[serde(default)]
    pub security: bool,
    pub text: String,
    #[serde(default)]
    pub log: String,
    pub at: u64,
    /// The official copy and this server's then: nothing is tried again
    /// while both are the same.
    #[serde(default)]
    theirs: String,
    #[serde(default)]
    yours: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Taken {
    pub commit: String,
    pub subject: String,
    #[serde(default)]
    pub security: bool,
    /// Files that keep this server's changes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merged: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unusual: Vec<String>,
    pub at: u64,
}

/// A package from before an official change that hasn't built yet, in
/// `<data_dir>/followed/<pkgbase>/`: `files/` is its directory, this is
/// `before.json`.
#[derive(Serialize, Deserialize)]
struct Before {
    at: u64,
    change: Waiting,
    /// The pkgver before, and the one the change brought when that differs.
    pkgver: String,
    raised: Option<String>,
    version: String,
    /// `merge::id` of what the change came to: anything else in the tree is
    /// someone's edit since.
    after: String,
    build_failed: Option<Failure>,
    bump_failed: Option<Failure>,
    held_major: Option<Held>,
}

fn before_dir(cfg: &Config, base: &str) -> PathBuf {
    cfg.data_dir.join("followed").join(base)
}

fn before(cfg: &Config, base: &str) -> Option<Before> {
    let text = std::fs::read_to_string(before_dir(cfg, base).join("before.json")).ok()?;
    serde_json::from_str(&text).ok()
}

/// Whether the official tree's changes come into this package.
pub fn follows(cfg: &Config, s: &Settings) -> bool {
    !cfg.tree_upstream.is_empty() && s.hub.is_none() && s.follow != Some(false) && s.origin.as_ref().is_some_and(|o| official::same_tree(o, &cfg.tree_upstream))
}

/// The pkgver a package had, and the one the official tree brought it to,
/// until that is built.
pub fn raised(cfg: &Config, base: &str) -> Option<(String, String)> {
    let b = before(cfg, base)?;
    let to = b.raised?;
    let now = srcinfo::parse(&std::fs::read_to_string(cfg.tree().join(base).join(".SRCINFO")).ok()?).pkgver;
    (now == to).then_some((b.pkgver, to))
}

/// What kind of release a new official version is. One that can't be
/// placed (another scheme, an epoch) is treated like a major one.
pub fn kind(old: &str, new: &str, prereleases: bool) -> Kind {
    match releases::classify(old, new, prereleases) {
        Status::Newer { kind, .. } => kind,
        Status::Noise { why, .. } if why.starts_with("VCS") => Kind::Patch,
        _ => Kind::Major,
    }
}

/// Packages the official tree brought to the same new version that depend
/// on each other: one release (a qt6 one), published together or not at all.
pub fn released_together(cfg: &Config, tree: &Tree, base: &str, version: &str) -> BTreeMap<String, String> {
    let same: BTreeSet<String> = unsettled(cfg).into_iter().filter(|b| tree.pkgs.contains_key(b) && raised(cfg, b).is_some_and(|(_, to)| to == version)).collect();
    crate::daemon::connected_groups(tree, &same).into_iter().find(|g| g.contains(base)).unwrap_or_default().into_iter().map(|b| (b, version.to_string())).collect()
}

fn unsettled(cfg: &Config) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(cfg.data_dir.join("followed")) else { return vec![] };
    let mut v: Vec<String> = rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| hub::name_ok(n)).collect();
    v.sort();
    v
}

/// The daemon's part: fetch the official tree and take what changed.
pub fn cycle(cfg: &Config, state: &mut State) -> Result<()> {
    settle(cfg, state)?;
    if cfg.tree_upstream.is_empty() {
        return Ok(());
    }
    crate::state::phase(cfg, "looking at the official tree");
    let known = state.official.as_ref().and_then(official::trouble);
    let target = official::sync(cfg, state)?;
    if let Some(t) = state.official.as_ref().and_then(official::trouble).filter(|t| Some(t) != known.as_ref()) {
        println!("official tree: {t}");
    }
    let Some(target) = target else { return Ok(()) };
    let repo = Repo::of(cfg);
    let theirs = repo.packages(&target)?;
    let tree = Tree::load(cfg)?;
    // Most packages were taken at a few commits and didn't change since.
    let mut then: BTreeMap<&str, BTreeMap<String, String>> = BTreeMap::new();
    for pkg in tree.pkgs.values() {
        if !follows(cfg, &pkg.settings) {
            if let Some(st) = state.pkgs.get_mut(&pkg.base) {
                st.official = None;
            }
            continue;
        }
        let now = theirs.get(&pkg.base);
        let from = pkg.settings.origin_commit.as_str();
        if now.is_some() && then.entry(from).or_insert_with(|| repo.packages(from).unwrap_or_default()).get(&pkg.base) == now {
            if let Some(st) = state.pkgs.get_mut(&pkg.base) {
                st.official = None;
            }
            continue;
        }
        if let Err(e) = consider(cfg, state, &tree, pkg, &target, now, false) {
            println!("{}: official change not taken: {e:#}", pkg.base);
        }
        state.save(cfg)?;
    }
    state.save(cfg)
}

/// Look at what the official tree has for a package and do what's right.
/// `now`: a person asked for it, so policies and earlier failures don't count.
fn consider(cfg: &Config, state: &mut State, tree: &Tree, pkg: &Pkg, target: &str, theirs: Option<&String>, now: bool) -> Result<()> {
    let repo = Repo::of(cfg);
    let base = &pkg.base;
    let from = &pkg.settings.origin_commit;
    let known = state.pkgs.get(base).and_then(|s| s.official.clone());
    let Some(theirs) = theirs else {
        if known.is_none_or(|w| w.why != Why::Removed) {
            let (c, name) = repo.removal(target, base)?;
            let text = match name {
                Some(n) => format!("the official tree calls it {n} now; yours stays (to change over: buildbot add {n})"),
                None => "the official tree dropped it; yours stays".to_string(),
            };
            println!("{base}: {text} ({} {})", short(&c.commit), c.subject);
            wait(state, base, Waiting { text, ..waiting(Why::Removed, &c, "", "") });
        }
        return Ok(());
    };
    if from == target {
        state.pkg(base).official = None;
        return Ok(());
    }
    if !repo.has(from) {
        let c = Change { commit: target.into(), subject: String::new(), body: String::new(), security: false };
        wait(state, base, Waiting { text: format!("its origin_commit, {from:?}, isn't in the official tree: buildbot follow {base} --mine or --official"), ..waiting(Why::Refused, &c, theirs, "") });
        return Ok(());
    }
    // Ours is from a newer commit than the newest one that counts.
    if repo.is_ancestor(target, from) || repo.packages(from)?.get(base) == Some(theirs) {
        state.pkg(base).official = None;
        return Ok(());
    }
    let changes = repo.changes(Some(from), target, base)?;
    let newest = changes.first().context("the official copy differs, but no commit says why")?;
    // The one that says it's about security names the lot.
    let lead = changes.iter().find(|c| c.security).unwrap_or(newest);
    let yours = merge::id(&merge::read(&pkg.dir)?);
    let same = known.as_ref().is_some_and(|w| w.theirs == *theirs && w.yours == yours);
    if !now && same && known.as_ref().is_some_and(|w| [Why::Conflict, Why::Refused, Why::Failed].contains(&w.why)) {
        return Ok(());
    }
    let mark = if lead.security { "SECURITY: " } else { "" };
    let hold = |state: &mut State, why: Why, text: String| {
        let text = hub::printable(&text);
        if !same || known.as_ref().is_some_and(|w| w.why != why || w.text != text) {
            println!("{base}: {mark}official change {} not taken: {text} ({})", short(&lead.commit), lead.subject);
        }
        wait(state, base, Waiting { text, ..waiting(why, lead, theirs, &yours) });
        Ok(())
    };
    if !now && pkg.settings.pinned {
        return hold(state, Why::Policy, "it's pinned to a commit".into());
    }
    if !now && pkg.settings.policy == "manual" {
        return hold(state, Why::Policy, "automatic updates are off".into());
    }
    let theirs_now = match repo.copy(target, base)? {
        Copy::Files(f) => f,
        Copy::Refused(why) => return hold(state, Why::Refused, why),
        Copy::Gone => bail!("it's in the official tree and it isn't"),
    };
    let then = match repo.copy(from, base)? {
        Copy::Files(f) => f,
        // Nothing to compare with: every difference is a conflict.
        _ => Default::default(),
    };
    let ready = match merge::merge(cfg, base, &pkg.dir, &then, &theirs_now) {
        Ok(Outcome::Nothing) => {
            let mut s = pkg.settings.clone();
            s.origin_commit = newest.commit.clone();
            s.write(&pkg.dir)?;
            state.pkg(base).official = None;
            treegit::note(format!("{base}: has everything of the official {} already", short(&newest.commit)));
            return Ok(());
        }
        Ok(Outcome::Conflict(what)) => return hold(state, Why::Conflict, format!("it and your changes clash in {what}")),
        Ok(Outcome::Refused(why)) => return hold(state, Why::Refused, why),
        Ok(Outcome::Ready(r)) => r,
        Err(e) => return hold(state, Why::Later, format!("{e:#}").lines().next().unwrap_or("").to_string()),
    };
    // What a new version has to wait for, a new official one does too.
    let held = if now || !ready.raise {
        None
    } else if pkg.settings.policy == "hold-majors" && ops::must_stage(cfg, pkg, kind(&pkg.info.pkgver, &ready.info.pkgver, pkg.settings.prereleases)) {
        Some((Why::Policy, format!("{} is a major release", ready.info.pkgver)))
    } else if !lead.security && pkg.settings.update_days.is_some_and(|d| util::now() < state.pkg(base).updated_at + d as u64 * 86400) {
        Some((Why::Policy, "it updates every few days (update-days)".into()))
    } else {
        None
    };
    let held = held.or_else(|| missing(cfg, tree, pkg, &ready.info).map(|m| (Why::Missing, format!("it needs {m}, which your tree lacks"))));
    if let Some((why, text)) = held {
        util::remove_dir(&ready.dir)?;
        return hold(state, why, text);
    }
    take(cfg, state, pkg, &ready, &changes, lead, &waiting(Why::Failed, lead, theirs, &yours))
}

fn waiting(why: Why, c: &Change, theirs: &str, yours: &str) -> Waiting {
    Waiting { why, commit: c.commit.clone(), subject: c.subject.clone(), security: c.security, text: String::new(), log: String::new(), at: util::now(), theirs: theirs.into(), yours: yours.into() }
}

fn wait(state: &mut State, base: &str, mut w: Waiting) {
    let st = state.pkg(base);
    // Since when, not since the last look.
    if let Some(before) = st.official.as_ref().filter(|b| b.why == w.why && b.commit == w.commit) {
        w.at = before.at;
    }
    st.official = Some(w);
}

/// What the package newly needs that no tree package gives. (A library's
/// own name, `libfoo.so`, is only known once its package is built.)
fn missing(cfg: &Config, tree: &Tree, pkg: &Pkg, info: &srcinfo::SrcInfo) -> Option<String> {
    let prov = tree.providers();
    let stand_in = cfg.chroot_native.get("stand_in").and_then(|t| t.as_table());
    let mut checks = pkg.info.check_deps.clone();
    checks.extend(pkg.info.deps.iter().cloned());
    let new: Vec<&str> = info
        .deps
        .iter()
        .chain(info.check_deps.iter().filter(|_| crate::build::runs_checks(cfg, pkg)))
        .filter(|d| !checks.contains(d) && !prov.contains_key(*d) && !d.contains(".so"))
        .filter(|d| !info.pkgnames.contains(d) && !info.provides.contains(d) && !stand_in.is_some_and(|t| t.contains_key(*d)))
        .map(String::as_str)
        .collect();
    (!new.is_empty()).then(|| new.join(", "))
}

fn commit_tree(cfg: &Config) -> Result<()> {
    if cfg.tree_history { treegit::commit(&cfg.tree(), false) } else { Ok(()) }
}

/// Put a merged change into the tree, keeping what was there until it has built.
fn take(cfg: &Config, state: &mut State, pkg: &Pkg, ready: &merge::Ready, changes: &[Change], lead: &Change, failed: &Waiting) -> Result<()> {
    let base = &pkg.base;
    let (old, new) = (pkg.info.full_version(), ready.info.full_version());
    let mut s = pkg.settings.clone();
    s.origin = Some(cfg.tree_upstream.clone());
    s.origin_commit = changes[0].commit.clone();
    s.write(&ready.dir)?;
    // What this buildbot did before gets its own commit.
    commit_tree(cfg)?;
    if old != new {
        let st = state.pkg(base);
        let after = merge::id(&merge::read(&ready.dir)?);
        let to = ready.raise.then(|| ready.info.pkgver.clone());
        let b = match before(cfg, base) {
            // One that hasn't built is still underneath: the copy from
            // before that is the one to go back to.
            Some(b) => Before { raised: to.or(b.raised.clone()).filter(|v| *v != b.pkgver), after, at: util::now(), change: failed.clone(), ..b },
            None => {
                let dir = before_dir(cfg, base);
                let tmp = dir.with_file_name(format!(".{base}"));
                util::remove_dir(&dir)?;
                util::remove_dir(&tmp)?;
                util::copy_dir(&pkg.dir, &tmp.join("files"))?;
                std::fs::rename(&tmp, &dir)?;
                Before { at: util::now(), change: failed.clone(), pkgver: pkg.info.pkgver.clone(), raised: to, version: old.clone(), after, build_failed: st.build_failed.clone(), bump_failed: st.bump_failed.clone(), held_major: st.held_major.clone() }
            }
        };
        let file = before_dir(cfg, base).join("before.json");
        std::fs::write(file.with_extension("tmp"), serde_json::to_string_pretty(&b)?)?;
        std::fs::rename(file.with_extension("tmp"), &file)?;
    }
    ops::swap(cfg, &pkg.dir, &ready.dir)?;

    let mut about = vec![];
    if changes.len() > 1 {
        about.push("Official commits in it:".to_string());
        about.extend(changes.iter().take(20).map(|c| format!("  {} {}", short(&c.commit), c.subject)));
        if changes.len() > 20 {
            about.push(format!("  and {} more", changes.len() - 20));
        }
    }
    if !ready.merged.is_empty() {
        about.push(format!("Merged with this server's own changes: {}", ready.merged.join(", ")));
    }
    about.extend(ready.unusual.iter().map(|u| format!("Look at this: {u}")));
    about.push(format!("From the official tree: {} {}", cfg.tree_upstream, lead.commit));
    if lead.security && !lead.body.to_lowercase().contains("security: yes") {
        about.push("Security: yes".into());
    }
    if cfg.tree_history {
        treegit::commit_one(&cfg.tree(), &lead.subject, &lead.body, &about.join("\n"))?;
    }

    let mark = if lead.security { "SECURITY: " } else { "" };
    let how = if ready.merged.is_empty() { String::new() } else { format!(", merged with your changes in {}", ready.merged.join(", ")) };
    let version = if old == new { format!("{old}, nothing to build") } else { format!("{old} -> {new}") };
    println!("{base}: {mark}official change {} taken{how}: {} ({version})", short(&lead.commit), lead.subject);
    for u in &ready.unusual {
        println!("  look at this: {u}");
    }
    let st = state.pkg(base);
    st.official = None;
    st.followed = Some(Taken { commit: lead.commit.clone(), subject: lead.subject.clone(), security: lead.security, merged: ready.merged.clone(), unusual: ready.unusual.clone(), at: util::now() });
    if ready.raise {
        st.updated_at = util::now();
    }
    state.save(cfg)
}

/// See what became of the changes that were taken: one that built is done,
/// one that didn't comes out again, as a failed bump does.
pub fn settle(cfg: &Config, state: &mut State) -> Result<()> {
    for base in unsettled(cfg) {
        let done = || util::remove_dir(&before_dir(cfg, &base));
        let dir = cfg.tree().join(&base);
        let Some(b) = before(cfg, &base).filter(|_| util::build_file(&dir).exists()) else {
            done()?;
            continue;
        };
        let saved = before_dir(cfg, &base).join("files");
        let version = srcinfo::parse(&std::fs::read_to_string(dir.join(".SRCINFO")).unwrap_or_default()).full_version();
        let now = merge::id(&merge::read(&dir)?);
        let st = state.pkg(&base);
        // Built, or never put in the tree (killed right before that).
        if st.built.as_deref() == Some(version.as_str()) || (version == b.version && now == merge::id(&merge::read(&saved)?)) {
            done()?;
            continue;
        }
        // Trouble around a build (a download, the chroot) is tried again
        // within 6 hours and says nothing about the change.
        let built = st.build_failed.as_ref().filter(|f| f.version == version && (f.retry_at == 0 || f.retry_at.saturating_sub(f.at) > 6 * 3600)).map(|f| (f.reason.clone(), f.log.clone()));
        let raise = b.raised.as_deref();
        let bumped = st.bump_failed.as_ref().filter(|f| Some(f.version.as_str()) == raise && f.at >= b.at && f.retry_at == 0).map(|f| (f.reason.clone(), f.log.clone()));
        let staged = st.held_major.as_ref().filter(|h| Some(h.upstream.as_str()) == raise && h.at >= b.at).map(|h| (h.reason.clone(), String::new()));
        let Some((reason, log)) = built.or(bumped).or(staged) else { continue };
        if now != b.after {
            // Edited since: it's no longer the official change that failed.
            done()?;
            continue;
        }
        fall_back(cfg, state, &base, b, &saved, &version, reason, log)?;
        done()?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn fall_back(cfg: &Config, state: &mut State, base: &str, b: Before, saved: &Path, version: &str, reason: String, log: String) -> Result<()> {
    let dir = cfg.tree().join(base);
    let new = cfg.work().join(format!("follow-{base}"));
    util::remove_dir(&new)?;
    util::copy_dir(saved, &new)?;
    // Settings changed since stay; where it is from goes back.
    let was = Settings::read(saved)?;
    let mut s = Settings::read(&dir)?;
    (s.origin, s.origin_commit) = (was.origin, was.origin_commit);
    s.write(&new)?;
    commit_tree(cfg)?;
    ops::swap(cfg, &dir, &new)?;
    println!("  official change {} rolled back: back on {}", short(&b.change.commit), b.version);
    if cfg.tree_history {
        treegit::commit_one(&cfg.tree(), &format!("{base}: the official change {} doesn't build, rolled back", short(&b.change.commit)), "", &format!("{version}: {reason}"))?;
    }
    let st = state.pkg(base);
    (st.build_failed, st.bump_failed, st.held_major) = (b.build_failed, b.bump_failed, b.held_major);
    st.transient = 0;
    st.followed = None;
    // The same release with the old build file wouldn't do better.
    if let Some(v) = b.raised.filter(|_| st.bump_failed.is_none() && st.held_major.is_none()) {
        st.bump_failed = Some(Failure { version: v, reason: reason.clone(), log: log.clone(), at: util::now(), pkgbuild: util::pkgbuild_id(&dir), retry_at: 0 });
    }
    st.official = Some(Waiting { text: format!("{version} doesn't build: {reason}"), log, at: util::now(), ..b.change });
    state.save(cfg)
}

/// `buildbot retry`: take the official change of these packages again.
pub fn again(cfg: &Config, state: &mut State, names: &[String]) -> Result<()> {
    let Ok(target) = official::current(cfg, state) else { return Ok(()) };
    let tree = Tree::load(cfg)?;
    for pkg in names.iter().filter_map(|n| tree.get(n)) {
        if follows(cfg, &pkg.settings) && state.pkgs.get(&pkg.base).and_then(|s| s.official.as_ref()).is_some_and(|w| w.why == Why::Failed) {
            consider(cfg, state, &tree, pkg, &target, Repo::of(cfg).packages(&target)?.get(&pkg.base), true)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// taking packages from it
// ---------------------------------------------------------------------------

/// The commit of the official tree a copy is of, whatever its version is:
/// the newest one whose files are all the same.
fn taken_at(repo: &Repo, target: &str, base: &str, files: &official::Files) -> Result<Option<Change>> {
    let id = merge::id(files);
    for c in repo.changes(None, target, base)?.into_iter().take(HISTORY) {
        if let Copy::Files(f) = repo.copy(&c.commit, base)?
            && merge::id(&f) == id
        {
            return Ok(Some(c));
        }
    }
    Ok(None)
}

/// A directory just put into the tree: one that is the official tree's copy
/// (from a clone of it, say) follows it from here on.
pub fn recognise(cfg: &Config, base: &str) -> Result<()> {
    let dir = cfg.tree().join(base);
    let mut s = Settings::read(&dir)?;
    let Ok(target) = official::current(cfg, &State::load(cfg)?) else { return Ok(()) };
    if s.hub.is_some() || s.follow == Some(false) {
        return Ok(());
    }
    let repo = Repo::of(cfg);
    if !repo.packages(&target)?.contains_key(base) {
        return Ok(());
    }
    match taken_at(&repo, &target, base, &merge::read(&dir)?)? {
        Some(c) if s.origin_commit == c.commit => {}
        Some(c) => {
            println!("  it's the official tree's copy at {}: it follows the tree from here on", short(&c.commit));
            (s.origin, s.origin_commit) = (Some(cfg.tree_upstream.clone()), c.commit);
            s.write(&dir)?;
        }
        None if s.origin.is_none() => println!("  the official tree has a {base} too; to take its changes: buildbot follow {base}"),
        None => {}
    }
    Ok(())
}

/// Put packages of the official tree into this one, with what they need
/// that this tree lacks. Call with the lock held.
pub fn add(cfg: &Config, state: &mut State, names: &[String], yes: bool) -> Result<()> {
    if cfg.tree_upstream.is_empty() {
        bail!("{}: no such directory (and no official tree to look in: tree_upstream in /etc/buildbot.toml names one)", names.join(", "));
    }
    let target = match official::sync(cfg, state) {
        Ok(Some(t)) => t,
        Ok(None) => official::current(cfg, state)?,
        Err(e) => return Err(e.context("fetching the official tree")),
    };
    let repo = Repo::of(cfg);
    let all = repo.packages(&target)?;
    let makers = repo.makers(&target)?;
    // The build file a package's name stands for.
    let maker = |n: &str| if all.contains_key(n) { Some(n.to_string()) } else { makers.get(n).filter(|b| all.contains_key(*b)).cloned() };
    let mut wanted: Vec<String> = vec![];
    for n in names {
        let Some(bundle) = n.strip_prefix('@') else {
            wanted.push(maker(n).with_context(|| format!("neither a directory here nor a package of the official tree: {n}"))?);
            continue;
        };
        let bundles = repo.bundles(&target)?;
        let Some(b) = bundles.iter().find(|b| b.name == bundle) else {
            let list: Vec<String> = bundles.iter().map(|b| format!("\n  @{:<16} {}", b.name, hub::printable(&b.description))).collect();
            bail!("the official tree has no bundle {n}{}", if list.is_empty() { String::new() } else { format!("; it has{}", list.concat()) });
        };
        let (there, gone): (Vec<_>, Vec<_>) = b.packages.iter().map(|p| (p, maker(p))).partition(|(_, m)| m.is_some());
        if !gone.is_empty() {
            println!("@{bundle}: not in the official tree: {}", gone.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>().join(", "));
        }
        for base in there.into_iter().filter_map(|(_, m)| m) {
            if !wanted.contains(&base) {
                wanted.push(base);
            }
        }
    }
    let names = &wanted;
    let mut todo: Vec<(String, Option<String>)> = names.iter().rev().map(|n| (n.clone(), None)).collect();
    let mut seen = BTreeSet::new();
    let mut lacking = BTreeSet::new();
    // Everything it takes is laid out first, so what's to come can be said
    // before the tree changes.
    let place = cfg.work().join(format!("follow-add-{}", std::process::id()));
    let mut new: Vec<(String, String, Option<String>)> = vec![];
    let mut tree = Tree::load(cfg)?;
    let laid = (|| -> Result<()> {
        while let Some((base, needed_by)) = todo.pop() {
            if !seen.insert(base.clone()) {
                continue;
            }
            if cfg.tree().join(&base).exists() {
                println!("{base}: in the tree already (to replace yours with the official copy: buildbot follow {base} --official)");
                continue;
            }
            let files = match repo.copy(&target, &base)? {
                Copy::Files(f) => f,
                Copy::Refused(why) => bail!("{base}: not taken: {why}"),
                Copy::Gone => bail!("{base} isn't in the official tree"),
            };
            let at = repo.changes(None, &target, &base)?.into_iter().next().map_or(target.clone(), |c| c.commit);
            let dir = place.join(&base);
            merge::lay_out_at(&dir, &files)?;
            Settings { origin: Some(cfg.tree_upstream.clone()), origin_commit: at.clone(), ..Settings::new() }.write(&dir)?;
            util::chown(&cfg.build_user, &dir)?;
            new.push((base.clone(), at, needed_by));
            tree = Tree::load_with(cfg, &new.iter().map(|(b, ..)| place.join(b)).collect::<Vec<_>>())?;
            let prov = tree.providers();
            let Some(p) = tree.pkgs.get(&base) else { bail!("{base}: {}", tree.broken.get(&base).map_or("can't be read", |w| w)) };
            for d in p.info.deps.iter().filter(|d| !prov.contains_key(*d)) {
                match maker(d) {
                    Some(m) => todo.push((m, Some(base.clone()))),
                    // A library the build chroot has from its own packages.
                    None if d.contains(".so") => {}
                    None => {
                        lacking.insert(format!("{d} ({base})"));
                    }
                }
            }
        }
        if cfg.add_ask_over > 0 && new.len() > cfg.add_ask_over && !yes {
            let mut list: Vec<&str> = new.iter().map(|(b, ..)| b.as_str()).collect();
            list.sort();
            println!("{} would put {} packages in the tree (with what {} needs that the tree lacks), and buildbot builds them all:", names.join(", "), new.len(), if names.len() == 1 { "it" } else { "they" });
            println!("  {}", ui::clip(&list.join(" "), 1200));
            if cfg!(test) || !std::io::stdin().is_terminal() {
                bail!("not added: more than add_ask_over ({}) packages, and no terminal to ask on (`buildbot add --yes` takes them)", cfg.add_ask_over);
            }
            print!("Add all {}? [y/N] ", new.len());
            std::io::stdout().flush()?;
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            if !matches!(line.trim().to_lowercase().as_str(), "y" | "yes") {
                bail!("not added");
            }
        }
        let added: BTreeSet<String> = new.iter().map(|(b, ..)| b.clone()).collect();
        let plan = loops::plan(cfg, state, &tree, ops::pending(cfg, state, &tree, false), false);
        for line in loops::foresee(&tree, &plan, &added) {
            println!("{line}");
        }
        for (base, at, needed_by) in &new {
            ops::put(cfg, &place.join(base), Some(base))?;
            println!("{base}: in the tree, from the official tree at {}{}", short(at), needed_by.as_ref().map(|n| format!(" ({n} needs it)")).unwrap_or_default());
        }
        Ok(())
    })();
    util::remove_dir(&place)?;
    laid?;
    if !lacking.is_empty() {
        println!("needed, and neither here nor in the official tree under that name: {}", lacking.into_iter().collect::<Vec<_>>().join(", "));
    }
    Ok(())
}

/// What `buildbot follow` was asked to do.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Do {
    /// Say how it stands; record where a package is from when nothing does.
    Look { yes: bool },
    Take,
    Mine,
    Official,
}

/// `buildbot follow <pkg>`.
pub fn follow(cfg: &Config, name: &str, what: Do) -> Result<()> {
    let tree = Tree::load(cfg)?;
    let pkg = tree.get(name).with_context(|| format!("'{name}' is not in the tree"))?;
    let base = &pkg.base;
    if let Some(page) = &pkg.settings.hub {
        bail!("{base} comes from a hub and follows its submission there ({page}). To take the official tree's instead: buildbot drop {base}, then buildbot add {base}");
    }
    let state = State::load(cfg)?;
    let target = official::current(cfg, &state)?;
    let repo = Repo::of(cfg);
    let Some(theirs) = repo.packages(&target)?.get(base).cloned() else { bail!("the official tree has no {base}") };
    let files = match repo.copy(&target, base)? {
        Copy::Files(f) => f,
        Copy::Refused(why) => bail!("the official {base} can't be taken: {why}"),
        Copy::Gone => bail!("the official tree has no {base}"),
    };
    let newest = repo.changes(None, &target, base)?.into_iter().next().context("no official commit has it")?;
    let known = follows(cfg, &pkg.settings) || (pkg.settings.follow == Some(false) && pkg.settings.origin.is_some());
    if let Do::Look { yes } = what {
        if known {
            return look(&state, pkg, &repo, &newest);
        }
        let ours = merge::read(&pkg.dir)?;
        let at = match taken_at(&repo, &target, base, &ours)? {
            Some(c) => {
                let since = repo.changes(Some(&c.commit), &target, base)?.len();
                println!("{base}: yours is the official copy at {} ({}), {}", short(&c.commit), c.subject, if since == 0 { "the newest".to_string() } else { format!("{since} official change{} behind", if since == 1 { "" } else { "s" }) });
                c.commit
            }
            None => {
                show(base, &pkg.dir, &files, &newest.commit)?;
                println!("\nWhat differs counts as your own changes from here on: they stay, and official changes from {} on are merged into them.", short(&newest.commit));
                newest.commit.clone()
            }
        };
        println!("Following {}, its later changes go into this build file and are built without asking.", cfg.tree_upstream);
        if !yes {
            if !std::io::stdin().is_terminal() {
                bail!("not following: there is no terminal to ask on (--yes answers it)");
            }
            print!("Follow it? [y/N] ");
            std::io::stdout().flush()?;
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            if !matches!(line.trim().to_lowercase().as_str(), "y" | "yes") {
                println!("not following");
                return Ok(());
            }
        }
        let _l = crate::state::Lock::acquire_wait(cfg)?;
        record(cfg, base, &at)?;
        println!("{base}: follows the official tree from {}", short(&at));
        return Ok(());
    }

    let _l = crate::state::Lock::acquire_wait(cfg)?;
    let mut state = State::load(cfg)?;
    let tree = Tree::load(cfg)?;
    let pkg = tree.pkgs.get(base).with_context(|| format!("'{base}' left the tree"))?;
    match what {
        Do::Look { .. } => {}
        Do::Mine => {
            record(cfg, base, &newest.commit)?;
            state.pkg(base).official = None;
            println!("{base}: yours stays as it is; official changes after {} are taken", short(&newest.commit));
        }
        Do::Take => {
            if !follows(cfg, &pkg.settings) {
                bail!("{base} doesn't follow the official tree (buildbot follow {base})");
            }
            let was = state.pkgs.get(base).and_then(|s| s.followed.as_ref()).map(|t| t.at);
            state.pkg(base).official = None;
            consider(cfg, &mut state, &tree, pkg, &target, Some(&theirs), true)?;
            if state.pkgs.get(base).is_some_and(|s| s.official.is_none() && s.followed.as_ref().map(|t| t.at) == was) {
                println!("{base}: nothing to take, it has everything up to {}", short(&newest.commit));
            }
        }
        Do::Official => {
            // As if nobody had changed it: then all of theirs goes in, and
            // a version buildbot bumped to stays.
            let ours = merge::read(&pkg.dir)?;
            match merge::merge(cfg, base, &pkg.dir, &ours, &files)? {
                Outcome::Ready(r) => {
                    let lead = Change { subject: format!("{base}: the official copy in place of this server's"), body: String::new(), security: false, ..newest.clone() };
                    let yours = merge::id(&ours);
                    take(cfg, &mut state, pkg, &r, std::slice::from_ref(&lead), &lead, &waiting(Why::Failed, &newest, &theirs, &yours))?;
                }
                Outcome::Nothing => {
                    record(cfg, base, &newest.commit)?;
                    state.pkg(base).official = None;
                    println!("{base}: is the official copy at {} already", short(&newest.commit));
                }
                Outcome::Conflict(why) | Outcome::Refused(why) => bail!("{base}: the official copy can't be taken: {why}"),
            }
            let dir = cfg.tree().join(base);
            let mut s = Settings::read(&dir)?;
            if s.follow.take().is_some() {
                s.write(&dir)?;
            }
        }
    }
    state.save(cfg)
}

fn record(cfg: &Config, base: &str, commit: &str) -> Result<()> {
    let dir = cfg.tree().join(base);
    let mut s = Settings::read(&dir)?;
    (s.origin, s.origin_commit, s.follow) = (Some(cfg.tree_upstream.clone()), commit.to_string(), None);
    treegit::note(format!("{base}: follows the official tree from {}", short(commit)));
    s.write(&dir)
}

fn look(state: &State, pkg: &Pkg, repo: &Repo, newest: &Change) -> Result<()> {
    let base = &pkg.base;
    let from = &pkg.settings.origin_commit;
    println!("{base}: from {} at {}", pkg.settings.origin.as_deref().unwrap_or(""), short(from));
    if pkg.settings.follow == Some(false) {
        println!("  its changes stay out (buildbot set {base} follow on)");
        return Ok(());
    }
    let waits = state.pkgs.get(base).and_then(|s| s.official.as_ref());
    match waits {
        Some(w) => {
            println!("  {}official change {} waits: {}", if w.security { "SECURITY: " } else { "" }, short(&w.commit), w.text);
            println!("  {}", w.subject);
            for l in way_out(base, w) {
                println!("  {l}");
            }
        }
        None if repo.has(from) && !repo.changes(Some(from), &newest.commit, base)?.is_empty() => println!("  official change {} is taken at the next cycle: {}", short(&newest.commit), newest.subject),
        None => println!("  it has everything up to {}", short(&newest.commit)),
    }
    if waits.is_none_or(|w| ![Why::Conflict, Why::Refused].contains(&w.why)) {
        println!("  what differs: buildbot diff {base}");
    }
    Ok(())
}

/// How a person settles a change that waits.
pub fn way_out(base: &str, w: &Waiting) -> Vec<String> {
    match w.why {
        Why::Conflict | Why::Refused => vec![format!("see both: buildbot diff {base}"), format!("keep yours, with what you want of theirs put in: buildbot follow {base} --mine"), format!("or take theirs: buildbot follow {base} --official")],
        Why::Missing => vec![format!("add what it needs (buildbot add <package>), and the next cycle takes it; or keep yours: buildbot follow {base} --mine")],
        Why::Policy => vec![format!("take it: buildbot follow {base} --take")],
        Why::Failed => vec![format!("tried again when the official copy or yours changes; now: buildbot retry {base}")],
        Why::Later => vec!["tried again at the next cycle".into()],
        Why::Removed => vec![],
    }
}

/// `buildbot diff <pkg>`.
pub fn diff(cfg: &Config, name: &str) -> Result<()> {
    let tree = Tree::load(cfg)?;
    let pkg = tree.get(name).with_context(|| format!("'{name}' is not in the tree"))?;
    let target = official::current(cfg, &State::load(cfg)?)?;
    let repo = Repo::of(cfg);
    let files = match repo.copy(&target, &pkg.base)? {
        Copy::Files(f) => f,
        Copy::Refused(why) => bail!("the official {} can't be read: {why}", pkg.base),
        Copy::Gone => bail!("the official tree has no {}", pkg.base),
    };
    let at = repo.changes(None, &target, &pkg.base)?.into_iter().next().map_or(target, |c| c.commit);
    show(&pkg.base, &pkg.dir, &files, &at)
}

/// Print what this server's copy differs in from the official one.
fn show(base: &str, dir: &Path, theirs: &official::Files, at: &str) -> Result<()> {
    let tmp = std::env::temp_dir().join(format!("buildbot-diff-{}", std::process::id()));
    std::fs::create_dir(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    let text = merge::lay_out_at(&tmp.join(base), theirs).and_then(|_| hub::diff_named(&tmp.join(base), dir, "official", "yours", &["keys"]));
    util::remove_dir(&tmp)?;
    let text = text?;
    if text.is_empty() {
        println!("{base}: yours is the official copy at {}", short(at));
    } else {
        println!("{base}: the official copy at {} (-) and yours (+)", short(at));
        print!("{}", if ui::on() { hub::colored(&text) } else { text });
    }
    Ok(())
}
