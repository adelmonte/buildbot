//! Packages that need each other to be built, and none of them is there yet:
//! which they are, and the fewest first builds that open such a loop.
//!
//! What a build needs is what native would install for it: its build
//! dependencies, with everything those need to run. A split package that
//! needs another one to run closes a loop only when a build installs it.

use crate::build;
use crate::config::Config;
use crate::state::State;
use crate::tree::{Pkg, Tree};
use crate::{index, merge, ops, util};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};

/// The most combinations of first builds tried for the smallest; past it,
/// one that none can be left out of is taken.
const MOST_TRIED: usize = 3000;

/// What becomes of a loop.
#[derive(Debug, Clone, PartialEq)]
pub enum How {
    /// First builds open it (`Plan::steps`).
    Open,
    /// None of its packages offers the first build it takes (`Plan::advice`).
    Shut,
    /// Its last run failed at these, and none was edited or retried since.
    Failed(Vec<String>),
    /// It also needs this package, which isn't there and isn't being built.
    Lacks(String),
}

#[derive(Debug, Clone)]
pub struct Loop {
    pub members: Vec<String>,
    pub how: How,
    /// Others to be built that need one of its packages.
    pub waiting: BTreeSet<String>,
}

/// What to build: the order as it was when no packages need each other.
#[derive(Default)]
pub struct Plan {
    pub order: Vec<String>,
    pub loops: Vec<Loop>,
    pub graph: Graph,
}

/// How far a package is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Has {
    Nothing,
    First,
    Full,
}

/// A dependency: the split packages that would do, the first choice first.
#[derive(Debug, Clone)]
struct Need {
    name: String,
    by: Vec<usize>,
    /// Those of them whose first build isn't one that would.
    not_first: Vec<usize>,
}

/// The dependencies between the tree's packages that aren't there yet.
#[derive(Clone, Default)]
pub struct Graph {
    pub bases: Vec<String>,
    at: BTreeMap<String, usize>,
    /// The package each split package is built by.
    of: Vec<usize>,
    /// For each package what its full and its first build install.
    build: Vec<Vec<Need>>,
    first: Vec<Option<Vec<Need>>>,
    /// What its full build installs, those only its tests need left out.
    made: Vec<Vec<Need>>,
    /// For each split package what it needs to run, and as a first build.
    run: Vec<Vec<Need>>,
    run_first: Vec<Vec<Need>>,
}

impl Graph {
    /// `there`: package names (and what they provide) that builds can have
    /// already.
    pub fn new(tree: &Tree, there: &BTreeSet<String>) -> Graph {
        let bases: Vec<String> = tree.pkgs.keys().cloned().collect();
        let at = bases.iter().enumerate().map(|(i, b)| (b.clone(), i)).collect();
        let (mut of, mut names) = (vec![], vec![]);
        let mut own: BTreeMap<&str, usize> = BTreeMap::new();
        for (i, p) in tree.pkgs.values().enumerate() {
            for n in &p.info.pkgnames {
                own.insert(n, of.len());
                names.push((n.as_str(), p));
                of.push(i);
            }
        }
        let mut provided: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (k, (n, p)) in names.iter().enumerate() {
            for v in p.info.provides_of(n) {
                provided.entry(v).or_default().push(k);
            }
        }
        let firsts: Vec<Option<Pkg>> = tree.pkgs.values().map(|p| p.info.has_first_build().then(|| p.for_first_build())).collect();
        let lacks = |k: usize, d: &String| firsts[of[k]].as_ref().is_some_and(|p| !(p.info.pkgnames.iter().any(|n| n == names[k].0) && (d == names[k].0 || p.info.provides_of(names[k].0).contains(d))));
        let needs = |deps: &[String]| -> Vec<Need> {
            deps.iter()
                .filter(|d| !there.contains(*d))
                .filter_map(|d| {
                    let mut by: Vec<usize> = own.get(d.as_str()).copied().into_iter().collect();
                    by.extend(provided.get(d.as_str()).into_iter().flatten().filter(|k| Some(*k) != own.get(d.as_str())));
                    // Nothing in the tree has it: native says so at the build.
                    let not_first = by.iter().copied().filter(|k| lacks(*k, d)).collect();
                    (!by.is_empty()).then(|| Need { name: d.clone(), by, not_first })
                })
                .collect()
        };
        Graph {
            build: tree.pkgs.values().map(|p| needs(&build::build_deps(p))).collect(),
            made: tree.pkgs.values().map(|p| needs(&build::build_deps(p).into_iter().filter(|d| !p.info.test_build_deps.contains(d)).collect::<Vec<_>>())).collect(),
            first: firsts.iter().map(|p| p.as_ref().map(|p| needs(&build::build_deps(p)))).collect(),
            run: names.iter().map(|(n, p)| needs(p.info.depends_of(n))).collect(),
            run_first: names.iter().zip(&of).map(|((n, p), i)| needs(firsts[*i].as_ref().unwrap_or(p).info.depends_of(n))).collect(),
            bases,
            at,
            of,
        }
    }

