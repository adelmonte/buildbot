//! Upstream version checks, and deciding what a new version means: patch,
//! minor, major, or noise to ignore.
//!
//! Every tree package's release-check.toml goes into one table (each section
//! renamed "<pkgbase>::<section>"), and a few threads work through it.

use crate::config::Config;
use crate::tree::{Pkg, Tree};
use crate::util;
use anyhow::Result;
use std::cmp::Ordering;
use std::collections::BTreeMap;

/// The file in a package's directory that says where its releases are announced.
pub const FILE: &str = "release-check.toml";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Patch,
    Minor,
    Major,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Patch => "patch",
            Kind::Minor => "minor",
            Kind::Major => "MAJOR",
        }
    }
}

#[derive(Debug, Clone)]
pub enum Status {
    /// Upstream has the version we have.
    Current,
    /// Upstream has something newer.
    Newer { version: String, kind: Kind },
    /// Upstream gave something we shouldn't act on (with why).
    Noise { version: String, why: String },
    /// No release-check.toml (or a VCS package that always builds HEAD).
    Untracked(String),
    /// The check failed for this package.
    Error(String),
}

#[derive(Debug, Clone)]
pub struct Check {
    pub base: String,
    pub current: String,
    pub status: Status,
    /// Why its own source failed, when `status` is its fallback's answer.
    pub fallback_for: Option<String>,
}

/// Does a section, or a fallback inside it, run a command?
fn runs_command(sec: &toml::Value) -> bool {
    sec.get("source").and_then(|s| s.as_str()) == Some("cmd") || sec.get("fallback").is_some_and(runs_command)
}

/// Combiners refer to other sections by name: rename those as the sections
/// are renamed, in a fallback too.
fn rename_from(sec: &mut toml::Value, rename: &dyn Fn(&str) -> String) {
    if let Some(from) = sec.get_mut("from").and_then(|f| f.as_array_mut()) {
        for item in from.iter_mut() {
            if let Some(s) = item.as_str() {
                *item = toml::Value::String(rename(s));
            }
        }
    }
    if let Some(f) = sec.get_mut("fallback") {
        rename_from(f, rename);
    }
}

/// Which section of a package's release-check.toml holds "the" version:
/// the one named after the pkgbase or a pkgname, else the only section, else
/// a combiner (e.g. bash = major + patch level).
fn primary_section(pkg: &Pkg, table: &toml::Table) -> Option<String> {
    let mut names = vec![pkg.base.clone()];
    names.extend(pkg.info.pkgnames.iter().cloned());
    if let Some(n) = names.into_iter().find(|n| table.contains_key(n)) {
        return Some(n);
    }
    let keys: Vec<&String> = table.keys().filter(|k| *k != "__config__").collect();
    if keys.len() == 1 {
        return Some(keys[0].clone());
    }
    keys.into_iter()
        .find(|k| table[*k].get("source").and_then(|s| s.as_str()) == Some("combiner"))
        .cloned()
}

/// Check upstream for the whole tree (or the named packages).
pub fn check(cfg: &Config, tree: &Tree, only: &[String]) -> Result<Vec<Check>> {
    let mut merged = toml::Table::new();
    let mut primary: BTreeMap<String, String> = BTreeMap::new(); // merged key -> base
    let mut results: BTreeMap<String, Check> = BTreeMap::new();
    let prereleases: std::collections::BTreeSet<String> =
        tree.pkgs.values().filter(|p| p.settings.prereleases).map(|p| p.base.clone()).collect();

    for pkg in tree.pkgs.values() {
        if !only.is_empty() && !only.contains(&pkg.base) {
            continue;
        }
        let current = pkg.info.pkgver.clone();
        let mut set = |status| {
            results.insert(pkg.base.clone(), Check { base: pkg.base.clone(), current: current.clone(), status, fallback_for: None })
        };
        let path = pkg.dir.join(FILE);
        // A VCS package is followed like one pinned to a commit when its
        // check names the branch (use_commit); with none it isn't followed.
        if is_vcs(&pkg.base) && !path.exists() {
            set(Status::Untracked(format!("VCS package with no {FILE}: built from the branch's head, never rebuilt for new commits")));
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            set(Status::Untracked(format!("no {FILE}")));
            continue;
        };
        let table: toml::Table = match toml::from_str(&text) {
            Ok(t) => t,
            Err(e) => {
                set(Status::Error(format!("bad {FILE}: {e}")));
                continue;
            }
        };
        let Some(main) = primary_section(pkg, &table) else {
            set(Status::Untracked(format!("can't tell which {FILE} section is the version")));
            continue;
        };
        // This check runs as root: no source that runs a command.
        if table.values().any(runs_command) {
            set(Status::Untracked(format!("its {FILE} runs a shell command, which buildbot doesn't do")));
            continue;
        }
        let rename = |k: &str| format!("{}::{}", pkg.base, k);
        for (k, v) in table.iter().filter(|(k, _)| *k != "__config__") {
            let mut v = v.clone();
            rename_from(&mut v, &rename);
            merged.insert(rename(k), v);
        }
        primary.insert(rename(&main), pkg.base.clone());
        set(Status::Error("no answer from upstream".into()));
    }

    if primary.is_empty() {
        return Ok(results.into_values().collect());
    }
    let answers = answers(cfg, &merged, &primary, &prereleases);
    // Of a command that failed, what it said last (curl's or git's own
    // error) rather than the command line.
    let brief = |e: String| -> String {
        let said = e.lines().rfind(|l| !l.trim().is_empty()).filter(|_| e.starts_with("command failed")).unwrap_or(&e);
        said.trim().chars().take(100).collect()
    };
    for (base, (answer, first_error)) in answers {
        let entry = results.get_mut(&base).unwrap();
        entry.status = match (answer, first_error) {
            (Ok(v), first) => {
                entry.fallback_for = first.map(brief);
                classify(&entry.current, &plain_version(&base, &v), prereleases.contains(&base))
            }
            (Err(e), None) => Status::Error(brief(e)),
            (Err(e), Some(first)) => Status::Error(format!("{} (the fallback failed too: {})", brief(first), brief(e))),
        };
    }
    Ok(results.into_values().collect())
}

