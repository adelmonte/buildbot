//! The daemon: every check_interval, build what's pending, check upstream,
//! auto-bump patch/minor releases, stage big ones, and retry what failed
//! when something changed (new upstream version or an edited build file).

use crate::config::Config;
use crate::releases::{self, Kind, Status};
use crate::ops;
use crate::state::{Lock, State};
use crate::tree::Tree;
use crate::util;
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};

/// Remember which packages' release checks failed, since when and how often
/// in a row; an answer (from the package's own source) forgets it.
fn remember_failures(state: &mut State, checks: &[releases::Check], now: u64) {
    for c in checks {
        let failed = match (&c.status, &c.fallback_for) {
            (Status::Error(e), _) => Some((e, false)),
            (_, Some(e)) => Some((e, true)),
            _ => None,
        };
        let st = state.pkg(&c.base);
        st.check_failing = failed.map(|(error, fallback)| {
            let before = st.check_failing.take().unwrap_or_default();
            crate::state::CheckFailure { since: if before.checks == 0 { now } else { before.since }, error: error.clone(), checks: before.checks + 1, fallback }
        });
    }
}

/// Ask upstream about every tree package and remember what it said.
fn upstream_check(cfg: &Config, state: &mut State) -> Result<Vec<releases::Check>> {
    let tree = Tree::load(cfg)?;
    let checks = match releases::check(cfg, &tree, &[]) {
        Ok(c) => c,
        Err(e) => {
            // Building what's pending goes on; `buildbot status` says this.
            println!("release check failed: {e:#}");
            state.check_failed = Some(format!("{e:#}"));
            state.save(cfg)?;
            return Ok(vec![]);
        }
    };
    state.check_failed = None;
    state.last_check = util::now();
    // A failed or held bump is moot once the tree reached that version
    // another way (edited by hand).
    for (b, st) in state.pkgs.iter_mut() {
        let Some(p) = tree.pkgs.get(b) else { continue };
        let reached = |v: &str| releases::reached(&p.info.pkgver, v);
        if st.bump_failed.as_ref().is_some_and(|f| reached(&f.version)) {
            st.bump_failed = None;
        }
        // (A hold without a version is a failed rebuild, not a release.)
        if st.held_major.as_ref().is_some_and(|h| !h.upstream.is_empty() && reached(&h.upstream)) {
            st.held_major = None;
        }
    }
    for c in &checks {
        state.pkg(&c.base).upstream = match &c.status {
            Status::Newer { version, .. } => Some(version.clone()),
            Status::Current => Some(c.current.clone()),
            _ => None,
        };
    }
    remember_failures(state, &checks, util::now());
    let newer = if cfg.hub_updates { crate::hub::newer(&tree) } else { vec![] };
    state.pkgs.values_mut().for_each(|s| s.hub_newer = None);
    for (b, page) in newer {
        state.pkg(&b).hub_newer = Some(page);
    }
    state.save(cfg)?;
    Ok(checks)
}

