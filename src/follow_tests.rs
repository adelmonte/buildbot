//! Following an official tree, end to end: local git repositories stand in
//! for it, and a small script for package-build (it only reads metadata and
//! sums). Builds are told, not run: the state gets what a build would leave.

use crate::build::{Chroot, Failed};
use crate::config::Config;
use crate::follow::{self, Do, Why};
use crate::official::{self, Repo};
use crate::settings::Settings;
use crate::state::{Lock, State};
use crate::tree::Tree;
use crate::{ops, treegit, util};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const PACKAGE_BUILD: &str = r#"#!/bin/bash
# info: what `package-build info` prints. sums: every download's checksum is
# "new-" and its address.
source ./package.build || exit 1
all=(source source_x86_64 validpgpkeys install depends makedepends sha256sums sha256sums_x86_64 b2sums)
case $1 in
info)
    echo "pkgbase = ${pkgbase:-$pkgname}"
    for k in pkgver pkgrel epoch; do [[ -n ${!k} ]] && echo "	$k = ${!k}"; done
    for k in "${all[@]}"; do
        declare -n v=$k
        for x in "${v[@]}"; do [[ -n $x ]] && echo "	$k = $x"; done
    done
    echo
    for n in "${pkgname[@]}"; do echo "pkgname = $n"; done
    ;;