/// What each package's upstream says, and why its own source failed when a
/// fallback was asked.
fn answers(
    cfg: &Config,
    merged: &toml::Table,
    primary: &BTreeMap<String, String>,
    prereleases: &std::collections::BTreeSet<String>,
) -> BTreeMap<String, (Result<String, String>, Option<String>)> {
    let token = cfg
        .release_check_keyfile
        .as_ref()
        .and_then(|k| std::fs::read_to_string(k).ok())
        .and_then(|t| toml::from_str::<toml::Table>(&t).ok())
        .and_then(|t| t.get("keys")?.get("github")?.as_str().map(str::to_string));
    let work: Vec<(&String, &String)> = primary.iter().collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let out = std::sync::Mutex::new(BTreeMap::new());
    let progress = crate::jobs::Progress::new(work.len());
    std::thread::scope(|s| {
        for _ in 0..cfg.release_check_concurrency.max(1) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some((key, base)) = work.get(i) else { break };
                    let a = crate::upstream::answer(merged, key, token.as_deref(), prereleases.contains(*base));
                    out.lock().unwrap().insert((*base).clone(), (a.version.map_err(|e| format!("{e:#}")), a.first_error));
                    progress.one_more();
                }
            });
        }
    });
    out.into_inner().unwrap()
}

pub fn is_vcs(base: &str) -> bool {
    ["-git", "-svn", "-hg", "-bzr", "-fossil"].iter().any(|s| base.ends_with(s))
}

/// A full commit id: what a check with `use_commit` prints.
pub fn is_commit(v: &str) -> bool {
    v.len() == 40 && v.chars().all(|c| c.is_ascii_hexdigit())
}

/// Is a package at `pkgver` at upstream's version `v`, or past it? A commit
/// has no order: only the pkgver that carries it is at it.
pub fn reached(pkgver: &str, v: &str) -> bool {
    if is_commit(v) { pkgver.contains(&v[..7]) } else { !util::vercmp(v, pkgver).is_gt() }
}

/// Does this look like a VCS snapshot version (e.g. 16.2.1+r23+gd564253eb6c8)?
fn looks_vcs(v: &str) -> bool {
    let has_rev = |sep: &str| {
        v.split(sep)
            .skip(1)
            .any(|part| part.starts_with('r') && part[1..].chars().next().is_some_and(|c| c.is_ascii_digit()))
    };
    has_rev("+") || has_rev(".") && v.contains(".g") || v.contains("+g")
}

/// Leading numbers of each version component: "1.22.3" -> [1, 22, 3].
fn numbers(v: &str) -> Vec<u64> {
    v.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|p| !p.is_empty())
        .map(|p| p.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap_or(0))
        .collect()
}