    pub fn index(&self, base: &str) -> Option<usize> {
        self.at.get(base).copied()
    }

    /// The packages a build of `b` has installed, or what stops it: a
    /// dependency none of whose packages is there.
    pub fn installs(&self, b: usize, first: bool, has: &[Has]) -> std::result::Result<BTreeSet<usize>, String> {
        let needs = if first { self.first[b].as_ref() } else { None }.unwrap_or(&self.build[b]);
        self.walk(needs, has, false).map_err(|n| n.name.clone())
    }

    /// Of those, the ones that have a part in what comes out: not there for
    /// its tests alone.
    pub fn goes_in(&self, b: usize, has: &[Has]) -> BTreeSet<usize> {
        self.walk(&self.made[b], has, true).unwrap_or_default()
    }

    /// The packages `b` needs to run, all of its split packages.
    pub fn runs_on(&self, b: usize, has: &[Has]) -> BTreeSet<usize> {
        let mut out = BTreeSet::new();
        for (k, _) in self.of.iter().enumerate().filter(|(_, i)| **i == b) {
            out.extend(self.walk(&self.run[k], has, true).unwrap_or_default());
        }
        out
    }

    fn there(&self, n: &Need, k: usize, has: &[Has]) -> bool {
        match has[self.of[k]] {
            Has::Nothing => false,
            Has::First => !n.not_first.contains(&k),
            Has::Full => true,
        }
    }

    /// From `needs` through everything that needs to run. `all`: what isn't
    /// there counts as if it were, by the first package that would do.
    fn walk<'a>(&'a self, needs: &'a [Need], has: &[Has], all: bool) -> std::result::Result<BTreeSet<usize>, &'a Need> {
        let mut seen = vec![false; self.of.len()];
        let mut out = BTreeSet::new();
        let mut todo: Vec<&Need> = needs.iter().rev().collect();
        while let Some(n) = todo.pop() {
            let there = n.by.iter().copied().find(|k| self.there(n, *k, has));
            let k = match there {
                Some(k) => k,
                None if all => n.by[0],
                None => return Err(n),
            };
            if std::mem::replace(&mut seen[k], true) {
                continue;
            }
            let b = self.of[k];
            out.insert(b);
            todo.extend(if has[b] == Has::First { &self.run_first[k] } else { &self.run[k] });
        }
        Ok(out)
    }

    /// Everything a build of `b` would have installed, there or not.
    fn wants(&self, b: usize, has: &[Has]) -> BTreeSet<usize> {
        self.walk(&self.build[b], has, true).unwrap_or_default()
    }

    /// Build what can be of `todo`, in its order; when nothing can, a first
    /// build of one of `firsts`; when none of those can either, a first-built
    /// one again in full. The builds in order (true: a first build). It all
    /// worked out when everything in `todo` is full.
    fn run(&self, todo: &[usize], firsts: &[usize], has: &mut [Has]) -> Vec<(usize, bool)> {
        let mut steps = vec![];
        let mut left: Vec<usize> = todo.iter().copied().filter(|b| has[*b] == Has::Nothing).collect();
        // What each of them waited for when last looked at.
        let mut waits: BTreeMap<usize, &Need> = BTreeMap::new();
        loop {
            let before = steps.len();
            left.retain(|b| {
                if waits.get(b).is_some_and(|n| !n.by.iter().any(|k| self.there(n, *k, has))) {
                    return true;
                }
                match self.walk(&self.build[*b], has, false) {
                    Ok(_) => {
                        has[*b] = Has::Full;
                        steps.push((*b, false));
                        false
                    }
                    Err(n) => {
                        waits.insert(*b, n);
                        true
                    }
                }
            });
            if steps.len() > before {
                continue;
            }
            let next = left.iter().position(|b| firsts.contains(b) && self.first[*b].as_ref().is_some_and(|n| self.walk(n, has, false).is_ok()));
            if let Some(i) = next {
                let b = left.remove(i);
                has[b] = Has::First;
                steps.push((b, true));
                continue;
            }
            let Some(b) = todo.iter().copied().find(|b| has[*b] == Has::First && self.walk(&self.build[*b], has, false).is_ok()) else { break };
            has[b] = Has::Full;
            steps.push((b, false));
        }
        steps
    }

