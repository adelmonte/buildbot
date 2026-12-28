//! Reading package metadata. We always generate .SRCINFO ourselves with
//! `package-build info` (as the build user) and parse that, rather than
//! trusting a .SRCINFO that came with the build file.

use crate::config::Config;
use crate::util;
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct SrcInfo {
    pub pkgbase: String,
    pub pkgver: String,
    pub pkgrel: String,
    pub epoch: String,
    pub pkgnames: Vec<String>,
    /// depends + makedepends, version constraints stripped. Tree::load adds
    /// `check_deps` for packages whose tests run.
    pub deps: Vec<String>,
    pub check_deps: Vec<String>,
    /// The `deps` that came from `check_deps` alone: only its tests need them.
    pub test_only: Vec<String>,
    /// The `build_deps` that came from `check_deps` alone.
    pub test_build_deps: Vec<String>,
    /// What a first build is made without, of packages that need each other
    /// (`bootstrap_without`).
    pub bootstrap_without: Vec<String>,
    /// What it can be built with or without (`choices`: "x11: what it does",
    /// with + where that's on by itself), and the names that are on.
    pub choices: Vec<String>,
    pub chosen: Vec<String>,
    /// What a build installs: the pkgbase's depends and
    /// makedepends (plus check_deps when tests run), not the split packages'
    /// own depends, which can clash with the build's (pipewire-jack, jack2).
    pub build_deps: Vec<String>,
    /// The pkgbase's makedepends: a package naming itself there (go, git,
    /// gcc's gcc-ada) builds with its previous release.
    pub make_deps: Vec<String>,
    /// Runtime depends only, of every package the pkgbase builds.
    pub runtime_deps: Vec<String>,
    /// The pkgbase's own `depends` (what split packages get unless they set their own).
    pub base_depends: Vec<String>,
    /// Split packages that set their own `depends`, with that list.
    pub pkg_depends: BTreeMap<String, Vec<String>>,
    pub provides: Vec<String>,
    /// The pkgbase's own `provides` and `replaces`, and the split packages'
    /// that set their own, as with `base_depends` and `pkg_depends`.
    pub base_provides: Vec<String>,
    pub pkg_provides: BTreeMap<String, Vec<String>>,
    pub sources: Vec<String>,
    pub validpgpkeys: Vec<String>,
    pub arch: Vec<String>,
}

impl SrcInfo {
    /// Full version: [epoch:]pkgver-pkgrel
    pub fn full_version(&self) -> String {
        if self.epoch.is_empty() || self.epoch == "0" {
            format!("{}-{}", self.pkgver, self.pkgrel)
        } else {
            format!("{}:{}-{}", self.epoch, self.pkgver, self.pkgrel)
        }
    }

}

/// Strip a version constraint: "foo>=1.2" -> "foo"
fn dep_name(d: &str) -> String {
    d.split(['<', '>', '=']).next().unwrap_or(d).trim().to_string()
}

