//! Keeping the tree in step with what clients have installed. `buildbot track`
//! sends the client's package list (`buildbot report`); each daemon cycle then
//! drops what no client has any more and nothing left in the tree needs.

use crate::config::Config;
use crate::ops;
use crate::state::State;
use crate::tree::{Pkg, Tree};
use crate::util;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Report {
    /// `native list --explicit`: what the client chose to install.
    pub explicit: Vec<String>,
    /// `native list`: everything installed, dependencies included.
    pub installed: Vec<String>,
    /// What the client's sandboxed apps took from buildbot into their roots.
    #[serde(default)]
    pub apps: Vec<String>,
    #[serde(default)]
    pub at: u64,
}

#[derive(Debug, Default)]
pub struct Plan {
    pub drop: Vec<String>,
    /// Drops held back because there were suspiciously many.
    pub too_many_drops: bool,
}

fn dir(cfg: &Config) -> PathBuf {
    cfg.data_dir.join("state/clients")
}

/// Store a client's report (atomically; no lock needed).
pub fn save(cfg: &Config, client: &str, mut report: Report) -> Result<()> {
    if client.is_empty() || !client.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) {
        bail!("bad client name {client:?}");
    }
    report.at = util::now();
    std::fs::create_dir_all(dir(cfg))?;
    let p = dir(cfg).join(format!("{client}.json"));
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string(&report)?)?;
    std::fs::rename(tmp, p)?;
    Ok(())
}

/// Has any client sent a report since `t`?
pub fn changed_since(cfg: &Config, t: u64) -> bool {
    load_all(cfg).iter().any(|r| r.at >= t)
}

pub fn load_all(cfg: &Config) -> Vec<Report> {
    let mut all = client_reports(cfg);
    all.extend(host_report(cfg));
    all
}

/// The clients' own reports, without the build host's system.
pub fn client_reports(cfg: &Config) -> Vec<Report> {
    match std::fs::read_dir(dir(cfg)) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| serde_json::from_str(&std::fs::read_to_string(e.path()).ok()?).ok())
            .collect(),
        Err(_) => vec![],
    }
}

/// The package names the clients' repo is for: what some client (not the
/// build host's own system) has installed or its apps took from buildbot, and
/// what those need to run, split package by split package. None when no
/// client has reported anything: then every package is the clients'.
pub fn client_names(cfg: &Config, pkgs: &BTreeMap<String, Pkg>) -> Option<BTreeSet<String>> {
    let reports = client_reports(cfg);
    if reports.iter().all(|r| r.installed.is_empty()) {
        return None;
    }
    let mut base_of: BTreeMap<&str, &Pkg> = BTreeMap::new();
    let mut offers: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for p in pkgs.values() {
        for n in &p.info.pkgnames {
            base_of.insert(n, p);
            for v in p.info.provides_of(n) {
                offers.entry(v).or_default().push(n);
            }
        }
    }
    let mut want = BTreeSet::new();
    // A prebuilt X-bin installed counts as X, as in `plan`.
    let mut todo: Vec<String> = reports
        .iter()
        .flat_map(|r| r.installed.iter().chain(&r.apps))
        .flat_map(|n| [n.clone(), n.strip_suffix("-bin").unwrap_or(n).to_string()])
        .chain(pkgs.values().filter(|p| p.settings.keep).flat_map(|p| p.info.pkgnames.iter().cloned()))
        .collect();
    // Names that are only provided wait until the packages are in: a
    // provider a client has meets them, else the first.
    let mut provided: Vec<String> = vec![];
    loop {
        while let Some(n) = todo.pop() {
            if let Some(p) = base_of.get(n.as_str()) {
                if want.insert(n.clone()) {
                    todo.extend(p.info.depends_of(&n).iter().cloned());
                }
            } else if offers.contains_key(n.as_str()) {
                provided.push(n);
            }
        }
        let Some(n) = provided.pop() else { break };
        let by = &offers[n.as_str()];
        if !by.iter().any(|x| want.contains(*x)) {
            todo.push(by[0].to_string());
        }
    }
    Some(want)
}