/// Decide what a new upstream version means relative to ours.
/// What upstream calls a release, as a pkgver: tags often carry the project's
/// name (`intel-gmmlib-22.10.2`, `libunibreak_8_0`) or write the version with
/// other separators (`2026-09-03`).
pub fn plain_version(base: &str, upstream: &str) -> String {
    let mut v = upstream;
    if v.len() > base.len() && v.is_char_boundary(base.len()) && v[..base.len()].eq_ignore_ascii_case(base) {
        let rest = v[base.len()..].trim_start_matches(['-', '_']);
        if rest.starts_with(|c: char| c.is_ascii_digit()) {
            v = rest;
        }
    }
    let digits_only = v.split(['-', '_']).all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    if digits_only && v.contains(['-', '_']) { v.replace(['-', '_'], ".") } else { v.to_string() }
}

/// Does a version name a pre-release? The word has to start there: the "rc"
/// in `4.20.4.arch1` isn't one.
fn is_prerelease(v: &str) -> bool {
    ["alpha", "beta", "rc", "pre", "dev"].iter().any(|t| {
        v.match_indices(t).any(|(i, _)| !v[..i].chars().next_back().is_some_and(|c| c.is_ascii_alphabetic()))
    })
}

pub fn classify(current: &str, upstream: &str, prereleases: bool) -> Status {
    let noise = |why: &str| Status::Noise { version: upstream.into(), why: why.into() };
    if upstream.is_empty() {
        return noise("empty version");
    }
    // A commit: ours when the pkgver carries it (r3222.b35605a), else the
    // branch has moved on.
    if is_commit(upstream) {
        return if current.contains(&upstream[..7]) { Status::Current } else { Status::Newer { version: upstream.into(), kind: Kind::Patch } };
    }
    // pkgver can't contain these, so upstream gave something odd (vendor strings).
    // Nor anything else that isn't plain: the version is written into the
    // build file, which is a shell script.
    if upstream.contains(['-', ':', '/', ' ']) || !upstream.chars().all(|c| c.is_ascii_alphanumeric() || "._+~".contains(c) || c == '_') {
        return noise("not a valid pkgver");
    }
    if looks_vcs(upstream) {
        return noise("VCS snapshot version");
    }
    // Pre-releases (4.1.0.beta3, 2.0rc1), unless ours already is one or the
    // package follows pre-releases.
    let (cur, up) = (current.to_lowercase(), upstream.to_lowercase());
    if !prereleases && is_prerelease(&up) && !is_prerelease(&cur) {
        return noise("pre-release");
    }
    // A date where we have a dotted version, or the other way round, is an old
    // or odd tag (kexec-tools 2.0.32 -> 20080324), not a release to bump to.
    let first = |v: &str| numbers(v).first().copied().unwrap_or(0);
    if (first(upstream) >= 1900) != (first(current) >= 1900) {
        return noise("version scheme differs (date vs dotted)");
    }
    match util::vercmp(upstream, current) {
        Ordering::Equal => return Status::Current,
        Ordering::Less => return noise("older than ours"),
        Ordering::Greater => {}
    }
    let (a, b) = (numbers(current), numbers(upstream));
    let get = |v: &Vec<u64>, i: usize| v.get(i).copied().unwrap_or(0);
    // Date versions (20260617, 2026.11) are never "major".
    let datey = get(&a, 0) >= 1900 && get(&b, 0) >= 1900;
    let kind = if datey {
        Kind::Minor
    } else if get(&a, 0) != get(&b, 0) {
        Kind::Major
    } else if get(&a, 0) == 0 && get(&a, 1) != get(&b, 1) {
        // 0.x releases break compatibility on the second number.
        Kind::Major
    } else if get(&a, 1) != get(&b, 1) {
        Kind::Minor
    } else {
        Kind::Patch
    };
    Status::Newer { version: upstream.into(), kind }
}

