//! `buildbot status` and `buildbot status --all`. Problems first, sorted by who
//! has to act: "Needs you" is what buildbot gave up on, "Handled by buildbot" is
//! what it works around by itself (the old version stays). The short form fits a screen; --all lists every package with its log.

use crate::config::Config;
use crate::state::{self, PkgState, State};
use crate::follow::{Taken, Waiting, Why};
use crate::tree::{Pkg, Tree};
use crate::ui::{self, FROST, GREEN, RED, YELLOW};
use crate::{loops, build, ops, queue, repo, track, util};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};

/// A package stuck for this long won't sort itself out: it moves from
/// "Handled by buildbot" to "Needs you".
const STUCK_TOO_LONG: u64 = 14 * 86400;
/// Automatic fixes are news for this long.
const NEWS_SECS: u64 = 14 * 86400;
/// Rows a section of the short form shows before "and N more".
const SHOW: usize = 6;

/// One package in a section: what's up, and (dim) the lines under it.
struct Row {
    name: String,
    text: String,
    more: Vec<String>,
}

impl Row {
    fn new(name: &str, text: impl Into<String>) -> Row {
        Row { name: name.to_string(), text: text.into(), more: vec![] }
    }
    fn with(mut self, line: impl Into<String>) -> Row {
        let line = line.into();
        if !line.is_empty() {
            self.more.push(line);
        }
        self
    }
}

/// git snapshot versions: 2.44+r50+g1848099f063e-1 -> 2.44+r50-1
fn short(v: &str) -> String {
    match (v.find("+g"), v.rfind('-')) {
        (Some(g), Some(r)) if g < r => format!("{}{}", &v[..g], &v[r..]),
        _ => v.to_string(),
    }
}

fn names(list: &[String], max: usize) -> String {
    if list.len() > max {
        format!("{}, +{}", list[..max].join(", "), list.len() - max)
    } else {
        list.join(", ")
    }
}

fn dep_name(d: &str) -> &str {
    d.split(['<', '>', '=']).next().unwrap_or(d)
}

/// Why a package no client has installed is in the tree at all: the apps
/// or packages that need it. None for an installed package (the usual case).
fn kept_for(tree: &Tree, reports: &[track::Report], p: &Pkg) -> Option<String> {
    let mine: BTreeSet<&str> = p.info.pkgnames.iter().chain(&p.info.provides).map(|s| dep_name(s)).collect();
    if reports.iter().any(|r| r.installed.iter().any(|n| p.info.pkgnames.contains(n))) {
        return None;
    }
    let users = |runtime: bool| -> Vec<String> {
        tree.pkgs
            .values()
            .filter(|q| q.base != p.base)
            .filter(|q| {
                let deps = if runtime { &q.info.runtime_deps } else { &q.info.deps };
                deps.iter().any(|d| mine.contains(dep_name(d)))
            })
            .map(|q| q.base.clone())
            .collect()
    };
    if reports.iter().any(|r| r.apps.iter().any(|n| p.info.pkgnames.contains(n))) {
        return Some("one of your sandboxed apps".into());
    }
    let run = users(true);
    if !run.is_empty() {
        return Some(format!("needed by {}", names(&run, 5)));
    }
    let build = users(false);
    if !build.is_empty() {
        return Some(format!("only needed to build {}", names(&build, 5)));
    }
    Some("nothing installed needs it".into())
}

/// A staging run's failed packages: those that failed themselves, and those
/// skipped because something they need failed first. The bumped package
/// itself is always its own failure.
fn split_failed(tree: &Tree, prov: &BTreeMap<String, String>, base: &str, failed: &[String], why: &BTreeMap<String, String>) -> (Vec<String>, Vec<String>) {
    let set: BTreeSet<&str> = failed.iter().map(String::as_str).collect();
    let skipped = |f: &str| {
        // Everything else in the run needs the package itself.
        set.contains(base)
            || why.get(f).is_some_and(|w| w == ops::DEP_FAILED_FIRST)
            || tree.deps_of(f, prov).iter().any(|d| set.contains(d.as_str()))
    };
    let (own, untried): (Vec<String>, Vec<String>) = failed.iter().cloned().partition(|f| f == base || !skipped(f));
    if own.is_empty() { (failed.to_vec(), vec![]) } else { (own, untried) }
}