pub fn parse(text: &str) -> SrcInfo {
    let mut s = SrcInfo::default();
    // The package section we're in (None = the pkgbase section at the top).
    let mut section: Option<String> = None;
    for line in text.lines() {
        let t = line.trim();
        // An empty value ("depends = " trimmed) clears a list for a split package.
        let (k, v) = match t.split_once(" = ") {
            Some(kv) => kv,
            None => match t.strip_suffix(" =") {
                Some(k) => (k, ""),
                None => continue,
            },
        };
        let v = v.trim().to_string();
        // Architecture-specific keys look like depends_x86_64.
        let key = k.trim().split('_').next().unwrap_or(k);
        let push = |list: &mut Vec<String>, item: String| {
            if !list.contains(&item) {
                list.push(item)
            }
        };
        match (k.trim(), key) {
            ("pkgbase", _) => s.pkgbase = v,
            ("pkgname", _) => {
                section = Some(v.clone());
                push(&mut s.pkgnames, v)
            }
            ("pkgver", _) => s.pkgver = v,
            ("pkgrel", _) => s.pkgrel = v,
            ("epoch", _) => s.epoch = v,
            ("validpgpkeys", _) => push(&mut s.validpgpkeys, v),
            ("arch", _) => push(&mut s.arch, v),
            (_, "depends") => {
                let list = match &section {
                    None => &mut s.base_depends,
                    Some(p) => s.pkg_depends.entry(p.clone()).or_default(),
                };
                if v.is_empty() {
                    continue;
                }
                if section.is_none() {
                    push(&mut s.build_deps, dep_name(&v));
                }
                push(list, dep_name(&v));
                push(&mut s.runtime_deps, dep_name(&v));
                push(&mut s.deps, dep_name(&v));
            }
            (_, "makedepends") if !v.is_empty() => {
                push(&mut s.build_deps, dep_name(&v));
                if section.is_none() {
                    push(&mut s.make_deps, dep_name(&v));
                }
                push(&mut s.deps, dep_name(&v))
            }
            ("choices", _) => s.choices.push(v.to_string()),
            ("chosen", _) => s.chosen.push(v.to_string()),
            ("bootstrap_without", _) if !v.is_empty() => push(&mut s.bootstrap_without, v),
            (_, "checkdepends") if !v.is_empty() => push(&mut s.check_deps, dep_name(&v)),
            (_, "provides") | (_, "replaces") => {
                let list = match &section {
                    None => &mut s.base_provides,
                    Some(p) => s.pkg_provides.entry(p.clone()).or_default(),
                };
                if v.is_empty() {
                    continue;
                }
                push(list, dep_name(&v));
                push(&mut s.provides, dep_name(&v));
            }
            (_, "source") if !v.is_empty() => push(&mut s.sources, v),
            _ => {}
        }
    }
    s
}

impl SrcInfo {
    /// The tests run: what they need, the build needs.
    pub fn take_checks(&mut self) {
        for d in std::mem::take(&mut self.check_deps) {
            if !self.build_deps.contains(&d) {
                self.build_deps.push(d.clone());
                self.test_build_deps.push(d.clone());
            }
            if !self.deps.contains(&d) {
                self.test_only.push(d.clone());
                self.deps.push(d);
            }
        }
    }

    /// Whether a first build of it needs less than a full one.
    pub fn has_first_build(&self) -> bool {
        !self.bootstrap_without.is_empty() || !self.test_build_deps.is_empty()
    }

    /// What it comes to in a first build when its build file says nothing
    /// about one: without its tests (and `bootstrap_without`).
    pub fn first(&self) -> SrcInfo {
        let mut s = self.clone();
        let (without, tests) = (std::mem::take(&mut s.bootstrap_without), std::mem::take(&mut s.test_only));
        let build_tests = std::mem::take(&mut s.test_build_deps);
        s.check_deps.clear();
        s.build_deps.retain(|d| !without.contains(d) && !build_tests.contains(d));
        s.deps.retain(|d| !without.contains(d) && !tests.contains(d));
        for l in [&mut s.make_deps, &mut s.runtime_deps, &mut s.base_depends].into_iter().chain(s.pkg_depends.values_mut()) {
            l.retain(|d| !without.contains(d));
        }
        s
    }
}

/// Every field of the pkgbase section with its values, as they are written,
/// and the install scripts of the split packages too.
pub fn lists(text: &str) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut top = true;
    for (k, v) in text.lines().filter_map(|l| l.trim().split_once(" = ")) {
        top = top && k != "pkgname";
        if top || k == "install" {
            out.entry(k.to_string()).or_default().push(v.trim().to_string());
        }
    }
    out
}

impl SrcInfo {
    /// What split package `name` depends on.
    pub fn depends_of(&self, name: &str) -> &[String] {
        self.pkg_depends.get(name).unwrap_or(&self.base_depends)
    }

    /// What split package `name` provides (and replaces).
    pub fn provides_of(&self, name: &str) -> &[String] {
        self.pkg_provides.get(name).unwrap_or(&self.base_provides)
    }
}

/// The host repo's own .SRCINFO of a package that differs by machine.
pub const HOST_FILE: &str = ".SRCINFO.host";

/// The .SRCINFO of a package's first build, for one that offers one.
pub const FIRST_FILE: &str = ".SRCINFO.first";

