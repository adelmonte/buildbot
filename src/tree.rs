//! The tree: one directory per pkgbase holding package.build, SETTINGS, release-check.toml
//! and whatever else the package needs. Also the dependency graph between
//! tree packages (build order, reverse dependencies).

use crate::config::Config;
use crate::settings::Settings;
use crate::srcinfo::{self, SrcInfo};
use crate::util;
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Pkg {
    pub base: String,
    pub dir: PathBuf,
    pub info: SrcInfo,
    pub settings: Settings,
    /// The build for the build host (`host_march`, for the host repo), not
    /// the clients'. In the tree: a package only the build host uses
    /// (`host_only`, or nothing of it is in the clients' set), built once.
    pub host: bool,
    /// The build for one of the further targets (`[[target]]`), by its name.
    pub target: Option<String>,
    /// A first build (see `for_first_build`).
    pub first: bool,
    /// Built with a first build of another package installed.
    pub beside_first: bool,
}

impl Pkg {
    /// Is this a kernel? Kernels provide these module markers and ship a
    /// matching -headers package. Kernels always go through staging so
    /// prebuilt modules (nvidia-open etc.) are rebuilt with them.
    pub fn is_kernel(&self) -> bool {
        let p = &self.info.provides;
        p.iter().any(|x| x == "WIREGUARD-MODULE" || x == "KSMBD-MODULE")
            || (self.base.starts_with("linux") && self.info.pkgnames.contains(&format!("{}-headers", self.base)))
    }

    /// The same package as built for a further target: with its -march.
    /// Its tests ran when the clients' build was made.
    pub fn for_target(&self, t: &crate::config::Target) -> Pkg {
        let mut p = self.clone();
        p.target = Some(t.name.clone());
        p.settings.march = Some(t.march.clone());
        p.settings.tests = Some(false);
        p
    }

    /// The same package as built for the host repo: its tests run there, so
    /// it needs their dependencies too.
    pub fn for_host(&self) -> Pkg {
        let mut p = self.clone();
        p.host = true;
        // Where the build file differs by machine: what it comes to for this one.
        if let Some(info) = crate::srcinfo::for_host(&p.dir).filter(|i| i.full_version() == p.info.full_version()) {
            p.info = info;
        }
        p.info.take_checks();
        p
    }

    /// The first build of it, of packages that need each other: made without
    /// what its build file says it can do without, and without its tests.
    pub fn for_first_build(&self) -> Pkg {
        let mut p = self.clone();
        p.first = true;
        p.info = crate::srcinfo::for_first(&p.dir).filter(|i| i.full_version() == p.info.full_version()).unwrap_or_else(|| p.info.first());
        p
    }
}

pub struct Tree {
    pub pkgs: BTreeMap<String, Pkg>,
    /// Packages that couldn't be loaded (bad build file/SETTINGS), with why.
    /// They are skipped, so one broken package never stops everything else.
    pub broken: BTreeMap<String, String>,
    /// With `host_system`: the package names the clients' repo lists
    /// (`track::client_names`). None: all of them.
    pub clients: Option<BTreeSet<String>>,
}

impl Tree {
    /// Load every package in the tree (regenerating stale .SRCINFO files).
    pub fn load(cfg: &Config) -> Result<Tree> {
        Tree::load_with(cfg, &[])
    }

    /// The tree as it would be with these package directories in it.
    pub fn load_with(cfg: &Config, more: &[PathBuf]) -> Result<Tree> {
        let mut pkgs = BTreeMap::new();
        let mut broken = BTreeMap::new();
        let root = cfg.tree();
        let mut dirs: Vec<PathBuf> = more.to_vec();
        if root.exists() {
            for entry in std::fs::read_dir(&root)? {
                dirs.push(entry?.path());
            }
        }
        for dir in dirs {
            if !util::build_file(&dir).exists() {
                continue;
            }
            let base = dir.file_name().unwrap().to_string_lossy().to_string();
            let loaded = srcinfo::load(cfg, &dir).and_then(|info| Ok((info, Settings::read(&dir)?)));
            match loaded {
                Ok((info, settings)) => {
                    pkgs.insert(base.clone(), Pkg { base, dir, info, settings, host: false, target: None, first: false, beside_first: false });
                }
                Err(e) => {
                    let text = format!("{e:#}");
                    let why = text
                        .lines()
                        .find(|l| l.contains("ERROR"))
                        .or(text.lines().last())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    eprintln!("warning: skipping {base}: {why}");
                    broken.insert(base, why);
                }
            }
        }
        let clients = if cfg.uses_host_system() { crate::track::client_names(cfg, &pkgs) } else { None };
        for pkg in pkgs.values_mut() {
            // A host package: every build is the build host's (host_march, tests on).
            let for_clients = clients.as_ref().is_none_or(|c| pkg.info.pkgnames.iter().any(|n| c.contains(n)));
            pkg.host = cfg.uses_host_system() && (pkg.settings.host_only || !for_clients);
            if crate::build::runs_checks(cfg, pkg) {
                pkg.info.take_checks();
            }
        }
        Ok(Tree { pkgs, broken, clients })
    }