/// One full cycle. Also what `buildbot cycle` runs once by hand. `daemon`: when
/// buildbot is busy, start as soon as it's free (otherwise a long build
/// across every hourly start would keep it from ever checking), and start
/// builds only when `build_hours` and `on_battery` allow: everything else
/// in the cycle goes on, and what wasn't started waits for a later cycle.
pub fn cycle(cfg: &Config, daemon: bool) -> Result<()> {
    let _lock = if daemon { Lock::acquire_wait(cfg)? } else { Lock::acquire(cfg)? };
    let mut state = State::load(cfg)?;
    state.builds_held = false;
    let began = util::now();
    println!("== cycle {} ==", util::fmt_time(began));
    let stopped = |e: &anyhow::Error| e.to_string() == crate::build::STOPPED;
    crate::treegit::subject(format!("Daemon cycle {}", util::fmt_time(util::now())));
    ops::prune_logs(cfg);
    // What was asked for while buildbot was busy runs first, and again between
    // builds (a drop saves its build).
    crate::queue::drain(cfg, &mut state)?;

    // Drop what no client has any more.
    crate::state::phase(cfg, "dropping what no client has");
    if let Err(e) = crate::track::apply(cfg, &mut state) {
        println!("tracking error: {e:#}");
    }
    if let Err(e) = ops::prune_unused(cfg) {
        println!("prune error: {e:#}");
    }

    // The official tree's changes, before the check for new releases: one
    // that brings a release saves buildbot the bump.
    if let Err(e) = crate::follow::cycle(cfg, &mut state) {
        println!("official tree: {e:#}");
    }

    // 1. Upstream check first, so new releases are known (and shown by
    //    `buildbot status`) even while a long backlog builds.
    crate::state::phase(cfg, "checking for new releases");
    println!("checking for new releases");
    let mut checks = upstream_check(cfg, &mut state)?;
    crate::state::phase(cfg, "between builds");

    // 2. Anything in the tree not built yet (new packages, edits),
    //    and what a rebuild_with package's new version calls for.
    if let Err(e) = ops::rebuild_with(cfg, &mut state) {
        println!("rebuild_with error: {e:#}");
    }
    // An error here (the chroot can't be updated, say) mustn't keep new
    // releases from being tried.
    match ops::build_many(cfg, &mut state, &[], false, daemon) {
        Ok((ok, bad)) if ok + bad > 0 => println!("pending builds: {ok} ok, {bad} failed"),
        Ok(_) => {}
        Err(e) if stopped(&e) => {
            state.save(cfg)?;
            return Err(e);
        }
        Err(e) => println!("pending builds: {e:#}"),
    }
    state.save(cfg)?;
    // That can take days: check again before acting on stale results.
    if util::now() >= state.last_check + cfg.check_interval_secs {
        checks = upstream_check(cfg, &mut state)?;
    }

    // 3. Act on newer versions. Work out which ones are allowed to go now.
    let tree = Tree::load(cfg)?;
    let mut singles: Vec<(String, String, Kind)> = vec![];
    let mut taken_before: BTreeMap<String, u64> = BTreeMap::new();
    for c in &checks {
        let Status::Newer { version, kind } = &c.status else { continue };
        let Some(pkg) = tree.pkgs.get(&c.base) else { continue };
        if pkg.settings.pinned {
            continue;
        }
        let staged = ops::must_stage(cfg, pkg, *kind);
        match pkg.settings.policy.as_str() {
            "manual" => continue,
            "hold-majors" if staged => {
                state.pkg(&c.base).held_back = true;
                continue;
            }
            // Everything else goes now, libraries included: a build that
            // drops a soname, or a major release, rebuilds what links it
            // through staging, and a failure keeps the old set.
            _ => {}
        }
        state.pkg(&c.base).held_back = false;
        // One that only updates every so many days waits its time out.
        if pkg.settings.update_days.is_some_and(|d| util::now() < state.pkg(&c.base).updated_at + d as u64 * 86400) {
            continue;
        }
        // Don't retry a failure until upstream moved on, the build file was
        // edited, or its retry timer ran out.
        let st = state.pkgs.get(&c.base).cloned().unwrap_or_default();
        let blocked_bump = st.bump_failed.as_ref().is_some_and(|f| f.version == *version && f.blocks());
        let blocked_held = st.held_major.as_ref().is_some_and(|h| h.upstream == *version);
        if blocked_bump || blocked_held {
            let now = util::pkgbuild_id(&pkg.dir);
            let old = st.bump_failed.as_ref().map(|f| f.pkgbuild.clone())
                .or(st.held_major.as_ref().map(|h| h.pkgbuild.clone()))
                .unwrap_or_default();
            let other = blocked_held
                && st.held_major.as_ref().is_some_and(|h| h.failed_edited(|b| tree.pkgs.get(b).map(|p| util::pkgbuild_id(&p.dir))));
            if now == old && !other {
                continue;
            }
            let whose = if now == old { "a build file that failed with it was" } else { "build file" };
            println!("{}: {whose} edited since the last failure, retrying", c.base);
        }
        taken_before.insert(c.base.clone(), state.pkg(&c.base).updated_at);
        state.pkg(&c.base).updated_at = util::now();
        singles.push((c.base.clone(), version.clone(), *kind));
    }

    // Plain bumps of packages that depend on each other (a qt6 release, say)
    // are staged together so clients never get half the set.
    let plain: BTreeSet<String> = singles
        .iter()
        .filter(|(b, _, k)| !ops::must_stage(cfg, &tree.pkgs[b], *k))
        .map(|(b, _, _)| b.clone())
        .collect();
    let groups = connected_groups(&tree, &plain);
    let mut grouped: BTreeSet<String> = BTreeSet::new();
    // Requests that came in meanwhile run before each of these; a package
    // one of them dropped is left out.
    let still_here = |state: &mut State| -> Result<BTreeSet<String>> {
        crate::queue::drain(cfg, state)?;
        // One of them may have taken the release already.
        let newer = |p: &crate::tree::Pkg| {
            singles.iter().find(|(b, ..)| *b == p.base).is_some_and(|(_, v, _)| matches!(releases::classify(&p.info.pkgver, v, p.settings.prereleases), Status::Newer { .. }))
        };
        Ok(Tree::load(cfg)?.pkgs.into_iter().filter(|(_, p)| newer(p)).map(|(b, _)| b).collect())
    };
    // `buildbot stop` ends the cycle: what it kept from being taken wasn't
    // (see `update_days`).
    let give_back = |state: &mut State, left: &[String]| {
        for b in left {
            state.pkg(b).updated_at = taken_before.get(b).copied().unwrap_or(0);
        }
    };
    // `build_hours` and `on_battery` are asked before each bump and each
    // group, never inside one: a group staged together is finished. A
    // release they keep from starting wasn't taken (see `update_days`).
    let mut held = false;
    let mut hold = |state: &mut State, bases: &mut dyn Iterator<Item = &String>| {
        held = held || (daemon && crate::schedule::hold(cfg, state, "new releases"));
        if held {
            for b in bases {
                state.pkg(b).updated_at = taken_before.get(b).copied().unwrap_or(0);
            }
        }
        held
    };
    for g in groups.iter().filter(|g| g.len() > 1) {
        grouped.extend(g.iter().cloned());
        let here = still_here(&mut state)?;
        let bumps: BTreeMap<String, String> =
            singles.iter().filter(|(b, _, _)| g.contains(b) && here.contains(b)).map(|(b, v, _)| (b.clone(), v.clone())).collect();
        if bumps.is_empty() {
            continue;
        }
        if hold(&mut state, &mut bumps.keys()) {
            continue;
        }
        println!("related bumps, staging together: {}", bumps.keys().cloned().collect::<Vec<_>>().join(", "));
        if let Err(e) = ops::stage_group(cfg, &mut state, &bumps) {
            if stopped(&e) {
                let left: Vec<String> = singles.iter().map(|(b, ..)| b.clone()).filter(|b| bumps.contains_key(b) || !grouped.contains(b)).collect();
                give_back(&mut state, &left);
                state.save(cfg)?;
                return Err(e);
            }
            println!("group error: {e:#}");
        }
        state.save(cfg)?;
    }

    // Everything else one at a time: patches first, majors (staging) last.
    let mut alone: Vec<&(String, String, Kind)> = singles.iter().filter(|(b, _, _)| !grouped.contains(b)).collect();
    alone.sort_by_key(|t| t.2);
    for (i, (base, version, kind)) in alone.iter().enumerate() {
        if !still_here(&mut state)?.contains(base) {
            continue;
        }
        if hold(&mut state, &mut std::iter::once(base)) {
            continue;
        }
        if let Err(e) = ops::bump(cfg, &mut state, base, version, *kind) {
            if stopped(&e) {
                give_back(&mut state, &alone[i..].iter().map(|(b, ..)| b.clone()).collect::<Vec<_>>());
                state.save(cfg)?;
                return Err(e);
            }
            println!("{base}: error during bump: {e:#}");
        }
        state.save(cfg)?;
    }

    // 4. The host repo catches up with what was published, until the next
    //    release check is due (it continues next cycle). Counted from this
    //    cycle at the latest: a release check that keeps failing mustn't
    //    leave the host repo no time at all.
    let until = state.last_check.max(began) + cfg.check_interval_secs;
    match ops::host_catch_up(cfg, &mut state, false, Some(until), &[], daemon) {
        Ok((ok, bad)) if ok + bad > 0 => println!("host repo: {ok} ok, {bad} failed"),
        Ok(_) => {}
        Err(e) if stopped(&e) => {
            state.save(cfg)?;
            return Err(e);
        }
        Err(e) => println!("host repo: {e:#}"),
    }
    // 5. So do the further targets' repos, in the time that leaves.
    for t in &cfg.target {
        match ops::target_catch_up(cfg, &mut state, t, false, Some(until), &[], daemon) {
            Ok((ok, bad)) if ok + bad > 0 => println!("{}: {ok} ok, {bad} failed", cfg.target_repo(t).1),
            Ok(_) => {}
            Err(e) if stopped(&e) => {
                state.save(cfg)?;
                return Err(e);
            }
            Err(e) => println!("{}: {e:#}", cfg.target_repo(t).1),
        }
    }
    if let Err(e) = Tree::load(cfg).and_then(|t| crate::repo::publish_flags(cfg, &state, &t)) {
        println!("flags.toml not published: {e:#}");
    }

    state.last_cycle = util::now();
    state.save(cfg)?;
    Ok(())
}