/// Write a release-check.toml for a package that has none, based on its
/// source URLs. Returns true if one was written.
pub fn generate_config(pkg_dir: &std::path::Path, base: &str, sources: &[String]) -> Result<bool> {
    if is_vcs(base) || base.ends_with("-bin") {
        return Ok(false);
    }
    for src in sources {
        // Strip "name::" prefixes and "git+" schemes.
        let url = src.rsplit("::").next().unwrap_or(src);
        let url = url.trim_start_matches("git+");
        let body = if let Some(rest) = url.strip_prefix("https://github.com/") {
            let mut parts = rest.split('/');
            let (Some(o), Some(r)) = (parts.next(), parts.next()) else { continue };
            let r = r.split(['#', '?']).next().unwrap_or(r).trim_end_matches(".git");
            format!("source = \"git\"\ngit = \"https://github.com/{o}/{r}.git\"\nprefix = \"v\"\n")
        } else if let Some(rest) = url.strip_prefix("https://gitlab.com/") {
            let parts: Vec<&str> = rest.split("/-/").next().unwrap_or("").split('/').collect();
            if parts.len() < 2 {
                continue;
            }
            let proj = parts.join("/").trim_end_matches(".git").to_string();
            format!("source = \"gitlab\"\ngitlab = \"{proj}\"\nuse_max_tag = true\nprefix = \"v\"\n")
        } else if url.contains("files.pythonhosted.org/packages/source/") || url.contains("pypi.io/packages/source/") {
            let name = url.split("/source/").nth(1).and_then(|r| r.split('/').nth(1)).unwrap_or(base);
            format!("source = \"pypi\"\npypi = \"{name}\"\n")
        } else if url.contains("crates.io/api/v1/crates/") || url.contains("static.crates.io/crates/") {
            let name = url.split("/crates/").nth(1).and_then(|r| r.split('/').next()).unwrap_or(base);
            format!("source = \"cratesio\"\ncratesio = \"{name}\"\n")
        } else {
            continue;
        };
        let text = format!("# Generated by buildbot from the build file's source URL. Review me.\n[\"{base}\"]\n{body}");
        std::fs::write(pkg_dir.join(FILE), text)?;
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(a: &str, b: &str) -> String {
        match classify(a, b, false) {
            Status::Newer { kind, .. } => kind.as_str().to_string(),
            Status::Current => "current".into(),
            Status::Noise { why, .. } => format!("noise: {why}"),
            _ => "?".into(),
        }
    }

    /// Check a tree of packages at 1.0 whose release-check.toml is given.
    fn checked(name: &str, files: &[(&str, &str)]) -> BTreeMap<String, Check> {
        let dir = std::env::temp_dir().join(format!("buildbot-releases-{name}-{}", std::process::id()));
        let mut tree = Tree { pkgs: BTreeMap::new(), broken: BTreeMap::new(), clients: None };
        for (base, text) in files {
            let d = dir.join(base);
            std::fs::create_dir_all(&d).unwrap();
            if !text.is_empty() {
                std::fs::write(d.join(FILE), text).unwrap();
            }
            let info = crate::srcinfo::SrcInfo { pkgbase: base.to_string(), pkgnames: vec![base.to_string()], pkgver: "1.0".into(), ..Default::default() };
            tree.pkgs.insert(base.to_string(), Pkg { base: base.to_string(), dir: d, info, settings: crate::settings::Settings::new(), host: false, target: None, first: false, beside_first: false });
        }
        let out = check(&Config::default(), &tree, &[]).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        out.into_iter().map(|c| (c.base.clone(), c)).collect()
    }

    #[test]
    fn a_fallback_answers_for_a_source_that_fails() {
        // A manual source with no version fails without asking anyone.
        let got = checked("fallback", &[
            ("fine", "[fine]\nsource = 'manual'\nmanual = '1.0'\n[fine.fallback]\nsource = 'manual'\nmanual = '2.0'\n"),
            ("dead", "[dead]\nsource = 'manual'\n[dead.fallback]\nsource = 'manual'\nmanual = '1.1'\n"),
            ("deeper", "[deeper]\nsource = 'manual'\n[deeper.fallback]\nsource = 'nowhere'\n[deeper.fallback.fallback]\nsource = 'combiner'\nfrom = ['a', 'a']\nformat = '$1.$2'\n[a]\nsource = 'manual'\nmanual = 2\n"),
            ("lost", "[lost]\nsource = 'manual'\n[lost.fallback]\nsource = 'nowhere'\n"),
            ("runs", "[runs]\nsource = 'manual'\n[runs.fallback]\nsource = 'cmd'\ncmd = 'id'\n"),
            ("none", ""),
        ]);
        // Its own source answered (with what we have): the fallback's newer one isn't asked for.
        assert!(matches!(got["fine"].status, Status::Current) && got["fine"].fallback_for.is_none());
        assert!(matches!(&got["dead"].status, Status::Newer { version, .. } if version == "1.1"));
        assert_eq!(got["dead"].fallback_for.as_deref(), Some("no manual version"));
        assert!(matches!(&got["deeper"].status, Status::Newer { version, .. } if version == "2.2"));
        assert_eq!(got["deeper"].fallback_for.as_deref(), Some("no manual version"));
        assert!(matches!(&got["lost"].status, Status::Error(e) if e.starts_with("no manual version (the fallback failed too: ")));
        assert!(got["lost"].fallback_for.is_none());
        assert!(matches!(got["runs"].status, Status::Untracked(_)));
        assert!(matches!(got["none"].status, Status::Untracked(_)));
    }

    #[test]
    fn a_commit_is_reached_by_the_pkgver_that_carries_it() {
        for c in ["b35605ace3ddf7c1a5d67a2eb553f034aef41d55", "035605ace3ddf7c1a5d67a2eb553f034aef41d55"] {
            assert!(!reached("r75.b354ec8", c));
            assert!(reached(&format!("r76.{}", &c[..7]), c));
        }
        assert!(reached("1.2", "1.2") && reached("1.3", "1.2") && !reached("1.1", "1.2"));
    }

    #[test]
    fn a_commit_is_current_when_the_pkgver_carries_it() {
        let head = "b35605ace3ddf7c1a5d67a2eb553f034aef41d55";
        assert!(matches!(classify("0.165.r3222.b35605a", head, false), Status::Current));
        assert!(matches!(classify("r2921+644251f25", head, false), Status::Newer { kind: Kind::Patch, .. }));
    }

    #[test]
    fn tag_names_become_versions() {
        assert_eq!(plain_version("intel-gmmlib", "intel-gmmlib-22.10.2"), "22.10.2");
        assert_eq!(plain_version("libunibreak", "libunibreak_8_0"), "8.0");
        assert_eq!(plain_version("wireless-regdb", "2026-09-03"), "2026.09.03");
        assert_eq!(plain_version("lvm2", "2.03.33-6.el9_9.1"), "2.03.33-6.el9_9.1");
        assert_eq!(plain_version("go", "gopher-1"), "gopher-1");
        assert_eq!(plain_version("zstd", "1.6.0"), "1.6.0");
        assert!(is_prerelease("2.0rc1") && is_prerelease("4.1.0.beta3") && is_prerelease("1.3.0_rc.1"));
        assert!(!is_prerelease("4.20.4.r1") && !is_prerelease("1.2.3"));
        assert!(matches!(classify("4.20.0.r1", "4.20.4.r1", false), Status::Newer { .. }));
    }

    #[test]
    fn odd_versions_are_noise() {
        for v in ["1.0;reboot", "$(id)", "1.0`id`", "2.0 beta", "1.0\n"] {
            assert!(matches!(classify("1.0", v, false), Status::Noise { .. }), "{v}");
        }
        assert!(matches!(classify("1.0", "1.1+r3.gabc~1_2", true), Status::Newer { .. } | Status::Noise { .. }));
    }

    #[test]
    fn classification() {
        assert_eq!(kind("2.56.0", "2.56.1"), "patch");
        assert_eq!(kind("26.2.6", "26.2.7"), "patch");
        assert_eq!(kind("1.11.0", "1.12.0"), "minor");
        assert_eq!(kind("3.6.5", "4.1.0"), "MAJOR");
        assert_eq!(kind("3.14.9", "3.15.2"), "minor");
        assert_eq!(kind("8.6.16", "9.0.4"), "MAJOR");
        assert_eq!(kind("0.3.0", "0.4.0"), "MAJOR");
        assert_eq!(kind("0.26.9", "0.26.10"), "patch");
        assert_eq!(kind("20260617", "20261110"), "minor");
        assert_eq!(kind("10.6p1", "10.6p2"), "patch");
        assert_eq!(kind("1.5", "1.5"), "current");
        assert!(kind("2.03.44", "2.03.33-6.el9_9.1").starts_with("noise"));
        assert!(kind("16.2.0", "16.2.1+r23+gd564253eb6c8").starts_with("noise"));
        assert!(kind("2.1.4", "1.37.2").starts_with("noise"));
        assert_eq!(kind("3.6.9", "4.1.0.beta3"), "noise: pre-release");
        assert_eq!(kind("2.0rc1", "2.0rc2"), "patch");
        assert_eq!(kind("2.0.32", "20080324"), "noise: version scheme differs (date vs dotted)");
    }

    #[test]
    fn kernel_prereleases() {
        let pre = |a: &str, b: &str| match classify(a, b, true) {
            Status::Newer { kind, .. } => kind.as_str().to_string(),
            Status::Current => "current".into(),
            Status::Noise { why, .. } => format!("noise: {why}"),
            _ => "?".into(),
        };
        assert_eq!(pre("7.4rc4", "7.4rc5"), "patch");
        assert_eq!(pre("7.4rc7", "7.4"), "patch");
        assert_eq!(pre("7.4", "7.4.1"), "patch");
        assert_eq!(pre("7.4.2", "7.5rc1"), "minor");
        assert_eq!(pre("7.4rc4", "7.4rc4"), "current");
        assert_eq!(kind("7.4.2", "7.5rc1"), "noise: pre-release");
        assert!(pre("7.4rc4", "7.4-rc5").starts_with("noise"));
    }
}
