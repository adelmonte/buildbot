//! Opening a loop of packages that need each other (`loops.rs` says which
//! first builds it takes): those, the rest with them, then the first-built
//! ones again in full, and only then anything published.
//!
//! The run has two repos of its own in `first-builds/`, one of first builds
//! and one of full ones, over a copy of the build chroot in `staging/`. What
//! is published comes from the second alone, and `repo::publish_to` refuses
//! a first build whatever happens here. `run.json` says of each build what
//! it was made from and what was installed for it, so a run cut short goes
//! on from there, and nothing of an older build file gets in.

use crate::build::{self, Built, Chroot, Failed};
use crate::config::Config;
use crate::loops::{self, Has, Loop, Plan};
use crate::state::State;
use crate::tree::{Pkg, Tree};
use crate::{index, ops, repo, util};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// What builds one package in a chroot: `build::build`, or a test's own.
pub type Work<'a> = dyn Fn(&Chroot, &Pkg) -> Result<std::result::Result<Built, Failed>> + Sync + 'a;

/// Builds of an unfinished run older than this aren't used.
const KEPT_SECS: u64 = 7 * 86400;

/// What a build had installed of another package of the loop.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Used {
    first: bool,
    /// Only for the tests: it has no part in what came out.
    tests: bool,
    /// `seen` of that build.
    seen: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Item {
    at: u64,
    /// `loops::id_of` of every package that went into it, its own included.
    from: BTreeMap<String, String>,
    with: BTreeMap<String, Used>,
    /// A fingerprint of what another build can tell of it (see `seen`).
    seen: String,
    /// File names, with their checksums.
    files: BTreeMap<String, String>,
    log: String,
    untested: bool,
    autofixed: Vec<String>,
    flags: BTreeMap<String, String>,
    portable: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Record {
    first: BTreeMap<String, Item>,
    full: BTreeMap<String, Item>,
}

fn repo_of(cfg: &Config, first: bool) -> (PathBuf, String) {
    if first { (cfg.first_builds_dir().join("first"), cfg.first_name()) } else { (cfg.first_builds_dir().join("full"), cfg.staging_name()) }
}

fn sum(file: &Path) -> Result<String> {
    Ok(util::output(Command::new("sha256sum").arg(file))?.split_whitespace().next().unwrap_or("").to_string())
}

impl Record {
    fn file(cfg: &Config) -> PathBuf {
        cfg.first_builds_dir().join("run.json")
    }

    /// What the last run left that still holds for a loop of `members`: made
    /// from the build files as they are, with nothing from outside it.
    fn load(cfg: &Config, tree: &Tree, members: &[String]) -> Record {
        let mut r: Record = std::fs::read_to_string(Self::file(cfg)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let ids: BTreeMap<&String, String> = members.iter().map(|b| (b, loops::id_of(&tree.pkgs[b]))).collect();
        for (first, items) in [(true, &mut r.first), (false, &mut r.full)] {
            let dir = repo_of(cfg, first).0;
            items.retain(|b, i| {
                ids.contains_key(b)
                    && util::now().saturating_sub(i.at) < KEPT_SECS
                    && i.from.iter().all(|(d, id)| ids.get(d) == Some(id))
                    && i.files.iter().all(|(f, s)| sum(&dir.join(f)).is_ok_and(|now| now == *s))
            });
        }
        r
    }

    fn save(&self, cfg: &Config) -> Result<()> {
        let file = Self::file(cfg);
        std::fs::create_dir_all(cfg.first_builds_dir())?;
        let tmp = file.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string(self)?)?;
        Ok(std::fs::rename(tmp, file)?)
    }

    fn files(&self, cfg: &Config, b: &str, first: bool) -> Vec<PathBuf> {
        let dir = repo_of(cfg, first).0;
        if first { &self.first } else { &self.full }.get(b).into_iter().flat_map(|i| i.files.keys()).map(|f| dir.join(f)).collect()
    }

    /// The two repos hold what the record says and nothing else: a run cut
    /// short may have put a file there it never wrote down. A first build
    /// goes off the list once its package is there in full.
    fn lay_out(&self, cfg: &Config) -> Result<()> {
        for first in [true, false] {
            let (dir, name) = repo_of(cfg, first);
            std::fs::create_dir_all(&dir)?;
            util::remove_dir(&crate::files::lists_dir(&dir))?;
            let items = if first { &self.first } else { &self.full };
            let ours: BTreeSet<&String> = items.values().flat_map(|i| i.files.keys()).collect();
            for e in std::fs::read_dir(&dir)?.flatten() {
                let f = e.file_name().to_string_lossy().to_string();
                if !ours.contains(&f.trim_end_matches(".sig").to_string()) {
                    std::fs::remove_file(e.path())?;
                }
            }
            index::ensure(cfg, &dir, &name, cfg.sign)?;
            let listed: Vec<PathBuf> = items.keys().filter(|b| !first || !self.full.contains_key(*b)).flat_map(|b| self.files(cfg, b, first)).collect();
            index::add(cfg, &dir, &name, &listed, cfg.sign)?;
        }
        Ok(())
    }
}

/// What a run came to.
#[derive(Debug, Default)]
pub struct Outcome {
    pub published: Vec<String>,
    pub failed: usize,
    /// Packages of the loop that aren't published.
    pub left: BTreeSet<String>,
}

/// A loop's packages, as a line has room for.
pub fn names(list: &[String]) -> String {
    if list.len() > 12 { format!("{} and {} more", list[..12].join(", "), list.len() - 12) } else { list.join(", ") }
}

/// How a loop is opened, for people: which first builds, without what.
pub fn how(tree: &Tree, steps: &[(String, bool)]) -> String {
    let firsts: Vec<String> = steps
        .iter()
        .filter(|(_, first)| *first)
        .map(|(b, _)| {
            let without = &tree.pkgs[b].info.bootstrap_without;
            format!("{b} without {}", if without.is_empty() { "its tests".to_string() } else { without.join(", ") })
        })
        .collect();
    let all: BTreeSet<&String> = steps.iter().map(|(b, _)| b).collect();
    let rest = all.len() - firsts.len();
    format!("first {}{}, then {} again in full", firsts.join("; "), match rest {
        0 => String::new(),
        1 => ", then the other one".to_string(),
        n => format!(", then the other {n}"),
    }, if firsts.len() == 1 { "it" } else { "those" })
}

/// Build the open loop `l` and publish what came out right.
pub fn run(cfg: &Config, state: &mut State, tree: &Tree, plan: &Plan, l: &Loop, work: &Work) -> Result<Outcome> {
    let steps = plan.steps(tree, l);
    println!("{} need{} to be built: {}", names(&l.members), if l.members.len() == 1 { "s itself" } else { " each other" }, how(tree, &steps));
    let main = ops::main_chroot(cfg)?;
    let sdir = cfg.staging();
    util::remove_dir(&sdir)?;
    let extra = [false, true].map(|first| repo_of(cfg, first)).map(|(dir, name)| (name, dir));
    let ch = Chroot { dir: sdir.join("chroot"), extra: extra.to_vec(), slot: 0 };
    std::fs::create_dir_all(&ch.dir)?;
    util::run(Command::new("cp").args(["-a", "--reflink=auto"]).arg(main.root()).arg(ch.root()))?;
    let rec = Record::load(cfg, tree, &l.members);
    rec.lay_out(cfg)?;
    rec.save(cfg)?;
    let mut r = Run { cfg, tree, plan, members: l.members.iter().cloned().collect(), ch, rec, has: vec![], failed: BTreeMap::new(), work };
    let done = r.build_all(&steps, l).and_then(|_| r.publish(state, &main, l));
    util::remove_dir(&sdir)?;
    done
}

struct Run<'a> {
    cfg: &'a Config,
    tree: &'a Tree,
    plan: &'a Plan,
    members: BTreeSet<String>,
    ch: Chroot,
    rec: Record,
    has: Vec<Has>,
    failed: BTreeMap<String, Failed>,
    work: &'a Work<'a>,
}