    /// The loop `m` by itself, everything else it needs being there: what
    /// needs one of its packages through another package needs it directly.
    fn only(&self, m: &[usize]) -> Graph {
        let place: BTreeMap<usize, usize> = m.iter().enumerate().map(|(i, b)| (*b, i)).collect();
        let own: Vec<usize> = (0..self.of.len()).filter(|k| place.contains_key(&self.of[*k])).collect();
        let new: BTreeMap<usize, usize> = own.iter().enumerate().map(|(i, k)| (*k, i)).collect();
        let tight = |needs: &Vec<Need>| -> Vec<Need> {
            let mut out = vec![];
            for direct in needs {
                let mut seen = BTreeSet::new();
                let mut todo = vec![direct];
                while let Some(n) = todo.pop() {
                    match n.by.iter().find(|k| !new.contains_key(k)) {
                        Some(k) if seen.insert(*k) => todo.extend(&self.run[*k]),
                        Some(_) => {}
                        None => out.push(Need { name: direct.name.clone(), by: n.by.iter().map(|k| new[k]).collect(), not_first: n.not_first.iter().map(|k| new[k]).collect() }),
                    }
                }
            }
            out
        };
        Graph {
            bases: m.iter().map(|b| self.bases[*b].clone()).collect(),
            at: m.iter().enumerate().map(|(i, b)| (self.bases[*b].clone(), i)).collect(),
            of: own.iter().map(|k| place[&self.of[*k]]).collect(),
            build: m.iter().map(|b| tight(&self.build[*b])).collect(),
            made: vec![],
            first: m.iter().map(|b| self.first[*b].as_ref().map(&tight)).collect(),
            run: own.iter().map(|k| tight(&self.run[*k])).collect(),
            run_first: own.iter().map(|k| tight(&self.run_first[*k])).collect(),
        }
    }

    /// Do first builds of `firsts` open the loop this is all of?
    fn opens(&self, firsts: &[usize]) -> bool {
        let mut has = vec![Has::Nothing; self.bases.len()];
        self.run(&(0..self.bases.len()).collect::<Vec<_>>(), firsts, &mut has);
        has.iter().all(|h| *h == Has::Full)
    }

    /// The groups of `nodes` that need each other (one that needs itself
    /// too), each in the order of `nodes`; those that others need first.
    fn loops(&self, nodes: &[usize], has: &[Has]) -> Vec<Vec<usize>> {
        let within: BTreeSet<usize> = nodes.iter().copied().collect();
        let needs: BTreeMap<usize, Vec<usize>> = nodes.iter().map(|b| (*b, self.wants(*b, has).into_iter().filter(|d| within.contains(d)).collect())).collect();
        // Tarjan's, with a stack of its own: a chain may be thousands long.
        let (mut number, mut low) = (BTreeMap::new(), BTreeMap::new());
        let (mut stack, mut on, mut out) = (vec![], BTreeSet::new(), vec![]);
        for start in nodes {
            if number.contains_key(start) {
                continue;
            }
            let mut calls = vec![(*start, 0)];
            while let Some((b, i)) = calls.pop() {
                if i == 0 {
                    number.insert(b, number.len());
                    low.insert(b, number[&b]);
                    stack.push(b);
                    on.insert(b);
                } else {
                    let l = low[&needs[&b][i - 1]].min(low[&b]);
                    if on.contains(&needs[&b][i - 1]) {
                        low.insert(b, l);
                    }
                }
                let mut i = i;
                let mut down = false;
                while let Some(d) = needs[&b].get(i) {
                    i += 1;
                    if !number.contains_key(d) {
                        calls.push((b, i));
                        calls.push((*d, 0));
                        down = true;
                        break;
                    }
                    if on.contains(d) {
                        low.insert(b, low[&b].min(number[d]));
                    }
                }
                if !down && low[&b] == number[&b] {
                    let mut group = BTreeSet::new();
                    while let Some(x) = stack.pop() {
                        on.remove(&x);
                        group.insert(x);
                        if x == b {
                            break;
                        }
                    }
                    if group.len() > 1 || needs[&b].contains(&b) {
                        out.push(nodes.iter().copied().filter(|n| group.contains(n)).collect());
                    }
                }
            }
        }
        out
    }

    /// `m` with a first build made without these too.
    fn give(&mut self, m: usize, without: &[String]) {
        let goes = |n: &Need| without.contains(&n.name);
        let mut needs = self.first[m].clone().unwrap_or_else(|| self.build[m].clone());
        needs.retain(|n| !goes(n));
        self.first[m] = Some(needs);
        for (k, _) in self.of.iter().enumerate().filter(|(_, b)| **b == m) {
            self.run_first[k].retain(|n| !goes(n));
        }
    }
}

