//! Packages that need each other, end to end: small fake packages in a tree
//! of their own, a script for package-build, and builds that install what a
//! real one would from the repos the chroot is given, or fail for want of it.

use crate::build::{self, Built, Chroot, Failed};
use crate::config::Config;
use crate::state::{Lock, State};
use crate::tree::{Pkg, Tree};
use crate::{index, loops, ops, repo, treegit, util};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

const PACKAGE_BUILD: &str = r#"#!/bin/bash
# info, and info --bootstrap: the dependencies and provides as a first build has them.
[[ $1 == --version ]] && exit
BOOTSTRAP=0; [[ $2 == --bootstrap ]] && BOOTSTRAP=1
source ./package.build || exit 1
echo "pkgbase = $pkgname"
echo "	pkgver = $pkgver"
echo "	pkgrel = $pkgrel"
for k in makedepends depends checkdepends provides bootstrap_without; do
    ((BOOTSTRAP)) && [[ $k == checkdepends ]] && continue
    declare -n v=$k
    for x in "${v[@]}"; do
        ((BOOTSTRAP)) && [[ $k == *depends && " ${bootstrap_without[*]} " == *" $x "* ]] && continue
        echo "	$k = $x"
    done
done
echo
echo "pkgname = $pkgname"
"#;

struct World {
    dir: PathBuf,
    cfg: Config,
    /// Every build, in order; "*": a first one.
    built: Mutex<Vec<String>>,
    /// Builds that fail ("a", "a*"), and those the run is stopped at.
    fails: Mutex<BTreeSet<String>>,
    stops: Mutex<BTreeSet<String>>,
    _turn: std::sync::MutexGuard<'static, ()>,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn script(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

impl World {
    /// `packages`: each a name and the lines of its build file.
    fn new(name: &str, packages: &[(&str, &str)]) -> World {
        let _turn = treegit::tests::TURN.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("buildbot-first-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let data = dir.join("data");
        for d in ["tree", "work", "state", "repo/buildbot", "chroot/root"] {
            std::fs::create_dir_all(data.join(d)).unwrap();
        }
        std::fs::write(data.join("chroot/root/.buildbot-chroot"), "").unwrap();
        script(&dir.join("package-build"), PACKAGE_BUILD);
        script(&dir.join("native"), "#!/bin/sh\nexit 0\n");
        let me = util::output(Command::new("id").arg("-un")).unwrap().trim().to_string();
        let cfg = Config { data_dir: data, build_user: me, package_build: dir.join("package-build"), native: dir.join("native"), sign: false, ..Config::default() };
        let w = World { dir, cfg, built: Mutex::default(), fails: Mutex::default(), stops: Mutex::default(), _turn };
        packages.iter().for_each(|(n, text)| w.put(n, text));
        w
    }

    fn put(&self, name: &str, text: &str) {
        let d = self.cfg.tree().join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("package.build"), format!("pkgname={name}\npkgver=1\npkgrel=1\n{text}\n")).unwrap();
        crate::srcinfo::generate(&self.cfg, &d).unwrap();
    }

    fn state(&self) -> State {
        State::load(&self.cfg).unwrap()
    }

    fn tree(&self) -> Tree {
        Tree::load(&self.cfg).unwrap()
    }

    /// The daemon's build of what waits, or of `names`: (built, failed), and
    /// the builds it took.
    fn build(&self, names: &[&str]) -> (Option<(usize, usize)>, String) {
        self.built.lock().unwrap().clear();
        let _l = Lock::acquire(&self.cfg).unwrap();
        let mut state = self.state();
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        let (fails, stops) = (self.fails.lock().unwrap().clone(), self.stops.lock().unwrap().clone());
        let r = ops::build_many_by(&self.cfg, &mut state, &names, false, false, &|ch: &Chroot, pkg: &Pkg| {
            let name = format!("{}{}", pkg.base, if pkg.first { "*" } else { "" });
            if stops.contains(&name) {
                return Ok(Err(Failed { reason: build::STOPPED.into(), log: PathBuf::new(), transient: false }));
            }
            self.built.lock().unwrap().push(name.clone());
            Ok(if fails.contains(&name) { Err(Failed { reason: "build(): no".into(), log: PathBuf::new(), transient: false }) } else { self.make(ch, pkg) })
        });
        state.save(&self.cfg).unwrap();
        (r.ok(), self.built.lock().unwrap().join(" "))
    }