/// The cause of a recorded failure: read again from its log while that
/// exists (so old records get today's wording), else as it was recorded.
fn cause(reason: &str, log: &str) -> String {
    let p = std::path::Path::new(log);
    if !log.is_empty() && p.exists() { util::failure_reason(p) } else { reason.to_string() }
}

/// The row for a release check that keeps failing, and whether it needs a
/// person: it does once it has failed for `alert_days` (0: never). `steady`:
/// without the time, for lines that are compared with the last ones.
fn check_row(b: &str, f: &state::CheckFailure, alert_days: u64, now: u64, all: bool, steady: bool) -> (bool, Row) {
    let secs = now.saturating_sub(f.since);
    let alert = alert_days > 0 && secs >= alert_days * 86400;
    let how = if f.fallback { " (the fallback answers)" } else { "" };
    let error = f.error.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = if steady { format!("release check keeps failing{how}: {error}") } else { format!("release check failing for {}{how}: {error}", span(secs)) };
    let more = if all { format!("failed {} time{} in a row, first {} · to see it: buildbot check {b}", f.checks, if f.checks == 1 { "" } else { "s" }, state::ago(f.since)) } else { String::new() };
    (alert, Row::new(b, text).with(more))
}

/// The row for an official change that wasn't taken, and whether it needs a
/// person: a clash always does, a failed or held one when it's about security.
fn official_row(b: &str, w: &Waiting, all: bool) -> (bool, Row) {
    let needed = match w.why {
        Why::Conflict | Why::Refused | Why::Missing => true,
        Why::Policy | Why::Failed => w.security,
        Why::Later | Why::Removed => false,
    };
    let commit = crate::official::short(&w.commit);
    let text = match w.why {
        Why::Removed => w.text.clone(),
        _ => format!("{}official change {commit} not taken: {}", if w.security { "SECURITY: " } else { "" }, w.text),
    };
    let mut row = Row::new(b, text).with(&w.subject);
    if needed || all {
        for l in crate::follow::way_out(b, w) {
            row = row.with(l);
        }
    }
    if all && !w.log.is_empty() {
        row = row.with(format!("log: {}", w.log));
    }
    (needed, row)
}

fn taken_row(b: &str, t: &Taken) -> Row {
    let how = if t.merged.is_empty() { String::new() } else { format!(", merged with your changes in {}", t.merged.join(", ")) };
    let row = Row::new(b, format!("{}took official change {}{how}: {}", if t.security { "SECURITY: " } else { "" }, crate::official::short(&t.commit), t.subject));
    t.unusual.iter().fold(row, |r, u| r.with(format!("look at this: {u}")))
}

fn print_rows(rows: &[Row], color: ui::Rgb, all: bool, hint: &str) {
    let shown = if all { rows.len() } else { rows.len().min(SHOW) };
    let w = rows[..shown].iter().map(|r| r.name.len()).max().unwrap_or(0).min(28);
    let room = ui::width().saturating_sub(3 + w + 2).max(20);
    let indent = " ".repeat(3 + w + 2);
    for r in &rows[..shown] {
        // A name longer than the column gets a line of its own.
        let name = format!("   {}{}", ui::cb(color, &r.name), " ".repeat(w.saturating_sub(r.name.len())));
        let mut first = if r.name.len() > w { println!("{name}"); indent.clone() } else { format!("{name}  ") };
        let text = if all { ui::wrap(&r.text, room) } else { vec![ui::clip(&r.text, room)] };
        for (i, t) in text.iter().enumerate() {
            println!("{}{t}", if i == 0 { std::mem::take(&mut first) } else { indent.clone() });
        }
        for m in &r.more {
            let lines = if all { ui::wrap(m, room) } else { vec![ui::clip(m, room)] };
            for l in lines {
                println!("{indent}{}", ui::d(l));
            }
        }
    }
    if rows.len() > shown {
        println!("   {}", ui::d(format!("and {} more{hint}", rows.len() - shown)));
    }
}