    /// Is package name `name` listed in the clients' repo?
    pub fn for_clients(&self, name: &str) -> bool {
        self.clients.as_ref().is_none_or(|c| c.contains(name))
    }

    pub fn get(&self, name: &str) -> Option<&Pkg> {
        self.pkgs.get(name).or_else(|| self.pkgs.values().find(|p| p.info.pkgnames.iter().any(|n| n == name)))
    }

    /// Map every pkgname and provided name to the pkgbase that builds it.
    /// Real package names win over `provides`.
    pub fn providers(&self) -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        for p in self.pkgs.values() {
            for prov in &p.info.provides {
                m.entry(prov.clone()).or_insert(p.base.clone());
            }
        }
        for p in self.pkgs.values() {
            for n in &p.info.pkgnames {
                m.insert(n.clone(), p.base.clone());
            }
        }
        m
    }

    /// Tree pkgbases that `base` needs to build (any kind of dependency).
    pub fn deps_of(&self, base: &str, prov: &BTreeMap<String, String>) -> BTreeSet<String> {
        let Some(p) = self.pkgs.get(base) else { return BTreeSet::new() };
        p.info.deps.iter().filter_map(|d| prov.get(d)).filter(|b| *b != base).cloned().collect()
    }

    /// The dependencies of `base` that its tests alone need.
    fn only_for_tests(&self, base: &str, prov: &BTreeMap<String, String>) -> BTreeSet<String> {
        let Some(p) = self.pkgs.get(base) else { return BTreeSet::new() };
        p.info.test_only.iter().filter_map(|d| prov.get(d)).cloned().collect()
    }

    /// Order `bases` so dependencies build first. A cycle is broken at a
    /// member that only waits for what its tests need, or else at the one
    /// most others depend on (and reported).
    pub fn build_order(&self, bases: &BTreeSet<String>) -> (Vec<String>, Vec<String>) {
        let prov = self.providers();
        let mut indeg: BTreeMap<&String, usize> = bases.iter().map(|b| (b, 0)).collect();
        let mut rev: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for b in bases {
            for d in self.deps_of(b, &prov) {
                if bases.contains(&d) {
                    *indeg.get_mut(b).unwrap() += 1;
                    rev.entry(d).or_default().push(b.clone());
                }
            }
        }
        let hard: BTreeMap<&String, BTreeSet<String>> = bases
            .iter()
            .map(|b| {
                let tests = self.only_for_tests(b, &prov);
                let mut h = self.deps_of(b, &prov);
                h.retain(|d| bases.contains(d) && !tests.contains(d));
                (b, h)
            })
            .collect();
        let mut ready: VecDeque<String> =
            indeg.iter().filter(|(_, n)| **n == 0).map(|(b, _)| (*b).clone()).collect();
        let mut order = vec![];
        let mut done = BTreeSet::new();
        let mut cycles = vec![];
        loop {
            while let Some(b) = ready.pop_front() {
                if !done.insert(b.clone()) {
                    continue;
                }
                order.push(b.clone());
                for r in rev.get(&b).cloned().unwrap_or_default() {
                    let n = indeg.get_mut(&r).unwrap();
                    *n = n.saturating_sub(1);
                    if *n == 0 {
                        ready.push_back(r);
                    }
                }
            }
            // Anything left is in a cycle: take the one most of the rest
            // waits on (python before llvm when python is the update), so a
            // failure there shows before the others are built for nothing.
            let waiting = |b: &String| rev.get(b).map_or(0, |r| r.iter().filter(|x| !done.contains(*x)).count());
            let missing = |b: &String| hard[b].iter().filter(|d| !done.contains(*d)).count();
            // cycle_first counts once all that's left of its dependencies
            // are packages that wait on it in turn.
            let first = |b: &String| {
                self.pkgs.get(b).is_some_and(|p| p.settings.cycle_first)
                    && hard[b].iter().filter(|d| !done.contains(*d)).all(|d| hard.get(d).is_some_and(|h| h.contains(b)))
            };
            match bases.iter().filter(|b| !done.contains(*b)).max_by(|a, b| first(a).cmp(&first(b)).then((missing(a) == 0).cmp(&(missing(b) == 0))).then(waiting(a).cmp(&waiting(b))).then(b.cmp(a))) {
                Some(b) => {
                    cycles.push(b.clone());
                    ready.push_back(b.clone());
                }
                None => break,
            }
        }
        (order, cycles)
    }

    /// The pkgbases the build chroot installs: what is in it (`chroot`), every
    /// build, check and runtime dependency of a tree package, and what those
    /// need to run. With `host_repo` they get a host build.
    pub fn host_set(&self, chroot: &BTreeSet<String>) -> BTreeSet<String> {
        let prov = self.providers();
        let mut todo: Vec<String> = chroot
            .iter()
            .chain(self.pkgs.values().flat_map(|p| p.info.deps.iter().chain(&p.info.check_deps)))
            .filter_map(|n| prov.get(n).cloned())
            .collect();
        let mut set = BTreeSet::new();
        while let Some(b) = todo.pop() {
            if !set.insert(b.clone()) {
                continue;
            }
            if let Some(p) = self.pkgs.get(&b) {
                todo.extend(p.info.runtime_deps.iter().filter_map(|d| prov.get(d)).filter(|d| !set.contains(*d)).cloned());
            }
        }
        set
    }

    /// Package names that only the build host gets (host packages).
    pub fn host_only_names(&self) -> BTreeSet<String> {
        self.pkgs.values().filter(|p| p.host).flat_map(|p| p.info.pkgnames.iter().cloned()).collect()
    }

    /// Tree packages that need `base` to run, directly. Not their dependents
    /// in turn: rebuilding a package doesn't change what it offers them.
    pub fn runtime_dependents(&self, base: &str) -> BTreeSet<String> {
        let prov = self.providers();
        self.pkgs
            .values()
            .filter(|p| p.base != base && p.info.runtime_deps.iter().any(|d| prov.get(d).is_some_and(|b| b == base)))
            .map(|p| p.base.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkg(name: &str, deps: &[&str]) -> (String, Pkg) {
        let settings = Settings { policy: "manual".into(), ..Settings::new() };
        let info = SrcInfo { pkgbase: name.into(), pkgnames: vec![name.into()], deps: deps.iter().map(|d| d.to_string()).collect(), ..Default::default() };
        (name.into(), Pkg { base: name.into(), dir: PathBuf::new(), info, settings, host: false, target: None, first: false, beside_first: false })
    }

    #[test]
    fn cycle_breaks_at_what_most_wait_on() {
        // python and llvm need each other; mesa and meson need python.
        let tree = Tree {
            pkgs: [pkg("python", &["llvm"]), pkg("llvm", &["python"]), pkg("mesa", &["python", "llvm"]), pkg("meson", &["python"])].into(),
            broken: BTreeMap::new(),
            clients: None,
        };
        let set: BTreeSet<String> = tree.pkgs.keys().cloned().collect();
        let (order, cycles) = tree.build_order(&set);
        assert_eq!(cycles, vec!["python"]);
        assert_eq!(order, vec!["python", "llvm", "meson", "mesa"]);
    }

    #[test]
    fn a_cycle_breaks_where_only_tests_wait() {
        // sphinx runs on jinja, whose tests alone need pytest, which needs sphinx.
        let mut tree = Tree {
            pkgs: [pkg("cairo", &["sphinx"]), pkg("sphinx", &["jinja"]), pkg("jinja", &["pytest"]), pkg("pytest", &["sphinx"])].into(),
            broken: BTreeMap::new(),
            clients: None,
        };
        tree.pkgs.get_mut("jinja").unwrap().info.test_only = vec!["pytest".into()];
        let set: BTreeSet<String> = tree.pkgs.keys().cloned().collect();
        let (order, cycles) = tree.build_order(&set);
        assert_eq!(cycles, vec!["jinja"]);
        assert_eq!(order, vec!["jinja", "sphinx", "cairo", "pytest"]);
    }

    #[test]
    fn host_set_is_what_builds_install_and_what_that_needs() {
        let mut tree = Tree {
            pkgs: [pkg("app", &["meson", "libfoo"]), pkg("meson", &["python"]), pkg("python", &[]), pkg("libfoo", &[]), pkg("libbar", &[]), pkg("bash", &[]), pkg("readline", &[])].into(),
            broken: BTreeMap::new(),
            clients: None,
        };
        tree.pkgs.get_mut("python").unwrap().info.runtime_deps = vec!["libbar".into()];
        tree.pkgs.get_mut("bash").unwrap().info.runtime_deps = vec!["readline".into()];
        let got = tree.host_set(&BTreeSet::from(["bash".to_string()]));
        let want: BTreeSet<String> = ["meson", "python", "libfoo", "libbar", "bash", "readline"].map(String::from).into();
        assert_eq!(got, want, "app is built, never installed into the chroot");
    }
}