    /// What a build comes to: everything it needs is installed from the
    /// repos of its chroot, the first that has it; the package has a header
    /// that says what it was built with, and its documentation which of all
    /// it had installed was a first build.
    fn make(&self, ch: &Chroot, pkg: &Pkg) -> std::result::Result<Built, Failed> {
        let repos: Vec<Vec<toml::Table>> = ch.extra.iter().map(|(_, d)| d.clone()).chain([self.cfg.repo()]).map(|d| index::load(&d).unwrap()).collect();
        let list = |t: &toml::Table, k: &str| -> Vec<String> { t.get(k).and_then(|v| v.as_array()).into_iter().flatten().filter_map(|v| v.as_str()).map(String::from).collect() };
        let fail = |reason: String| Failed { reason, log: PathBuf::new(), transient: false };
        let (mut todo, mut had, mut firsts) = (build::build_deps(pkg), BTreeSet::new(), vec![]);
        while let Some(d) = todo.pop() {
            let found = repos.iter().flatten().find(|t| t["name"].as_str() == Some(&d) || list(t, "provides").contains(&d));
            let t = found.ok_or_else(|| fail(format!("no repo has {d}")))?;
            let name = t["name"].as_str().unwrap().to_string();
            if had.insert(name.clone()) {
                if t.contains_key("bootstrap") {
                    firsts.push(name);
                }
                todo.extend(list(t, "depends"));
            }
        }
        let out = self.cfg.work().join(format!("out-{}{}", if pkg.first { "first-" } else { "" }, pkg.base));
        let _ = std::fs::remove_dir_all(&out);
        for d in ["files/usr/include", "files/usr/share/doc"] {
            std::fs::create_dir_all(out.join(d)).unwrap();
        }
        let mut t = toml::Table::new();
        let strings = |v: &[String]| toml::Value::Array(v.iter().map(|s| s.clone().into()).collect());
        t.insert("name".into(), pkg.base.clone().into());
        t.insert("version".into(), pkg.info.full_version().into());
        t.insert("depends".into(), strings(pkg.info.depends_of(&pkg.base)));
        t.insert("provides".into(), strings(pkg.info.provides_of(&pkg.base)));
        t.insert("format".into(), 1.into());
        t.insert("arch".into(), "x86_64".into());
        let date = 1_700_000_000 - pkg.first as i64;
        t.insert("build".into(), toml::Table::from_iter([("date".to_string(), date.into())]).into());
        if pkg.first {
            t.insert("bootstrap".into(), true.into());
        }
        std::fs::write(out.join("package.toml"), toml::to_string(&t).unwrap()).unwrap();
        // Tests change nothing in what's built.
        let with: Vec<&String> = pkg.info.build_deps.iter().filter(|d| !pkg.info.test_build_deps.contains(d)).collect();
        std::fs::write(out.join(format!("files/usr/include/{}.h", pkg.base)), format!("{with:?}\n")).unwrap();
        std::fs::write(out.join(format!("files/usr/share/doc/{}", pkg.base)), firsts.join(" ")).unwrap();
        let file = out.join(format!("{}-{}-x86_64.native.tar.zst", pkg.base, pkg.info.full_version()));
        util::output(Command::new("bsdtar").arg("-caf").arg(&file).arg("-C").arg(&out).args(["package.toml", "files"])).unwrap();
        Ok(Built { files: vec![file], log: PathBuf::new(), untested: !build::runs_checks(&self.cfg, pkg), autofixed: vec![], flags: BTreeMap::new(), portable: false })
    }