/// The header's right side: what buildbot is doing this moment.
fn activity(cfg: &Config, state: &State) -> String {
    let now = util::now();
    let running = build::building_for(cfg);
    if let Some((b, v, at, _)) = running.first() {
        let mins = now.saturating_sub(*at) / 60;
        let since = if mins < 1 { "just started".to_string() } else if mins < 120 { format!("{mins} min") } else { format!("{} h", mins / 60) };
        let mut what = format!("{b} {}", short(v));
        if running.len() > 1 {
            what = ui::clip(&format!("{what} + {}", running[1..].iter().map(|r| r.0.as_str()).collect::<Vec<_>>().join(", ")), 60);
        }
        // Builds for the host repo: which repo, and how far its catch-up is.
        let mut host = String::new();
        if running.iter().any(|r| r.3) {
            let n = state::current_phase(cfg).and_then(|p| p.strip_prefix("host repo: ").and_then(|p| p.rsplit_once(" (")).map(|(_, r)| format!(" ({}", r)));
            host = format!(" for {}{}", cfg.host_repo_name(), n.unwrap_or_default());
        }
        return ui::c(GREEN, format!("building {what}{host} · {since}"));
    }
    if cfg.lock_file().exists() {
        if let Some(p) = state::current_phase(cfg) {
            return ui::c(GREEN, p);
        }
        // Someone's command, between builds: say which.
        let cmd = std::fs::read_to_string(cfg.lock_file())
            .ok()
            .and_then(|pid| std::fs::read(format!("/proc/{}/cmdline", pid.trim())).ok())
            .map(|raw| raw.split(|b| *b == 0).skip(1).map(|a| String::from_utf8_lossy(a).to_string()).collect::<Vec<_>>().join(" "))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        return ui::c(GREEN, cmd.map_or("working".to_string(), |c| ui::clip(&format!("running: buildbot {c}"), 44)));
    }
    let due = state.last_cycle + cfg.check_interval_secs;
    if state.last_cycle == 0 {
        ui::d("idle · hasn't checked yet")
    } else if now > due + 600 {
        // The daemon starts a cycle the moment buildbot is free: late means it isn't running.
        ui::c(RED, format!("idle · check overdue by {} (is the daemon running?)", span(now - due)))
    } else if let Some(why) = crate::schedule::held(cfg).filter(|_| state.builds_held) {
        ui::d(format!("waiting · {why}"))
    } else if due <= now + 60 {
        ui::d("idle · next check in under a minute")
    } else {
        ui::d(format!("idle · next check in {} min", (due - now) / 60))
    }
}

fn span(secs: u64) -> String {
    match secs {
        0..=7199 => format!("{} min", secs / 60),
        7200..=172799 => format!("{} h", secs / 3600),
        _ => format!("{} days", secs / 86400),
    }
}

/// Published in the last 24 hours, newest first: (pkgbase, version, when).
fn built_today(cfg: &Config, tree: &Tree) -> Vec<(String, String, u64)> {
    let mut files: Vec<(u64, String, String)> = [cfg.repo()]
        .iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flat_map(|rd| rd.filter_map(|e| e.ok()))
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if !crate::repo::is_package_file(&name) {
                return None;
            }
            let t = e.metadata().ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
            let (n, v) = repo::parse_filename(&name)?;
            // Split packages (gvfs-smb, gvfs-nfs, ...) count once, as their pkgbase.
            Some((t, tree.get(&n).map_or(n, |p| p.base.clone()), v))
        })
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    let day = util::now().saturating_sub(86400);
    let mut seen = BTreeSet::new();
    files
        .into_iter()
        .filter(|(t, n, _)| *t > day && !n.ends_with("-debug") && seen.insert(n.clone()))
        .map(|(t, n, v)| (n, short(&v), t))
        .collect()
}

/// `buildbot needs`: what waits for a person, one plain line each (for
/// scripts: contrib/buildbot-notify turns new lines into notifications).
pub fn needs(cfg: &Config) -> Result<()> {
    report(cfg, false, true)
}

pub fn status(cfg: &Config, all: bool) -> Result<()> {
    report(cfg, all, false)
}