/// The build host's own system as a client (`host_system`): what its native
/// has installed, plus the names in `host_packages`.
pub fn host_report(cfg: &Config) -> Option<Report> {
    if !cfg.uses_host_system() {
        return None;
    }
    let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs());
    let mut names = BTreeSet::new();
    let mut at = 0;
    let db = Path::new(HOST_DB);
    if let Some(t) = mtime(db) {
        at = t;
        names.extend(crate::build::installed(cfg, Path::new("/")));
    }
    if let Ok(text) = std::fs::read_to_string(&cfg.host_packages) {
        at = at.max(mtime(&cfg.host_packages).unwrap_or(0));
        names.extend(parse_names(&text));
    }
    let names: Vec<String> = names.into_iter().collect();
    Some(Report { explicit: names.clone(), installed: names, apps: vec![], at })
}

/// The build host's native database.
const HOST_DB: &str = "/var/lib/native/native.db";

/// One package name per line; `#` starts a comment.
pub fn parse_names(text: &str) -> BTreeSet<String> {
    text.lines().map(|l| l.split('#').next().unwrap_or("").trim()).filter(|l| !l.is_empty()).map(String::from).collect()
}

/// What the build host's system has or should have (`host_system`).
pub fn host_names(cfg: &Config) -> BTreeSet<String> {
    host_report(cfg).map(|r| r.installed.into_iter().collect()).unwrap_or_default()
}

/// What the reports ask for: pkgbases to drop.
pub fn plan(cfg: &Config, tree: &Tree, state: &State) -> Plan {
    let reports = load_all(cfg);
    if reports.is_empty() {
        return Plan::default();
    }
    let _ = state;
    let prov = tree.providers();
    let installed: BTreeSet<&String> = reports.iter().flat_map(|r| &r.installed).collect();

    // Keep every package some client has, and what every build chroot gets
    // (chroot_with), plus everything those need to build or run; the rest can go.
    // A prebuilt X-bin installed counts as X: buildbot's build of X is what
    // replaces it, so it mustn't be dropped before the client switches.
    // Same for a package it replaces (NAME-git when buildbot builds NAME).
    // Apps are counted apart: what their roots took from buildbot stays for them.
    let in_apps: BTreeSet<&String> = reports.iter().flat_map(|r| &r.apps).collect();
    let named = |n: &String, set: &BTreeSet<&String>| set.contains(n) || set.contains(&format!("{n}-bin"));
    let names = |p: &Pkg| p.info.pkgnames.iter().chain(&p.info.provides).cloned().collect::<Vec<_>>();
    let mut sys: BTreeSet<String> =
        tree.pkgs.values().filter(|p| p.settings.keep || names(p).iter().any(|n| named(n, &installed) || cfg.chroot_tools().contains(n))).map(|p| p.base.clone()).collect();
    let mut app: BTreeSet<String> = tree
        .pkgs
        .values()
        .filter(|p| !sys.contains(&p.base) && names(p).iter().any(|n| named(n, &in_apps)))
        .map(|p| p.base.clone())
        .collect();
    // A name several packages provide (init-logind) is met by the one a
    // client has; otherwise the tree's usual provider would be kept, and
    // everything it needs with it.
    let have: BTreeSet<String> = sys.union(&app).cloned().collect();
    let mut offers: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for p in tree.pkgs.values() {
        for n in &p.info.provides {
            offers.entry(n).or_default().push(&p.base);
        }
    }
    let real: BTreeSet<&str> = tree.pkgs.values().flat_map(|p| p.info.pkgnames.iter().map(String::as_str)).collect();
    let mut todo: Vec<(String, bool)> = sys.iter().map(|b| (b.clone(), true)).chain(app.iter().map(|b| (b.clone(), false))).collect();
    while let Some((b, system)) = todo.pop() {
        let Some(p) = tree.pkgs.get(&b) else { continue };
        // Host builds run the tests: what those need stays too.
        let checks = if cfg.uses_host_repo() { p.info.check_deps.as_slice() } else { &[] };
        for d in p.info.deps.iter().chain(checks) {
            let Some(c) = provider(d, &prov, &real, &offers, &have) else { continue };
            if c == b {
                continue;
            }
            if system {
                if sys.insert(c.clone()) {
                    todo.push((c, true));
                }
            } else if !sys.contains(&c) && tree.pkgs.get(&c).is_some_and(|q| names(q).iter().any(|n| named(n, &in_apps))) && app.insert(c.clone()) {
                todo.push((c, false));
            }
        }
    }
    let keep: BTreeSet<String> = sys.union(&app).cloned().collect();
    let drop: Vec<String> = tree.pkgs.keys().filter(|b| !keep.contains(*b)).cloned().collect();
    // A broken or partial report shouldn't empty the tree.
    let too_many_drops = drop.len() > 20.max(tree.pkgs.len() / 10);
    Plan { drop: if too_many_drops { vec![] } else { drop }, too_many_drops }
}