/// The smallest part of `from` that `opens`, which holds for all of it; the
/// ones that come first in `from` rather than later ones.
fn smallest(from: &[usize], opens: &dyn Fn(&[usize]) -> bool) -> Vec<usize> {
    // Without these it never opens.
    let (must, rest): (Vec<usize>, Vec<usize>) = from.iter().partition(|c| !opens(&from.iter().copied().filter(|x| x != *c).collect::<Vec<_>>()));
    if opens(&must) {
        return must;
    }
    let mut tried = 0;
    for size in 1..rest.len() {
        let mut pick: Vec<usize> = (0..size).collect();
        loop {
            tried += 1;
            if tried > MOST_TRIED {
                let mut set = from.to_vec();
                for c in rest.iter().rev() {
                    let less: Vec<usize> = set.iter().copied().filter(|x| x != c).collect();
                    if opens(&less) {
                        set = less;
                    }
                }
                return set;
            }
            let set: Vec<usize> = from.iter().copied().filter(|x| must.contains(x) || pick.iter().any(|i| rest[*i] == *x)).collect();
            if opens(&set) {
                return set;
            }
            // The next combination.
            let Some(i) = (0..size).rev().find(|i| pick[*i] < rest.len() - size + i) else { break };
            pick[i] += 1;
            for j in i + 1..size {
                pick[j] = pick[j - 1] + 1;
            }
        }
    }
    from.to_vec()
}

/// What builds can have already: what buildbot's repos list, what the build
/// chroot holds, and what it is told to go without (`stand_in`).
fn there(cfg: &Config, state: &State, tree: &Tree) -> BTreeSet<String> {
    let bare = |d: &str| d.split(['<', '>', '=']).next().unwrap_or(d).to_string();
    let mut out = build::installed(cfg, &build::Chroot::main(cfg).root());
    if let Some(s) = cfg.chroot_native.get("stand_in").and_then(|v| v.as_table()) {
        out.extend(s.keys().cloned());
    }
    // Built, and a split package of it isn't listed (no client has it): as
    // it always was, not a loop.
    let missing = ops::missing_builds(cfg, state, tree);
    for p in tree.pkgs.values().filter(|p| state.pkgs.get(&p.base).is_some_and(|s| s.built.is_some()) && !missing.contains(&p.base)) {
        out.extend(p.info.pkgnames.iter().chain(&p.info.provides).cloned());
    }
    // What's listed, as long as what it needs in turn can be had too.
    let mut listed: Vec<(Vec<String>, Vec<String>)> = vec![];
    for dir in std::iter::once(cfg.repo()).chain(cfg.uses_host_repo().then(|| cfg.host_repo_dir())) {
        for t in index::load(&dir).unwrap_or_default() {
            let list = |k: &str| t.get(k).and_then(|v| v.as_array()).into_iter().flatten().filter_map(|v| v.as_str()).map(bare).collect::<Vec<_>>();
            listed.push((t.get("name").and_then(|v| v.as_str()).map(String::from).into_iter().chain(list("provides")).collect(), list("depends")));
        }
    }
    let ours = tree.providers();
    loop {
        let all: BTreeSet<&String> = out.iter().chain(listed.iter().flat_map(|(names, _)| names)).collect();
        let good: Vec<bool> = listed.iter().map(|(_, needs)| needs.iter().all(|d| all.contains(d) || !ours.contains_key(d))).collect();
        if good.iter().all(|g| *g) {
            break;
        }
        let mut good = good.into_iter();
        listed.retain(|_| good.next() == Some(true));
    }
    out.extend(listed.into_iter().flat_map(|(names, _)| names));
    out
}

/// A fingerprint of a loop's build files and what lies beside them.
pub fn files_of(tree: &Tree, members: &[String]) -> String {
    let all: Vec<String> = members.iter().filter_map(|b| tree.pkgs.get(b)).map(id_of).collect();
    util::fingerprint(all.join(" ").as_bytes())
}

/// What a package is built from: its version and its files.
pub fn id_of(p: &Pkg) -> String {
    format!("{} {}", p.info.full_version(), merge::read(&p.dir).map(|f| merge::exact(&f, false)).unwrap_or_default())
}

pub fn key(members: &[String]) -> String {
    let mut m = members.to_vec();
    m.sort();
    m.join(" ")
}

/// `order` (packages to build, in build order) with its loops: each one's
/// packages together where it's their turn, and what can't be built left
/// out. Without loops it stays exactly as it is. `again`: loops whose last
/// run failed are tried too.
pub fn plan(cfg: &Config, state: &State, tree: &Tree, order: Vec<String>, again: bool) -> Plan {
    if !cfg.first_builds || order.is_empty() {
        return Plan { order, ..Plan::default() };
    }
    plan_with(Graph::new(tree, &there(cfg, state, tree)), order, |members| {
        let note = state.loops.get(&key(members))?;
        let failed: Vec<String> = members.iter().filter(|b| state.pkgs.get(*b).and_then(|s| s.build_failed.as_ref()).is_some_and(|f| f.blocks())).cloned().collect();
        (!again && !failed.is_empty() && note.failed == files_of(tree, members)).then_some(failed)
    })
}