fn report(cfg: &Config, all: bool, needs_only: bool) -> Result<()> {
    let tree = Tree::load(cfg)?;
    let state = State::load(cfg)?;
    let reports = track::load_all(cfg);
    let now = util::now();

    let mut needs: Vec<Row> = vec![];
    let mut handled: Vec<Row> = vec![];
    for (b, why) in &tree.broken {
        needs.push(Row::new(b, format!("its build file can't be read: {why}")));
    }
    if let Some(why) = &state.check_failed {
        needs.push(Row::new("releases", "buildbot can't check for new releases").with(why.clone()).with(format!("last good check {}", state::ago(state.last_check))));
    }
    let seen = state.official.as_ref().filter(|s| crate::official::same_tree(&s.tree, &cfg.tree_upstream));
    if let Some(s) = seen {
        if let Some(t) = crate::official::trouble(s) {
            let mut row = Row::new("official tree", t);
            if let Some(new) = &s.rewritten {
                row = row.with(format!("ask who keeps it why; then: buildbot follow --history {}", crate::official::short(new)));
            }
            needs.push(row);
        }
        if let Some(f) = &s.failing {
            let long = cfg.release_check_alert_days > 0 && now.saturating_sub(f.since) >= cfg.release_check_alert_days * 86400;
            let row = Row::new("official tree", format!("can't be fetched: {}", f.error.split_whitespace().collect::<Vec<_>>().join(" "))).with(format!("{} time{} in a row, first {}", f.checks, if f.checks == 1 { "" } else { "s" }, state::ago(f.since)));
            if long { needs.push(row) } else if all { handled.push(row) }
        }
    }
    let empty = PkgState::default();
    let prov = tree.providers();
    for (b, p) in &tree.pkgs {
        let s = state.pkgs.get(b).unwrap_or(&empty);
        if let Some(page) = &s.hub_newer {
            needs.push(Row::new(b, "a newer revision is on the hub, for you to read").with(format!("buildbot add {page}")));
        }
        if crate::follow::follows(cfg, &p.settings) {
            if let Some(w) = &s.official {
                let (needed, row) = official_row(b, w, all);
                if needed { needs.push(row) } else if all || w.why == Why::Failed { handled.push(row) }
            }
            if let Some(t) = s.followed.as_ref().filter(|t| now.saturating_sub(t.at) < NEWS_SECS) {
                // The unusual ones show in the short form too.
                if all || !t.unusual.is_empty() {
                    handled.push(taken_row(b, t));
                }
            }
        }
        let has = match &s.built {
            Some(v) => format!("staying on {}", short(v)),
            None => "never built".to_string(),
        };
        let kept = kept_for(&tree, &reports, p).unwrap_or_default();
        let stuck_long = s.stuck_since > 0 && now.saturating_sub(s.stuck_since) > STUCK_TOO_LONG;
        let stuck_note = if stuck_long { format!("stuck for {} days", (now - s.stuck_since) / 86400) } else { String::new() };
        // A rebuild that failed in staging is told below, once.
        let rebuild_held = s.held_major.as_ref().is_some_and(|h| h.upstream.is_empty());
        if let Some(f) = s.build_failed.as_ref().filter(|_| !rebuild_held) {
            let row = Row::new(b, cause(&f.reason, &f.log))
                .with(format!("{} · {has} · failed {}", short(&f.version), state::ago(f.at)))
                .with(&kept);
            if s.transient > 0 {
                // Network trouble: retried quietly.
                handled.push(Row::new(b, "a download failed; trying again next check").with(if all { f.log.clone() } else { String::new() }));
            } else if f.retry_at > now {
                // buildbot tries it again by itself.
                handled.push(row.with(if all { format!("tried again within {} days · log: {} · now: buildbot retry {b}", (f.retry_at - now) / 86400 + 1, f.log) } else { String::new() }));
            } else {
                needs.push(row.with(if all { format!("log: {} · then: buildbot retry {b}", f.log) } else { String::new() }));
            }
        }
        let undeclared: Vec<&str> = s.undeclared.iter().filter(|u| !p.settings.links_ok.iter().any(|l| u.split(' ').next() == Some(l.as_str()))).map(String::as_str).collect();
        if !undeclared.is_empty() {
            needs.push(Row::new(b, format!("links {} without depending on it", undeclared.join(", "))).with(if all {
                format!("add the package to its depends, or: buildbot set {b} links-ok <libraries>")
            } else {
                String::new()
            }));
        }
        if let Some(c) = s.cycle.as_ref().filter(|_| !p.settings.cycle_ok) {
            needs.push(Row::new(b, format!("depends on itself: {c}")).with(if all { format!("drop one of those depends, or: buildbot set {b} cycle-ok on") } else { String::new() }));
        }
        if let Some(f) = &s.check_failing {
            // New releases go unseen (or come from the fallback): quiet at
            // first, since most of these are a site that is down for a day.
            let (alert, row) = check_row(b, f, cfg.release_check_alert_days, now, all, needs_only);
            if alert {
                needs.push(row);
            } else if all {
                handled.push(row);
            }
        }
        // (A version the official tree brought is told above, once.)
        let told = |v: &str| s.official.as_ref().is_some_and(|w| w.why == Why::Failed && w.text.contains(&format!("{v}-")));
        if let Some(f) = s.bump_failed.as_ref().filter(|f| !told(&f.version)) {
            let row = Row::new(b, format!("{} doesn't build yet · {has}", short(&f.version)))
                .with(if all { cause(&f.reason, &f.log) } else { String::new() })
                .with(if all { format!("tried {} · log: {}", state::ago(f.at), f.log) } else { String::new() });
            if stuck_long { needs.push(row.with(&stuck_note).with(&kept)) } else { handled.push(row) }
        }
        if let Some(h) = &s.held_major {
            if h.upstream.is_empty() {
                // Not a new release: a rebuild its libraries call for. It's
                // tried again when its build file changes, and once a week.
                let why = h.why.get(b).or_else(|| h.why.values().next()).cloned().unwrap_or_else(|| h.reason.clone());
                let retried = s.build_failed.as_ref().is_some_and(|f| f.retry_at > 0) && s.built.as_deref() != Some(p.info.full_version().as_str());
                let row = Row::new(b, format!("rebuild failed: {why}"))
                    .with(format!("{} · {has} · failed {}", short(&p.info.full_version()), state::ago(h.at)))
                    .with(&kept);
                let more = |hint: &str| if all { format!("logs: {}/ · {hint}buildbot retry {b}", cfg.logs().join(b).display()) } else { String::new() };
                if retried && !stuck_long {
                    handled.push(row.with(more("tried again weekly · now: ")));
                } else {
                    needs.push(row.with(&stuck_note).with(more("then: ")));
                }
            } else {
                // Packages whose dependency failed first were never built:
                // they didn't break.
                let (own, untried) = split_failed(&tree, &prov, b, &h.failed, &h.why);
                let what = match h.reason.strip_suffix(" failed, the run stopped there") {
                    Some(f) if h.already.iter().any(|a| a == f) => format!("{} waits for {f}, which doesn't build without it either", h.upstream),
                    Some(f) if f == b => format!("{} doesn't build yet", h.upstream),
                    Some(f) => format!("{} breaks {f} (the rebuild stopped there)", h.upstream),
                    None if own.iter().any(|f| f == b) => format!("{} doesn't build yet", h.upstream),
                    None => format!("{} breaks {}", h.upstream, names(&own, 3)),
                };
                let mut row = Row::new(b, format!("{what} · staying on {}", p.info.pkgver));
                if all {
                    row = row.with(format!("failed: {}", own.join(", ")));
                    if !untried.is_empty() {
                        let need = if own.len() == 1 { "it" } else { "one of those" };
                        row = row.with(format!("not tried (they need {need}): {}", untried.join(", ")));
                    }
                    for (pkg, why) in h.why.iter().take(8) {
                        row = row.with(format!("{pkg}: {why}"));
                    }
                }
                if stuck_long { needs.push(row.with(&stuck_note)) } else { handled.push(row) }
            }
        }
    }

    // Packages that need each other: what's said of them once, at the build,
    // stands here as long as it is so.
    let plan = loops::plan(cfg, &state, &tree, ops::pending(cfg, &state, &tree, false), false);
    for l in &plan.loops {
        let waits = match l.waiting.len() {
            0 => String::new(),
            n => format!("{n} other package{} for it", if n == 1 { " waits" } else { "s wait" }),
        };
        match (&l.how, state.loops.get(&loops::key(&l.members))) {
            (loops::How::Shut, Some(note)) if note.told == loops::files_of(&tree, &l.members) => {
                let Some((b, without)) = note.advice.first() else { continue };
                let others: Vec<String> = l.members.iter().filter(|m| *m != b).cloned().collect();
                let who = if others.is_empty() { "needs itself".to_string() } else { format!("and {} need each other", names(&others, 3)) };
                let mut row = Row::new(b, format!("{who} to be built; a first build without {} would open that", without.join(", ")));
                for g in loops::gives(&note.advice) {
                    row = row.with(format!("if it builds without: {g}"));
                }
                needs.push(row.with(waits));
            }
            (loops::How::Failed(b), _) => {
                let others: Vec<String> = l.members.iter().filter(|m| !b.contains(m)).cloned().collect();
                if let Some(first) = others.first() {
                    handled.push(Row::new(first, format!("{}waits for {}, which it needs and which needs it", if others.len() > 1 { format!("(+{}) ", others.len() - 1) } else { String::new() }, names(b, 3))).with(waits));
                }
            }
            _ => {}
        }
    }

    // (A stable sort: what's about security comes first.)
    needs.sort_by_key(|r| !r.text.starts_with("SECURITY"));
    if needs_only {
        // Not what a staging run is rebuilding right now (its backup is
        // there): that verdict is from before, and the run may clear it.
        for r in needs.iter().filter(|r| !cfg.work().join(format!("backup-{}", r.name)).exists()) {
            println!("{}: {}", r.name, r.text);
        }
        return Ok(());
    }

    // What buildbot holds back or patched up on its own: no rows of their own
    // in the short form, one line each.
    let waiting: Vec<(String, String, String)> = tree
        .pkgs
        .iter()
        .filter_map(|(b, p)| {
            let s = state.pkgs.get(b)?;
            let up = s.upstream.as_ref()?;
            if crate::releases::reached(&p.info.pkgver, up) || s.bump_failed.is_some() || s.held_major.is_some() {
                return None;
            }
            let why = match p.settings.policy.as_str() {
                _ if p.settings.pinned => format!("pinned to a commit (buildbot unpin {b})"),
                "manual" => format!("automatic updates off (buildbot set {b} policy auto)"),
                _ if s.held_back => format!("a major release: waits for buildbot bump {b}"),
                _ if p.settings.update_days.is_some_and(|d| now < s.updated_at + d as u64 * 86400) => {
                    let d = p.settings.update_days.unwrap_or(0) as u64;
                    let left = (s.updated_at + d * 86400 - now).div_ceil(86400);
                    format!("updates every {d} days: in {left} day{} (buildbot bump {b} takes it now)", if left == 1 { "" } else { "s" })
                }
                _ => "at the next check".to_string(),
            };
            let to = if crate::releases::is_commit(up) { format!("commit {}", &up[..7]) } else { up.clone() };
            Some((b.clone(), format!("{} -> {to}", p.info.pkgver), why))
        })
        .collect();
    let held_libs = waiting.iter().filter(|w| w.2.starts_with("a major release")).count();
    let autofixed: Vec<(&String, &String)> = state.autofixed.iter().filter(|(b, (_, t))| now.saturating_sub(*t) < NEWS_SECS && tree.pkgs.contains_key(*b)).map(|(b, (w, _))| (b, w)).collect();

    // Builds waiting their turn: not what's running, not what needs a person first.
    let building: BTreeSet<String> = build::building(cfg).into_iter().map(|(b, ..)| b).collect();
    let blocked: BTreeSet<&str> = needs.iter().map(|r| r.name.as_str()).collect();
    let pending: Vec<String> = plan
        .order
        .into_iter()
        .filter(|b| !building.contains(b) && !blocked.contains(b.as_str()))
        .collect();
    let commands = queue::list(cfg);
    let today = built_today(cfg, &tree);
    let built = tree.pkgs.keys().filter(|b| state.pkgs.get(*b).is_some_and(|s| s.built.is_some())).count();

    // ---- the report ----
    ui::section("buildbot", &activity(cfg, &state));
    let summary = vec![format!("last full check {}", state::ago(state.last_check)), format!("{built} of {} built", tree.pkgs.len())];
    println!("   {}", ui::d(summary.join(" · ")));
    if all {
        // Each repo by itself: the clients' and, with host_repo, the build host's.
        let gb = |d: &std::path::Path| repo::size(d) as f64 / 1e9;
        let for_clients = tree.pkgs.values().filter(|p| !p.host).count();
        println!("   {}", ui::d(format!("clients' repo ({}): {for_clients} tree packages, {:.1} GB", cfg.repo_name, gb(&cfg.repo()))));
        if cfg.uses_host_repo() {
            let on_host = tree.pkgs.keys().filter(|b| state.pkgs.get(*b).is_some_and(|s| s.host_built.is_some())).count();
            let only = tree.pkgs.values().filter(|p| p.host).count();
            println!("   {}", ui::d(format!("build host's repo ({}): {on_host} tree packages, {only} of them for the build host only, {:.1} GB", cfg.host_repo_name(), gb(&cfg.host_repo_dir()))));
        }
    }
    if all {
        for c in &commands {
            println!("   {} buildbot {c}", ui::d("queued:"));
        }
    } else if !commands.is_empty() {
        let n = commands.len();
        println!("   {} {}", ui::d(format!("{n} queued command{} (buildbot queue):", if n == 1 { "" } else { "s" })), ui::clip(&names(&commands, 3), ui::width().saturating_sub(38)));
    }
    let cancelled: Vec<String> = crate::cancel::list(cfg).into_iter().filter(|(b, v)| tree.pkgs.get(b).is_some_and(|p| &p.info.full_version() == v)).map(|(b, v)| format!("{b} {}", short(&v))).collect();
    if !cancelled.is_empty() {
        println!("   {} {}", ui::d("cancelled (buildbot build <pkg> builds one again):"), cancelled.join(", "));
    }

    println!();
    if needs.is_empty() {
        ui::section("Needs you", &ui::c(GREEN, "nothing"));
    } else {
        ui::section("Needs you", &ui::cb(RED, needs.len()));
        print_rows(&needs, RED, all, " · buildbot status --all");
    }

    let handled_n = handled.len() + held_libs + autofixed.len();
    if handled_n > 0 {
        println!();
        ui::section("Handled by buildbot", &ui::d(handled_n));
        if all {
            // One list, so every name shares a column.
            let rows = autofixed.iter().map(|(b, w)| Row::new(b, format!("build file fixed automatically: {w}")));
            let rows3 = waiting.iter().filter(|w| !w.2.starts_with("at the next") && !w.2.starts_with("automatic")).map(|(b, v, why)| Row::new(b, format!("{v} · {why}")));
            let rows: Vec<Row> = handled.into_iter().chain(rows).chain(rows3).collect();
            if !rows.is_empty() {
                print_rows(&rows, YELLOW, true, "");
            }
        } else {
            if !handled.is_empty() {
                print_rows(&handled, YELLOW, all, " · buildbot status --all");
            }
            if held_libs > 0 {
                println!("   {}", ui::d(format!("{held_libs} major releases wait for buildbot bump")));
            }
            if !autofixed.is_empty() {
                let who: Vec<String> = autofixed.iter().map(|(b, _)| b.to_string()).collect();
                let what = if who.len() == 1 { "build file" } else { "build files" };
                println!("   {}", ui::d(format!("{} {what} auto-fixed ({})", who.len(), names(&who, 4))));
            }
        }
    }

    let manual: Vec<Row> = waiting.iter().filter(|w| w.2.starts_with("at the next") || w.2.starts_with("automatic")).map(|(b, v, why)| Row::new(b, format!("{v} · {why}"))).collect();
    if !pending.is_empty() || (all && !manual.is_empty()) {
        println!();
        ui::section("Coming up", &ui::d(pending.len() + if all { manual.len() } else { 0 }));
        let mut rows: Vec<Row> = pending.iter().map(|b| Row::new(b, format!("{} · builds next", tree.pkgs.get(b).map(|p| short(&p.info.full_version())).unwrap_or_default()))).collect();
        if all {
            rows.extend(manual);
        }
        if !rows.is_empty() {
            print_rows(&rows, FROST, all, " · buildbot status --all");
        }
    }

    println!();
    ui::section("Built today", &ui::d(today.len()));
    if all {
        let vw = today.iter().map(|(_, v, _)| v.len()).max().unwrap_or(0);
        let rows: Vec<Row> = today.iter().map(|(n, v, at)| Row::new(n, format!("{v:<vw$}  {}", state::ago(*at)))).collect();
        if !rows.is_empty() {
            print_rows(&rows, FROST, true, "");
        }
        let untested = tree.pkgs.keys().filter(|b| state.pkgs.get(*b).is_some_and(|s| s.untested)).count();
        if untested > 0 {
            println!();
            println!("   {}", ui::d(format!("{untested} packages are built without running their tests · buildbot list --untested")));
        }
    } else if !today.is_empty() {
        // As many as fit on one line.
        let room = ui::width().saturating_sub(3 + 8);
        let mut line = String::new();
        let mut n = 0;
        for (name, v, _) in &today {
            let item = format!("{name} {v}");
            if !line.is_empty() && line.len() + 3 + item.len() > room {
                break;
            }
            if !line.is_empty() {
                line += " · ";
            }
            line += &item;
            n += 1;
        }
        let rest = if today.len() > n { format!(" · +{}", today.len() - n) } else { String::new() };
        println!("   {line}{}", ui::d(rest));
    }
    Ok(())
}