impl Run<'_> {
    fn at(&self, b: &str) -> usize {
        self.plan.graph.index(b).expect("a loop's packages are in the tree")
    }

    fn build_all(&mut self, steps: &[(String, bool)], l: &Loop) -> Result<()> {
        self.has = vec![Has::Full; self.plan.graph.bases.len()];
        for b in &l.members {
            let i = self.at(b);
            self.has[i] = Has::Nothing;
        }
        // Before hours of builds: can every one of them install what it needs?
        for (b, why) in ops::unmet_deps(self.cfg, &self.ch, self.tree, &l.members) {
            println!("  {b} couldn't install what it needs to build: {why}");
            self.failed.insert(b, Failed { reason: why, log: PathBuf::new(), transient: false });
        }
        if !self.failed.is_empty() {
            println!("  not starting: that would fail hours in");
            return Ok(());
        }
        for (b, first) in steps {
            let i = self.at(b);
            let kept = if *first { &self.rec.first } else { &self.rec.full }.contains_key(b);
            if kept {
                println!("  {b} {}{}: built before the last run ended", self.tree.pkgs[b].info.full_version(), if *first { " (first build)" } else { "" });
            } else if self.failed.contains_key(b) || !self.build(b, *first)? {
                continue;
            }
            self.has[i] = if *first { Has::First } else { Has::Full };
        }
        self.settle(steps)
    }

    /// Build again, once, what was built with a package that isn't what it
    /// was then: a first build whose full one looks different to a build
    /// (its libraries, their symbols, headers, what it links or needs), or
    /// one built again here itself. Its own build of before doesn't count:
    /// any package may have that installed.
    fn settle(&mut self, steps: &[(String, bool)]) -> Result<()> {
        let mut again: BTreeSet<&String> = BTreeSet::new();
        loop {
            let next = steps.iter().filter(|(b, first)| !*first && !again.contains(b)).find_map(|(b, _)| {
                let i = self.rec.full.get(b)?;
                let now: Option<Vec<(&String, &Used, &Item)>> = i.with.iter().filter(|(d, u)| *d != b && !u.tests).map(|(d, u)| Some((d, u, self.rec.full.get(d)?))).collect();
                // One of them has no full build: this one goes nowhere.
                now?.into_iter().find(|(_, u, n)| u.seen != n.seen).map(|(d, u, _)| (b, d.clone(), u.first))
            });
            let Some((b, dep, first)) = next else { return Ok(()) };
            again.insert(b);
            println!("  {b} once more: {dep} is different {}", if first { "in full" } else { "now" });
            if !self.build(b, false)? {
                self.rec.full.remove(b);
                self.rec.save(self.cfg)?;
            }
        }
    }

    /// One build, into its repo. False: it failed, or can't be built because
    /// another did.
    fn build(&mut self, b: &str, first: bool) -> Result<bool> {
        let cfg = self.cfg;
        let i = self.at(b);
        let installs = match self.plan.graph.installs(i, first, &self.has) {
            Ok(s) => s,
            Err(d) => {
                println!("  skip {b}: {d}, which it needs, failed first");
                return Ok(false);
            }
        };
        let goes_in = if first { installs.clone() } else { self.plan.graph.goes_in(i, &self.has) };
        let mut with = BTreeMap::new();
        let mut from = BTreeMap::new();
        for d in installs.iter().map(|d| &self.plan.graph.bases[*d]) {
            let Some((item, first)) = self.rec.full.get(d).map(|x| (x, false)).or(self.rec.first.get(d).map(|x| (x, true))) else { continue };
            with.insert(d.clone(), Used { first, tests: !goes_in.contains(&self.at(d)), seen: item.seen.clone() });
            from.extend(item.from.clone());
        }
        let on_first: Vec<String> = with.iter().filter(|(d, u)| u.first && (*d != b || installs.len() == 1)).map(|(d, _)| d.clone()).collect();
        let mut pkg = if first { self.tree.pkgs[b].for_first_build() } else { self.tree.pkgs[b].clone() };
        pkg.beside_first = with.values().any(|u| u.first);
        println!("  building {b} {}{}", pkg.info.full_version(), match (first, on_first.is_empty()) {
            (true, _) => " (first build)".to_string(),
            (_, true) => String::new(),
            _ => format!(" (with the first build of {})", names(&on_first)),
        });
        build::update_staging_chroot(cfg, &self.ch)?;
        match (self.work)(&self.ch, &pkg)? {
            Ok(built) => {
                let own = seen(cfg, &built.files)?;
                let (dir, name) = repo_of(cfg, first);
                let placed = repo::publish_to(cfg, &dir, &name, &built.files, cfg.sign)?;
                if !first {
                    let (dir, name) = repo_of(cfg, true);
                    index::remove(cfg, &dir, &name, &self.tree.pkgs[b].info.pkgnames, cfg.sign)?;
                }
                ops::force_install(cfg, &self.ch, &placed);
                // A build may have mended the build file.
                let now = Pkg { info: crate::srcinfo::load(cfg, &pkg.dir)?, ..pkg.clone() };
                from.insert(b.to_string(), loops::id_of(&now));
                let mut files = BTreeMap::new();
                for f in &placed {
                    files.insert(f.file_name().unwrap().to_string_lossy().to_string(), sum(f)?);
                }
                let item = Item { at: util::now(), from, with, seen: own, files, log: built.log.display().to_string(), untested: built.untested, autofixed: built.autofixed, flags: built.flags, portable: built.portable };
                if first { &mut self.rec.first } else { &mut self.rec.full }.insert(b.to_string(), item);
                self.rec.save(cfg)?;
                Ok(true)
            }
            Err(f) if f.reason == build::STOPPED => {
                println!("  stopped (what's built stays for the next run)");
                bail!(build::STOPPED)
            }
            Err(mut f) => {
                println!("    FAILED: {} (log: {})", f.reason, f.log.display());
                if first {
                    f.reason = format!("its first build: {}", f.reason);
                } else if !on_first.is_empty() {
                    f.reason = format!("{} (built with the first build of {})", f.reason, names(&on_first));
                }
                self.failed.insert(b.to_string(), f);
                Ok(false)
            }
        }
    }

    /// The full builds that are right as they are: nothing without a right
    /// full build of its own went into them, directly or through something
    /// that did, and they need nothing such to run. One that only their
    /// tests ran on has no part in them.
    fn right(&self) -> BTreeSet<String> {
        let mut good: BTreeSet<String> = self.rec.full.keys().filter(|b| !self.failed.contains_key(*b)).cloned().collect();
        loop {
            let bad: Vec<String> = good
                .iter()
                .filter(|b| {
                    let runs = self.plan.graph.runs_on(self.at(b), &self.has);
                    let needs = runs.iter().map(|d| &self.plan.graph.bases[*d]).filter(|d| self.members.contains(*d));
                    self.rec.full[*b].with.iter().filter(|(_, u)| !u.tests).map(|(d, _)| d).chain(needs).any(|d| !good.contains(d))
                })
                .cloned()
                .collect();
            if bad.is_empty() {
                return good;
            }
            bad.iter().for_each(|b| {
                good.remove(b);
            });
        }
    }

    /// Full builds that link a library only a first build had.
    fn stranded(&self, good: &BTreeSet<String>) -> Result<Vec<(String, String)>> {
        let mut gone: BTreeSet<String> = BTreeSet::new();
        let mut kept: BTreeSet<String> = BTreeSet::new();
        for b in self.rec.first.keys() {
            gone.extend(build::sonames(self.cfg, &self.rec.files(self.cfg, b, true))?);
            kept.extend(build::sonames(self.cfg, &self.rec.files(self.cfg, b, false))?);
        }
        gone.retain(|n| !kept.contains(n));
        let mut out = vec![];
        for b in good.iter().filter(|_| !gone.is_empty()) {
            for f in self.rec.files(self.cfg, b, false) {
                if let Some(n) = build::needed(self.cfg, &f)?.into_iter().find(|n| gone.contains(n)) {
                    out.push((b.clone(), n));
                    break;
                }
            }
        }
        Ok(out)
    }

    fn publish(&mut self, state: &mut State, main: &Chroot, l: &Loop) -> Result<Outcome> {
        let cfg = self.cfg;
        let fail = |reason: String| Failed { reason, log: PathBuf::new(), transient: false };
        for (b, lib) in self.stranded(&self.right())? {
            self.failed.insert(b, fail(format!("links {lib}, which only a first build had")));
        }
        for b in self.right() {
            let files = self.rec.files(cfg, &b, false);
            let gone = ops::dropped_sonames(cfg, state, &self.tree.pkgs[&b], &files)?;
            let users: Vec<String> = if gone.is_empty() { vec![] } else { ops::linkers(cfg, state, self.tree, &b, &gone)?.into_iter().filter(|u| !l.members.contains(u)).collect() };
            if !users.is_empty() {
                self.failed.insert(b, fail(format!("no longer ships {}, which {} link", gone.join(", "), names(&users))));
            }
        }
        if self.failed.is_empty() && l.members.iter().any(|b| cfg.toolchain.contains(b)) {
            build::update_staging_chroot(cfg, &self.ch)?;
            if let Err(e) = ops::smoke_test(cfg, &self.ch) {
                let b = l.members.iter().find(|b| cfg.toolchain.contains(b)).unwrap();
                self.failed.insert(b.clone(), fail(format!("smoke test: {e}")));
            }
        }
        let good = self.right();
        let mut out = Outcome { failed: self.failed.len(), left: l.members.iter().filter(|b| !good.contains(*b)).cloned().collect(), ..Outcome::default() };
        if !good.is_empty() {
            let files: Vec<PathBuf> = good.iter().flat_map(|b| self.rec.files(cfg, b, false)).collect();
            repo::publish(cfg, &files)?;
            repo::prune(cfg, &cfg.repo())?;
            let tree = Tree::load(cfg)?;
            for b in &good {
                let Some(pkg) = tree.pkgs.get(b) else { continue };
                let i = self.rec.full.remove(b).unwrap();
                self.rec.first.remove(b);
                let st = state.pkg(b);
                let version = pkg.info.full_version();
                (st.built, st.untested, st.flags) = (Some(version.clone()), i.untested, i.flags);
                st.portable = i.portable.then_some(version);
                (st.build_failed, st.bump_failed, st.held_major, st.transient) = (None, None, None, 0);
                ops::note_autofixed(state, b, &i.autofixed);
            }
            for b in &good {
                if let Some(pkg) = tree.pkgs.get(b) {
                    ops::note_dep_faults(cfg, state, &tree, pkg, &ops::published_files(cfg, state, pkg));
                }
            }
            state.save(cfg)?;
        }
        let tree = Tree::load(cfg)?;
        // The others wait for what failed: a failure of before, for want of
        // each other, says nothing any more.
        for b in &out.left {
            if let Some(s) = state.pkgs.get_mut(b) {
                s.build_failed = None;
            }
        }
        for (b, f) in std::mem::take(&mut self.failed).into_iter().filter(|(b, _)| tree.pkgs.contains_key(b)) {
            ops::note_failure(state, &b, self.tree.pkgs[&b].info.full_version(), f);
        }
        if out.left.is_empty() {
            util::remove_dir(&cfg.first_builds_dir())?;
            state.loops.remove(&loops::key(&l.members));
            println!("  ok: published {} package(s) together", good.len());
        } else {
            self.rec.save(cfg)?;
            if out.left.iter().any(|b| state.pkgs.get(b).is_some_and(|s| s.build_failed.is_some())) {
                state.loops.entry(loops::key(&l.members)).or_default().failed = loops::files_of(&tree, &l.members);
            }
            let left: Vec<String> = out.left.iter().cloned().collect();
            println!("  not published: {}{}", names(&left), if good.is_empty() { String::new() } else { format!("; published, as nothing of those went into them: {}", names(&good.iter().cloned().collect::<Vec<_>>())) });
        }
        out.published = good.into_iter().collect();
        if !out.published.is_empty()
            && let Err(e) = build::update_chroot(cfg, main)
        {
            println!("  warning: {e:#}");
        }
        Ok(out)
    }
}