fn plan_with(g: Graph, order: Vec<String>, failed: impl Fn(&[String]) -> Option<Vec<String>>) -> Plan {
    let none = vec![Has::Nothing; g.bases.len()];
    let want: Vec<usize> = order.iter().filter_map(|b| g.index(b)).collect();
    let wanted: BTreeSet<usize> = want.iter().copied().collect();
    let mut has = none.clone();
    g.run(&want, &[], &mut has);
    if want.iter().all(|b| has[*b] == Has::Full) {
        return Plan { order, loops: vec![], graph: g };
    }
    // The packages not being built are in it too: one that failed for want
    // of the others is part of the loop.
    let stuck: Vec<usize> = want.iter().copied().chain((0..g.bases.len()).filter(|b| !wanted.contains(b))).filter(|b| has[*b] == Has::Nothing).collect();
    let groups: Vec<Vec<usize>> = g.loops(&stuck, &has).into_iter().filter(|m| m.iter().any(|b| wanted.contains(b))).collect();
    if groups.is_empty() {
        return Plan { order, loops: vec![], graph: g };
    }
    let looped: BTreeSet<usize> = groups.iter().flatten().copied().collect();
    let name = |b: &usize| g.bases[*b].clone();
    let needs: BTreeMap<usize, BTreeSet<usize>> = want.iter().chain(&looped).map(|b| (*b, g.wants(*b, &has))).collect();
    let mut loops: Vec<(Vec<usize>, Loop)> = vec![];
    // Packages of loops that stay closed.
    let mut shut: BTreeSet<usize> = BTreeSet::new();
    for m in groups {
        let all: BTreeSet<usize> = m.iter().flat_map(|b| needs[b].iter().copied()).collect();
        let members: Vec<String> = m.iter().map(name).collect();
        if !all.is_disjoint(&shut) {
            // It waits for that one, like any other package.
            shut.extend(&m);
            continue;
        }
        let lacks = all.iter().find(|b| has[**b] == Has::Nothing && !wanted.contains(b) && !looped.contains(b));
        let how = match (failed(&members), lacks) {
            (Some(f), _) => How::Failed(f),
            (_, Some(b)) => How::Lacks(name(b)),
            _ if opens(&g, &m) => How::Open,
            _ => How::Shut,
        };
        if how != How::Open {
            shut.extend(&m);
        }
        loops.push((m, Loop { members, how, waiting: BTreeSet::new() }));
    }
    // Whatever needs one of these, however far down.
    let after = |from: &[usize]| -> BTreeSet<usize> {
        let mut out: BTreeSet<usize> = from.iter().copied().collect();
        loop {
            let more: Vec<usize> = want.iter().copied().filter(|b| !out.contains(b) && !needs[b].is_disjoint(&out)).collect();
            if more.is_empty() {
                break;
            }
            out.extend(more);
        }
        out
    };
    for (m, l) in &mut loops {
        l.waiting = after(m).iter().filter(|b| !m.contains(b)).map(name).collect();
    }
    let shut = after(&shut.into_iter().collect::<Vec<_>>());
    let open: Vec<&Vec<usize>> = loops.iter().filter(|(_, l)| l.how == How::Open).map(|(m, _)| m).collect();
    // Each open loop takes its turn as one, after what any of it needs.
    let mut units: Vec<Vec<usize>> = vec![];
    for b in &want {
        if shut.contains(b) || units.iter().any(|u| u.contains(b)) {
            continue;
        }
        units.push(open.iter().find(|m| m.contains(b)).map(|m| m.to_vec()).unwrap_or(vec![*b]));
    }
    let unit_of: BTreeMap<usize, usize> = units.iter().enumerate().flat_map(|(i, u)| u.iter().map(move |b| (*b, i))).collect();
    let mut left: Vec<BTreeSet<usize>> = units.iter().enumerate().map(|(i, u)| u.iter().flat_map(|b| &needs[b]).filter_map(|d| unit_of.get(d).copied()).filter(|d| *d != i).collect()).collect();
    let mut waiting: BTreeSet<usize> = (0..units.len()).collect();
    let mut out = vec![];
    while let Some(i) = waiting.iter().copied().find(|i| left[*i].is_empty()).or(waiting.first().copied()) {
        waiting.remove(&i);
        left.iter_mut().for_each(|l| {
            l.remove(&i);
        });
        out.extend(units[i].iter().map(name));
    }
    Plan { order: out, loops: loops.into_iter().map(|(_, l)| l).collect(), graph: g }
}

fn opens(g: &Graph, m: &[usize]) -> bool {
    let g = g.only(m);
    g.opens(&(0..m.len()).filter(|b| g.first[*b].is_some()).collect::<Vec<_>>())
}