#[cfg(test)]
mod split_tests {
    use super::*;

    fn pkg(name: &str, deps: &[&str]) -> (String, Pkg) {
        let settings = crate::settings::Settings::new();
        let info = crate::srcinfo::SrcInfo { pkgbase: name.into(), pkgnames: vec![name.into()], deps: deps.iter().map(|d| d.to_string()).collect(), ..Default::default() };
        (name.into(), Pkg { base: name.into(), dir: std::path::PathBuf::new(), info, settings, host: false, target: None, first: false, beside_first: false })
    }

    #[test]
    fn an_official_change_that_clashes_needs_you() {
        let mut w: Waiting = serde_json::from_str(r#"{"why":"conflict","commit":"0123456789abcdef","subject":"hexyl: fix","security":true,"text":"it and your changes clash in package.build","at":1}"#).unwrap();
        let (needed, row) = official_row("hexyl", &w, false);
        assert!(needed);
        assert_eq!(row.text, "SECURITY: official change 0123456789ab not taken: it and your changes clash in package.build");
        assert!(row.more.iter().any(|l| l.contains("buildbot follow hexyl --mine")) && row.more.iter().any(|l| l.contains("buildbot follow hexyl --official")));
        // One the policy holds, or that failed, only when it's about security.
        for why in [Why::Policy, Why::Failed] {
            (w.why, w.security) = (why, true);
            assert!(official_row("hexyl", &w, false).0);
            w.security = false;
            assert!(!official_row("hexyl", &w, false).0);
        }
    }

    #[test]
    fn a_failing_release_check_needs_you_after_the_alert_days() {
        let day = 86400;
        let f = state::CheckFailure { since: 10 * day, error: "curl: (22) The requested URL\n returned error: 404".into(), checks: 80, fallback: false };
        let (alert, row) = check_row("mesa", &f, 3, 12 * day + 3600, false, false);
        assert!(!alert && row.more.is_empty());
        assert_eq!(row.text, "release check failing for 2 days: curl: (22) The requested URL returned error: 404");
        let (alert, row) = check_row("mesa", &f, 3, 14 * day, true, false);
        assert!(alert && row.text.starts_with("release check failing for 4 days: curl") && row.more.len() == 1);
        // Exactly at the threshold; and never with 0.
        assert!(check_row("mesa", &f, 3, 13 * day, false, false).0);
        assert!(!check_row("mesa", &f, 0, 400 * day, false, false).0);
        let f = state::CheckFailure { fallback: true, error: "404".into(), ..f };
        assert_eq!(check_row("mesa", &f, 3, 14 * day, false, false).1.text, "release check failing for 4 days (the fallback answers): 404");
        assert_eq!(check_row("mesa", &f, 3, 14 * day, false, true).1.text, "release check keeps failing (the fallback answers): 404");
    }

    #[test]
    fn what_failed_itself_and_what_was_never_tried() {
        let tree = Tree { pkgs: [pkg("protobuf", &[]), pkg("grpc", &["protobuf"]), pkg("libuhd", &["grpc", "protobuf"]), pkg("python", &[]), pkg("meson", &["python"])].into(), broken: BTreeMap::new(), clients: None };
        let prov = tree.providers();
        let v = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let none = BTreeMap::new();
        assert_eq!(split_failed(&tree, &prov, "protobuf", &v(&["grpc", "libuhd"]), &none), (v(&["grpc"]), v(&["libuhd"])));
        assert_eq!(split_failed(&tree, &prov, "python", &v(&["meson", "python"]), &none), (v(&["python"]), v(&["meson"])));
        assert_eq!(split_failed(&tree, &prov, "protobuf", &v(&["grpc"]), &none), (v(&["grpc"]), v(&[])));
    }
}