/// What the build file in `dir` comes to in a first build, by its own word:
/// its functions aside, it may differ by `$BOOTSTRAP` too (in what it
/// provides, say).
pub fn for_first(dir: &Path) -> Option<SrcInfo> {
    std::fs::read_to_string(dir.join(FIRST_FILE)).ok().map(|t| parse(&t)).filter(|i| !i.pkgbase.is_empty())
}

/// A build file that asks which machine it is built for (`$BUILD_FOR`: the
/// repo's name) can differ by it: in what it needs, builds and ships.
pub fn varies(dir: &Path) -> bool {
    std::fs::read_to_string(util::build_file(dir)).is_ok_and(|t| t.contains("BUILD_FOR"))
}

/// What the build file in `dir` comes to for the host repo, where that differs.
pub fn for_host(dir: &Path) -> Option<SrcInfo> {
    if !varies(dir) {
        return None;
    }
    std::fs::read_to_string(dir.join(HOST_FILE)).ok().map(|t| parse(&t)).filter(|i| !i.pkgbase.is_empty())
}

/// What package-build is asked to build `dir` with and without (`$CHOICES`):
/// the config's, then the package's own, whose word counts.
pub fn choices(cfg: &Config, dir: &Path) -> String {
    let own = crate::settings::Settings::read(dir).map(|s| s.choices).unwrap_or_default();
    cfg.choices.iter().chain(&own).map(String::as_str).collect::<Vec<_>>().join(" ")
}

/// .SRCINFO's first line for a build file with choices: what it was read with.
fn read_with(asked: &str) -> String {
    format!("# choices: {asked}\n")
}

fn has_choices(dir: &Path) -> bool {
    std::fs::read_to_string(util::build_file(dir)).is_ok_and(|t| t.lines().any(|l| l.starts_with("choices=")))
}

/// Run `package-build info` as the build user in `dir` and write .SRCINFO.
/// The directory must be readable by the build user.
pub fn generate(cfg: &Config, dir: &Path) -> Result<SrcInfo> {
    let asked = choices(cfg, dir);
    let info = |build_for: &str| {
        util::output(util::as_user(&cfg.build_user, cfg.package_build.to_str().unwrap_or("package-build")).arg("info").env("BUILD_FOR", build_for).env("CHOICES", &asked).current_dir(dir))
            .with_context(|| format!("package-build info in {}", dir.display()))
    };
    // The host repo's side of a package that differs by machine.
    let _ = std::fs::remove_file(dir.join(HOST_FILE));
    if varies(dir) && cfg.uses_host_repo() {
        std::fs::write(dir.join(HOST_FILE), info(&cfg.host_repo_name())?)?;
    }
    let mut text = info(&cfg.repo_name)?;
    if has_choices(dir) {
        text.insert_str(0, &read_with(&asked));
    }
    let info = parse(&text);
    let _ = std::fs::remove_file(dir.join(FIRST_FILE));
    let offers = !info.bootstrap_without.is_empty();
    if offers || std::fs::read_to_string(util::build_file(dir)).is_ok_and(|t| t.contains("BOOTSTRAP")) {
        let first = util::output(util::as_user(&cfg.build_user, cfg.package_build.to_str().unwrap_or("package-build")).args(["info", "--bootstrap"]).env("BUILD_FOR", &cfg.repo_name).env("CHOICES", &asked).current_dir(dir));
        match first {
            Ok(t) => std::fs::write(dir.join(FIRST_FILE), t)?,
            Err(e) if offers => return Err(e.context(format!("package-build info --bootstrap in {}", dir.display()))),
            // A package-build from before first builds.
            Err(_) => {}
        }
    }
    if info.pkgbase.is_empty() || info.pkgver.is_empty() {
        bail!("{}: the build file gave no pkgbase/pkgver", dir.display());
    }
    std::fs::write(dir.join(".SRCINFO"), text)?;
    Ok(info)
}