/// A fingerprint of what a build that has these packages installed can tell
/// of them: what they need and provide, the files in them, the text of those
/// that aren't documentation (headers, .pc files, scripts), and of programs
/// and libraries what they are called, link and export. The code itself
/// isn't in it: no two builds need be alike there.
pub fn seen(cfg: &Config, files: &[PathBuf]) -> Result<String> {
    let mut lines: Vec<String> = vec![];
    for f in files.iter().filter(|f| !f.file_name().is_some_and(|n| repo::parse_filename(&n.to_string_lossy()).is_some_and(|(n, _)| n.ends_with("-debug")))) {
        let dir = cfg.work().join(format!("seen-{}", std::process::id()));
        util::remove_dir(&dir)?;
        std::fs::create_dir_all(&dir)?;
        util::output(Command::new("bsdtar").arg("-xf").arg(f).arg("-C").arg(&dir)).with_context(|| format!("unpacking {}", f.display()))?;
        let t: toml::Table = std::fs::read_to_string(dir.join("package.toml"))?.parse()?;
        for k in ["name", "depends", "provides"] {
            lines.push(format!("{k} {}", t.get(k).map(|v| v.to_string()).unwrap_or_default()));
        }
        let mut walk = vec![dir.join("files")];
        while let Some(d) = walk.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                let (path, kind) = (e.path(), e.file_type()?);
                if kind.is_dir() {
                    walk.push(path);
                    continue;
                }
                let name = path.strip_prefix(&dir)?.to_string_lossy().into_owned();
                lines.push(format!("{name} {}", if kind.is_symlink() { std::fs::read_link(&path)?.display().to_string() } else { told(&name, &path) }));
            }
        }
        util::remove_dir(&dir)?;
    }
    lines.sort();
    Ok(util::fingerprint(lines.join("\n").as_bytes()))
}