/// The tree package that meets dependency `dep`: the package of that name;
/// for a name that is only provided, a provider some client has, before the
/// tree's default one.
fn provider(dep: &str, prov: &BTreeMap<String, String>, real: &BTreeSet<&str>, offers: &BTreeMap<&str, Vec<&str>>, have: &BTreeSet<String>) -> Option<String> {
    if !real.contains(dep)
        && let Some(b) = offers.get(dep).and_then(|v| v.iter().find(|b| have.contains(**b)))
    {
        return Some(b.to_string());
    }
    prov.get(dep).cloned()
}

/// Daemon: carry out the plan. Call with the lock held.
pub fn apply(cfg: &Config, state: &mut State) -> Result<()> {
    let tree = Tree::load(cfg)?;
    let plan = plan(cfg, &tree, state);
    if plan.too_many_drops {
        println!("tracking: not dropping anything, the client reports would drop over 10% of the tree");
    }
    for b in &plan.drop {
        println!("tracking: no client has {b} any more");
        crate::treegit::note(format!("{b}: no client has it any more"));
        ops::drop(cfg, state, b)?;
    }
    state.save(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_packages_file_is_names_with_comments() {
        let got = parse_names("# the server\nk3s\n  nginx  # web\n\nlinux-mediabox\n");
        assert_eq!(got, ["k3s", "linux-mediabox", "nginx"].map(String::from).into());
    }

    #[test]
    fn no_host_report_without_host_system() {
        assert!(host_report(&Config::default()).is_none());
        assert!(host_report(&Config { host_system: true, ..Config::default() }).is_none(), "host_system needs the host repo");
    }

    fn pkg(name: &str, deps: &[&str]) -> (String, Pkg) {
        let info = crate::srcinfo::SrcInfo { pkgbase: name.into(), pkgnames: vec![name.into()], deps: deps.iter().map(|d| d.to_string()).collect(), ..Default::default() };
        (name.into(), Pkg { base: name.into(), dir: PathBuf::new(), info, settings: crate::settings::Settings::new(), host: false, target: None, first: false, beside_first: false })
    }

    #[test]
    fn apps_keep_only_what_they_took_from_buildbot() {
        let c = Config {
            data_dir: std::env::temp_dir().join(format!("buildbot-track-{}", std::process::id())),
            chroot_with: vec!["stand-in".into()],
            ..Default::default()
        };
        let _ = std::fs::remove_dir_all(&c.data_dir);
        let tree = Tree {
            pkgs: [
                pkg("ladybird-bin", &["qt6-base", "aur-helper-lib"]),
                pkg("aur-helper-lib", &["icu"]),
                pkg("qt6-base", &["icu"]),
                pkg("icu", &[]),
                pkg("mpv", &["ffmpeg"]),
                pkg("ffmpeg", &[]),
                pkg("gone", &[]),
                pkg("stand-in", &["esys"]),
                pkg("esys", &[]),
            ]
            .into(),
            broken: BTreeMap::new(),
            clients: None,
        };
        // 50 more installed ones, so the drops stay under the safety limit.
        let mut tree = tree;
        let mut installed = vec!["mpv".to_string(), "ffmpeg".to_string()];
        for i in 0..50 {
            let n = format!("filler{i}");
            tree.pkgs.insert(n.clone(), pkg(&n, &[]).1);
            installed.push(n);
        }
        // The client reports only what its apps took from buildbot.
        let apps = ["ladybird-bin", "aur-helper-lib"].map(String::from).to_vec();
        save(&c, "laptop", Report { installed, apps, ..Default::default() }).unwrap();
        let mut drop = plan(&c, &tree, &State::default()).drop;
        drop.sort();
        assert_eq!(drop, ["gone", "icu", "qt6-base"]);
        let _ = std::fs::remove_dir_all(&c.data_dir);
    }

    #[test]
    fn clients_get_only_the_split_packages_they_use() {
        let c = Config { data_dir: std::env::temp_dir().join(format!("buildbot-clients-{}", std::process::id())), ..Default::default() };
        let _ = std::fs::remove_dir_all(&c.data_dir);
        let si = |text: &str| crate::srcinfo::parse(text);
        let mk = |base: &str, info| (base.to_string(), Pkg { base: base.into(), dir: PathBuf::new(), info, settings: crate::settings::Settings::new(), host: false, target: None, first: false, beside_first: false });
        let pkgs: BTreeMap<String, Pkg> = [
            mk("thunderbird", si("pkgbase = thunderbird\n\tdepends = libicu.so\n\npkgname = thunderbird\n\npkgname = thunderbird-i18n-de\n\tdepends = thunderbird\n")),
            mk("icu", si("pkgbase = icu\n\tprovides = libicu.so\n\npkgname = icu\n")),
            mk("gcc", si("pkgbase = gcc\n\npkgname = gcc\n\tdepends = gcc-libs\n\npkgname = gcc-libs\n\tdepends =\n\npkgname = gcc-fortran\n\tdepends = gcc\n")),
            mk("meson", si("pkgbase = meson\n\tdepends = python\n\npkgname = meson\n")),
            mk("python", si("pkgbase = python\n\npkgname = python\n")),
            mk("yt-dlp", si("pkgbase = yt-dlp\n\npkgname = yt-dlp\n")),
        ]
        .into();
        assert_eq!(client_names(&c, &pkgs), None, "no client has reported: everything is theirs");
        let installed = ["thunderbird", "gcc", "zoom-bin"].map(String::from).to_vec();
        save(&c, "laptop", Report { installed, ..Default::default() }).unwrap();
        let got = client_names(&c, &pkgs).unwrap();
        let want: BTreeSet<String> = ["thunderbird", "icu", "gcc", "gcc-libs"].map(String::from).into();
        assert_eq!(got, want, "no language packs, no gcc-fortran, no build tools (meson, python), nothing only the build host has (yt-dlp)");
        let _ = std::fs::remove_dir_all(&c.data_dir);
    }

    #[test]
    fn a_provided_name_is_met_by_what_a_client_has() {
        let prov: BTreeMap<String, String> =
            [("init-logind", "elogind-dinit"), ("keys-upstream", "keys-upstream")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        let real = BTreeSet::from(["keys-upstream", "elogind-dinit", "init-sv", "native-keyring"]);
        let offers = BTreeMap::from([("init-logind", vec!["elogind-dinit", "init-sv"]), ("keys-upstream", vec!["native-keyring"])]);
        let have = BTreeSet::from(["init-sv".to_string(), "native-keyring".to_string()]);
        assert_eq!(provider("init-logind", &prov, &real, &offers, &have).as_deref(), Some("init-sv"));
        // A real package of that name is what's meant (native-keyring is built from keys-upstream).
        assert_eq!(provider("keys-upstream", &prov, &real, &offers, &have).as_deref(), Some("keys-upstream"));
        assert_eq!(provider("init-logind", &prov, &real, &offers, &BTreeSet::new()).as_deref(), Some("elogind-dinit"));
        assert_eq!(provider("nothing", &prov, &real, &offers, &have), None);
    }
}