impl Plan {
    /// The loop by itself, and its packages that offer a first build: the
    /// ones that only leave out tests first, then those that have everything
    /// the package needs to run.
    fn only(&self, tree: &Tree, l: &Loop) -> (Graph, Vec<usize>) {
        let g = self.graph.only(&l.members.iter().filter_map(|b| self.graph.index(b)).collect::<Vec<_>>());
        let info = |b: &usize| &tree.pkgs[&g.bases[*b]].info;
        let mut offer: Vec<usize> = (0..g.bases.len()).filter(|b| g.first[*b].is_some()).collect();
        offer.sort_by_key(|b| (!info(b).bootstrap_without.is_empty(), info(b).bootstrap_without.iter().filter(|w| info(b).runtime_deps.contains(w)).count()));
        (g, offer)
    }

    /// The builds that open a loop, in order, with the fewest first builds;
    /// true: a first build.
    pub fn steps(&self, tree: &Tree, l: &Loop) -> Vec<(String, bool)> {
        let (g, offer) = self.only(tree, l);
        let firsts = smallest(&offer, &|f| g.opens(f));
        let mut has = vec![Has::Nothing; g.bases.len()];
        g.run(&(0..g.bases.len()).collect::<Vec<_>>(), &firsts, &mut has).into_iter().map(|(b, first)| (g.bases[b].clone(), first)).collect()
    }

    /// What would open a loop nothing opens: the fewest packages to give a
    /// first build beside those that have one, and the fewest names in each
    /// one's `bootstrap_without`. Whether the package can do without those
    /// is for a person to find out.
    pub fn advice(&self, tree: &Tree, l: &Loop) -> Vec<(String, Vec<String>)> {
        let (g, offer) = self.only(tree, l);
        let info = |b: &usize| &tree.pkgs[&g.bases[*b]].info;
        let could: Vec<Vec<String>> = g.build.iter().map(|needs| needs.iter().map(|n| n.name.clone()).collect::<BTreeSet<_>>().into_iter().collect()).collect();
        let runs = |b: &usize, w: &String| info(b).runtime_deps.contains(w);
        let opens = |given: &[(usize, Vec<String>)]| {
            let mut h = g.clone();
            given.iter().for_each(|(b, w)| h.give(*b, w));
            h.opens(&offer.iter().copied().chain(given.iter().map(|(b, _)| *b)).collect::<Vec<_>>())
        };
        let whole = |f: &[usize]| f.iter().map(|b| (*b, could[*b].clone())).collect::<Vec<_>>();
        let mut from: Vec<usize> = (0..g.bases.len()).filter(|b| !could[*b].is_empty()).collect();
        from.sort_by_key(|b| (could[*b].iter().filter(|w| runs(b, w)).count(), could[*b].len()));
        let mut given = whole(&smallest(&from, &|f| opens(&whole(f))));
        for i in 0..given.len() {
            let b = given[i].0;
            let mut names = given[i].1.clone();
            // What it needs to run stays, if that can be.
            names.sort_by_key(|w| !runs(&b, w));
            for w in names {
                let was = given[i].1.clone();
                given[i].1.retain(|x| *x != w);
                if !opens(&given) {
                    given[i].1 = was;
                }
            }
        }
        let had = |b: &usize| info(b).bootstrap_without.iter().cloned();
        given.into_iter().map(|(b, w)| (g.bases[b].clone(), had(&b).chain(w).collect::<BTreeSet<_>>().into_iter().collect())).collect()
    }
}

/// "a, b need each other", or "a needs itself".
pub fn who(l: &Loop) -> String {
    format!("{} {}", crate::first::names(&l.members), if l.members.len() == 1 { "needs itself" } else { "need each other" })
}

/// What would open a loop, one line for each build file to change.
pub fn gives(advice: &[(String, Vec<String>)]) -> Vec<String> {
    advice.iter().map(|(b, w)| format!("bootstrap_without=({}) in {b}'s build file", w.join(" "))).collect()
}

fn others(n: usize) -> String {
    match n {
        0 => String::new(),
        1 => "; 1 other package waits for that".into(),
        n => format!("; {n} other packages wait for that"),
    }
}

/// Say which loops stay closed, and why: `every` one, or only those nothing
/// opens, once until one of their build files changes.
pub fn tell(state: &mut State, tree: &Tree, plan: &Plan, every: bool) {
    for l in &plan.loops {
        match &l.how {
            How::Open => {}
            How::Shut => {
                let files = files_of(tree, &l.members);
                let note = state.loops.entry(key(&l.members)).or_default();
                if note.told != files {
                    note.advice = plan.advice(tree, l);
                } else if !every {
                    continue;
                }
                note.told = files;
                println!("{} to be built, and none offers a first build that would do{}", who(l), others(l.waiting.len()));
                println!("  what would, if it builds without: {}", gives(&note.advice).join("; "));
            }
            How::Failed(b) if every => println!("{} to be built, which failed last time at {}: buildbot retry {}", who(l), b.join(", "), b.join(" ")),
            How::Lacks(b) if every => println!("{} to be built, and {b} too, which isn't built", who(l)),
            _ => {}
        }
    }
}