/// What there is to tell of one file.
fn told(name: &str, path: &Path) -> String {
    if ["files/usr/share/man/", "files/usr/share/doc/", "files/usr/share/info/", "files/usr/share/gtk-doc/", "files/usr/share/locale/"].iter().any(|d| name.starts_with(d)) || name.ends_with(".pyc") {
        return String::new();
    }
    let bytes = std::fs::read(path).unwrap_or_default();
    let elf = bytes.starts_with(b"\x7fELF");
    if !elf && !bytes.starts_with(b"!<arch>") {
        return util::fingerprint(&bytes);
    }
    let run = |c: &mut Command| c.arg(path).stderr(Stdio::null()).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    let mut nm = Command::new("nm");
    nm.args(if elf { ["-D", "--defined-only", "-P"] } else { ["-g", "--defined-only", "-P"] });
    // No symbols to read is an answer too, no nm isn't.
    let mut out: Vec<String> = match run(&mut nm) {
        Some(t) => t.lines().filter_map(|l| l.split_once(' ')).map(|(n, rest)| format!("{n} {}", rest.chars().next().unwrap_or(' '))).collect(),
        None => vec![util::fingerprint(&bytes)],
    };
    if elf {
        out.extend(run(Command::new("readelf").args(["-d", "--wide"])).unwrap_or_default().lines().filter(|l| l.contains("(NEEDED)") || l.contains("(SONAME)")).filter_map(|l| l.split_once('(')).map(|(_, l)| l.to_string()));
    }
    out.sort();
    out.dedup();
    out.join("\n")
}