/// Split `set` into groups that are connected by dependencies within the set.
pub fn connected_groups(tree: &Tree, set: &BTreeSet<String>) -> Vec<BTreeSet<String>> {
    let prov = tree.providers();
    let mut groups: Vec<BTreeSet<String>> = vec![];
    for b in set {
        let linked: BTreeSet<String> = tree.deps_of(b, &prov).into_iter().filter(|d| set.contains(d)).collect();
        // Merge every existing group that touches b or its linked deps.
        let mut merged: BTreeSet<String> = BTreeSet::from([b.clone()]);
        merged.extend(linked.iter().cloned());
        let (touching, rest): (Vec<_>, Vec<_>) =
            groups.into_iter().partition(|g| g.iter().any(|x| merged.contains(x)));
        for g in touching {
            merged.extend(g);
        }
        groups = rest;
        groups.push(merged);
    }
    groups
}

/// Run cycles forever. When buildbot itself is updated, the next cycle runs the
/// new binary (exec, same pid), so a deploy doesn't need a restart. The
/// config is read again before every cycle.
pub fn run(cfg: &Config) -> Result<()> {
    let mut cfg = cfg.clone();
    let cfg = &mut cfg;
    let exe = crate::queue::exe()?;
    let stamp = |p: &std::path::Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let started = stamp(&exe);
    loop {
        if stamp(&exe) != started {
            println!("buildbot was updated: restarting into the new version");
            let err = std::os::unix::process::CommandExt::exec(
                std::process::Command::new(&exe).args(std::env::args_os().skip(1)),
            );
            println!("restart failed ({err}); carrying on with this version");
        }
        match Config::load(&crate::queue::config()) {
            Ok(c) => *cfg = c,
            Err(e) => println!("config not read again, keeping the last one: {e:#}"),
        }
        if let Err(e) = cycle(cfg, true) {
            println!("cycle error: {e:#}");
            // SIGTERM (the service stopping) ended a build: end with it.
            if crate::build::interrupted() {
                return Ok(());
            }
        }
        println!("sleeping {}s", cfg.check_interval_secs);
        sleep(cfg);
    }
}