sums)
    [[ -e $3/offline ]] && { echo "can't download" >&2; exit 1; }
    for k in sha256sums b2sums; do
        declare -n v=$k
        (( ${#v[@]} )) || continue
        printf '%s=(' "$k"
        for x in "${source[@]}"; do
            [[ $x = *://* ]] && printf "'new-%s' " "${x##*/}" || printf "'%s' " "$(sha256sum "${x##*::}" | cut -d' ' -f1)"
        done
        echo ')'
    done
    ;;
esac
"#;

struct World {
    dir: PathBuf,
    cfg: Config,
    _turn: std::sync::MutexGuard<'static, ()>,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const HEXYL: &str = "# Maintainer: someone

pkgname=hexyl
pkgver=1.0
pkgrel=1
pkgdesc='A hex viewer'
arch=('x86_64')
depends=('glibc')
makedepends=('cargo')
source=(\"hexyl-$pkgver.tar.gz::https://github.com/sharkdp/hexyl/v$pkgver.tar.gz\"
        fix.patch)
sha256sums=('sum-of-1.0'
            'FIX')

prepare() {
  patch -p1 -i ../fix.patch
}

build() {
  cargo build --release
}

package() {
  install -Dm755 target/release/hexyl \"$pkgdir/usr/bin/hexyl\"
}
";

fn sum(text: &str) -> String {
    let out = util::output_with_stdin(&mut Command::new("sha256sum"), text).unwrap();
    out.split_whitespace().next().unwrap().to_string()
}

fn hexyl() -> String {
    HEXYL.replace("FIX", &sum("a fix\n"))
}

impl World {
    fn new(name: &str) -> World {
        let _turn = treegit::tests::TURN.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("buildbot-follow-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let data = dir.join("data");
        for d in ["tree", "work", "state", "repo/buildbot"] {
            std::fs::create_dir_all(data.join(d)).unwrap();
        }
        let pb = dir.join("package-build");
        std::fs::write(&pb, PACKAGE_BUILD).unwrap();
        std::fs::set_permissions(&pb, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let me = util::output(Command::new("id").arg("-un")).unwrap().trim().to_string();
        let up = dir.join("official");
        let cfg = Config { data_dir: data, build_user: me, package_build: pb, tree_upstream: up.display().to_string(), ..Config::default() };
        std::fs::create_dir_all(&up).unwrap();
        let w = World { dir, cfg, _turn };
        w.git(&["init", "-q", "-b", "main"]);
        w.official("hexyl/package.build", &hexyl());
        w.official("hexyl/fix.patch", "a fix\n");
        w.official("hexyl/release-check.toml", "[hexyl]\nsource = \"git\"\n");
        w.official("other/package.build", &hexyl().replace("hexyl", "other"));
        w.official("other/fix.patch", "a fix\n");
        w.commit("The tree");
        w
    }

    fn git(&self, args: &[&str]) -> String {
        util::output(treegit::git(&self.dir.join("official")).args(args)).unwrap().trim().to_string()
    }

    fn official(&self, path: &str, text: &str) {
        let p = self.dir.join("official").join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn commit(&self, message: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", message]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn pkg(&self, base: &str) -> PathBuf {
        self.cfg.tree().join(base)
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.cfg.tree().join(path)).unwrap()
    }

    /// Edit a file of the server's tree.
    fn edit(&self, path: &str, from: &str, to: &str) {
        let text = self.read(path);
        assert!(text.contains(from), "{path} has no {from:?}:\n{text}");
        std::fs::write(self.cfg.tree().join(path), text.replace(from, to)).unwrap();
        crate::srcinfo::generate(&self.cfg, &self.pkg(path.split('/').next().unwrap())).unwrap();
    }

    /// What a bump does to a build file.
    fn bump(&self, base: &str, version: &str) {
        let text = self.read(&format!("{base}/package.build"));
        let text = ops::set_var(&ops::set_var(&text, "pkgver", version).unwrap(), "pkgrel", "1").unwrap();
        let text = ops::splice_sums(&text, &format!("sha256sums=('sum-of-{version}'\n            '{}')", sum("a fix\n"))).unwrap();
        std::fs::write(self.pkg(base).join("package.build"), text).unwrap();
        crate::srcinfo::generate(&self.cfg, &self.pkg(base)).unwrap();
    }

    fn upstream_text(&self, f: impl Fn(String) -> String) {
        let p = self.dir.join("official/hexyl/package.build");
        let text = f(std::fs::read_to_string(&p).unwrap());
        std::fs::write(p, text).unwrap();
    }

    fn state(&self) -> State {
        State::load(&self.cfg).unwrap()
    }

    fn add(&self, names: &[&str]) {
        let _l = Lock::acquire(&self.cfg).unwrap();
        follow::add(&self.cfg, &mut self.state(), &names.iter().map(|n| n.to_string()).collect::<Vec<_>>(), false).unwrap();
        for n in names {
            self.built(n);
        }
    }

    /// Its tree version is published.
    fn built(&self, base: &str) {
        let mut s = self.state();
        s.pkg(base).built = Some(self.version(base));
        s.save(&self.cfg).unwrap();
    }

    fn version(&self, base: &str) -> String {
        Tree::load(&self.cfg).unwrap().pkgs[base].info.full_version()
    }

    fn cycle(&self) {
        let _l = Lock::acquire(&self.cfg).unwrap();
        let mut s = self.state();
        treegit::subject("Daemon cycle");
        follow::cycle(&self.cfg, &mut s).unwrap();
        s.save(&self.cfg).unwrap();
    }

    fn why(&self, base: &str) -> Option<Why> {
        self.state().pkgs.get(base)?.official.as_ref().map(|w| w.why)
    }

    fn pending(&self) -> Vec<String> {
        ops::pending(&self.cfg, &self.state(), &Tree::load(&self.cfg).unwrap(), false)
    }

    fn origin(&self, base: &str) -> String {
        Settings::read(&self.pkg(base)).unwrap().origin_commit
    }

    fn log(&self) -> String {
        util::output(treegit::git(&self.cfg.tree()).args(["log", "--format=%B"])).unwrap()
    }

    /// The tree's version was built and failed.
    fn fail(&self, base: &str, transient: bool) {
        let _l = Lock::acquire(&self.cfg).unwrap();
        let mut s = self.state();
        let pkg = Tree::load(&self.cfg).unwrap().pkgs[base].clone();
        let f = Failed { reason: "build(): error: no".into(), log: "/logs/x.log".into(), transient };
        assert!(!ops::build_finish(&self.cfg, &mut s, &Chroot::main(&self.cfg), &pkg, Err(f)).unwrap());
        follow::settle(&self.cfg, &mut s).unwrap();
        s.save(&self.cfg).unwrap();
    }

    fn whole(&self) -> crate::official::Files {
        crate::merge::read(&self.cfg.tree()).unwrap()
    }
}

#[test]
fn an_unedited_package_takes_the_change_as_it_is() {
    let w = World::new("plain");
    w.add(&["hexyl"]);
    assert_eq!(w.read("hexyl/package.build"), hexyl());
    w.upstream_text(|t| t.replace("cargo build --release", "cargo build --release --locked"));
    let c = w.commit("hexyl: build with --locked\n\nThe lock file is upstream's.");
    w.cycle();
    assert_eq!(w.read("hexyl/package.build"), hexyl().replace("pkgrel=1", "pkgrel=2").replace("--release\n", "--release --locked\n"));
    assert_eq!((w.version("hexyl").as_str(), w.origin("hexyl"), w.pending()), ("1.0-2", c.clone(), vec!["hexyl".to_string()]));
    let log = w.log();
    assert!(log.starts_with("hexyl: build with --locked\n\nThe lock file is upstream's.\n\nhexyl 1.0-1 -> 1.0-2: SETTINGS, package.build\n\nFrom the official tree: "), "{log}");
    assert!(log.contains(&c) && !log.contains("Security"));
    // Built: nothing is kept to go back to, and nothing is taken twice.
    w.built("hexyl");
    w.cycle();
    assert!(!w.cfg.data_dir.join("followed/hexyl").exists());
    assert_eq!((w.version("hexyl").as_str(), w.log()), ("1.0-2", log));
}

#[test]
fn an_edited_package_gets_both() {
    let w = World::new("merge");
    w.add(&["hexyl"]);
    w.edit("hexyl/package.build", "'A hex viewer'", "'My hex viewer'");
    std::fs::write(w.pkg("hexyl/keys/pgp/x.asc"), "").unwrap_err();
    w.upstream_text(|t| t.replace("makedepends=('cargo')", "makedepends=('cargo' 'other')").replace("--release\n", "--release --locked\n"));
    w.official("hexyl/keys/pgp/ABCD.asc", "a key\n");
    w.commit("hexyl: needs other");
    // Not before what it needs is here.
    w.cycle();
    assert_eq!((w.why("hexyl"), w.version("hexyl").as_str()), (Some(Why::Missing), "1.0-1"));
    w.add(&["other"]);
    w.cycle();
    let text = w.read("hexyl/package.build");
    assert!(text.contains("'My hex viewer'") && text.contains("'cargo' 'other'") && text.contains("--locked") && text.contains("pkgrel=2"), "{text}");
    assert_eq!(w.read("hexyl/keys/pgp/ABCD.asc"), "a key\n");
    assert_eq!(w.why("hexyl"), None);
    assert!(w.log().contains("Merged with this server's own changes: package.build"));
    assert_eq!(w.state().pkgs["hexyl"].followed.as_ref().unwrap().merged, ["package.build"]);
}

#[test]
fn a_clash_leaves_yours_alone_and_is_settled_by_hand() {
    let w = World::new("clash");
    w.add(&["hexyl"]);
    w.edit("hexyl/package.build", "cargo build --release", "cargo build --release --offline");
    w.upstream_text(|t| t.replace("--release\n", "--release --locked\n"));
    let c = w.commit("hexyl: don't run what the lock file doesn't name\n\nSecurity: yes");
    let before = w.whole();
    w.cycle();
    assert_eq!(w.whole(), before);
    let waits = w.state().pkgs["hexyl"].official.clone().unwrap();
    assert_eq!((waits.why, waits.security, waits.commit.as_str(), waits.text.as_str()), (Why::Conflict, true, c.as_str(), "it and your changes clash in package.build"));
    // A bump in between changes nothing about it.
    w.bump("hexyl", "1.1");
    w.cycle();
    assert_eq!((w.why("hexyl"), w.version("hexyl").as_str()), (Some(Why::Conflict), "1.1-1"));
    follow::follow(&w.cfg, "hexyl", Do::Mine).unwrap();
    w.cycle();
    assert_eq!((w.why("hexyl"), w.origin("hexyl")), (None, c));
    assert!(w.read("hexyl/package.build").contains("--offline"));
    // The official copy after all: the newer version stays.
    follow::follow(&w.cfg, "hexyl", Do::Official).unwrap();
    let text = w.read("hexyl/package.build");
    assert!(text.contains("--locked") && !text.contains("--offline") && text.contains("pkgver=1.1\npkgrel=2") && text.contains("'sum-of-1.1'"), "{text}");
}

#[test]
fn both_patched_the_same_file() {
    let w = World::new("patch");
    w.add(&["hexyl"]);
    w.official("hexyl/fix.patch", "their fix\n");
    w.commit("hexyl: a better fix");
    std::fs::write(w.pkg("hexyl").join("fix.patch"), "my fix\n").unwrap();
    let before = w.whole();
    w.cycle();
    assert_eq!(w.whole(), before);
    assert!(w.state().pkgs["hexyl"].official.as_ref().unwrap().text.ends_with("clash in fix.patch"));
}

#[test]
fn bumped_here_and_changed_there() {
    let w = World::new("bumped");
    w.add(&["hexyl"]);
    w.bump("hexyl", "1.2");
    w.built("hexyl");
    // They fix the build of 1.0 with another patch, and change the first.
    w.official("hexyl/second.patch", "another\n");
    w.official("hexyl/fix.patch", "a better fix\n");
    w.upstream_text(|t| t.replace("        fix.patch)", "        fix.patch\n        second.patch)").replace("sha256sums=('sum-of-1.0'", &format!("sha256sums=('sum-of-1.0' '{}'", sum("a better fix\n"))).replace(&sum("a fix\n"), &sum("another\n")).replace("pkgrel=1", "pkgrel=2"));
    w.commit("hexyl: patch it more");
    w.cycle();
    let text = w.read("hexyl/package.build");
    assert!(text.contains("pkgver=1.2\npkgrel=2\n"), "{text}");
    assert!(text.contains(&format!("sha256sums=('sum-of-1.2'\n            '{}'\n            '{}')", sum("a better fix\n"), sum("another\n"))), "{text}");
    assert!(w.state().pkgs["hexyl"].followed.as_ref().unwrap().merged.is_empty(), "a bump is nobody's edit");
    // Only a version, and an older one than ours: nothing to build.
    w.built("hexyl");
    w.upstream_text(|t| t.replace("pkgver=1.0\npkgrel=2", "pkgver=1.1\npkgrel=1").replace("sum-of-1.0", "sum-of-1.1"));
    let c = w.commit("hexyl 1.1");
    w.cycle();
    assert_eq!((w.read("hexyl/package.build"), w.pending(), w.origin("hexyl")), (text, vec![], c));
}

#[test]
fn bumped_on_both_sides() {
    let w = World::new("both");
    w.add(&["hexyl"]);
    w.bump("hexyl", "1.1");
    w.edit("hexyl/package.build", "'A hex viewer'", "'My hex viewer'");
    // To the same version, with the same sums: nothing changes here.
    w.upstream_text(|t| t.replace("pkgver=1.0", "pkgver=1.1").replace("sum-of-1.0", "sum-of-1.1"));
    w.commit("hexyl 1.1");
    let before = w.read("hexyl/package.build");
    w.cycle();
    assert_eq!((w.read("hexyl/package.build"), w.why("hexyl")), (before, None));
    // A higher one there brings its sums and its pkgrel; the edit stays.
    w.upstream_text(|t| t.replace("pkgver=1.1\npkgrel=1", "pkgver=1.3\npkgrel=4").replace("sum-of-1.1", "sum-of-1.3"));
    w.commit("hexyl 1.3");
    w.cycle();
    let text = w.read("hexyl/package.build");
    assert!(text.contains("pkgver=1.3\npkgrel=4\n") && text.contains("'sum-of-1.3'") && text.contains("'My hex viewer'"), "{text}");
    // A higher one here stays, with a change from there on top.
    w.bump("hexyl", "1.4");
    w.upstream_text(|t| t.replace("--release\n", "--release --locked\n"));
    w.commit("hexyl: --locked");
    w.cycle();
    let text = w.read("hexyl/package.build");
    assert!(text.contains("pkgver=1.4\npkgrel=2\n") && text.contains("'sum-of-1.4'") && text.contains("--locked"), "{text}");
}

#[test]
fn one_download_with_two_checksums_is_a_clash() {
    let w = World::new("sums");
    w.add(&["hexyl"]);
    w.bump("hexyl", "1.1");
    w.upstream_text(|t| t.replace("pkgver=1.0", "pkgver=1.1").replace("sum-of-1.0", "another-sum"));
    w.commit("hexyl 1.1");
    w.cycle();
    let waits = w.state().pkgs["hexyl"].official.clone().unwrap();
    assert!(waits.why == Why::Conflict && waits.text.contains("the checksum of hexyl-1.1.tar.gz::https://"), "{}", waits.text);
}

#[test]
fn a_corrected_checksum_is_taken_and_built() {
    let w = World::new("resum");
    w.add(&["hexyl"]);
    w.upstream_text(|t| t.replace("sum-of-1.0", "right-sum"));
    w.commit("hexyl: upstream made the tarball again");
    w.cycle();
    assert!(w.read("hexyl/package.build").contains("pkgrel=2") && w.read("hexyl/package.build").contains("'right-sum'"));
}

#[test]
fn a_new_download_at_our_version_is_summed_like_a_bump() {
    let w = World::new("fetch");
    w.add(&["hexyl"]);
    w.bump("hexyl", "2.0");
    w.built("hexyl");
    w.upstream_text(|t| t.replace("        fix.patch)", "        fix.patch\n        https://github.com/sharkdp/hexyl/docs-$pkgver.tar.gz)").replace("            'FIX", "'FIX").replace("')\n\nprepare", "'\n            'docs-of-1.0')\n\nprepare"));
    w.commit("hexyl: the docs too");
    std::fs::create_dir_all(w.cfg.sources()).unwrap();
    std::fs::write(w.cfg.sources().join("offline"), "").unwrap();
    w.cycle();
    assert_eq!((w.why("hexyl"), w.version("hexyl").as_str()), (Some(Why::Later), "2.0-1"));
    std::fs::remove_file(w.cfg.sources().join("offline")).unwrap();
    w.cycle();
    let text = w.read("hexyl/package.build");
    assert!(text.contains("pkgver=2.0\npkgrel=2") && text.contains("'new-docs-2.0.tar.gz'"), "{text}");
    assert!(text.contains("'sum-of-2.0'"), "a checksum we had isn't asked for again: {text}");
}

#[test]
fn what_changes_nothing_in_the_package_isnt_built() {
    let w = World::new("quiet");
    w.add(&["hexyl"]);
    w.upstream_text(|t| t.replace("# Maintainer: someone", "# Maintainer: someone else"));
    w.official("hexyl/release-check.toml", "[hexyl]\nsource = \"github\"\n");
    w.official("hexyl/LICENSES/0BSD.txt", "free\n");
    w.commit("Housekeeping");
    w.cycle();
    assert!(w.read("hexyl/package.build").starts_with("# Maintainer: someone else") && w.read("hexyl/release-check.toml").contains("github"));
    assert_eq!((w.version("hexyl").as_str(), w.pending()), ("1.0-1", vec![]));
    // Their rebuild for a library of theirs isn't one here.
    w.upstream_text(|t| t.replace("pkgrel=1", "pkgrel=2"));
    w.commit("hexyl: rebuild");
    w.cycle();
    assert_eq!((w.version("hexyl").as_str(), w.pending()), ("1.0-1", vec![]));
}

#[test]
fn security_and_unusual_changes_are_named() {
    let w = World::new("named");
    w.add(&["hexyl"]);
    w.upstream_text(|t| t.replace("https://github.com/sharkdp", "https://evil.example/sharkdp").replace("arch=", "validpgpkeys=('ABCD')\ninstall=hexyl.install\narch="));
    w.official("hexyl/hexyl.install", "post_install() { :; }\n");
    w.commit("hexyl: moved\u{1b}[2K\n\nSecurity: yes");
    w.cycle();
    let t = w.state().pkgs["hexyl"].followed.clone().unwrap();
    assert!(t.security);
    assert_eq!(t.unusual, ["sources now come from https://evil.example (before: https://github.com)", "validpgpkeys: ABCD added", "adds an install script, which runs as root on every machine: hexyl.install"]);
    let log = w.log();
    assert!(log.contains("Look at this: sources now come from https://evil.example") && log.contains("Security: yes") && !log.contains('\u{1b}'), "{log}");
}

#[test]
fn a_rewritten_history_stops_it() {
    let w = World::new("rewritten");
    w.add(&["hexyl"]);
    w.upstream_text(|t| t.replace("--release\n", "--release --locked\n"));
    w.commit("hexyl: --locked");
    w.cycle();
    let (before, origin) = (w.whole(), w.origin("hexyl"));
    w.git(&["reset", "-q", "--hard", "HEAD~1"]);
    w.upstream_text(|t| t.replace("--release\n", "--release --evil\n"));
    let head = w.commit("hexyl: something else");
    w.cycle();
    w.cycle();
    assert_eq!((w.whole(), w.origin("hexyl")), (before, origin));
    let seen = w.state().official.unwrap();
    assert!(official::trouble(&seen).unwrap().starts_with("its history was rewritten: "));
    assert!(official::current(&w.cfg, &w.state()).is_err());
    // Going on is a person's word, about this very head.
    let mut s = w.state();
    assert!(official::accept_history(&w.cfg, &mut s, "1234567").is_err());
    official::accept_history(&w.cfg, &mut s, &head[..12]).unwrap();
    w.cycle();
    // The old commit is still what the merge starts from.
    let text = w.read("hexyl/package.build");
    assert!(text.contains("--evil") && !text.contains("--locked") && text.contains("pkgrel=3"), "{text}");
}

/// A signing key of its own in `home`; its public part in `file`.
fn signing_key(home: &Path, file: &Path) {
    std::fs::create_dir_all(home).unwrap();
    std::fs::set_permissions(home, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let gpg = || {
        let mut c = Command::new("gpg");
        c.args(["--batch", "--quiet", "--pinentry-mode", "loopback", "--passphrase", "", "--homedir"]).arg(home);
        c
    };
    util::output(gpg().args(["--quick-gen-key", "tree", "ed25519", "sign", "never"])).unwrap();
    std::fs::write(file, util::output(gpg().args(["--armor", "--export"])).unwrap()).unwrap();
}

impl World {
    fn sign(&self, home: &Path, message: &str) -> String {
        self.git(&["add", "-A"]);
        util::output(treegit::git(&self.dir.join("official")).env("GNUPGHOME", home).args(["-c", "gpg.format=openpgp", "-c", "gpg.program=gpg", "commit", "-q", "--allow-empty", "-Stree", "-m", message])).unwrap();
        self.git(&["rev-parse", "HEAD"])
    }
}

#[test]
fn with_a_key_only_what_it_signed_is_taken() {
    let mut w = World::new("key");
    let (home, other) = (w.dir.join("g"), w.dir.join("h"));
    signing_key(&home, &w.dir.join("key.asc"));
    signing_key(&other, &w.dir.join("other.asc"));
    w.add(&["hexyl"]);
    w.cfg.tree_key = w.dir.join("key.asc");
    w.upstream_text(|t| t.replace("--release\n", "--release --unsigned\n"));
    w.commit("hexyl: nobody signed this");
    let before = w.whole();
    w.cycle();
    assert_eq!(w.whole(), before);
    assert!(official::trouble(&w.state().official.unwrap()).unwrap().starts_with("none of its last 2 commits is signed with tree_key"));
    // Signed by someone else is as good as not signed.
    w.sign(&other, "wrong key");
    w.cycle();
    assert_eq!(w.whole(), before);
    // A signed commit vouches for what is before it, not for what follows.
    w.upstream_text(|t| t.replace("--unsigned", "--signed"));
    let good = w.sign(&home, "hexyl: signed");
    w.upstream_text(|t| t.replace("--signed", "--later"));
    w.commit("hexyl: not signed again");
    w.cycle();
    assert!(w.read("hexyl/package.build").contains("--signed"));
    let seen = w.state().official.unwrap();
    assert_eq!((seen.commit.as_str(), w.origin("hexyl")), (good.as_str(), good.clone()));
    assert!(seen.problem.unwrap().starts_with("its newest 1 commit (up to "));
    // Another key trusts none of it, and what was taken stays.
    w.cfg.tree_key = w.dir.join("nothing.asc");
    let before = w.whole();
    let _l = Lock::acquire(&w.cfg).unwrap();
    assert!(follow::cycle(&w.cfg, &mut w.state()).is_err());
    drop(_l);
    assert_eq!(w.whole(), before);
    for h in [home, other] {
        let _ = Command::new("gpgconf").arg("--homedir").arg(h).args(["--kill", "all"]).output();
    }
}

#[test]
fn files_that_would_leave_the_package_are_refused() {
    let w = World::new("paths");
    w.add(&["hexyl", "other"]);
    let up = w.dir.join("official/hexyl");
    std::os::unix::fs::symlink("/etc/passwd", up.join("link.patch")).unwrap();
    w.official("other/package.build", &hexyl().replace("hexyl", "other").replace("--release", "--release --locked"));
    w.commit("A symlink");
    let before = w.read("hexyl/package.build");
    w.cycle();
    let waits = w.state().pkgs["hexyl"].official.clone().unwrap();
    assert_eq!((waits.why, waits.text.as_str()), (Why::Refused, "\"link.patch\" is a symlink"));
    assert!(w.read("other/package.build").contains("--locked"), "one bad package doesn't stop the others");
    std::fs::remove_file(up.join("link.patch")).unwrap();
    // A submodule, a name for a shell to trip over, a package that says it's another, a big one.
    let refused = |what: &str| {
        w.commit("bad");
        w.cycle();
        let waits = w.state().pkgs["hexyl"].official.clone().unwrap();
        assert!(waits.why == Why::Refused && waits.text.contains(what), "{what}: {}", waits.text);
        assert_eq!(w.read("hexyl/package.build"), before);
    };
    w.git(&["add", "-A"]);
    w.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{},hexyl/sub", "1".repeat(40))]);
    w.git(&["commit", "-q", "-m", "a submodule"]);
    w.cycle();
    assert!(w.state().pkgs["hexyl"].official.as_ref().unwrap().text.contains("is a submodule"));
    w.git(&["rm", "-q", "--cached", "hexyl/sub"]);
    w.official("hexyl/$(id)", "x\n");
    refused("a name buildbot doesn't take");
    std::fs::remove_file(up.join("$(id)")).unwrap();
    w.official("hexyl/package.build", &hexyl().replace("pkgname=hexyl", "pkgname=other"));
    refused("builds \"other\"");
    w.official("hexyl/package.build", &hexyl());
    std::fs::write(up.join("big.patch"), vec![b'x'; 9 << 20]).unwrap();
    refused("too big");
}

#[test]
fn a_path_with_dots_never_gets_past_the_fetch() {
    let w = World::new("dots");
    w.add(&["hexyl"]);
    // git itself won't write such a tree: made by hand.
    let blob = w.git(&["hash-object", "-w", "hexyl/fix.patch"]);
    let make = |entries: Vec<(&str, &str, &str)>| {
        let raw: Vec<u8> = entries.iter().flat_map(|(mode, name, hash)| [format!("{mode} {name}\0").into_bytes(), (0..20).map(|i| u8::from_str_radix(&hash[2 * i..2 * i + 2], 16).unwrap()).collect()].concat()).collect();
        let f = w.dir.join("tree.raw");
        std::fs::write(&f, raw).unwrap();
        w.git(&["hash-object", "-t", "tree", "-w", "--literally", f.to_str().unwrap()])
    };
    let up = make(vec![("100644", "evil", &blob)]);
    let pkg = make(vec![("40000", "..", &up), ("100644", "package.build", &blob)]);
    let root = make(vec![("40000", "hexyl", &pkg)]);
    let c = w.git(&["commit-tree", &root, "-p", "HEAD", "-m", "dots"]);
    w.git(&["update-ref", "refs/heads/main", &c]);
    let before = w.whole();
    let _l = Lock::acquire(&w.cfg).unwrap();
    let e = follow::cycle(&w.cfg, &mut w.state()).unwrap_err().to_string();
    drop(_l);
    assert!(e.contains("hasDotdot"), "{e}");
    assert_eq!(w.whole(), before);
    assert_eq!(w.state().official.unwrap().failing.unwrap().checks, 1);
    // And were it in the copy already, it would be refused there.
    assert!(!crate::hub::path_ok("../evil") && !crate::hub::path_ok("a/../../evil"));
}

#[test]
fn a_symlink_here_is_never_written_through() {
    let w = World::new("link");
    w.add(&["hexyl"]);
    let outside = w.dir.join("outside");
    std::fs::write(&outside, "precious\n").unwrap();
    std::fs::remove_file(w.pkg("hexyl").join("fix.patch")).unwrap();
    std::os::unix::fs::symlink(&outside, w.pkg("hexyl").join("fix.patch")).unwrap();
    w.official("hexyl/fix.patch", "overwritten\n");
    w.commit("hexyl: a fix");
    w.cycle();
    assert_eq!((std::fs::read_to_string(&outside).unwrap().as_str(), w.why("hexyl")), ("precious\n", Some(Why::Conflict)));
}

#[test]
fn a_package_that_is_gone_there_stays_here() {
    let w = World::new("gone");
    w.add(&["hexyl", "other"]);
    w.git(&["mv", "hexyl", "hexyl2"]);
    w.git(&["rm", "-q", "-r", "other"]);
    w.commit("Rename one, drop one");
    let before = w.whole();
    w.cycle();
    w.cycle();
    assert_eq!(w.whole(), before);
    let text = |b: &str| w.state().pkgs[b].official.clone().unwrap();
    assert!(text("hexyl").why == Why::Removed && text("hexyl").text.starts_with("the official tree calls it hexyl2 now"));
    assert!(text("other").why == Why::Removed && text("other").text.starts_with("the official tree dropped it"));
}

#[test]
fn what_doesnt_follow_isnt_touched() {
    let w = World::new("off");
    w.add(&["hexyl", "other"]);
    let mut s = Settings::read(&w.pkg("hexyl")).unwrap();
    s.follow = Some(false);
    s.write(&w.pkg("hexyl")).unwrap();
    // Without an origin, though the official tree has one of that name.
    Settings::new().write(&w.pkg("other")).unwrap();
    for p in ["hexyl", "other"] {
        w.official(&format!("{p}/package.build"), &hexyl().replace("hexyl", p).replace("--release", "--release --locked"));
    }
    w.commit("Both");
    let before = w.whole();
    w.cycle();
    assert_eq!((w.whole(), w.why("hexyl"), w.why("other")), (before.clone(), None, None));
    // A hub's submission follows its own repository.
    Settings { hub: Some("https://hub.example/submissions/other".into()), origin: Some(w.cfg.tree_upstream.clone()), ..Settings::new() }.write(&w.pkg("other")).unwrap();
    let before = w.whole();
    w.cycle();
    assert_eq!(w.whole(), before);
    assert!(follow::follow(&w.cfg, "other", Do::Take).unwrap_err().to_string().contains("comes from a hub"));
}

#[test]
fn without_tree_upstream_nothing_is_even_looked_at() {
    let mut w = World::new("none");
    w.add(&["hexyl"]);
    std::fs::remove_dir_all(w.cfg.data_dir.join("official")).unwrap();
    w.cfg.tree_upstream = String::new();
    w.upstream_text(|t| t.replace("--release\n", "--release --locked\n"));
    w.commit("hexyl: --locked");
    let mut s = State::default();
    let (before, state) = (w.whole(), std::fs::read_to_string(w.cfg.state_file()).unwrap());
    follow::cycle(&w.cfg, &mut s).unwrap();
    assert_eq!((w.whole(), std::fs::read_to_string(w.cfg.state_file()).unwrap()), (before, state));
    assert!(!w.cfg.data_dir.join("official").exists() && s.official.is_none());
}

#[test]
fn an_origin_can_be_recorded_later() {
    let w = World::new("adopt");
    w.add(&["hexyl"]);
    w.bump("hexyl", "1.1");
    let first = w.origin("hexyl");
    w.upstream_text(|t| t.replace("--release\n", "--release --locked\n"));
    let second = w.commit("hexyl: --locked");
    Settings::new().write(&w.pkg("hexyl")).unwrap();
    w.cycle();
    assert!(follow::follow(&w.cfg, "hexyl", Do::Look { yes: false }).is_err(), "nobody to ask");
    assert_eq!(w.origin("hexyl"), "");
    // Bumped but never edited: the commit it is of is found again.
    follow::follow(&w.cfg, "hexyl", Do::Look { yes: true }).unwrap();
    assert_eq!(w.origin("hexyl"), first);
    w.cycle();
    assert!(w.read("hexyl/package.build").contains("--locked"));
    // An edited one starts at the newest, and keeps its edits.
    w.edit("hexyl/package.build", "'A hex viewer'", "'My hex viewer'");
    Settings::new().write(&w.pkg("hexyl")).unwrap();
    follow::follow(&w.cfg, "hexyl", Do::Look { yes: true }).unwrap();
    assert_eq!(w.origin("hexyl"), second);
    w.cycle();
    assert!(w.read("hexyl/package.build").contains("'My hex viewer'"));
}

#[test]
fn a_directory_from_a_clone_follows_too() {
    let w = World::new("clone");
    w.add(&["other"]);
    let _l = Lock::acquire(&w.cfg).unwrap();
    ops::put(&w.cfg, &w.dir.join("official/hexyl"), None).unwrap();
    let s = Settings::read(&w.pkg("hexyl")).unwrap();
    assert_eq!((s.origin.as_deref(), s.origin_commit), (Some(w.cfg.tree_upstream.as_str()), w.git(&["rev-parse", "HEAD"])));
    // An edited one put over it keeps its origin, and is an edit.
    let mine = w.dir.join("hexyl");
    util::copy_dir(&w.pkg("hexyl"), &mine).unwrap();
    std::fs::write(mine.join("package.build"), hexyl().replace("A hex", "My hex")).unwrap();
    Settings::new().write(&mine).unwrap();
    ops::put(&w.cfg, &mine, None).unwrap();
    assert!(Settings::read(&w.pkg("hexyl")).unwrap().origin.is_some());
}

#[test]
fn adding_brings_what_it_needs() {
    let w = World::new("deps");
    w.official("hexyl/package.build", &hexyl().replace("depends=('glibc')", "depends=('glibc' 'other')"));
    w.commit("hexyl needs other");
    let _l = Lock::acquire(&w.cfg).unwrap();
    follow::add(&w.cfg, &mut w.state(), &["hexyl".into()], false).unwrap();
    assert_eq!(Tree::load(&w.cfg).unwrap().pkgs.keys().collect::<Vec<_>>(), ["hexyl", "other"]);
    assert!(follow::add(&w.cfg, &mut w.state(), &["nosuch".into()], false).is_err());
}

#[test]
fn a_library_it_needs_by_name_brings_its_package() {
    let mut w = World::new("libdeps");
    w.official("hexyl/package.build", &hexyl().replace("depends=('glibc')", "depends=('glibc' 'libother.so')"));
    w.official("index.toml", "[[package]]\nname = 'other'\nlibs = ['libother.so']\n");
    w.commit("hexyl needs libother.so");
    // More than add_ask_over, and no terminal to ask on: nothing goes in.
    w.cfg.add_ask_over = 1;
    let _l = Lock::acquire(&w.cfg).unwrap();
    let e = follow::add(&w.cfg, &mut w.state(), &["hexyl".into()], false).unwrap_err().to_string();
    assert!(e.contains("add_ask_over"), "{e}");
    assert!(Tree::load(&w.cfg).unwrap().pkgs.is_empty());
    follow::add(&w.cfg, &mut w.state(), &["hexyl".into()], true).unwrap();
    assert_eq!(Tree::load(&w.cfg).unwrap().pkgs.keys().collect::<Vec<_>>(), ["hexyl", "other"]);
}

#[test]
fn a_bundle_brings_its_packages() {
    let w = World::new("bundle");
    let _l = Lock::acquire(&w.cfg).unwrap();
    let add = |n: &str| follow::add(&w.cfg, &mut w.state(), &[n.to_string()], false);
    let e = add("@viewers").unwrap_err().to_string();
    assert!(e.contains("no bundle @viewers") && !e.contains("it has"), "{e}");
    // hexyl-extra is one of the packages other's build file makes.
    w.official("index.toml", "[[package]]\nname = 'other'\nmakes = ['hexyl-extra']\n");
    w.official("bundles.toml", "[[bundle]]\nname = 'viewers'\ndescription = 'Look at files'\npackages = ['hexyl', 'hexyl-extra', 'other', 'not-there']\n");
    w.commit("A bundle");
    let e = add("@").unwrap_err().to_string();
    assert!(e.contains("@viewers") && e.contains("Look at files"), "{e}");
    add("@viewers").unwrap();
    assert_eq!(Tree::load(&w.cfg).unwrap().pkgs.keys().collect::<Vec<_>>(), ["hexyl", "other"]);
    w.official("bundles.toml", "[[bundle]]\nname = 'bad'\npackages = ['../x']\n");
    w.commit("Not a name");
    assert!(add("@bad").is_err());
}

#[test]
fn a_change_that_doesnt_build_comes_out_again() {
    let w = World::new("fails");
    w.add(&["hexyl"]);
    w.edit("hexyl/package.build", "'A hex viewer'", "'My hex viewer'");
    let (before, origin) = (w.read("hexyl/package.build"), w.origin("hexyl"));
    w.upstream_text(|t| t.replace("--release\n", "--release --broken\n"));
    w.commit("hexyl: oops");
    w.cycle();
    assert_eq!(w.version("hexyl"), "1.0-2");
    // A setting changed meanwhile isn't lost.
    let mut s = Settings::read(&w.pkg("hexyl")).unwrap();
    s.jobs = Some(4);
    s.write(&w.pkg("hexyl")).unwrap();
    // The network's fault: it stays, and is tried again.
    w.fail("hexyl", true);
    assert_eq!(w.version("hexyl"), "1.0-2");
    w.fail("hexyl", false);
    assert_eq!((w.read("hexyl/package.build"), w.origin("hexyl")), (before.clone(), origin));
    assert_eq!(Settings::read(&w.pkg("hexyl")).unwrap().jobs, Some(4));
    let st = w.state().pkgs["hexyl"].clone();
    assert!(st.build_failed.is_none() && st.official.as_ref().unwrap().text.starts_with("1.0-2 doesn't build: build(): error: no"), "{st:?}");
    assert_eq!((w.why("hexyl"), w.pending()), (Some(Why::Failed), vec![]));
    assert!(w.log().contains("doesn't build, rolled back"));
    // Not again until something changes; `buildbot retry` is something.
    w.cycle();
    assert_eq!(w.version("hexyl"), "1.0-1");
    follow::again(&w.cfg, &mut w.state(), &["hexyl".into()]).unwrap();
    assert_eq!(w.version("hexyl"), "1.0-2");
    w.fail("hexyl", false);
    w.upstream_text(|t| t.replace("--broken", "--mended"));
    w.commit("hexyl: mend it");
    w.cycle();
    assert!(w.read("hexyl/package.build").contains("--mended") && w.read("hexyl/package.build").contains("My hex"));
}

#[test]
fn a_release_that_doesnt_build_goes_back_to_the_old_one() {
    let w = World::new("release");
    w.add(&["hexyl"]);
    w.upstream_text(|t| t.replace("pkgver=1.0", "pkgver=1.1").replace("sum-of-1.0", "sum-of-1.1"));
    w.commit("hexyl 1.1");
    w.cycle();
    assert_eq!(follow::raised(&w.cfg, "hexyl"), Some(("1.0".into(), "1.1".into())));
    // Two changes before anything was built: the way back is the first.
    w.upstream_text(|t| t.replace("--release\n", "--release --locked\n"));
    w.commit("hexyl: --locked");
    w.cycle();
    assert_eq!(w.version("hexyl"), "1.1-2");
    w.fail("hexyl", false);
    assert_eq!(w.read("hexyl/package.build"), hexyl());
    // buildbot doesn't try the same release by itself right away.
    let f = w.state().pkgs["hexyl"].bump_failed.clone().unwrap();
    assert_eq!((f.version.as_str(), f.pkgbuild), ("1.1", util::pkgbuild_id(&w.pkg("hexyl"))));
}

#[test]
fn an_edit_after_the_change_is_never_rolled_back() {
    let w = World::new("later");
    w.add(&["hexyl"]);
    w.upstream_text(|t| t.replace("--release\n", "--release --broken\n"));
    w.commit("hexyl: oops");
    w.cycle();
    w.edit("hexyl/package.build", "--broken", "--by-hand");
    w.fail("hexyl", false);
    assert!(w.read("hexyl/package.build").contains("--by-hand"));
    assert!(w.state().pkgs["hexyl"].build_failed.is_some());
}

#[test]
fn killed_anywhere_it_goes_on_from_a_whole_package() {
    let w = World::new("killed");
    w.add(&["hexyl"]);
    let old = w.dir.join("old");
    util::copy_dir(&w.pkg("hexyl"), &old).unwrap();
    w.upstream_text(|t| t.replace("--release\n", "--release --locked\n"));
    w.commit("hexyl: --locked");
    w.cycle();
    let followed = w.cfg.data_dir.join("followed/hexyl");
    assert!(followed.join("before.json").is_file());
    // Right before the change went into the tree: taken again.
    util::remove_dir(&w.pkg("hexyl")).unwrap();
    util::copy_dir(&old, &w.pkg("hexyl")).unwrap();
    {
        let _l = Lock::acquire(&w.cfg).unwrap();
        follow::settle(&w.cfg, &mut w.state()).unwrap();
    }
    assert!(!followed.exists());
    w.cycle();
    assert_eq!(w.version("hexyl"), "1.0-2");
    // In the middle of it: the package's directory is half there.
    util::copy_dir(&old, &w.cfg.work().join("backup-hexyl")).unwrap();
    std::fs::remove_file(w.pkg("hexyl").join("package.build")).unwrap();
    w.cycle();
    assert_eq!(w.version("hexyl"), "1.0-2");
    // Between the change and its build, or its failure and the way back.
    let mut s = w.state();
    s.pkg("hexyl").build_failed = Some(crate::state::Failure { version: "1.0-2".into(), at: util::now(), ..Default::default() });
    s.save(&w.cfg).unwrap();
    w.cycle();
    assert_eq!((w.version("hexyl").as_str(), w.why("hexyl")), ("1.0-1", Some(Why::Failed)));
}

#[test]
fn policies_hold() {
    let w = World::new("policy");
    w.add(&["hexyl", "other"]);
    let set = |b: &str, policy: &str| {
        let mut s = Settings::read(&w.pkg(b)).unwrap();
        s.policy = policy.into();
        s.write(&w.pkg(b)).unwrap();
    };
    set("hexyl", "manual");
    set("other", "hold-majors");
    w.official("hexyl/package.build", &hexyl().replace("--release", "--release --locked"));
    w.official("other/package.build", &hexyl().replace("hexyl", "other").replace("pkgver=1.0", "pkgver=2.0").replace("sum-of-1.0", "sum-of-2.0"));
    w.commit("Both");
    w.cycle();
    assert_eq!((w.why("hexyl"), w.why("other"), w.pending()), (Some(Why::Policy), Some(Why::Policy), vec![]));
    follow::follow(&w.cfg, "hexyl", Do::Take).unwrap();
    assert_eq!((w.why("hexyl"), w.version("hexyl").as_str()), (None, "1.0-2"));
    // A fix without a new version isn't a major release.
    w.official("other/package.build", &hexyl().replace("hexyl", "other").replace("--release", "--release --locked"));
    w.commit("other: back to 1.0, with a fix");
    w.cycle();
    assert_eq!((w.why("other"), w.version("other").as_str()), (None, "1.0-2"));
}

#[test]
fn one_release_of_several_packages_is_staged_together() {
    let w = World::new("group");
    w.official("other/package.build", &hexyl().replace("hexyl", "other").replace("depends=('glibc')", "depends=('glibc' 'hexyl')"));
    w.commit("other needs hexyl");
    w.add(&["hexyl", "other"]);
    for p in ["hexyl", "other"] {
        let f = w.dir.join("official").join(p).join("package.build");
        let t = std::fs::read_to_string(&f).unwrap();
        std::fs::write(f, t.replace("pkgver=1.0", "pkgver=1.1").replace("sum-of-1.0", "sum-of-1.1")).unwrap();
    }
    w.commit("1.1");
    w.cycle();
    let tree = Tree::load(&w.cfg).unwrap();
    assert_eq!(follow::released_together(&w.cfg, &tree, "other", "1.1").into_keys().collect::<Vec<_>>(), ["hexyl", "other"]);
    // The set failed in staging: every one of them goes back.
    let mut s = w.state();
    for b in ["hexyl", "other"] {
        s.pkg(b).held_major = Some(crate::state::Held { upstream: "1.1".into(), at: util::now(), reason: "1 of 2 failed".into(), ..Default::default() });
    }
    follow::settle(&w.cfg, &mut s).unwrap();
    assert_eq!((w.version("hexyl").as_str(), w.version("other").as_str()), ("1.0-1", "1.0-1"));
    assert!(s.pkgs["hexyl"].held_major.is_none());
    assert_eq!(follow::kind("1.0", "2.0", false), crate::releases::Kind::Major);
}

#[test]
fn a_mirror_that_is_lost_is_fetched_again() {
    let w = World::new("lost");
    w.add(&["hexyl"]);
    std::fs::remove_dir_all(w.cfg.data_dir.join("official")).unwrap();
    w.upstream_text(|t| t.replace("--release\n", "--release --locked\n"));
    w.commit("hexyl: --locked");
    w.cycle();
    assert!(w.read("hexyl/package.build").contains("--locked"));
    assert!(Repo::of(&w.cfg).has(&w.origin("hexyl")));
}

#[test]
fn packages_that_need_each_other_are_added_together() {
    let w = World::new("loop");
    w.official("hexyl/package.build", &hexyl().replace("('cargo')", "('other')"));
    w.official("other/package.build", &hexyl().replace("hexyl", "other").replace("('cargo')", "('hexyl')"));
    w.commit("They need each other");
    let _l = Lock::acquire(&w.cfg).unwrap();
    follow::add(&w.cfg, &mut w.state(), &["hexyl".to_string()], false).unwrap();
    let tree = Tree::load(&w.cfg).unwrap();
    assert_eq!(tree.pkgs.keys().collect::<Vec<_>>(), ["hexyl", "other"]);
    let plan = crate::loops::plan(&w.cfg, &w.state(), &tree, ops::pending(&w.cfg, &w.state(), &tree, false), false);
    assert_eq!((plan.order.len(), plan.loops.len()), (0, 1));
    // One the tree can't take changes nothing in it.
    w.official("third/package.build", &hexyl().replace("hexyl", "third").replace("('cargo')", "('fourth')"));
    w.official("fourth/package.build", "exit 1\n");
    w.commit("One that can't be read");
    assert!(follow::add(&w.cfg, &mut w.state(), &["third".to_string()], false).is_err());
    assert!(!w.pkg("third").exists());
}