    /// What clients can get. None of it a first build, whatever happened.
    fn published(&self) -> String {
        let all = index::load(&self.cfg.repo()).unwrap();
        for t in &all {
            assert!(!t.contains_key("bootstrap"));
        }
        for e in std::fs::read_dir(self.cfg.repo()).unwrap().flatten().filter(|e| repo::is_package_file(&e.file_name().to_string_lossy())) {
            assert!(!repo::is_first_build(&e.path()).unwrap(), "{:?}", e.file_name());
        }
        all.iter().map(|t| t["name"].as_str().unwrap()).collect::<Vec<_>>().join(" ")
    }

    /// The first builds that were installed when the published `name` was built.
    fn firsts_in(&self, name: &str) -> String {
        repo::read_file(&self.cfg.repo().join(format!("{name}-1-1-x86_64.native.tar.zst")), &format!("usr/share/doc/{name}")).unwrap()
    }

    fn failed(&self) -> BTreeMap<String, String> {
        self.state().pkgs.iter().filter_map(|(b, s)| Some((b.clone(), s.build_failed.as_ref()?.reason.clone()))).collect()
    }
}

const FREETYPE: (&str, &str) = ("freetype", "makedepends=(harfbuzz)\nbootstrap_without=(harfbuzz)");
const HARFBUZZ: (&str, &str) = ("harfbuzz", "depends=(freetype)");

#[test]
fn a_loop_is_opened_and_only_full_builds_come_out() {
    let w = World::new("open", &[FREETYPE, HARFBUZZ, ("cairo", "depends=(harfbuzz)"), ("zlib", "")]);
    // harfbuzz saw a freetype without harfbuzz: once more with the full one.
    assert_eq!(w.build(&[]), (Some((4, 0)), "zlib freetype* harfbuzz freetype harfbuzz cairo".into()));
    assert_eq!((w.published(), w.firsts_in("harfbuzz")), ("cairo freetype harfbuzz zlib".into(), String::new()));
    assert!(!w.cfg.first_builds_dir().exists() && !w.cfg.staging().exists());
    // The same version and release: it counts as built, and builds no more.
    assert_eq!(w.build(&[]), (Some((0, 0)), String::new()));
    // The next version of one of them has the other: no loop.
    w.put("freetype", &format!("pkgrel=2\n{}", FREETYPE.1));
    assert_eq!(w.build(&[]), (Some((1, 0)), "freetype".into()));
}

#[test]
fn a_loop_of_tests_needs_no_array_and_nothing_twice() {
    let w = World::new("tests", &[("rake", "checkdepends=(bundler)"), ("bundler", "depends=(rake)")]);
    // The full rake is what the first one was: bundler stays as it is.
    assert_eq!(w.build(&[]), (Some((2, 0)), "rake* bundler rake".into()));
    assert_eq!(w.published(), "bundler rake");
    assert!(!w.state().pkgs["rake"].untested);
}

#[test]
fn a_package_that_needs_itself() {
    let w = World::new("self", &[("go", "makedepends=(go)\nbootstrap_without=(go)"), ("app", "makedepends=(go)")]);
    assert_eq!(w.build(&["app"]), (Some((2, 0)), "go* go app".into()));
    assert_eq!((w.published(), w.firsts_in("go")), ("app go".into(), "go".into()));
    assert_eq!(w.build(&["go"]), (Some((1, 0)), "go".into()));
}

#[test]
fn a_first_build_that_provides_less() {
    // Like ruby, which brings its gems only in full: tool waits for that.
    let ruby = "makedepends=(rdoc)\nbootstrap_without=(rdoc)\n((BOOTSTRAP)) || provides=(gems)";
    let w = World::new("provides", &[("ruby", ruby), ("rdoc", "depends=(ruby)"), ("tool", "makedepends=(gems)")]);
    assert_eq!(w.build(&[]), (Some((3, 0)), "ruby* rdoc ruby rdoc tool".into()));
    assert_eq!(w.published(), "rdoc ruby tool");
}

#[test]
fn a_failed_full_build_takes_what_was_built_with_its_first_one() {
    let w = World::new("failed", &[FREETYPE, HARFBUZZ, ("cairo", "depends=(harfbuzz)"), ("zlib", "")]);
    w.fails.lock().unwrap().insert("freetype".into());
    assert_eq!(w.build(&[]), (Some((1, 1)), "zlib freetype* harfbuzz freetype".into()));
    assert_eq!(w.published(), "zlib");
    // It is freetype's failure; the others wait for it, unblamed.
    assert_eq!(w.failed(), BTreeMap::from([("freetype".to_string(), "build(): no".to_string())]));
    assert_eq!(w.build(&[]), (Some((0, 0)), String::new()));
    // Mended: nothing built from the old build file is used.
    w.fails.lock().unwrap().clear();
    w.put("freetype", &format!("# mended\n{}", FREETYPE.1));
    assert_eq!(w.build(&[]), (Some((3, 0)), "freetype* harfbuzz freetype harfbuzz cairo".into()));
    assert_eq!((w.published(), w.failed()), ("cairo freetype harfbuzz zlib".into(), BTreeMap::new()));
}

#[test]
fn what_a_failed_package_had_no_part_in_is_published() {
    // Each needs the others for its tests alone, but the last to run too.
    let tests = |of: &str| format!("checkdepends=({of})");
    let w = World::new("part", &[("busted", &tests("say term")), ("say", &tests("busted")), ("term", &format!("{}\ndepends=(busted)", tests("say")))]);
    w.fails.lock().unwrap().insert("busted".into());
    assert_eq!(w.build(&[]), (Some((1, 1)), "busted* say term busted".into()));
    assert_eq!((w.published(), w.failed().into_keys().collect::<Vec<_>>()), ("say".into(), vec!["busted".to_string()]));
    w.fails.lock().unwrap().clear();
    w.put("busted", &format!("# mended\n{}", tests("say term")));
    assert_eq!(w.build(&[]), (Some((2, 0)), "busted* term busted".into()));
}

#[test]
fn a_run_cut_short_goes_on_where_it_was() {
    let w = World::new("cut", &[FREETYPE, HARFBUZZ]);
    w.stops.lock().unwrap().insert("freetype".into());
    assert_eq!(w.build(&[]), (None, "freetype* harfbuzz".into()));
    assert_eq!((w.published(), w.failed()), (String::new(), BTreeMap::new()));
    // A file the run was putting in place when it died is not taken for one.
    let full = w.cfg.first_builds_dir().join("full");
    std::fs::copy(w.cfg.first_builds_dir().join("first/freetype-1-1-x86_64.native.tar.zst"), full.join("freetype-1-1-x86_64.native.tar.zst")).unwrap();
    w.stops.lock().unwrap().clear();
    assert_eq!(w.build(&[]), (Some((2, 0)), "freetype harfbuzz".into()));
    assert_eq!((w.published(), w.firsts_in("harfbuzz")), ("freetype harfbuzz".into(), String::new()));
    drop(w);
    // A build file edited in between starts over.
    let w = World::new("edited", &[FREETYPE, HARFBUZZ]);
    w.stops.lock().unwrap().insert("freetype".into());
    w.build(&[]);
    w.stops.lock().unwrap().clear();
    w.put("harfbuzz", &format!("# edited\n{}", HARFBUZZ.1));
    assert_eq!(w.build(&[]).1, "harfbuzz freetype harfbuzz");
}

#[test]
fn a_loop_nobody_can_open_is_told_once_and_stops_nothing() {
    let w = World::new("shut", &[("a", "makedepends=(b)"), ("b", "depends=(a)"), ("app", "makedepends=(b)"), ("zlib", "")]);
    assert_eq!(w.build(&[]), (Some((1, 0)), "zlib".into()));
    let note = w.state().loops["a b"].clone();
    assert_eq!(loops::gives(&note.advice), ["bootstrap_without=(b) in a's build file"]);
    assert!(!note.told.is_empty());
    assert_eq!((w.build(&[]), w.failed(), w.state().loops["a b"].clone()), ((Some((0, 0)), String::new()), BTreeMap::new(), note));
    // Asked for by name, it counts as failed.
    assert_eq!(w.build(&["app"]), (Some((0, 1)), String::new()));
    w.put("a", "makedepends=(b)\nbootstrap_without=(b)");
    assert_eq!(w.build(&[]), (Some((3, 0)), "a* b a b app".into()));
    assert!(w.state().loops.is_empty());
}

#[test]
fn a_plan_says_it_before_anything_is_built() {
    let w = World::new("plan", &[FREETYPE, HARFBUZZ, ("cairo", "depends=(harfbuzz)"), ("x", "makedepends=(x)"), ("zlib", "")]);
    let (tree, state) = (w.tree(), w.state());
    let plan = loops::plan(&w.cfg, &state, &tree, ops::pending(&w.cfg, &state, &tree, false), false);
    let says = |b: &str| loops::foresee(&tree, &plan, &BTreeSet::from([b.to_string()]));
    assert_eq!(says("cairo"), ["harfbuzz, freetype need each other to be built: first freetype without harfbuzz, then the other one, then it again in full"]);
    assert_eq!(says("x"), ["x needs itself to be built, and none offers a first build that would do: they can't be built yet", "  what would, if it builds without: bootstrap_without=(x) in x's build file"]);
    assert!(says("zlib").is_empty());
}

#[test]
fn a_package_that_failed_for_want_of_the_others_is_no_hindrance() {
    // As a buildbot without first builds left them.
    let mut w = World::new("before", &[FREETYPE, HARFBUZZ]);
    w.cfg.first_builds = false;
    assert_eq!(w.build(&[]).0, Some((0, 2)));
    assert_eq!(w.failed().len(), 2);
    w.put("harfbuzz", &format!("pkgrel=2\n{}", HARFBUZZ.1));
    w.cfg.first_builds = true;
    assert_eq!(w.build(&[]), (Some((2, 0)), "freetype* harfbuzz freetype harfbuzz".into()));
}

#[test]
fn a_seed_in_the_repo_keeps_the_loop_open() {
    for needs in [vec![], vec!["freetype".to_string()]] {
        let w = World::new("seed", &[FREETYPE, HARFBUZZ]);
        // An older harfbuzz, from someone else's repo.
        let mut old = w.tree().pkgs["harfbuzz"].clone();
        (old.info.pkgrel, old.info.build_deps, old.info.base_depends) = ("0".into(), vec![], needs.clone());
        let built = w.make(&Chroot::main(&w.cfg), &old).ok().unwrap();
        repo::publish(&w.cfg, &built.files).unwrap();
        // One that can't be installed opens nothing.
        assert_eq!(w.build(&[]), (Some((2, 0)), if needs.is_empty() { "freetype harfbuzz" } else { "freetype* harfbuzz freetype harfbuzz" }.into()));
    }
}

#[test]
fn a_first_build_is_refused_by_every_repo_but_its_own() {
    let w = World::new("refused", &[FREETYPE]);
    let built = w.make(&Chroot::main(&w.cfg), &w.tree().pkgs["freetype"].for_first_build()).ok().unwrap();
    let e = repo::publish(&w.cfg, &built.files).unwrap_err().to_string();
    assert!(e.contains("is a first build"), "{e}");
    assert!(index::add(&w.cfg, &w.cfg.repo(), "buildbot", &built.files, false).is_err());
    assert!(std::fs::read_dir(w.cfg.repo()).unwrap().flatten().all(|e| !repo::is_package_file(&e.file_name().to_string_lossy())));
    repo::publish_to(&w.cfg, &w.dir.join("own"), &w.cfg.first_name(), &built.files, false).unwrap();
}

#[test]
fn without_loops_nothing_is_different() {
    let packages = [("app", "depends=(lib)\nmakedepends=(tool)"), ("lib", "checkdepends=(tool)"), ("tool", "bootstrap_without=(zlib)\nmakedepends=(zlib)"), ("zlib", ""), ("other", "makedepends=(app nothere)")];
    let mut runs = vec![];
    for on in [true, false] {
        let mut w = World::new("plain", &packages);
        w.cfg.first_builds = on;
        let (tree, state) = (w.tree(), w.state());
        let order = ops::pending(&w.cfg, &state, &tree, false);
        let plan = loops::plan(&w.cfg, &state, &tree, order.clone(), false);
        assert_eq!((plan.order, plan.loops.len()), (order, 0));
        let r = w.build(&[]);
        runs.push((r, w.published(), w.failed(), serde_json::to_string(&w.state().loops).unwrap()));
    }
    assert_eq!(runs[0], runs[1]);
    assert_eq!(runs[0].0, (Some((4, 1)), "zlib tool lib app other".into()));
}

#[test]
fn several_builds_at_once_leave_a_loop_to_itself() {
    let mut w = World::new("parallel", &[FREETYPE, HARFBUZZ, ("zlib", ""), ("bzip", ""), ("cairo", "depends=(harfbuzz zlib)"), ("pango", "depends=(harfbuzz)")]);
    w.cfg.parallel_builds = 3;
    let (r, built) = w.build(&[]);
    assert_eq!(r, Some((6, 0)));
    assert!(built.contains("freetype* harfbuzz freetype harfbuzz"), "{built}");
    assert_eq!(w.published(), "bzip cairo freetype harfbuzz pango zlib");
}

#[test]
fn native_takes_the_full_build_for_the_first_one() {
    // The real one, in a root of its own, where it is installed.
    if Command::new("native").arg("--version").output().is_ok_and(|o| o.status.success()) {
        let w = World::new("native", &[("freetype", "makedepends=(harfbuzz)\nbootstrap_without=(harfbuzz)"), ("harfbuzz", "")]);
        let mut old = w.tree().pkgs["harfbuzz"].clone();
        old.info.build_deps.clear();
        let ch = Chroot { dir: w.dir.join("ch"), extra: vec![(w.cfg.first_name(), w.dir.join("one"))], slot: 0 };
        let cfg = Config { native: "native".into(), ..w.cfg.clone() };
        repo::publish(&w.cfg, &w.make(&ch, &old).ok().unwrap().files).unwrap();
        let header = || std::fs::read_to_string(ch.root().join("usr/include/freetype.h")).unwrap();
        let pkg = w.tree().pkgs["freetype"].clone();
        let native = |args: &[&str]| util::output(build::native(&cfg, &ch.root()).args(args)).unwrap();
        repo::publish_to(&w.cfg, &w.dir.join("one"), &w.cfg.first_name(), &w.make(&ch, &pkg.for_first_build()).ok().unwrap().files, false).unwrap();
        build::prepare(&cfg, &ch).unwrap();
        native(&["update", "-y"]);
        native(&["install", "-y", "freetype"]);
        assert_eq!(header(), "[]\n");
        // Same name, version and file name, in the repo below it.
        repo::publish(&w.cfg, &w.make(&ch, &pkg).ok().unwrap().files).unwrap();
        index::remove(&w.cfg, &w.dir.join("one"), &w.cfg.first_name(), &["freetype".into()], false).unwrap();
        native(&["update", "-y"]);
        assert_eq!(header(), "[\"harfbuzz\"]\n");
    }
}