/// Sleep until the next cycle is due. When the last one left builds
/// unstarted because of `build_hours` or `on_battery`, look twice a minute
/// whether they may start now, and end the sleep when they may.
fn sleep(cfg: &Config) {
    let secs = std::time::Duration::from_secs;
    let mut left = cfg.check_interval_secs;
    if !State::load(cfg).is_ok_and(|s| s.builds_held) {
        return std::thread::sleep(secs(left));
    }
    while left > 0 {
        let step = left.min(30);
        std::thread::sleep(secs(step));
        left -= step;
        if crate::schedule::held(cfg).is_none() {
            println!("builds may start now: not sleeping the {left}s left");
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(status: Status, fallback_for: Option<&str>) -> Vec<releases::Check> {
        vec![releases::Check { base: "mesa".into(), current: "1.0".into(), status, fallback_for: fallback_for.map(String::from) }]
    }

    #[test]
    fn a_failing_release_check_is_remembered_until_it_answers() {
        let mut state = State::default();
        let failing = |state: &State| state.pkgs["mesa"].check_failing.clone();
        remember_failures(&mut state, &check(Status::Error("timed out".into()), None), 1000);
        remember_failures(&mut state, &check(Status::Error("404".into()), None), 5000);
        let f = failing(&state).unwrap();
        assert_eq!((f.since, f.error.as_str(), f.checks, f.fallback), (1000, "404", 2, false));
        // The fallback answers: its own source still counts as failing.
        remember_failures(&mut state, &check(Status::Current, Some("404")), 9000);
        let f = failing(&state).unwrap();
        assert_eq!((f.since, f.checks, f.fallback), (1000, 3, true));
        // Kept across a restart, and a state file from before has none.
        let saved = serde_json::to_string(&state).unwrap();
        let loaded: State = serde_json::from_str(&saved).unwrap();
        assert_eq!(failing(&loaded), failing(&state));
        let old: State = serde_json::from_str(r#"{"pkgs":{"mesa":{"built":"1.0-1"}}}"#).unwrap();
        assert!(failing(&old).is_none());
        // Any answer clears it, and so does a package that isn't followed.
        remember_failures(&mut state, &check(Status::Noise { version: "0.9".into(), why: "older than ours".into() }, None), 9500);
        assert!(failing(&state).is_none());
        remember_failures(&mut state, &check(Status::Error("404".into()), None), 9600);
        assert_eq!(failing(&state).unwrap().since, 9600);
        remember_failures(&mut state, &check(Status::Untracked("no release-check.toml".into()), None), 9700);
        assert!(failing(&state).is_none());
    }
}