/// What a plan that isn't started yet says of its loops, for `only` these
/// packages or what they wait for.
pub fn foresee(tree: &Tree, plan: &Plan, only: &BTreeSet<String>) -> Vec<String> {
    let mut out = vec![];
    for l in plan.loops.iter().filter(|l| l.members.iter().any(|m| only.contains(m)) || !l.waiting.is_disjoint(only)) {
        match &l.how {
            How::Open => out.push(format!("{} to be built: {}", who(l), crate::first::how(tree, &plan.steps(tree, l)))),
            How::Shut => {
                out.push(format!("{} to be built, and none offers a first build that would do: they can't be built yet{}", who(l), others(l.waiting.len())));
                out.push(format!("  what would, if it builds without: {}", gives(&plan.advice(tree, l)).join("; ")));
            }
            How::Failed(b) => out.push(format!("{} to be built, which failed last time at {}", who(l), b.join(", "))),
            How::Lacks(b) => out.push(format!("{} to be built, and {b} too, which isn't built", who(l))),
        }
    }
    out
}

/// The loops packages just put in the tree are part of, or wait for.
pub fn said_of(cfg: &Config, bases: &BTreeSet<String>) -> Result<()> {
    let (tree, state) = (Tree::load(cfg)?, State::load(cfg)?);
    let plan = plan(cfg, &state, &tree, ops::pending(cfg, &state, &tree, false), false);
    foresee(&tree, &plan, bases).iter().for_each(|l| println!("{l}"));
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::settings::Settings;
    use crate::srcinfo::SrcInfo;
    use std::path::PathBuf;

    fn list(text: &str) -> Vec<String> {
        text.split_whitespace().map(String::from).collect()
    }

    /// A tree from lines of "name: what its build needs | what it needs to
    /// run | what its tests need | bootstrap_without".
    fn tree(lines: &[&str]) -> Tree {
        let pkgs = lines.iter().map(|l| {
            let (name, rest) = l.split_once(':').unwrap();
            let part = |i: usize| list(rest.split('|').nth(i).unwrap_or(""));
            let (make, run) = (part(0), part(1));
            let all: Vec<String> = make.iter().chain(&run).cloned().collect();
            let mut info = SrcInfo {
                pkgbase: name.into(),
                pkgnames: vec![name.into()],
                pkgver: "1".into(),
                pkgrel: "1".into(),
                deps: all.clone(),
                build_deps: all,
                make_deps: make,
                runtime_deps: run.clone(),
                base_depends: run,
                check_deps: part(2),
                bootstrap_without: part(3),
                ..Default::default()
            };
            info.take_checks();
            (name.to_string(), Pkg { base: name.into(), dir: PathBuf::new(), info, settings: Settings::new(), host: false, target: None, first: false, beside_first: false })
        });
        Tree { pkgs: pkgs.collect(), broken: BTreeMap::new(), clients: None }
    }

    fn plan_of(t: &Tree, there: &str, want: &[&str]) -> Plan {
        let set: BTreeSet<String> = if want.is_empty() { t.pkgs.keys().cloned().collect() } else { want.iter().map(|w| w.to_string()).collect() };
        plan_with(Graph::new(t, &list(there).into_iter().collect()), t.build_order(&set).0, |_| None)
    }

    fn steps(t: &Tree, p: &Plan, i: usize) -> String {
        let l = &p.loops[i];
        match &l.how {
            How::Open => p.steps(t, l).iter().map(|(b, first)| format!("{b}{}", if *first { "*" } else { "" })).collect::<Vec<_>>().join(" "),
            How::Shut => format!("shut: {}", p.advice(t, l).iter().map(|(b, w)| format!("{b}({})", w.join(" "))).collect::<Vec<_>>().join(" ")),
            other => format!("{other:?}"),
        }
    }

    #[test]
    fn a_first_build_opens_a_loop() {
        let t = tree(&["zlib:", "freetype: harfbuzz zlib|||harfbuzz", "harfbuzz: |freetype", "cairo: |freetype harfbuzz", "app: cairo"]);
        let p = plan_of(&t, "", &[]);
        assert_eq!(p.loops.len(), 1);
        assert_eq!(p.loops[0].members.iter().collect::<BTreeSet<_>>(), ["freetype".to_string(), "harfbuzz".to_string()].iter().collect());
        assert_eq!(steps(&t, &p, 0), "freetype* harfbuzz freetype");
        assert_eq!(p.loops[0].waiting, ["app".to_string(), "cairo".to_string()].into());
        let at = |b: &str| p.order.iter().position(|x| x == b).unwrap();
        assert!(at("zlib") < at("freetype") && at("freetype").abs_diff(at("harfbuzz")) == 1 && at("harfbuzz") < at("cairo") && at("cairo") < at("app"), "{:?}", p.order);
    }

    #[test]
    fn what_is_there_already_keeps_it_open() {
        let t = tree(&["freetype: harfbuzz|||harfbuzz", "harfbuzz: |freetype", "go: go|||go"]);
        for there in ["harfbuzz go", "freetype go"] {
            let p = plan_of(&t, there, &[]);
            assert!(p.loops.is_empty());
            assert_eq!(p.order, t.build_order(&t.pkgs.keys().cloned().collect()).0);
        }
        let p = plan_of(&t, "freetype", &[]);
        assert_eq!((p.loops.len(), steps(&t, &p, 0)), (1, "go* go".to_string()));
    }

    #[test]
    fn the_fewest_first_builds_are_taken() {
        // b alone opens both rings; a and c would take two.
        let t = tree(&["a: b|||b", "b: a c|||a c", "c: b|||b"]);
        assert_eq!(steps(&t, &plan_of(&t, "", &[]), 0), "b* a c b");
        // Of two that would do, the one that only goes without its tests.
        let t = tree(&["a: b|||b", "b: ||a"]);
        assert_eq!(steps(&t, &plan_of(&t, "", &[]), 0), "b* a b");
        // Two rings that touch at c, which has no first build.
        let t = tree(&["a: c|||c", "b: c|||c", "c: a b"]);
        assert_eq!(steps(&t, &plan_of(&t, "", &[]), 0), "a* b* c a b");
    }

    #[test]
    fn a_split_package_only_counts_where_it_is_installed() {
        // foo-gui needs bar to run; bar is built with foo alone.
        let mut t = tree(&["foo:", "bar: foo"]);
        let i = &mut t.pkgs.get_mut("foo").unwrap().info;
        i.pkgnames.push("foo-gui".into());
        i.pkg_depends.insert("foo-gui".into(), vec!["bar".into()]);
        i.deps.push("bar".into());
        i.runtime_deps.push("bar".into());
        assert!(plan_of(&t, "", &[]).loops.is_empty());
        // Built with foo-gui, bar needs itself through it.
        t.pkgs.get_mut("bar").unwrap().info.build_deps = vec!["foo-gui".into()];
        t.pkgs.get_mut("bar").unwrap().info.bootstrap_without = vec!["foo-gui".into()];
        let p = plan_of(&t, "", &[]);
        assert_eq!((p.loops[0].members.clone(), steps(&t, &p, 0)), (vec!["bar".to_string()], "bar* bar".to_string()));
    }

    #[test]
    fn a_loop_nothing_opens_says_what_would_and_the_rest_goes_on() {
        let t = tree(&["a: b |", "b: |a c", "c: a", "app: b", "tool: app", "zlib:", "x: y|||y", "y: x"]);
        let p = plan_of(&t, "", &[]);
        let i = p.loops.iter().position(|l| l.members.contains(&"a".to_string())).unwrap();
        let shut = &p.loops[i];
        // Not b, which needs a to run.
        assert_eq!(steps(&t, &p, i), "shut: a(b)");
        assert_eq!(shut.waiting, ["app".to_string(), "tool".to_string()].into());
        assert_eq!(p.order.iter().cloned().collect::<BTreeSet<_>>(), ["x", "y", "zlib"].map(String::from).into());
        // One that offers something, but not enough.
        let t = tree(&["a: b c|||c", "b: |a", "c: |a"]);
        assert_eq!(steps(&t, &plan_of(&t, "", &[]), 0), "shut: a(b c)");
    }

    #[test]
    fn a_loop_that_needs_another_waits_for_it() {
        let t = tree(&["a: b", "b: a", "x: y a|||y", "y: x"]);
        let p = plan_of(&t, "", &[]);
        assert_eq!((p.loops.len(), p.order.len()), (1, 0));
        assert_eq!(p.loops[0].waiting, ["x".to_string(), "y".to_string()].into());
        // One that needs a package that failed.
        let p = plan_of(&tree(&["x: y z|||y", "y: x", "z:"]), "", &["x", "y"]);
        assert_eq!((p.loops[0].how.clone(), p.order.len()), (How::Lacks("z".into()), 0));
    }

    #[test]
    fn the_smallest_set_is_found_however_many_there_are() {
        let need = |k: &'static [usize]| move |s: &[usize]| k.iter().all(|x| s.contains(x)) && s.iter().any(|x| *x > 90);
        let from: Vec<usize> = (0..100).collect();
        assert_eq!(smallest(&from, &need(&[3, 7])), [3, 7, 91]);
        // Too many to try: still none that could be left out.
        let hard = |s: &[usize]| s.iter().filter(|x| **x % 2 == 0).count() >= 20;
        assert_eq!(smallest(&from, &hard).len(), 20);
    }
}