/// Read .SRCINFO, regenerating it if it is missing or older than the build file.
pub fn load(cfg: &Config, dir: &Path) -> Result<SrcInfo> {
    let si = dir.join(".SRCINFO");
    let pb = util::build_file(dir);
    let stale = match (si.metadata(), pb.metadata()) {
        (Ok(a), Ok(b)) => a.modified()? < b.modified()?,
        _ => true,
    };
    // Read with other choices than now.
    let stale = stale || has_choices(dir) && std::fs::read_to_string(&si).is_ok_and(|t| !t.starts_with(&read_with(&choices(cfg, dir))));
    // Only root can run package-build as the build user and write into the tree.
    // Anyone else (buildbot status, buildbot needs) reads the file that is there:
    // the daemon brings it up to date at its next check.
    let root = unsafe { libc::geteuid() } == 0;
    if stale && (root || !si.exists()) {
        return generate(cfg, dir);
    }
    Ok(parse(&std::fs::read_to_string(si)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_are_the_configs_then_the_packages() {
        let dir = std::env::temp_dir().join(format!("buildbot-choices-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = Config { choices: vec!["x11".into(), "-pulse".into()], ..Config::default() };
        assert_eq!(choices(&cfg, &dir), "x11 -pulse");
        let own = crate::settings::Settings { choices: vec!["-x11".into()], ..crate::settings::Settings::new() };
        own.write(&dir).unwrap();
        assert_eq!(choices(&cfg, &dir), "x11 -pulse -x11");
        std::fs::remove_dir_all(&dir).unwrap();
        let s = parse(&format!("{}pkgbase = foo\n\tpkgver = 1\n\tpkgrel = 1\n\tchoices = x11: windows on X11\n\tchoices = +pulse: sound\n\tchosen = pulse\n\npkgname = foo\n", read_with("x11 -x11")));
        assert_eq!((s.pkgbase.as_str(), s.choices.len(), s.chosen), ("foo", 2, vec!["pulse".to_string()]));
    }

    #[test]
    fn parses_split_package() {
        let text = "pkgbase = foo\n\tpkgver = 1.2\n\tpkgrel = 3\n\tepoch = 1\n\tmakedepends = cmake>=3\n\tdepends = glibc\n\tdepends_x86_64 = zlib\n\tsource = https://x/foo-1.2.tar.gz\n\tvalidpgpkeys = ABCD\n\npkgname = foo\n\tprovides = libfoo.so=1-64\n\npkgname = foo-docs\n\tdepends = foo=1.2\n";
        let s = parse(text);
        assert_eq!(s.pkgbase, "foo");
        assert_eq!(s.full_version(), "1:1.2-3");
        assert_eq!(s.pkgnames, vec!["foo", "foo-docs"]);
        assert_eq!(s.deps, vec!["cmake", "glibc", "zlib", "foo"]);
        assert_eq!(s.runtime_deps, vec!["glibc", "zlib", "foo"]);
        assert_eq!(s.build_deps, vec!["cmake", "glibc", "zlib"]);
        assert_eq!(s.provides, vec!["libfoo.so"]);
        assert_eq!(s.validpgpkeys, vec!["ABCD"]);
    }

    #[test]
    fn a_first_build_needs_less() {
        let text = "pkgbase = foo\n\tpkgver = 1\n\tpkgrel = 1\n\tmakedepends = cmake>=3\n\tmakedepends = pango\n\tcheckdepends = check\n\tcheckdepends = cmake\n\tdepends = glibc\n\tdepends = pango>=1\n\tbootstrap_without = pango\n\npkgname = foo\n\npkgname = foo-gui\n\tdepends = foo\n\tdepends = pango\n";
        let mut s = parse(text);
        assert_eq!((s.bootstrap_without.clone(), s.has_first_build()), (vec!["pango".to_string()], true));
        s.take_checks();
        assert_eq!((s.build_deps.clone(), s.test_build_deps.clone()), (["cmake", "pango", "glibc", "check"].map(String::from).to_vec(), vec!["check".to_string()]));
        let f = s.first();
        assert_eq!((f.build_deps.clone(), f.deps.clone()), (["cmake", "glibc"].map(String::from).to_vec(), ["cmake", "glibc", "foo"].map(String::from).to_vec()));
        assert_eq!((f.depends_of("foo"), f.depends_of("foo-gui")), (["glibc".to_string()].as_slice(), ["foo".to_string()].as_slice()));
        assert!(!f.has_first_build());
    }

}
