//! The things buildbot does to the tree and repo: put, drop, build+publish,
//! bump (with rollback), staging for big releases, toolchain rebuilds and
//! the Rust target fix. The CLI and the daemon both call these.

use crate::build::{self, Chroot};
use crate::config::Config;
use crate::loops;
use crate::releases::{self, Kind};
use crate::settings::Settings;
use crate::repo;
use crate::srcinfo;
use crate::state::{Failure, Held, State};
use crate::tree::{Pkg, Tree};
use crate::util;
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

// ---------------------------------------------------------------------------
// add / drop
// ---------------------------------------------------------------------------

/// Put a package directory into the tree as tree/<pkgbase>/, replacing
/// what was there. The package keeps its SETTINGS and release-check.toml unless
/// the directory brings its own. Returns the pkgbase. With `name`, a build
/// file that turns out to be for another package is refused: it would
/// replace that one in the tree.
pub fn put(cfg: &Config, dir: &Path, name: Option<&str>) -> Result<String> {
    if !util::build_file(dir).is_file() {
        bail!("{} has no {}", dir.display(), util::BUILD_FILE);
    }
    let tmp = cfg.work().join(format!("put-{}", std::process::id()));
    util::remove_dir(&tmp)?;
    util::run(Command::new("cp").arg("-a").arg(dir).arg(&tmp))?;
    place(cfg, &tmp, name)
}

/// `put` for a directory sent as a tar (what a client's `buildbot add` sends).
pub fn receive(cfg: &Config, tar: impl std::io::Read) -> Result<String> {
    let tmp = cfg.work().join(format!("put-{}", std::process::id()));
    util::remove_dir(&tmp)?;
    std::fs::create_dir_all(&tmp)?;
    let mut child = Command::new("bsdtar")
        .arg("-xf")
        .arg("-")
        .arg("-C")
        .arg(&tmp)
        .args(["--no-same-owner", "--no-same-permissions"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .context("could not run bsdtar")?;
    let mut tar = tar;
    std::io::copy(&mut tar, child.stdin.as_mut().unwrap())?;
    std::mem::drop(child.stdin.take());
    if !child.wait()?.success() {
        util::remove_dir(&tmp)?;
        bail!("could not unpack what was sent");
    }
    if !util::build_file(&tmp).is_file() {
        util::remove_dir(&tmp)?;
        bail!("what was sent has no {}", util::BUILD_FILE);
    }
    place(cfg, &tmp, None)
}

/// Move a staged copy (in work/) into the tree.
fn place(cfg: &Config, tmp: &Path, name: Option<&str>) -> Result<String> {
    for junk in ["src", "pkg", ".SRCINFO", srcinfo::HOST_FILE, srcinfo::FIRST_FILE] {
        let p = tmp.join(junk);
        if p.is_dir() {
            util::remove_dir(&p)?;
        } else {
            let _ = std::fs::remove_file(&p);
        }
    }
    if util::am_root() {
        util::run(Command::new("chown").args(["-R", &cfg.build_user]).arg(tmp))?;
    }
    let info = match srcinfo::generate(cfg, tmp) {
        Ok(i) => i,
        Err(e) => {
            util::remove_dir(tmp)?;
            return Err(e);
        }
    };
    if name.is_some_and(|n| n != info.pkgbase) {
        util::remove_dir(tmp)?;
        bail!("{} says it builds {}, not {}: not added", util::BUILD_FILE, info.pkgbase, name.unwrap());
    }
    let dest = cfg.tree().join(&info.pkgbase);
    let existed = dest.exists();
    for keep in [crate::settings::FILE, releases::FILE] {
        if existed && !tmp.join(keep).exists() && dest.join(keep).exists() {
            std::fs::copy(dest.join(keep), tmp.join(keep))?;
        }
    }
    if !tmp.join(releases::FILE).exists() && releases::generate_config(tmp, &info.pkgbase, &info.sources)? {
        let mut s = Settings::read(tmp)?;
        s.release_check_generated = true;
        s.write(tmp)?;
        println!("  note: generated {} from the source URL; review it", releases::FILE);
    }
    if !tmp.join(crate::settings::FILE).exists() {
        Settings::new().write(tmp)?;
    }
    // Where it came from isn't lost to a SETTINGS file that doesn't say.
    let before = Settings::read(&dest)?;
    let mut s = Settings::read(tmp)?;
    if s.origin.is_none() && s.hub.is_none() && before.origin.is_some() {
        (s.origin, s.origin_commit) = (before.origin, before.origin_commit);
        s.write(tmp)?;
    }
    std::fs::create_dir_all(cfg.tree())?;
    util::remove_dir(&dest)?;
    util::run(Command::new("mv").arg(tmp).arg(&dest))?;
    own(&dest)?;
    crate::treegit::note(format!("{}: {} {}", info.pkgbase, if existed { "replaced, now" } else { "added at" }, info.full_version()));
    if let Err(e) = crate::follow::recognise(cfg, &info.pkgbase) {
        println!("  official tree: {e:#}");
    }
    Ok(info.pkgbase)
}

/// Remove a package from the tree and the repo's index.toml.
pub fn drop(cfg: &Config, state: &mut State, pkg: &str) -> Result<()> {
    let tree = Tree::load(cfg)?;
    let p = tree.get(pkg).with_context(|| format!("'{pkg}' is not in the tree"))?;
    let dependents: Vec<String> = tree.runtime_dependents(&p.base).into_iter().collect();
    if !dependents.is_empty() {
        println!("warning: still needed by {}", dependents.join(", "));
    }
    repo::remove(cfg, &p.info.pkgnames)?;
    util::remove_dir(&p.dir)?;
    state.pkgs.remove(&p.base);
    println!("dropped {} (remove it on clients too if you no longer want it)", p.base);
    Ok(())
}

// ---------------------------------------------------------------------------
// build + publish
// ---------------------------------------------------------------------------

/// Undo whatever an interrupted buildbot (crash, kill, reboot) left behind:
/// half-edited tree packages are restored from their backups, and a staging
/// run that never finished is thrown away. Nothing from either was published.
/// Call with the lock held.
pub fn recover(cfg: &Config) -> Result<()> {
    let Ok(rd) = std::fs::read_dir(cfg.work()) else { return Ok(()) };
    for e in rd.filter_map(|e| e.ok()) {
        let name = e.file_name().to_string_lossy().to_string();
        let Some(base) = name.strip_prefix("backup-") else { continue };
        let b = Backup { dir: cfg.tree().join(base), saved: e.path() };
        println!("recovering {base}: restoring the tree copy from before an interrupted bump/staging");
        b.restore()?;
    }
    if cfg.staging().exists() {
        println!("removing an unfinished staging run");
        util::remove_dir(&cfg.staging())?;
    }
    // No buildbot holds the lock: no build is running for anyone.
    let n = build::kill_leftovers(cfg);
    if n > 0 {
        println!("stopped {n} build{} no buildbot was running any more", if n == 1 { "" } else { "s" });
    }
    build::clear_building(cfg);
    build::release_ram(cfg);
    let _ = std::fs::remove_file(build::stop_file(cfg));
    sweep(cfg);
    Ok(())
}

/// `buildbot stop`: stop the build that's running (its package isn't marked
/// failed, and the rest of that run stops too), then clean up after builds
/// cut off before: leftover build processes, the "building" line, stale locks.
pub fn stop(cfg: &Config) -> Result<()> {
    let holder = std::fs::read_to_string(cfg.lock_file()).ok().map(|p| p.trim().to_string()).filter(|p| !p.is_empty() && Path::new(&format!("/proc/{p}")).exists());
    let running = build::building(cfg);
    if holder.is_some() && !running.is_empty() {
        let file = build::stop_file(cfg);
        std::fs::write(&file, util::now().to_string())?;
        let what: Vec<String> = running.iter().map(|(b, v, _)| format!("{b} {v}")).collect();
        println!("stopping {}", what.join(", "));
        // Builds look every second, then have 30 seconds to end.
        for _ in 0..45 {
            if build::building(cfg).is_empty() {
                let _ = std::fs::remove_file(&file);
                println!("stopped {}: not marked failed, they build again with what's pending (`buildbot drop <pkg>` keeps one from building)", what.join(", "));
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        let _ = std::fs::remove_file(&file);
        let left: Vec<String> = build::building(cfg).into_iter().map(|(b, ..)| b).collect();
        bail!("{} didn't stop within 45 seconds; `buildbot status` shows what buildbot is doing", left.join(", "));
    }
    if crate::jobs::stop(cfg)? {
        // Taking the lock puts back what it was changing (see `recover`).
        let _lock = crate::state::Lock::acquire(cfg)?;
        println!("stopped the running command");
        return Ok(());
    }
    match crate::state::Lock::acquire(cfg) {
        // Taking the lock cleaned up whatever was left (see `recover`).
        Ok(_lock) => println!("nothing is building"),
        Err(e) if e.to_string().contains("busy") => println!("nothing is building (buildbot is busy with something else: `buildbot status`)"),
        Err(e) => return Err(e),
    }
    Ok(())
}

/// `buildbot cancel`: see its help.
pub fn cancel(cfg: &Config, names: &[String]) -> Result<()> {
    let tree = Tree::load(cfg)?;
    let state = State::load(cfg)?;
    let mut pkgs = vec![];
    for n in names {
        pkgs.push(tree.get(n).with_context(|| format!("'{n}' is not in the tree"))?);
    }
    let mut given: Vec<String> = names.to_vec();
    given.extend(pkgs.iter().map(|p| p.base.clone()));
    for c in crate::queue::strip(cfg, &given)? {
        println!("taken out of the queue: buildbot {c}");
    }
    let installed: BTreeSet<String> = crate::track::load_all(cfg).into_iter().flat_map(|r| r.installed.into_iter().chain(r.apps)).collect();
    for p in pkgs {
        let ver = p.info.full_version();
        if state.pkgs.get(&p.base).and_then(|s| s.built.as_deref()) == Some(ver.as_str()) {
            println!("{} {ver} is published already: nothing to call off", p.base);
            continue;
        }
        crate::cancel::add(cfg, &p.base, &ver)?;
        if build::building(cfg).iter().any(|(b, ..)| b == &p.base) {
            println!("stopping the build of {} {ver}", p.base);
            // Builds look every second, then have 30 seconds to end.
            let gone = (0..45).any(|_| {
                std::thread::sleep(std::time::Duration::from_secs(1));
                !build::building(cfg).iter().any(|(b, ..)| b == &p.base)
            });
            if !gone {
                bail!("{} didn't stop within 45 seconds; `buildbot status` shows what buildbot is doing", p.base);
            }
        }
        if p.settings.keep && !p.info.pkgnames.iter().any(|n| installed.contains(n)) {
            let mut o = p.settings.clone();
            o.keep = false;
            o.write(&p.dir)?;
            println!("{} {ver} cancelled; no client has it, so the next cycle drops it from the tree with what only it needed", p.base);
        } else {
            println!("{} {ver} cancelled: it builds again at a newer version, or with `buildbot build {}`", p.base, p.base);
        }
    }
    Ok(())
}

/// `buildbot progress`: one line, or one JSON object, per name.
pub fn progress(cfg: &Config, names: &[String], json: bool) -> Result<()> {
    let tree = Tree::load(cfg)?;
    let state = State::load(cfg)?;
    let building = build::building(cfg);
    let waiting = crate::queue::list(cfg);
    let order = pending(cfg, &state, &tree, false);
    let mut all = vec![];
    for n in names {
        let Some(p) = tree.get(n) else {
            all.push(serde_json::json!({ "name": n, "state": "gone", "line": "not on the build server" }));
            if !json {
                println!("{n}: not on the build server");
            }
            continue;
        };
        let ver = p.info.full_version();
        let st = state.pkgs.get(&p.base);
        let failed = st.and_then(|s| s.build_failed.as_ref()).filter(|f| f.version == ver && f.blocks());
        let queued = waiting.iter().position(|c| {
            let mut w = c.split_whitespace().filter(|a| !a.starts_with('-'));
            matches!(w.next(), Some("build" | "retry")) && w.any(|a| a == n || a == p.base)
        });
        let (what, line) = if let Some((_, _, since)) = building.iter().find(|(b, ..)| b == &p.base) {
            ("building", format!("building, for {}", crate::state::ago(*since).trim_end_matches(" ago")))
        } else if let Some(i) = queued {
            ("queued", format!("queued, {} in line (buildbot queue)", i + 1))
        } else if st.and_then(|s| s.built.as_deref()) == Some(ver.as_str()) {
            ("published", "published".to_string())
        } else if crate::cancel::is(cfg, &p.base, &ver) {
            ("cancelled", format!("cancelled (buildbot build {} builds it)", p.base))
        } else if let Some(f) = failed {
            ("failed", format!("failed: {} (buildbot log {})", f.reason, p.base))
        } else if let Some(i) = order.iter().position(|b| b == &p.base) {
            ("pending", format!("builds at the next cycle, {} of {}", i + 1, order.len()))
        } else {
            ("pending", "waits for the build of what it needs".to_string())
        };
        if json {
            all.push(serde_json::json!({ "name": n, "base": p.base, "version": ver, "state": what, "line": line, "queued": queued.map(|i| i + 1), "reason": failed.map(|f| f.reason.clone()) }));
        } else {
            println!("{} {ver}: {line}", crate::ui::b(&p.base));
        }
    }
    if json {
        println!("{}", serde_json::Value::Array(all));
    }
    Ok(())
}

/// Is this name in work/ scratch space nobody is using? With the lock held no
/// build, bump or merge is running; `<kind>-<pid>` dirs belong to commands
/// that work without the lock, and are left while that process lives.
/// Built packages (`out-`) stay.
fn is_leftover(name: &str, alive: impl Fn(&str) -> bool) -> bool {
    if ["build-", "tmp-backup-", "sums-", "autofix-", "follow-", "trim-", "seen-"].iter().any(|p| name.starts_with(p)) {
        return true;
    }
    ["elf-", "merge-", "import-", "put-"].iter().any(|p| name.strip_prefix(p).is_some_and(|pid| pid.parse::<u32>().is_ok() && !alive(pid)))
}

/// What a killed buildbot or git left behind: scratch directories, and
/// the lock file that would make every later commit to the tree fail. Call
/// with the lock held.
fn sweep(cfg: &Config) {
    if let Ok(rd) = std::fs::read_dir(cfg.work()) {
        for e in rd.filter_map(|e| e.ok()) {
            let name = e.file_name().to_string_lossy().to_string();
            if e.path().is_dir() && is_leftover(&name, |pid| Path::new(&format!("/proc/{pid}")).exists()) {
                let _ = util::remove_dir(&e.path());
            }
        }
    }
    let l = cfg.tree().join(".git/index.lock");
    if l.exists() && std::fs::remove_file(&l).is_ok() {
        println!("removed a stale lock: {}", l.display());
    }
}

/// A file of the lists a repo had before index.toml (`<repo>.db`,
/// `<repo>.files` and what went with them: .tar.gz, .sig, .old, .lck).
/// Nothing reads them any more.
fn is_old_list(file: &str, repo: &str) -> bool {
    [".db", ".files"].iter().any(|ext| file.strip_prefix(repo).and_then(|rest| rest.strip_prefix(ext)).is_some_and(|rest| rest.is_empty() || rest.starts_with('.')))
}

/// The name of a source download in the sources directory, or None for a local file.
pub(crate) fn source_filename(src: &str) -> Option<String> {
    if let Some((name, _)) = src.split_once("::") {
        return Some(name.to_string());
    }
    let (scheme, _) = src.split_once("://")?;
    let proto = scheme.split('+').next().unwrap_or(scheme);
    if ["git", "svn", "hg", "bzr", "fossil"].contains(&proto) {
        let url = src.split('#').next()?.split('?').next()?.trim_end_matches('/');
        let name = url.rsplit('/').next()?;
        return Some(if proto == "git" { name.split(".git").next()?.to_string() } else { name.to_string() });
    }
    src.rsplit('/').next().map(str::to_string)
}

/// Clean up after packages that left the tree: their repo files, source
/// downloads no tree package uses any more (old versions too), and old
/// packages in the chroot's cache. Repo files and sources wait
/// dropped_retention_days, so a rollback stays possible for a while. Build
/// output dirs all go: what built was copied into the repo, and this runs
/// with the lock held before anything builds.
pub fn prune_unused(cfg: &Config) -> Result<()> {
    let tree = Tree::load(cfg)?;
    // Files stay for every package the clients' repo builds; index.toml
    // lists only the ones a client uses.
    let names: BTreeSet<&str> = tree.pkgs.values().filter(|p| !p.host).flat_map(|p| p.info.pkgnames.iter().map(String::as_str)).collect();
    let listed: BTreeSet<&str> = names.iter().copied().filter(|n| tree.for_clients(n)).collect();
    let sources: BTreeSet<String> =
        tree.pkgs.values().flat_map(|p| p.info.sources.iter().filter_map(|s| source_filename(s))).collect();
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(cfg.dropped_retention_days * 86400);
    let old = |p: &Path| std::fs::symlink_metadata(p).and_then(|m| m.modified()).is_ok_and(|t| t < cutoff);
    let entries = |dir: PathBuf| -> Vec<(String, PathBuf)> {
        std::fs::read_dir(dir)
            .map(|rd| rd.filter_map(|e| e.ok()).map(|e| (e.file_name().to_string_lossy().to_string(), e.path())).collect())
            .unwrap_or_default()
    };
    let remove = |p: &Path| if p.is_dir() { util::remove_dir(p) } else { Ok(std::fs::remove_file(p)?) };

    let stale = repo::stale(cfg, &listed)?;
    if !stale.is_empty() {
        println!("unlisted {} package(s) no client uses or could install: {}", stale.len(), stale.join(" "));
        repo::remove(cfg, &stale)?;
    }
    let back = unlisted_files(cfg, &tree)?;
    if !back.is_empty() {
        println!("listing {} package(s) a client now uses", back.len());
        repo::list(cfg, &back)?;
    }
    // The lists from before index.toml, in every repo buildbot keeps.
    let mut repos = vec![(cfg.repo(), cfg.repo_name.clone())];
    if cfg.uses_host_repo() {
        repos.push((cfg.host_repo_dir(), cfg.host_repo_name()));
    }
    repos.extend(cfg.target.iter().map(|t| cfg.target_repo(t)));
    let mut lists = 0;
    for (dir, repo) in repos {
        for (name, path) in entries(dir) {
            if is_old_list(&name, &repo) && !repo::is_package_file(&name) && !path.is_dir() && std::fs::remove_file(&path).is_ok() {
                lists += 1;
            }
        }
    }
    if lists > 0 {
        println!("pruned {lists} file(s) of the repo lists from before index.toml");
    }
    let (mut files, mut bytes) = (0, 0u64);
    // The host repo keeps builds of host-only packages too.
    let host_names: BTreeSet<&str> = tree.pkgs.values().flat_map(|p| p.info.pkgnames.iter().map(String::as_str)).collect();
    let mut dirs = vec![(cfg.repo(), &names)];
    if cfg.uses_host_repo() {
        dirs.push((cfg.host_repo_dir(), &host_names));
    }
    for (name, path, names) in dirs.into_iter().flat_map(|(dir, names)| entries(dir).into_iter().map(move |(n, p)| (n, p, names))) {
        if !repo::is_package_file(&name) {
            continue;
        }
        let Some((n, _)) = repo::parse_filename(&name) else { continue };
        if !names.contains(n.as_str()) && old(&path) {
            bytes += path.metadata().map(|m| m.len()).unwrap_or(0);
            std::fs::remove_file(&path)?;
            let _ = std::fs::remove_file(format!("{}.sig", path.display()));
            files += 1;
        }
    }
    for (name, path) in entries(cfg.work()) {
        if name.starts_with("out-") {
            remove(&path)?;
        }
    }
    let mut srcs = 0;
    for (name, path) in entries(cfg.sources()) {
        if !sources.contains(&name) && old(&path) {
            remove(&path)?;
            srcs += 1;
        }
    }
    let cache = cfg.data_dir.join("pkgcache");
    if cache.is_dir() {
        let _ = repo::prune_to(&cache, 1);
    }
    if files + srcs > 0 {
        println!("pruned {files} repo file(s) of dropped packages ({} MiB) and {srcs} unused source(s)", bytes >> 20);
    }
    Ok(())
}

/// Delete build logs older than log_retention_days.
pub fn prune_logs(cfg: &Config) {
    if cfg.log_retention_days == 0 {
        return;
    }
    let _ = Command::new("find")
        .arg(cfg.logs())
        .args(["-type", "f", "-name", "*.log", "-mtime", &format!("+{}", cfg.log_retention_days), "-delete"])
        .status();
}

/// Prepare the main chroot (create if missing, then update).
pub fn main_chroot(cfg: &Config) -> Result<Chroot> {
    repo::check_tools(cfg)?;
    let ch = Chroot::main(cfg);
    crate::index::ensure(cfg, &cfg.repo(), &cfg.repo_name, cfg.sign && repo::signing_key(cfg).is_some())?;
    if cfg.uses_host_repo() {
        crate::index::ensure(cfg, &cfg.host_repo_dir(), &cfg.host_repo_name(), cfg.sign)?;
    }
    build::ensure_chroot(cfg, &ch)?;
    build::update_chroot(cfg, &ch)?;
    Ok(ch)
}

/// Build one package and publish it. Records success/failure in state.
/// Returns true on success.
/// Versions of the package's files in buildbot's repo with the tree's pkgver:
/// an old build there (one buildbot no longer remembers) may be what clients have.
fn repo_versions(cfg: &Config, pkg: &Pkg) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(cfg.repo()) else { return vec![] };
    rd.filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|f| repo::is_package_file(f))
        .filter_map(|f| repo::parse_filename(&f))
        .filter(|(n, _)| pkg.info.pkgnames.contains(n))
        .map(|(_, v)| v)
        // Only builds of this version: a newer one left from a release
        // rolled back by hand isn't a pkgrel to outrun.
        .filter(|v| v.rsplit_once('-').is_some_and(|(ver, _)| ver == pkg.info.full_version().rsplit_once('-').map_or("", |(t, _)| t)))
        .collect()
}

pub enum Prepared {
    /// Handled here already (a toolchain package goes through staging).
    Done(bool),
    /// Build this: the package, its pkgrel raised if that was needed.
    Build(Pkg),
}

/// What comes before a package's build, on the thread that publishes.
pub fn build_prepare(cfg: &Config, state: &mut State, pkg: &Pkg) -> Result<Prepared> {
    if is_toolchain(cfg, &pkg.base) {
        println!("{} is part of the toolchain: building it through staging, with the smoke test", pkg.base);
        return Ok(Prepared::Done(stage_set(cfg, state, &pkg.base, &BTreeMap::new(), BTreeSet::from([pkg.base.clone()]), true, &[], false)?));
    }
    // A new version from the official tree goes the way a bump to it would.
    if let Some((old, version)) = crate::follow::raised(cfg, &pkg.base) {
        let group = crate::follow::released_together(cfg, &Tree::load(cfg)?, &pkg.base, &version);
        if must_stage(cfg, pkg, crate::follow::kind(&old, &version, pkg.settings.prereleases)) {
            return Ok(Prepared::Done(stage(cfg, state, &pkg.base, Some(&version))?));
        }
        if group.len() > 1 {
            println!("related versions from the official tree, staging together: {}", group.keys().cloned().collect::<Vec<_>>().join(", "));
            return Ok(Prepared::Done(stage_group(cfg, state, &group)?));
        }
    }
    let published = state.pkgs.get(&pkg.base).and_then(|s| s.built.clone()).into_iter().chain(repo_versions(cfg, pkg));
    match published.max_by(|a, b| util::vercmp(a, b)) {
        // arch-native's dotted pkgrels (1.8-2.2) sort above the tree's 1.8-2:
        // publishing that would look like a downgrade to every client.
        Some(b) if util::vercmp(&b, &pkg.info.full_version()).is_gt() => {
            crate::treegit::note(format!("{}: pkgrel+1, {b} is already published", pkg.base));
            bump_pkgrel(cfg, pkg)?;
            Ok(Prepared::Build(Tree::load(cfg)?.pkgs.remove(&pkg.base).with_context(|| format!("'{}' left the tree", pkg.base))?))
        }
        _ => Ok(Prepared::Build(pkg.clone())),
    }
}

/// What follows a package's build: the link checks, staging when the new
/// build needs company, publishing and the state.
pub fn build_finish(cfg: &Config, state: &mut State, ch: &Chroot, pkg: &Pkg, built: std::result::Result<build::Built, build::Failed>) -> Result<bool> {
    let ver = pkg.info.full_version();
    match built {
        Ok(built) => {
            let tree = Tree::load(cfg)?;
            if let Some((linked, dep, ships)) = stale_links(cfg, state, &tree, pkg, &built.files)?.first() {
                println!("  links {linked}, but buildbot's {dep} ships {ships}: rebuilding it with {dep} through staging");
                return stage_with(cfg, state, dep, &pkg.base, &BTreeMap::new());
            }
            if let Some((name, used, dep, ours)) = built_against_other(cfg, state, &tree, pkg, &built.log).first() {
                println!("  built against {name} {used}, but buildbot ships {ours}: rebuilding it with {dep} through staging");
                return stage_with(cfg, state, dep, &pkg.base, &BTreeMap::new());
            }
            // A new version can drop a library version the
            // published build shipped (libplacebo.so.360 -> .387): publishing
            // it alone would strand every package that links the old one.
            let gone = dropped_sonames(cfg, state, pkg, &built.files)?;
            if !gone.is_empty() {
                let users = linkers(cfg, state, &tree, &pkg.base, &gone)?;
                if !users.is_empty() {
                    let users: Vec<&str> = users.iter().map(String::as_str).collect();
                    println!(
                        "  no longer ships {}, which {} link: rebuilding them together through staging",
                        gone.join(", "),
                        users.join(", ")
                    );
                    return stage(cfg, state, &pkg.base, None);
                }
            }
            repo::publish(cfg, &built.files)?;
            repo::prune(cfg, &cfg.repo())?;
            let st = state.pkg(&pkg.base);
            st.built = Some(ver.clone());
            st.untested = built.untested;
            st.flags = built.flags.clone();
            st.portable = built.portable.then(|| ver.clone());
            st.build_failed = None;
            if st.held_major.as_ref().is_some_and(|h| h.upstream.is_empty()) {
                st.held_major = None;
            }
            st.transient = 0;
            note_autofixed(state, &pkg.base, &built.autofixed);
            println!("  ok, published {} (log: {})", ver, built.log.display());
            note_dep_faults(cfg, state, &tree, pkg, &published_files(cfg, state, pkg));
            if let Err(e) = repo::publish_flags(cfg, state, &tree) {
                println!("  warning: flags.toml not published: {e:#}");
            }
            // With several builds at once the host repo catches up at the end
            // of the cycle instead: this thread publishes everyone's builds.
            if cfg.parallel_builds <= 1 && cfg.uses_host_repo() && tree.host_set(&host_roots(cfg, ch)).contains(&pkg.base) {
                state.save(cfg)?;
                // The clients' build is out either way; the host repo catches up later.
                match host_publish(cfg, state, ch, pkg) {
                    Err(e) if e.to_string() == build::STOPPED => return Err(e),
                    Err(e) => println!("  host repo: {e:#}"),
                    Ok(_) => {}
                }
            }
            // Next build may need this package; refresh the chroot's view.
            // (The package is published either way.)
            if let Err(e) = build::update_chroot(cfg, ch) {
                println!("  warning: {e:#}");
            }
            Ok(true)
        }
        Err(f) if f.reason == build::STOPPED => {
            println!("  stopped (not marked failed: it builds again with what's pending)");
            bail!(build::STOPPED)
        }
        Err(f) => {
            if !(f.transient && state.pkg(&pkg.base).transient < 4) {
                println!("  FAILED: {} (log: {})", f.reason, f.log.display());
            }
            note_failure(state, &pkg.base, ver, f);
            Ok(false)
        }
    }
}

/// What the host repo is for: what the build chroot installs and, with
/// `host_system`, what the build host's own system has or should have.
pub fn host_roots(cfg: &Config, ch: &Chroot) -> BTreeSet<String> {
    let mut roots = build::installed(cfg, &ch.root());
    roots.extend(crate::track::host_names(cfg));
    roots
}

/// The host repo's packages whose published version it doesn't have yet
/// (and whose host build didn't already fail at it), in build order.
pub fn host_pending(cfg: &Config, state: &State, tree: &Tree, ch: &Chroot, force: bool) -> Vec<String> {
    let want: BTreeSet<String> = tree
        .host_set(&host_roots(cfg, ch))
        .into_iter()
        .filter(|b| {
            let Some(p) = tree.pkgs.get(b) else { return false };
            if p.host {
                return false; // their one build is already the host's
            }
            let Some(st) = state.pkgs.get(b) else { return false };
            let ver = p.info.full_version();
            let failed = st.host_failed.as_ref().is_some_and(|f| f.version == ver && f.blocks());
            st.built.as_deref() == Some(ver.as_str()) && st.host_built.as_deref() != Some(ver.as_str()) && (force || !failed)
        })
        .collect();
    tree.build_order(&want).0
}

/// Put a package's published version in the host repo: the clients' own
/// files when they run on the build host, else a build with `host_march`.
/// A failure is recorded (`host_failed`) and doesn't touch the clients' repo.
pub fn host_publish(cfg: &Config, state: &mut State, ch: &Chroot, pkg: &Pkg) -> Result<bool> {
    if let Some(done) = host_without_build(cfg, state, pkg)? {
        return Ok(done);
    }
    println!("building {} {} for the build host", pkg.base, pkg.info.full_version());
    let built = build::build(cfg, ch, &pkg.for_host())?;
    host_record(cfg, state, pkg, built)
}

/// The host repo's copy when it needs no build of its own: a host-only
/// package (its one build was the host's) or one whose clients' build runs
/// on the build host. None: it needs a host build.
fn host_without_build(cfg: &Config, state: &mut State, pkg: &Pkg) -> Result<Option<bool>> {
    let ver = pkg.info.full_version();
    if pkg.host {
        let st = state.pkg(&pkg.base);
        st.host_built = st.built.clone();
        return Ok(Some(st.built.is_some()));
    }
    // An `any` package is the same for every CPU, whenever it was built.
    let portable = state.pkgs.get(&pkg.base).and_then(|s| s.portable.as_deref()) == Some(ver.as_str()) || pkg.info.arch.iter().all(|a| a == "any");
    // One that differs by machine is never the clients' build.
    if srcinfo::varies(&pkg.dir) || (!portable && !build::runs_on_host(cfg, pkg)) {
        return Ok(None);
    }
    let why = if portable { "has no machine code" } else { "runs on the build host as built" };
    println!("  {} {} {why}: into the host repo", pkg.base, ver);
    let files = published_files(cfg, state, pkg);
    host_files(cfg, state, pkg, &files)?;
    Ok(Some(true))
}

/// A host build's outcome into the host repo and the state.
fn host_record(cfg: &Config, state: &mut State, pkg: &Pkg, built: std::result::Result<build::Built, build::Failed>) -> Result<bool> {
    let ver = pkg.info.full_version();
    match built {
        Ok(b) => {
            host_files(cfg, state, pkg, &b.files)?;
            println!("  ok, in the host repo: {} {ver}", pkg.base);
            Ok(true)
        }
        Err(f) if f.reason == build::STOPPED => {
            println!("  {}: stopped", pkg.base);
            bail!(build::STOPPED)
        }
        Err(f) if f.reason == crate::cancel::CANCELLED => {
            println!("  {}: cancelled", pkg.base);
            Ok(false)
        }
        Err(f) => {
            println!("  {}: host build FAILED: {} (log: {})", pkg.base, f.reason, f.log.display());
            state.pkg(&pkg.base).host_failed = Some(Failure {
                version: ver,
                reason: f.reason,
                log: f.log.display().to_string(),
                at: util::now(),
                pkgbuild: String::new(),
                retry_at: if f.transient { util::now() + 6 * 3600 } else { 0 },
            });
            Ok(false)
        }
    }
}

fn host_files(cfg: &Config, state: &mut State, pkg: &Pkg, files: &[PathBuf]) -> Result<()> {
    let ver = pkg.info.full_version();
    if files.is_empty() {
        bail!("{}: no published files of {ver} to put in the host repo", pkg.base);
    }
    repo::publish_to(cfg, &cfg.host_repo_dir(), &cfg.host_repo_name(), files, cfg.sign)?;
    repo::prune(cfg, &cfg.host_repo_dir())?;
    let st = state.pkg(&pkg.base);
    st.host_built = Some(ver);
    st.host_failed = None;
    Ok(())
}

/// Bring the host repo up to date: every package the build chroot installs,
/// at its published version. Names that left that set leave the host repo.
/// `until`: stop starting builds after this time (the daemon's next release check).
/// `scheduled`: the daemon's, which keeps to `build_hours` and `on_battery`.
pub fn host_catch_up(cfg: &Config, state: &mut State, force: bool, until: Option<u64>, only: &[String], scheduled: bool) -> Result<(usize, usize)> {
    if !cfg.uses_host_repo() {
        return Ok((0, 0));
    }
    let tree = Tree::load(cfg)?;
    let ch = main_chroot(cfg)?;
    let set = tree.host_set(&host_roots(cfg, &ch));
    let keep: BTreeSet<&str> = set.iter().filter_map(|b| tree.pkgs.get(b)).flat_map(|p| p.info.pkgnames.iter().map(String::as_str)).collect();
    let gone: Vec<String> = crate::index::entries(&cfg.host_repo_dir())?.into_iter().map(|(n, _)| n).filter(|n| !keep.contains(n.as_str())).collect();
    if !gone.is_empty() {
        println!("host repo: {} left the build chroot's set: {}", gone.len(), gone.join(" "));
        repo::remove_in(cfg, &cfg.host_repo_dir(), &cfg.host_repo_name(), &gone)?;
    }
    for b in state.pkgs.iter_mut().filter(|(b, _)| !set.contains(*b)).map(|(_, st)| st) {
        b.host_built = None;
        b.host_failed = None;
    }
    let order = if only.is_empty() {
        host_pending(cfg, state, &tree, &ch, force)
    } else {
        // Named ones build again even if the host repo has them.
        let bases: BTreeSet<String> = only.iter().filter_map(|n| tree.get(n).map(|p| p.base.clone())).collect();
        for b in &bases {
            state.pkg(b).host_built = None;
        }
        tree.build_order(&bases).0
    };
    let (mut ok, mut bad) = (0, 0);
    let left = order.len();
    let mut started = 0;
    let mut stopped = false;
    pool(cfg, &tree, &ch, order, &|ch: &Chroot, pkg: &Pkg| build::build(cfg, ch, &pkg.for_host()), |ev| {
        match ev {
            Ev::Start(base, running) => {
                if until.is_some_and(|t| util::now() >= t) {
                    println!("host repo: {} left for the next cycle", left - started);
                    return Ok(Flow::Stop);
                }
                // Requests that came in meanwhile run first, once the builds
                // running now are done (they change the tree and the chroot
                // under them); they may have built, dropped or put it in the
                // host repo already.
                if running > 0 && crate::queue::waiting(cfg) {
                    return Ok(Flow::Wait);
                }
                crate::queue::drain(cfg, state)?;
                let now = Tree::load(cfg)?;
                let Some(pkg) = now.pkgs.get(base) else { return Ok(Flow::Skip) };
                let st = state.pkgs.get(base);
                let ver = pkg.info.full_version();
                if st.and_then(|s| s.built.as_deref()) != Some(ver.as_str()) || st.and_then(|s| s.host_built.as_deref()) == Some(ver.as_str()) {
                    return Ok(Flow::Skip);
                }
                if scheduled && crate::schedule::hold(cfg, state, "host repo") {
                    return Ok(Flow::Stop);
                }
                started += 1;
                crate::state::phase(cfg, &format!("host repo: {base} ({started}/{left})"));
                match host_without_build(cfg, state, pkg) {
                    Ok(Some(true)) => {
                        ok += 1;
                        state.save(cfg)?;
                        Ok(Flow::Skip)
                    }
                    Ok(Some(false)) => Ok(Flow::Skip),
                    Ok(None) => {
                        println!("building {base} {ver} for the build host");
                        Ok(Flow::Go(None))
                    }
                    Err(e) => {
                        println!("  {base}: {e:#}");
                        bad += 1;
                        Ok(Flow::Skip)
                    }
                }
            }
            Ev::Done(base, built) => {
                let Some(pkg) = tree.pkgs.get(base) else { return Ok(Flow::Go(None)) };
                let recorded = built.and_then(|b| host_record(cfg, state, pkg, b));
                state.save(cfg)?;
                match recorded {
                    Ok(true) => ok += 1,
                    Ok(false) => bad += 1,
                    Err(e) if e.to_string() == build::STOPPED => {
                        stopped = true;
                        return Ok(Flow::Stop);
                    }
                    Err(e) => {
                        println!("  {base}: {e:#}");
                        bad += 1;
                    }
                }
                if let Err(e) = build::update_chroot(cfg, &ch) {
                    println!("  warning: {e:#}");
                }
                Ok(Flow::Go(None))
            }
        }
    })?;
    if stopped {
        bail!(build::STOPPED);
    }
    Ok((ok, bad))
}

/// The clients' files of a package serve a further target as they are:
/// they hold no machine code, or were built with stock flags or its -march.
fn serves_target(cfg: &Config, state: &State, pkg: &Pkg, t: &crate::config::Target) -> bool {
    let ver = pkg.info.full_version();
    !srcinfo::varies(&pkg.dir)
        && (state.pkgs.get(&pkg.base).and_then(|s| s.portable.as_deref()) == Some(ver.as_str())
            || pkg.info.arch.iter().all(|a| a == "any")
            || build::client_march(cfg, pkg).is_none_or(|m| m == t.march))
}

/// Bring a further target's repo (`[[target]]`) up to date: every package
/// of the clients' repo at its published version, built for the target's
/// -march unless the clients' files serve it. Names that left the clients'
/// repo leave it. `until`: start no build after this time. `scheduled`: the
/// daemon's, which keeps to `build_hours` and `on_battery`.
pub fn target_catch_up(cfg: &Config, state: &mut State, t: &crate::config::Target, force: bool, until: Option<u64>, only: &[String], scheduled: bool) -> Result<(usize, usize)> {
    let tree = Tree::load(cfg)?;
    let ch = main_chroot(cfg)?;
    let (dir, name) = cfg.target_repo(t);
    crate::index::ensure(cfg, &dir, &name, cfg.sign)?;
    let listed: BTreeSet<String> = repo::entries(cfg)?.into_iter().map(|(n, _)| n).collect();
    let gone: Vec<String> = crate::index::entries(&dir)?.into_iter().map(|(n, _)| n).filter(|n| !listed.contains(n)).collect();
    if !gone.is_empty() {
        println!("{name}: {} left the clients' repo: {}", gone.len(), gone.join(" "));
        repo::remove_in(cfg, &dir, &name, &gone)?;
    }
    // Done: recorded so, and still listed there (the repo may have been made anew).
    let have: BTreeSet<(String, String)> = crate::index::entries(&dir)?.into_iter().collect();
    let done = |state: &State, base: &str, ver: &str| {
        state.pkgs.get(base).and_then(|s| s.targets.get(&t.name)).and_then(|s| s.built.as_deref()) == Some(ver)
            && tree.pkgs.get(base).is_some_and(|p| p.info.pkgnames.iter().filter(|n| listed.contains(*n)).all(|n| have.iter().any(|(h, _)| h == n)))
    };
    let wanted = |state: &State, p: &Pkg| {
        let ver = p.info.full_version();
        !p.host && state.pkgs.get(&p.base).and_then(|s| s.built.as_deref()) == Some(ver.as_str()) && p.info.pkgnames.iter().any(|n| listed.contains(n))
    };
    let bases: BTreeSet<String> = if only.is_empty() {
        tree.pkgs
            .values()
            .filter(|p| wanted(state, p) && !done(state, &p.base, &p.info.full_version()))
            .filter(|p| {
                let failed = state.pkgs.get(&p.base).and_then(|s| s.targets.get(&t.name)).and_then(|s| s.failed.as_ref());
                force || !failed.is_some_and(|f| f.version == p.info.full_version() && f.blocks())
            })
            .map(|p| p.base.clone())
            .collect()
    } else {
        let bases: BTreeSet<String> = only.iter().filter_map(|n| tree.get(n).map(|p| p.base.clone())).collect();
        for b in &bases {
            state.pkg(b).targets.remove(&t.name);
        }
        bases
    };
    let order = tree.build_order(&bases).0;
    let put = |state: &mut State, pkg: &Pkg, files: &[PathBuf]| -> Result<()> {
        let ver = pkg.info.full_version();
        // Only what the clients' repo lists of it: the rest no client uses.
        let files: Vec<PathBuf> = files.iter().filter(|f| repo::parse_filename(&f.file_name().unwrap_or_default().to_string_lossy()).is_some_and(|(n, _)| listed.contains(&n))).cloned().collect();
        if files.is_empty() {
            bail!("{}: no files of {ver} to put in {name}", pkg.base);
        }
        repo::publish_to(cfg, &dir, &name, &files, cfg.sign)?;
        repo::prune(cfg, &dir)?;
        let st = state.pkg(&pkg.base).targets.entry(t.name.clone()).or_default();
        st.built = Some(ver);
        st.failed = None;
        Ok(())
    };
    let (mut ok, mut bad) = (0, 0);
    let left = order.len();
    let mut started = 0;
    let mut stopped = false;
    pool(cfg, &tree, &ch, order, &|ch: &Chroot, pkg: &Pkg| build::build(cfg, ch, &pkg.for_target(t)), |ev| {
        match ev {
            Ev::Start(base, running) => {
                if until.is_some_and(|u| util::now() >= u) {
                    println!("{name}: {} left for the next cycle", left - started);
                    return Ok(Flow::Stop);
                }
                if running > 0 && crate::queue::waiting(cfg) {
                    return Ok(Flow::Wait);
                }
                crate::queue::drain(cfg, state)?;
                let now = Tree::load(cfg)?;
                let Some(pkg) = now.pkgs.get(base) else { return Ok(Flow::Skip) };
                let ver = pkg.info.full_version();
                if !wanted(state, pkg) || done(state, base, &ver) {
                    return Ok(Flow::Skip);
                }
                if scheduled && crate::schedule::hold(cfg, state, &name) {
                    return Ok(Flow::Stop);
                }
                started += 1;
                crate::state::phase(cfg, &format!("{name}: {base} ({started}/{left})"));
                if serves_target(cfg, state, pkg, t) {
                    let files = published_files(cfg, state, pkg);
                    match put(state, pkg, &files) {
                        Ok(()) => ok += 1,
                        Err(e) => {
                            println!("  {base}: {e:#}");
                            bad += 1;
                        }
                    }
                    state.save(cfg)?;
                    return Ok(Flow::Skip);
                }
                println!("building {base} {ver} for {name}");
                Ok(Flow::Go(None))
            }
            Ev::Done(base, built) => {
                let Some(pkg) = tree.pkgs.get(base) else { return Ok(Flow::Go(None)) };
                match built {
                    Ok(Ok(b)) => match put(state, pkg, &b.files) {
                        Ok(()) => {
                            println!("  ok, in {name}: {base} {}", pkg.info.full_version());
                            ok += 1;
                        }
                        Err(e) => {
                            println!("  {base}: {e:#}");
                            bad += 1;
                        }
                    },
                    Ok(Err(f)) if f.reason == build::STOPPED => {
                        stopped = true;
                        return Ok(Flow::Stop);
                    }
                    Ok(Err(f)) => {
                        println!("  {base}: build for {name} FAILED: {} (log: {})", f.reason, f.log.display());
                        state.pkg(base).targets.entry(t.name.clone()).or_default().failed = Some(Failure {
                            version: pkg.info.full_version(),
                            reason: f.reason,
                            log: f.log.display().to_string(),
                            at: util::now(),
                            pkgbuild: String::new(),
                            retry_at: if f.transient { util::now() + 6 * 3600 } else { 0 },
                        });
                        bad += 1;
                    }
                    Err(e) => {
                        println!("  {base}: {e:#}");
                        bad += 1;
                    }
                }
                state.save(cfg)?;
                Ok(Flow::Go(None))
            }
        }
    })?;
    if stopped {
        bail!(build::STOPPED);
    }
    Ok((ok, bad))
}

/// What `pool` tells its caller: a package is about to start, with how many
/// builds are running (Go builds it, Skip passes it over, Wait asks again
/// once nothing is building, Stop starts nothing more), or a build finished.
pub enum Ev<'a, T> {
    Start(&'a str, usize),
    Done(&'a str, T),
}

pub enum Flow {
    /// Build it; with a package, that one (its pkgrel raised, say).
    Go(Option<Pkg>),
    Skip,
    /// Not beside the builds running now: asked again when they're done.
    Wait,
    Stop,
}

/// Build `order` (pkgbases in build order) up to `parallel_builds` at a
/// time, each in its own chroot slot: `work` runs on a worker thread, `on`
/// on this one, one event at a time. A package waits while one it depends
/// on is still waiting or building here; one with `alone` builds with
/// nothing beside it. After a Stop, the builds already running finish.
pub fn pool<T: Send>(cfg: &Config, tree: &Tree, ch: &Chroot, order: Vec<String>, work: &(dyn Fn(&Chroot, &Pkg) -> T + Sync), mut on: impl FnMut(Ev<T>) -> Result<Flow>) -> Result<()> {
    let slots = cfg.parallel_builds.max(1);
    let prov = tree.providers();
    let mut waiting: std::collections::VecDeque<String> = order.into();
    let mut running: BTreeMap<String, usize> = BTreeMap::new();
    let mut free: Vec<usize> = (1..=slots).rev().collect();
    let mut stopping = false;
    let alone = |b: &str| tree.pkgs.get(b).is_some_and(|p| p.settings.alone);
    std::thread::scope(|sc| -> Result<()> {
        let (tx, rx) = std::sync::mpsc::channel::<(String, T)>();
        loop {
            while !stopping && !free.is_empty() && !running.keys().any(|b| alone(b)) {
                // A package waits for what it needs that builds now or comes
                // before it; one after it is a broken dependency cycle, which
                // the order already settled.
                let mut ahead: BTreeSet<&String> = running.keys().collect();
                let ready = waiting.iter().position(|b| {
                    let go = (running.is_empty() || !alone(b)) && !tree.deps_of(b, &prov).iter().any(|d| ahead.contains(d));
                    ahead.insert(b);
                    go
                });
                let i = match ready {
                    Some(i) => i,
                    // Nothing ready and nothing running: a dependency cycle; take the first.
                    None if running.is_empty() && !waiting.is_empty() => 0,
                    None => break,
                };
                let Some(base) = waiting.remove(i) else { break };
                let pkg = match on(Ev::Start(&base, running.len()))? {
                    Flow::Skip => continue,
                    Flow::Wait if !running.is_empty() => {
                        waiting.insert(i, base);
                        break;
                    }
                    Flow::Wait => continue,
                    Flow::Stop => {
                        stopping = true;
                        break;
                    }
                    Flow::Go(p) => p,
                };
                let Some(pkg) = pkg.or_else(|| tree.pkgs.get(&base).cloned()) else { continue };
                let Some(slot) = free.pop() else { break };
                running.insert(base.clone(), slot);
                let (tx, slot_ch) = (tx.clone(), ch.in_slot(slot));
                sc.spawn(move || {
                    let r = work(&slot_ch, &pkg);
                    let _ = tx.send((base, r));
                });
            }
            if running.is_empty() {
                break;
            }
            let (base, r) = rx.recv()?;
            if let Some(slot) = running.remove(&base) {
                free.push(slot);
            }
            if let Flow::Stop = on(Ev::Done(&base, r))? {
                stopping = true;
            }
        }
        Ok(())
    })
}

/// Files in the clients' repo of packages a client uses that its index.toml
/// doesn't list: split packages a client took up since they were built.
fn unlisted_files(cfg: &Config, tree: &Tree) -> Result<Vec<PathBuf>> {
    let listed: BTreeSet<String> = repo::entries(cfg)?.into_iter().map(|(n, _)| n).collect();
    let state = State::load(cfg)?;
    Ok(tree
        .pkgs
        .values()
        .filter(|p| !p.host)
        .flat_map(|p| published_files(cfg, &state, p))
        .filter(|f| {
            let n = f.file_name().unwrap().to_string_lossy().to_string();
            repo::parse_filename(&n).is_some_and(|(name, _)| tree.for_clients(&name) && !listed.contains(&name))
        })
        .collect())
}

/// Packages built at their published version whose repo lacks it: the
/// clients' repo a package a client took up from the build host's packages,
/// or the host repo a package only the build host uses now. A package whose
/// files carry another version than the tree in both repos (pkgver() sets
/// it at build time) is there when a file of that name is.
pub fn missing_builds(cfg: &Config, state: &State, tree: &Tree) -> BTreeSet<String> {
    if !cfg.uses_host_system() {
        return BTreeSet::new();
    }
    let files = |dir: PathBuf| -> Vec<(String, String)> {
        std::fs::read_dir(dir)
            .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string()).collect::<Vec<_>>())
            .unwrap_or_default()
            .iter()
            .filter(|n| !n.ends_with(".sig"))
            .filter_map(|n| repo::parse_filename(n))
            .collect()
    };
    let (clients, host) = (files(cfg.repo()), files(cfg.host_repo_dir()));
    tree.pkgs
        .values()
        .filter(|p| {
            let Some(ver) = state.pkgs.get(&p.base).and_then(|s| s.built.as_ref()) else { return false };
            let mine = |n: &String| p.info.pkgnames.contains(n);
            let at = |v: &String| same_build_version(v, ver);
            let tracked = clients.iter().chain(&host).any(|(n, v)| mine(n) && at(v));
            let has = |repo: &[(String, String)], name: &String| repo.iter().any(|(n, v)| n == name && (!tracked || at(v)));
            if p.host {
                !p.info.pkgnames.iter().any(|n| has(&host, n))
            } else {
                tree.clients.is_some() && p.info.pkgnames.iter().any(|n| tree.for_clients(n) && !has(&clients, n))
            }
        })
        .map(|p| p.base.clone())
        .collect()
}

/// Packages whose tree version isn't published yet (and didn't already fail
/// at that version), in build order.
pub fn pending(cfg: &Config, state: &State, tree: &Tree, force: bool) -> Vec<String> {
    let missing = missing_builds(cfg, state, tree);
    let _ = crate::cancel::tidy(cfg, tree);
    let cancelled = crate::cancel::list(cfg);
    let want: BTreeSet<String> = tree
        .pkgs
        .values()
        .filter(|p| {
            let st = state.pkgs.get(&p.base);
            let ver = p.info.full_version();
            let built = st.and_then(|s| s.built.as_deref()) == Some(ver.as_str()) && !missing.contains(&p.base);
            let failed = st.and_then(|s| s.build_failed.as_ref()).is_some_and(|f| f.version == ver && f.blocks());
            !built && (force || !failed) && !cancelled.iter().any(|(b, v)| b == &p.base && v == &ver)
        })
        .map(|p| p.base.clone())
        .collect();
    tree.build_order(&want).0
}

/// Build the given packages (or everything pending) in dependency order.
/// `scheduled`: the daemon's building, which keeps to `build_hours` and
/// `on_battery`: once those hold a build, the ones running finish and no
/// other starts.
pub fn build_many(cfg: &Config, state: &mut State, names: &[String], force: bool, scheduled: bool) -> Result<(usize, usize)> {
    build_many_by(cfg, state, names, force, scheduled, &|ch: &Chroot, pkg: &Pkg| build::build(cfg, ch, pkg))
}

pub fn build_many_by(cfg: &Config, state: &mut State, names: &[String], force: bool, scheduled: bool, work: &crate::first::Work) -> Result<(usize, usize)> {
    let tree = Tree::load(cfg)?;
    let order = if names.is_empty() {
        pending(cfg, state, &tree, force)
    } else {
        let mut set = BTreeSet::new();
        for n in names {
            set.insert(tree.get(n).with_context(|| format!("'{n}' is not in the tree"))?.base.clone());
        }
        // Their dependencies in the tree that wait to be built come first:
        // a package just added brings the ones it needs.
        let waiting: BTreeSet<String> = pending(cfg, state, &tree, false).into_iter().collect();
        let prov = tree.providers();
        let mut todo: Vec<String> = set.iter().cloned().collect();
        while let Some(b) = todo.pop() {
            for d in tree.deps_of(&b, &prov) {
                if waiting.contains(&d) && set.insert(d.clone()) {
                    todo.push(d);
                }
            }
        }
        tree.build_order(&set).0
    };
    // Packages that need each other are built together where it's their turn
    // (first.rs); what can't be built for want of a first build is left out.
    let plan = loops::plan(cfg, state, &tree, order, force);
    if names.is_empty() {
        state.loops.retain(|k, _| plan.loops.iter().any(|l| loops::key(&l.members) == *k));
    }
    if names.is_empty() && plan.loops.is_empty() {
        util::remove_dir(&cfg.first_builds_dir())?;
    }
    loops::tell(state, &tree, &plan, !names.is_empty());
    let order = plan.order;
    let mut together: BTreeSet<String> = plan.loops.iter().filter(|l| l.how == loops::How::Open).flat_map(|l| l.members.iter().cloned()).collect();
    let (mut ok, mut bad) = (0, names.iter().filter(|n| tree.get(n).is_some_and(|p| !order.contains(&p.base))).count());
    if order.is_empty() {
        println!("nothing to build");
        return Ok((ok, bad));
    }
    let ch = main_chroot(cfg)?;
    // Built with a loop, or waiting for one that failed.
    let mut passed: BTreeSet<String> = BTreeSet::new();
    // Building everything pending can take days. Before each build, take in
    // what clients installed or removed since, and whatever was queued.
    let mut applied = util::now();
    let mut stopped = false;
    let fail = |state: &mut State, base: &str, version: String, e: &anyhow::Error| {
        // Something around the build went wrong (the chroot, the repo, the
        // disk): this package waits, the others still get their turn.
        println!("  {base}: {e:#}");
        state.pkg(base).build_failed = Some(Failure {
            version,
            reason: format!("{e:#}").lines().next().unwrap_or_default().to_string(),
            log: String::new(),
            at: util::now(),
            pkgbuild: String::new(),
            retry_at: util::now() + 6 * 3600,
        });
    };
    let all = order.clone();
    pool(cfg, &tree, &ch, order, work, |ev| match ev {
        Ev::Start(base, _) if passed.contains(base) => Ok(Flow::Skip),
        // A loop has the staging place to itself, and what it needs is built.
        Ev::Start(base, running) if running > 0 && together.contains(base) => Ok(Flow::Wait),
        Ev::Start(base, running) => {
            if names.is_empty() {
                if running > 0 && crate::queue::waiting(cfg) {
                    return Ok(Flow::Wait);
                }
                let ran = crate::queue::drain(cfg, state)?;
                if ran || crate::track::changed_since(cfg, applied) {
                    applied = util::now();
                    crate::track::apply(cfg, state)?;
                }
            }
            let now = Tree::load(cfg)?;
            let Some(pkg) = now.pkgs.get(base) else { return Ok(Flow::Skip) };
            if names.is_empty() && !pending(cfg, state, &now, force).iter().any(|b| b == base) {
                return Ok(Flow::Skip);
            }
            if scheduled && crate::schedule::hold(cfg, state, "pending builds") {
                return Ok(Flow::Stop);
            }
            if together.contains(base) {
                // As it stands now: one of them may have left the tree.
                let rest: Vec<String> = all.iter().filter(|b| now.pkgs.contains_key(*b) && !passed.contains(*b)).cloned().collect();
                let members = |l: &&loops::Loop| l.members.iter().any(|b| b == base);
                let plan = loops::plan(cfg, state, &now, rest.clone(), force);
                if let Some(l) = plan.loops.iter().find(members) {
                    passed.extend(l.members.iter().cloned());
                    if l.how != loops::How::Open {
                        return Ok(Flow::Skip);
                    }
                    match crate::first::run(cfg, state, &now, &plan, l, work) {
                        Ok(r) => {
                            ok += r.published.len();
                            bad += r.failed;
                            if !r.left.is_empty() && !l.waiting.is_empty() {
                                println!("  {} package(s) that need those wait", l.waiting.len());
                                passed.extend(l.waiting.iter().cloned());
                            }
                        }
                        Err(e) if e.to_string() == build::STOPPED => {
                            stopped = true;
                            return Ok(Flow::Stop);
                        }
                        Err(e) => {
                            bad += 1;
                            fail(state, base, pkg.info.full_version(), &e);
                            state.loops.entry(loops::key(&l.members)).or_default().failed = loops::files_of(&now, &l.members);
                            passed.extend(l.waiting.iter().cloned());
                        }
                    }
                    crate::follow::settle(cfg, state)?;
                    state.save(cfg)?;
                    return Ok(Flow::Skip);
                }
                together.remove(base);
            }
            match build_prepare(cfg, state, pkg) {
                Ok(Prepared::Done(r)) => {
                    if r { ok += 1 } else { bad += 1 }
                    crate::follow::settle(cfg, state)?;
                    state.save(cfg)?;
                    Ok(Flow::Skip)
                }
                Ok(Prepared::Build(p)) => {
                    println!("building {} {}", p.base, p.info.full_version());
                    Ok(Flow::Go(Some(p)))
                }
                Err(e) if e.to_string() == build::STOPPED => {
                    stopped = true;
                    Ok(Flow::Stop)
                }
                Err(e) => {
                    bad += 1;
                    fail(state, base, pkg.info.full_version(), &e);
                    state.save(cfg)?;
                    Ok(Flow::Skip)
                }
            }
        }
        Ev::Done(base, built) => {
            let now = Tree::load(cfg)?;
            let Some(pkg) = now.pkgs.get(base) else { return Ok(Flow::Go(None)) };
            let r = built.and_then(|b| build_finish(cfg, state, &ch, pkg, b));
            let flow = match r {
                Ok(true) => {
                    ok += 1;
                    Flow::Go(None)
                }
                Ok(false) => {
                    bad += 1;
                    Flow::Go(None)
                }
                // Stopped: so is the rest of this run.
                Err(e) if e.to_string() == build::STOPPED => {
                    stopped = true;
                    Flow::Stop
                }
                Err(e) => {
                    bad += 1;
                    fail(state, base, pkg.info.full_version(), &e);
                    Flow::Go(None)
                }
            };
            crate::follow::settle(cfg, state)?;
            state.save(cfg)?;
            Ok(flow)
        }
    })?;
    if stopped {
        bail!(build::STOPPED);
    }
    Ok((ok, bad))
}

/// `buildbot verify`: build packages as they stand and keep nothing. Nothing is
/// published and no state changes: it only says whether each one still
/// builds with what the repo has now. Without names, the whole tree.
pub fn verify(cfg: &Config, names: &[String]) -> Result<(usize, usize)> {
    let tree = Tree::load(cfg)?;
    let mut set = BTreeSet::new();
    if names.is_empty() {
        set.extend(tree.pkgs.keys().cloned());
    }
    for n in names {
        set.insert(tree.get(n).with_context(|| format!("'{n}' is not in the tree"))?.base.clone());
    }
    let order = tree.build_order(&set).0;
    let ch = main_chroot(cfg)?;
    let host = cfg.uses_host_repo();
    let (mut ok, mut bad) = (0, 0);
    let mut stopped = false;
    let work = |ch: &Chroot, pkg: &Pkg| build::build(cfg, ch, &if host && !pkg.host { pkg.for_host() } else { pkg.clone() });
    pool(cfg, &tree, &ch, order, &work, |ev| match ev {
        Ev::Start(base, _) => {
            println!("building {base}");
            Ok(Flow::Go(None))
        }
        Ev::Done(base, built) => match built {
            Ok(Ok(b)) => {
                for f in &b.files {
                    let _ = std::fs::remove_file(f);
                    let _ = std::fs::remove_file(format!("{}.sig", f.display()));
                }
                ok += 1;
                println!("  ok: {base} builds{}", if b.untested { " (tests didn't run)" } else { "" });
                Ok(Flow::Go(None))
            }
            Ok(Err(f)) if f.reason == build::STOPPED => {
                stopped = true;
                Ok(Flow::Stop)
            }
            Ok(Err(f)) => {
                bad += 1;
                println!("  FAILED: {base}: {} (log: {})", f.reason, f.log.display());
                Ok(Flow::Go(None))
            }
            Err(e) => {
                bad += 1;
                println!("  FAILED: {base}: {e:#}");
                Ok(Flow::Go(None))
            }
        },
    })?;
    if stopped {
        bail!(build::STOPPED);
    }
    Ok((ok, bad))
}

/// Does a package file's version match the tree version? arch-native sometimes
/// published a dotted pkgrel (1.2-3.1) for the same sources as 1.2-3.
fn same_build_version(file_ver: &str, tree_ver: &str) -> bool {
    if file_ver == tree_ver {
        return true;
    }
    match (file_ver.rsplit_once('-'), tree_ver.rsplit_once('-')) {
        (Some((fv, frel)), Some((tv, trel))) => fv == tv && frel.split('.').next() == Some(trel),
        _ => false,
    }
}

/// Take over packages another builder (arch-native) already built, instead of
/// compiling them again: for every tree package not yet built by buildbot, the
/// files `dir` has at the tree's version are re-signed with buildbot's key and
/// published in one go. arch-native only built the split packages a client
/// had installed, so missing siblings (python-tests, sqlite-doc) don't stop
/// the import; they come with the package's next build.
pub fn import_builds(cfg: &Config, state: &mut State, dir: &Path) -> Result<()> {
    let tree = Tree::load(cfg)?;
    let mut available: Vec<(String, String, PathBuf)> = vec![];
    for e in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let p = e?.path();
        let n = p.file_name().unwrap().to_string_lossy().to_string();
        if !repo::is_package_file(&n) {
            continue;
        }
        if let Some((name, ver)) = repo::parse_filename(&n) {
            available.push((name, ver, p));
        }
    }
    let (mut files, mut imported, mut partial, mut absent) = (vec![], vec![], vec![], 0);
    for p in tree.pkgs.values() {
        let ver = p.info.full_version();
        if state.pkgs.get(&p.base).and_then(|s| s.built.as_deref()) == Some(ver.as_str()) {
            continue;
        }
        let mut found = vec![];
        let mut missing = vec![];
        for name in p.info.pkgnames.iter().filter(|n| !n.ends_with("-debug")) {
            match available.iter().find(|(n, v, _)| n == name && same_build_version(v, &ver)) {
                Some((_, _, path)) => found.push(path.clone()),
                None => missing.push(name.clone()),
            }
        }
        if found.is_empty() {
            absent += 1;
            continue;
        }
        if !missing.is_empty() {
            partial.push(format!("{} (without {})", p.base, missing.join(" ")));
        }
        files.extend(found);
        imported.push((p.base.clone(), ver));
    }
    if !files.is_empty() {
        println!("importing {} package(s), {} file(s); re-signing with buildbot's key...", imported.len(), files.len());
        repo::publish(cfg, &files)?;
        for (base, ver) in &imported {
            let st = state.pkg(base);
            st.built = Some(ver.clone());
            st.untested = true;
            st.portable = None;
            st.build_failed = None;
        }
    }
    println!("imported {} · not built there at this version {} · of those imported, partial {}", imported.len(), absent, partial.len());
    if !partial.is_empty() {
        println!("imported without some split packages (they come with the next build):");
        for l in &partial {
            println!("  {l}");
        }
    }
    println!("everything not imported builds normally (`buildbot build` or the daemon)");
    Ok(())
}

// ---------------------------------------------------------------------------
// bumps
// ---------------------------------------------------------------------------

/// Copy of a tree package to roll back to.
struct Backup {
    dir: PathBuf,
    saved: PathBuf,
}

impl Backup {
    fn take(cfg: &Config, pkg_dir: &Path) -> Result<Backup> {
        let name = pkg_dir.file_name().unwrap().to_string_lossy().to_string();
        let saved = cfg.work().join(format!("backup-{name}"));
        // Whole or not at all: recover() restores from whatever is there.
        let tmp = cfg.work().join(format!("tmp-backup-{name}"));
        util::remove_dir(&saved)?;
        util::remove_dir(&tmp)?;
        util::run(Command::new("cp").arg("-a").arg(pkg_dir).arg(&tmp))?;
        std::fs::rename(&tmp, &saved)?;
        Ok(Backup { dir: pkg_dir.to_path_buf(), saved })
    }
    fn restore(&self) -> Result<()> {
        util::remove_dir(&self.dir)?;
        util::run(Command::new("cp").arg("-a").arg(&self.saved).arg(&self.dir))?;
        self.discard()
    }
    fn discard(&self) -> Result<()> {
        util::remove_dir(&self.saved)
    }
}

/// Record a failed build. Network trouble counts only the fifth time.
pub fn note_failure(state: &mut State, base: &str, version: String, f: build::Failed) {
    if f.reason == crate::cancel::CANCELLED {
        println!("  cancelled (not marked failed: a newer version or `buildbot build {base}` builds it)");
        return;
    }
    let st = state.pkg(base);
    if f.transient {
        st.transient += 1;
        if st.transient < 5 {
            println!("  network trouble ({}), will retry next cycle", f.reason);
            return;
        }
    }
    st.build_failed = Some(Failure {
        version,
        reason: f.reason,
        log: f.log.display().to_string(),
        at: util::now(),
        pkgbuild: String::new(),
        // Network failures that kept happening: try again in 6 hours.
        retry_at: if f.transient { util::now() + 6 * 3600 } else { 0 },
    });
}

/// Put `new` (a directory in work/) in place of a tree package, whole or
/// not at all: killed halfway, the next buildbot puts the old one back.
pub fn swap(cfg: &Config, pkg_dir: &Path, new: &Path) -> Result<()> {
    let backup = Backup::take(cfg, pkg_dir)?;
    util::remove_dir(pkg_dir)?;
    util::run(Command::new("mv").arg("-T").arg(new).arg(pkg_dir))?;
    own(pkg_dir)?;
    backup.discard()
}

/// A tree package belongs to root and everyone can read it.
fn own(dir: &Path) -> Result<()> {
    if util::am_root() {
        util::run(Command::new("chown").args(["-R", "root:root"]).arg(dir))?;
    }
    util::run(Command::new("chmod").args(["-R", "u+rwX,go+rX,go-w"]).arg(dir))
}

/// Replace a top-level `key=value` line in a build file.
pub fn set_var(text: &str, key: &str, value: &str) -> Option<String> {
    let prefix = format!("{key}=");
    let mut found = false;
    let out: Vec<String> = text
        .lines()
        .map(|l| {
            if !found && l.starts_with(&prefix) {
                found = true;
                format!("{key}={value}")
            } else {
                l.to_string()
            }
        })
        .collect();
    found.then(|| out.join("\n") + "\n")
}

/// The checksum array that starts on this line of a build file.
pub fn sums_name(l: &str) -> Option<&str> {
    let (name, _) = l.split_once("=(")?;
    let algo = name.split('_').next().unwrap_or("");
    (["md5sums", "sha1sums", "sha224sums", "sha256sums", "sha384sums", "sha512sums", "b2sums", "cksums"].contains(&algo)
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
    .then_some(name)
}

/// The checksum arrays `package-build sums` printed, in place of the
/// build file's (where the first one was).
pub fn splice_sums(text: &str, sums: &str) -> Option<String> {
    let sums = sums.trim();
    if sums.is_empty() {
        return None;
    }
    let mut out = vec![];
    let mut placed = false;
    let mut depth = 0i32;
    for l in text.lines() {
        if depth > 0 {
            depth += l.matches('(').count() as i32 - l.matches(')').count() as i32;
            continue;
        }
        if sums_name(l).is_some() {
            depth = l.matches('(').count() as i32 - l.matches(')').count() as i32;
            if !placed {
                out.push(sums.to_string());
                placed = true;
            }
            continue;
        }
        out.push(l.to_string());
    }
    placed.then(|| out.join("\n") + "\n")
}

/// Why a build file can't be bumped mechanically, if it can't.
fn unbumpable(text: &str) -> Option<&'static str> {
    let pkgver = text.lines().find(|l| l.starts_with("pkgver="))?;
    if pkgver.contains('$') || pkgver.contains('`') {
        return Some("pkgver is computed from other variables");
    }
    if text.contains("pkgver()") {
        return Some("pkgver() function (VCS package)");
    }
    // A commit spelled from pkgver (`#commit=v$pkgver`, or
    // `_commit=${pkgver##*+}`) moves with the bump; a literal hash doesn't.
    let commits = text.split("#commit=").skip(1).map(|r| r.split(['"', '\'', ')', ' ', '\n']).next().unwrap_or(""));
    let vars = text.lines().filter_map(|l| l.strip_prefix("_commit="));
    if commits.chain(vars).any(|v| !follows_pkgver(text, v)) {
        return Some("source is pinned to a commit");
    }
    None
}

/// Whether a build file value is spelled from pkgver, directly or through one
/// variable defined from it.
fn follows_pkgver(text: &str, value: &str) -> bool {
    if value.contains("pkgver") {
        return true;
    }
    value.split('$').skip(1).any(|r| {
        let name: String = r.trim_start_matches('{').chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
        !name.is_empty()
            && text.lines().any(|l| l.strip_prefix(&format!("{name}=")).is_some_and(|d| d.contains("pkgver")))
    })
}

/// Edit the tree copy to `version`: pkgver, pkgrel=1, fresh checksums.
/// Move a package that follows a branch to `commit`: its `_commit=` line if
/// it pins one, then the pkgver its own pkgver() gives for it.
fn apply_commit(cfg: &Config, pkg: &Pkg, commit: &str) -> Result<()> {
    let pb = util::build_file(&pkg.dir);
    let mut text = std::fs::read_to_string(&pb)?;
    let pinned = text.lines().any(|l| l.strip_prefix("_commit=").is_some_and(|v| releases::is_commit(v.trim_matches(['"', '\'']))));
    if pinned {
        text = set_var(&text, "_commit", commit).context("no _commit= line")?;
        std::fs::write(&pb, &text)?;
    } else if !releases::is_vcs(&pkg.base) {
        bail!("can't auto-bump: no _commit= line to move to {commit}");
    }
    if !text.contains("pkgver()") {
        bail!("can't auto-bump: no pkgver() to name the build after its commit");
    }
    // Fetch and let pkgver() run, as the build user (no build, no prepare()).
    let work = cfg.work().join(format!("sums-{}", pkg.base));
    util::remove_dir(&work)?;
    util::copy_dir(&pkg.dir, &work)?;
    std::fs::create_dir_all(cfg.sources())?;
    util::chown(&cfg.build_user, &work)?;
    util::chown(&cfg.build_user, &cfg.sources())?;
    let package_build = |args: &[&str]| {
        util::output(util::as_user(&cfg.build_user, cfg.package_build.to_str().unwrap_or("package-build")).args(args).arg("--sources").arg(cfg.sources()).current_dir(&work))
    };
    // A checksum on the git source itself (libyuv) changes with the commit:
    // the new ones go in first, or the fetch below fails its check.
    let mut r = Ok(String::new());
    if text.lines().any(|l| l.contains("sums=(") && !l.contains("'SKIP'")) {
        r = package_build(&["sums"]);
        if let Some(t) = r.as_ref().ok().and_then(|sums| splice_sums(&text, sums)) {
            text = t;
            std::fs::write(util::build_file(&work), &text)?;
            util::chown(&cfg.build_user, &work)?;
        }
    }
    // package-build prints the version pkgver() gives.
    let r = r.and_then(|_| package_build(&["pkgver"]));
    util::remove_dir(&work)?;
    let printed = match r {
        Ok(out) => out,
        Err(e) => bail!("updpkgsums failed (new source not downloadable?): {}", e.to_string().lines().last().unwrap_or("")),
    };
    let pkgver = printed.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
    if !pkgver.contains(&commit[..7]) {
        bail!("can't auto-bump: pkgver() gives {pkgver}, which doesn't carry the commit ({})", &commit[..7]);
    }
    let text = set_var(&text, "pkgver", &pkgver).context("no pkgver= line")?;
    let text = set_var(&text, "pkgrel", "1").context("no pkgrel= line")?;
    let text = never_lower(&text, &pkg.info.epoch, &pkg.info.pkgver, &pkgver)?;
    std::fs::write(&pb, text)?;
    srcinfo::generate(cfg, &pkg.dir)?;
    Ok(())
}

/// An older commit, or one of a rewritten branch, can have a version that
/// sorts below the published one, which no client would take: epoch+1.
fn never_lower(text: &str, epoch: &str, old: &str, new: &str) -> Result<String> {
    if !util::vercmp(new, old).is_lt() {
        return Ok(text.to_string());
    }
    let next = (epoch.parse::<u64>().unwrap_or(0) + 1).to_string();
    match set_var(text, "epoch", &next) {
        Some(t) => Ok(t),
        None => {
            let rel = text.lines().find(|l| l.starts_with("pkgrel=")).context("no pkgrel= line")?;
            Ok(text.replacen(&format!("\n{rel}\n"), &format!("\n{rel}\nepoch={next}\n"), 1))
        }
    }
}

/// The checksum arrays for the build file in `dir`: `package-build sums`
/// downloads the new sources, so run it as the build user.
pub fn fresh_sums(cfg: &Config, base: &str, dir: &Path) -> Result<String> {
    let work = cfg.work().join(format!("sums-{base}"));
    util::remove_dir(&work)?;
    util::copy_dir(dir, &work)?;
    std::fs::create_dir_all(cfg.sources())?;
    util::chown(&cfg.build_user, &work)?;
    util::chown(&cfg.build_user, &cfg.sources())?;
    let r = util::output(util::as_user(&cfg.build_user, cfg.package_build.to_str().unwrap_or("package-build")).arg("sums").arg("--sources").arg(cfg.sources()).current_dir(&work));
    util::remove_dir(&work)?;
    match r {
        Ok(s) => Ok(s),
        // (The message names updpkgsums: the daemon retries on it.)
        Err(e) => bail!("updpkgsums failed (new source not downloadable?): {}", e.to_string().lines().last().unwrap_or("")),
    }
}

fn apply_bump(cfg: &Config, pkg: &Pkg, version: &str) -> Result<()> {
    if releases::is_commit(version) {
        return apply_commit(cfg, pkg, version);
    }
    let pb = util::build_file(&pkg.dir);
    let text = std::fs::read_to_string(&pb)?;
    if let Some(why) = unbumpable(&text) {
        bail!("can't auto-bump: {why}");
    }
    let text = set_var(&text, "pkgver", version).context("no pkgver= line")?;
    let text = set_var(&text, "pkgrel", "1").context("no pkgrel= line")?;
    std::fs::write(&pb, text)?;

    let sums = fresh_sums(cfg, &pkg.base, &pkg.dir)?;
    let text = std::fs::read_to_string(&pb)?;
    let text = splice_sums(&text, &sums).context("updpkgsums failed: no checksum arrays in the build file")?;
    std::fs::write(&pb, text)?;
    let info = srcinfo::generate(cfg, &pkg.dir)?;
    if info.pkgver != version {
        bail!("the build file still reports pkgver {} after the bump", info.pkgver);
    }
    Ok(())
}

/// Packages with `rebuild_with` in their SETTINGS get pkgrel+1 (so the next
/// build takes them) when one of those packages has published a new version
/// since. The first time, the versions are only noted.
pub fn rebuild_with(cfg: &Config, state: &mut State) -> Result<()> {
    let tree = Tree::load(cfg)?;
    let wants: Vec<(String, Vec<String>)> = tree.pkgs.values().filter(|p| !p.settings.rebuild_with.is_empty()).map(|p| (p.base.clone(), p.settings.rebuild_with.clone())).collect();
    for (base, changed) in rebuilds_due(state, &wants) {
        println!("{base}: rebuilding for {}", changed.join(", "));
        crate::treegit::note(format!("{base}: pkgrel+1, rebuilt for {}", changed.join(", ")));
        bump_pkgrel(cfg, &tree.pkgs[&base])?;
    }
    state.save(cfg)
}

/// Which of `wants` (a package and what it's rebuilt with) are due, with
/// what changed, noting the current versions for next time.
fn rebuilds_due(state: &mut State, wants: &[(String, Vec<String>)]) -> Vec<(String, Vec<String>)> {
    let mut due = vec![];
    for (base, with) in wants {
        let now: BTreeMap<String, String> = with.iter().filter_map(|b| state.pkgs.get(b).and_then(|s| s.built.clone()).map(|v| (b.clone(), v))).collect();
        let before = std::mem::replace(&mut state.pkg(base).built_with, now.clone());
        if !before.is_empty() && before != now {
            due.push((base.clone(), now.iter().filter(|(b, v)| before.get(*b) != Some(*v)).map(|(b, v)| format!("{b} {v}")).collect()));
        }
    }
    due
}

/// Raise pkgrel by one (rebuild against a new dependency).
fn bump_pkgrel(cfg: &Config, pkg: &Pkg) -> Result<()> {
    let pb = util::build_file(&pkg.dir);
    let text = std::fs::read_to_string(&pb)?;
    let cur: u64 = pkg.info.pkgrel.split('.').next().unwrap_or("1").parse().unwrap_or(1);
    let text = set_var(&text, "pkgrel", &(cur + 1).to_string()).context("no pkgrel= line")?;
    std::fs::write(&pb, text)?;
    srcinfo::generate(cfg, &pkg.dir)?;
    Ok(())
}

/// Published package files for a base at its published version.
pub fn published_files(cfg: &Config, state: &State, pkg: &Pkg) -> Vec<PathBuf> {
    let Some(ver) = state.pkgs.get(&pkg.base).and_then(|s| s.built.clone()) else { return vec![] };
    std::fs::read_dir(if pkg.host { cfg.host_repo_dir() } else { cfg.repo() })
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    let n = p.file_name().unwrap().to_string_lossy().to_string();
                    !n.ends_with(".sig")
                        && repo::parse_filename(&n).is_some_and(|(name, v)| same_build_version(&v, &ver) && pkg.info.pkgnames.contains(&name))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub enum BumpOutcome {
    Published,
    Failed(String),
    /// Went (or must go) through staging instead.
    Staged(bool),
}

/// Bump a package to an upstream version, build, and publish — or roll back.
/// Big releases (and ABI changes with dependents) go through staging.
pub fn bump(cfg: &Config, state: &mut State, base: &str, version: &str, kind: Kind) -> Result<BumpOutcome> {
    let tree = Tree::load(cfg)?;
    let pkg = tree.get(base).with_context(|| format!("'{base}' is not in the tree"))?.clone();
    let commit = util::pkgbuild_id(&pkg.dir);
    if must_stage(cfg, &pkg, kind) {
        return Ok(BumpOutcome::Staged(stage(cfg, state, &pkg.base, Some(version))?));
    }
    println!("bumping {} {} -> {} ({})", pkg.base, pkg.info.pkgver, version, kind.as_str());
    let backup = Backup::take(cfg, &pkg.dir)?;
    let fail = |state: &mut State, reason: String, log: String, retry_in: u64| -> Result<BumpOutcome> {
        backup.restore()?;
        println!("  bump FAILED, rolled back: {reason}");
        let retry_at = if retry_in > 0 { util::now() + retry_in } else { 0 };
        state.pkg(base).bump_failed = Some(Failure {
            version: version.into(),
            reason: reason.clone(),
            log,
            at: util::now(),
            pkgbuild: commit.clone(),
            retry_at,
        });
        Ok(BumpOutcome::Failed(reason))
    };
    if let Err(e) = apply_bump(cfg, &pkg, version) {
        // A download failure often means the release tag appeared before the
        // tarball did: try again in 6 hours rather than waiting for the next release.
        let retry = if e.to_string().contains("updpkgsums failed") { 6 * 3600 } else { 0 };
        return fail(state, e.to_string(), String::new(), retry);
    }
    let tree = Tree::load(cfg)?;
    let bumped = tree.pkgs[&pkg.base].clone();
    let ch = main_chroot(cfg)?;
    let built = match build::build(cfg, &ch, &bumped)? {
        Ok(b) => b,
        Err(f) if f.reason == build::STOPPED => {
            backup.restore()?;
            println!("  stopped, rolled back (not marked failed: it's tried again)");
            bail!(build::STOPPED)
        }
        Err(f) => {
            let retry = if f.transient { 3600 } else { 0 };
            return fail(state, f.reason, f.log.display().to_string(), retry);
        }
    };
    // Did the library ABI change under packages that link it?
    let old = build::sonames(cfg, &published_files(cfg, state, &pkg))?;
    let new = build::sonames(cfg, &built.files)?;
    let gone: Vec<String> = old.iter().filter(|s| !new.contains(s)).cloned().collect();
    let users = if gone.is_empty() { BTreeSet::new() } else { linkers(cfg, state, &tree, &pkg.base, &gone)? };
    if !users.is_empty() {
        println!("  library versions changed ({}; {} tree package(s) link them): going through staging", gone.join(" "), users.len());
        backup.restore()?;
        return Ok(BumpOutcome::Staged(stage(cfg, state, &pkg.base, Some(version))?));
    }
    if let Some((linked, dep, ships)) = stale_links(cfg, state, &tree, &bumped, &built.files)?.first() {
        println!("  links {linked}, but buildbot's {dep} ships {ships}: going through staging with {dep}");
        backup.restore()?;
        let bumps = BTreeMap::from([(pkg.base.clone(), version.to_string())]);
        return Ok(BumpOutcome::Staged(stage_with(cfg, state, dep, &pkg.base, &bumps)?));
    }
    backup.discard()?;
    repo::publish(cfg, &built.files)?;
    repo::prune(cfg, &cfg.repo())?;
    let st = state.pkg(&pkg.base);
    st.built = Some(bumped.info.full_version());
    st.untested = built.untested;
    st.flags = built.flags.clone();
    st.portable = built.portable.then(|| bumped.info.full_version());
    st.bump_failed = None;
    note_autofixed(state, &pkg.base, &built.autofixed);
    let st = state.pkg(&pkg.base);
    st.build_failed = None;
    st.transient = 0;
    println!("  ok, published {}", bumped.info.full_version());
    Ok(BumpOutcome::Published)
}

/// Does a bump of this package have to go through staging?
/// Toolchain packages (glibc, gcc, ...) every program depends on: they're
/// only published through staging with the smoke test, however they're built.
fn is_toolchain(cfg: &Config, base: &str) -> bool {
    cfg.toolchain.iter().any(|t| t == base)
}

pub fn must_stage(cfg: &Config, pkg: &Pkg, kind: Kind) -> bool {
    kind == Kind::Major || cfg.always_stages(&pkg.base) || pkg.is_kernel() || is_toolchain(cfg, &pkg.base)
}

/// Remember a build's automatic fixes for `buildbot status`.
pub fn note_autofixed(state: &mut State, base: &str, fixes: &[String]) {
    if !fixes.is_empty() {
        state.autofixed.insert(base.to_string(), (fixes.join("; "), util::now()));
    }
}

// ---------------------------------------------------------------------------
// staging
// ---------------------------------------------------------------------------

/// Stage a package: optionally bump it to `version`, rebuild it and everything
/// in the tree that depends on it (pkgrel+1) in a separate chroot and repo,
/// and publish the whole set at once only if all of it built. Otherwise roll
/// everything back and record the package as held.
pub fn stage(cfg: &Config, state: &mut State, base: &str, version: Option<&str>) -> Result<bool> {
    let tree = Tree::load(cfg)?;
    let pkg = tree.get(base).with_context(|| format!("'{base}' is not in the tree"))?.clone();
    let mut set = rebuild_set(cfg, state, &tree, &pkg)?;
    if let Some(v) = version {
        let mut was = pkg.clone();
        if let Some((old, _)) = crate::follow::raised(cfg, base) {
            was.info.pkgver = old;
        }
        set.extend(series_modules(&tree, &was, v, &crate::files::of_buildbot(cfg)));
    }
    set.insert(pkg.base.clone());
    let bumps: BTreeMap<String, String> = version.map(|v| (pkg.base.clone(), v.to_string())).into_iter().collect();
    let smoke = set.iter().any(|b| is_toolchain(cfg, b));
    stage_set(cfg, state, &pkg.base, &bumps, set, smoke, &[], false)
}

/// Stage `dep` and what goes with it, plus `base` (which may not have been
/// published yet, so isn't found as a linker). `base` names the run.
fn stage_with(cfg: &Config, state: &mut State, dep: &str, base: &str, bumps: &BTreeMap<String, String>) -> Result<bool> {
    let tree = Tree::load(cfg)?;
    let d = tree.get(dep).with_context(|| format!("'{dep}' is not in the tree"))?.clone();
    // buildbot's published build of the dependency is right; only `base` got the
    // wrong one. Put the published packages in the staging repo (which the
    // staging chroot prefers) and rebuild just `base`. Rebuilding the
    // dependency and everything else that uses it gains nothing.
    let seed = published_files(cfg, state, &d);
    if seed.is_empty() {
        let mut set = rebuild_set(cfg, state, &tree, &d)?;
        set.insert(d.base.clone());
        set.insert(base.to_string());
        let smoke = set.iter().any(|b| is_toolchain(cfg, b));
        return stage_set(cfg, state, base, bumps, set, smoke, &[], false);
    }
    let set = BTreeSet::from([base.to_string()]);
    let smoke = is_toolchain(cfg, base);
    stage_set(cfg, state, base, bumps, set, smoke, &seed, false)
}

/// Bump several related packages together (e.g. a qt6 release: base and
/// modules) and publish them at once, so clients never get half the set.
pub fn stage_group(cfg: &Config, state: &mut State, bumps: &BTreeMap<String, String>) -> Result<bool> {
    let set: BTreeSet<String> = bumps.keys().cloned().collect();
    let first = bumps.keys().next().context("empty group")?.clone();
    stage_set(cfg, state, &first, bumps, set, false, &[], true)
}

/// The toolchain: rebuild cfg.toolchain in order through staging, with a
/// smoke test before publishing.
pub fn toolchain(cfg: &Config, state: &mut State) -> Result<bool> {
    let tree = Tree::load(cfg)?;
    let missing: Vec<&String> = cfg.toolchain.iter().filter(|t| tree.get(t).is_none()).collect();
    if !missing.is_empty() {
        bail!("toolchain packages not in the tree yet: {:?} (buildbot add them first)", missing);
    }
    let set: BTreeSet<String> = cfg.toolchain.iter().map(|t| tree.get(t).unwrap().base.clone()).collect();
    let first = cfg.toolchain[0].clone();
    stage_set(cfg, state, &first, &BTreeMap::new(), set, true, &[], false)
}

/// `buildbot stage --dry-run`: what staging `base` would rebuild with it.
pub fn stage_preview(cfg: &Config, state: &State, base: &str) -> Result<BTreeSet<String>> {
    let tree = Tree::load(cfg)?;
    let pkg = tree.get(base).with_context(|| format!("'{base}' is not in the tree"))?.clone();
    let mut set = rebuild_set(cfg, state, &tree, &pkg)?;
    // A held release is what staging it would take.
    if let Some(h) = state.pkgs.get(&pkg.base).and_then(|s| s.held_major.as_ref()).filter(|h| !h.upstream.is_empty()) {
        set.extend(series_modules(&tree, &pkg, &h.upstream, &crate::files::of_buildbot(cfg)));
    }
    Ok(set)
}

/// Tree packages with files in a directory of `pkg` named for its series
/// (usr/lib/python3.14/): modules for it, which a release of another series
/// (`version`) doesn't look at. They are rebuilt with it whether or not they
/// say they need it (python-cffi names python-pycparser, xcb-proto nothing).
fn series_modules(tree: &Tree, pkg: &Pkg, version: &str, files: &[(String, Vec<String>)]) -> BTreeSet<String> {
    let old = series(&pkg.info.full_version());
    if old.is_empty() || old == series(version) {
        return BTreeSet::new();
    }
    let mut dirs = BTreeSet::new();
    for (_, paths) in files.iter().filter(|(n, _)| pkg.info.pkgnames.contains(n)) {
        for p in paths {
            let parts: Vec<&str> = p.split('/').collect();
            if let Some(i) = parts[..parts.len() - 1].iter().position(|c| c.contains(&old)) {
                dirs.insert(format!("{}/", parts[..=i].join("/")));
            }
        }
    }
    let prov = tree.providers();
    files
        .iter()
        .filter(|(_, paths)| paths.iter().any(|p| dirs.iter().any(|d| p.starts_with(d.as_str()))))
        .filter_map(|(n, _)| prov.get(n).cloned())
        .filter(|b| *b != pkg.base)
        .collect()
}

/// What must be rebuilt along with `pkg`: tree packages that need it to run,
/// plus any whose published binaries link one of its libraries (declared or
/// not). Their own dependents don't: a rebuild doesn't
/// change what those see.
fn rebuild_set(cfg: &Config, state: &State, tree: &Tree, pkg: &Pkg) -> Result<BTreeSet<String>> {
    let mut set = tree.runtime_dependents(&pkg.base);
    let mut cache = ElfCache::sonames(cfg);
    let mut sonames = vec![];
    for f in published_files(cfg, state, pkg) {
        sonames.extend(cache.get(cfg, &f)?);
    }
    cache.save(cfg)?;
    if !sonames.is_empty() {
        set.extend(linkers(cfg, state, tree, &pkg.base, &sonames)?);
    }
    Ok(set)
}

/// Tree packages the build installed in another upstream version than buildbot
/// publishes: (name, version used, tree package, buildbot's version). A changed soname is
/// caught by stale_links, but ffmpeg 9.0 -> 9.1 keeps libavcodec.so.63, and
/// mpv built against 9.1 refuses to start on 9.0.
fn built_against_other(cfg: &Config, state: &State, tree: &Tree, pkg: &Pkg, log: &Path) -> Vec<(String, String, String, String)> {
    let _ = cfg;
    let text = std::fs::read_to_string(log).unwrap_or_default();
    // Runtime dependencies only: what it was compiled against and loads.
    let prov = tree.providers();
    let deps: BTreeSet<String> = pkg.info.runtime_deps.iter().filter_map(|d| prov.get(d)).filter(|b| **b != pkg.base).cloned().collect();
    let mut out = vec![];
    for line in text.lines().filter(|l| l.starts_with("Packages (")) {
        for tok in line.split_whitespace().skip(2) {
            let Some((name, used)) = split_name_version(tok) else { continue };
            let Some(p) = tree.get(name) else { continue };
            if !deps.contains(&p.base) || !p.info.pkgnames.iter().any(|n| n == name) {
                continue;
            }
            let Some(ours) = state.pkgs.get(&p.base).and_then(|s| s.built.clone()) else { continue };
            // Built against a newer one than clients get. The other way round
            // is how libraries are meant to work.
            if release(&ours) != release(used) && util::vercmp(used, &ours).is_gt() {
                out.push((name.to_string(), used.to_string(), p.base.clone(), ours));
            }
        }
    }
    out
}

/// "ffmpeg-2:9.1-1.1" -> ("ffmpeg", "2:9.1-1.1").
fn split_name_version(tok: &str) -> Option<(&str, &str)> {
    let (rest, _rel) = tok.rsplit_once('-')?;
    let (name, _ver) = rest.rsplit_once('-')?;
    Some((name, &tok[name.len() + 1..]))
}

/// "2:9.1-1.1" -> "2:9.1": the upstream release, without pkgrel.
fn release(v: &str) -> &str {
    v.rsplit_once('-').map_or(v, |(r, _)| r)
}

/// Sonames the published build of `pkg` ships that the new `files` don't.
pub fn dropped_sonames(cfg: &Config, state: &State, pkg: &Pkg, files: &[PathBuf]) -> Result<Vec<String>> {
    let mut cache = ElfCache::sonames(cfg);
    let mut old = BTreeSet::new();
    for f in published_files(cfg, state, pkg) {
        old.extend(cache.get(cfg, &f)?.into_iter().filter(|n| !n.contains('@')));
    }
    let mut new = BTreeSet::new();
    for f in files {
        new.extend(cache.get(cfg, f)?.into_iter().filter(|n| !n.contains('@')));
    }
    cache.save(cfg)?;
    Ok(old.difference(&new).cloned().collect())
}

/// Libraries a new build of `pkg` links in another version than buildbot ships
/// them: (linked, tree package, buildbot's soname). A build that links
/// libjxl.so.0.12 when buildbot publishes libjxl 0.13 is one clients couldn't run.
fn stale_links(cfg: &Config, state: &State, tree: &Tree, pkg: &Pkg, files: &[PathBuf]) -> Result<Vec<(String, String, String)>> {
    let mut needed = BTreeSet::new();
    let mut ncache = ElfCache::needed(cfg);
    for f in files {
        needed.extend(ncache.get(cfg, f)?);
    }
    ncache.save(cfg)?;
    // Its own private libraries (java's libnet.so) aren't the tree's.
    for f in files {
        let listing = repo::listing(f).unwrap_or_default();
        for l in listing.lines() {
            needed.remove(l.rsplit('/').next().unwrap_or(l));
        }
    }
    let mut cache = ElfCache::sonames(cfg);
    let mut ships = vec![];
    for dep in tree.deps_of(&pkg.base, &tree.providers()) {
        let mut names = vec![];
        for f in published_files(cfg, state, &tree.pkgs[&dep]) {
            names.extend(cache.get(cfg, &f)?);
        }
        ships.push((dep, names));
    }
    cache.save(cfg)?;
    Ok(stale_among(&needed, &ships))
}

/// The `needed` libraries that a dependency ships in another version, and none
/// in the one linked: rust's own libLLVM.so.23.1-rust-1.100.1-stable says
/// nothing about a link to llvm-libs' libLLVM.so.23.1.
fn stale_among(needed: &BTreeSet<String>, ships: &[(String, Vec<String>)]) -> Vec<(String, String, String)> {
    let mut stale = vec![];
    for n in needed.iter().filter(|n| !ships.iter().any(|(_, names)| names.contains(n))) {
        for (dep, names) in ships {
            // A symbol version the library no longer defines.
            if let Some((lib, _)) = n.split_once('@') {
                let defs: Vec<&str> = names.iter().filter_map(|s| s.strip_prefix(&format!("{lib}@"))).collect();
                if !defs.is_empty() {
                    stale.push((n.clone(), dep.clone(), format!("{lib}@{}", defs.join(","))));
                }
            } else if let Some(s) = names.iter().find(|s| !s.contains('@') && soname_stem(s) == soname_stem(n)) {
                stale.push((n.clone(), dep.clone(), s.clone()));
            }
        }
    }
    stale
}

/// Which tree package ships which library, from the published files, read
/// once for a whole run of `undeclared_links`.
struct Shipped(BTreeMap<String, BTreeSet<String>>);

impl Shipped {
    fn load(cfg: &Config, state: &State, tree: &Tree) -> Result<Shipped> {
        let mut by_name: BTreeMap<String, Vec<(String, PathBuf)>> = BTreeMap::new();
        for dir in [cfg.repo(), cfg.host_repo_dir()] {
            for p in std::fs::read_dir(dir).into_iter().flatten().filter_map(|e| e.ok().map(|e| e.path())) {
                let n = p.file_name().unwrap().to_string_lossy().to_string();
                if !n.ends_with(".sig")
                    && let Some((name, v)) = repo::parse_filename(&n)
                {
                    by_name.entry(name).or_default().push((v, p));
                }
            }
        }
        let mut cache = ElfCache::sonames(cfg);
        // Its own cache: each one forgets the files its directory lacks.
        let mut host_cache = ElfCache::load(cfg.data_dir.join("state/elf-sonames-host.json"), |cfg, f| build::sonames(cfg, &[f.to_path_buf()]), cfg.host_repo_dir());
        let mut m: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for p in tree.pkgs.values() {
            let Some(ver) = state.pkgs.get(&p.base).and_then(|s| s.built.as_deref()) else { continue };
            let host = if p.host { cfg.host_repo_dir() } else { cfg.repo() };
            for name in &p.info.pkgnames {
                for (v, f) in by_name.get(name).map(Vec::as_slice).unwrap_or_default() {
                    if same_build_version(v, ver) && f.parent() == Some(host.as_path()) {
                        let c = if p.host { &mut host_cache } else { &mut cache };
                        for s in c.get(cfg, f)?.into_iter().filter(|s| !s.contains('@')) {
                            m.entry(s).or_default().insert(p.base.clone());
                        }
                    }
                }
            }
        }
        cache.save(cfg)?;
        host_cache.save(cfg)?;
        Ok(Shipped(m))
    }
}

/// Libraries a build of `pkg` links that a tree package ships which it
/// doesn't depend on, directly or through its dependencies: (library, the
/// package that ships it). On a system without that package it won't start.
fn undeclared_links(cfg: &Config, tree: &Tree, shipped: &Shipped, pkg: &Pkg, files: &[PathBuf]) -> Result<Vec<(String, String)>> {
    let mut ncache = ElfCache::needed(cfg);
    let mut needed = BTreeSet::new();
    for f in files {
        needed.extend(ncache.get(cfg, f)?.into_iter().filter(|n| !n.contains('@')));
    }
    ncache.save(cfg)?;
    for f in files {
        let listing = repo::listing(f).unwrap_or_default();
        for l in listing.lines() {
            needed.remove(l.rsplit('/').next().unwrap_or(l));
        }
    }
    needed.retain(|n| !pkg.settings.links_ok.contains(n));
    if needed.is_empty() {
        return Ok(vec![]);
    }
    let prov = tree.providers();
    let mut closure = BTreeSet::from([pkg.base.clone()]);
    let mut todo = vec![pkg.base.clone()];
    while let Some(b) = todo.pop() {
        for d in tree.pkgs.get(&b).map(|p| p.info.runtime_deps.as_slice()).unwrap_or_default() {
            if let Some(x) = prov.get(d)
                && closure.insert(x.clone())
            {
                todo.push(x.clone());
            }
        }
    }
    Ok(needed
        .into_iter()
        .filter_map(|n| {
            let owners = shipped.0.get(&n)?;
            if owners.iter().any(|o| closure.contains(o)) { None } else { Some((n, owners.first()?.clone())) }
        })
        .collect())
}

/// The runtime dependency cycle a package of `pkg` is part of, by package
/// name ("tzdata -> glibc -> tzdata"): such packages can't be installed one
/// after the other.
fn runtime_cycle(tree: &Tree, pkg: &Pkg) -> Option<String> {
    let mut deps: BTreeMap<&str, &[String]> = BTreeMap::new();
    let mut provided: BTreeMap<&str, &str> = BTreeMap::new();
    for p in tree.pkgs.values() {
        for n in &p.info.pkgnames {
            deps.insert(n, p.info.pkg_depends.get(n).unwrap_or(&p.info.base_depends));
            for v in p.info.pkg_provides.get(n).unwrap_or(&p.info.base_provides) {
                provided.entry(v).or_insert(n);
            }
        }
    }
    let name = |d: &str| deps.get_key_value(d).map(|(k, _)| *k).or_else(|| provided.get(d).copied());
    for start in &pkg.info.pkgnames {
        // Breadth first, so the cycle told is the shortest one.
        let mut from: BTreeMap<&str, &str> = BTreeMap::new();
        let mut todo = std::collections::VecDeque::from([start.as_str()]);
        while let Some(n) = todo.pop_front() {
            for d in deps.get(n).copied().unwrap_or_default().iter().filter_map(|d| name(d)) {
                if d == start && n != start {
                    let mut path = vec![start.as_str()];
                    let mut at = n;
                    while at != start {
                        path.push(at);
                        at = from.get(at).copied().unwrap_or(start);
                    }
                    path.push(start);
                    path.reverse();
                    return Some(path.join(" -> "));
                }
                if d != start && !from.contains_key(d) {
                    from.insert(d, n);
                    todo.push_back(d);
                }
            }
        }
    }
    None
}

/// What a published build's dependency list gets wrong, into the state for
/// `buildbot status`: libraries it links without their package, and a cycle.
pub fn note_dep_faults(cfg: &Config, state: &mut State, tree: &Tree, pkg: &Pkg, files: &[PathBuf]) {
    let undeclared = match Shipped::load(cfg, state, tree).and_then(|sh| undeclared_links(cfg, tree, &sh, pkg, files)) {
        Ok(v) => v.into_iter().map(|(lib, from)| format!("{lib} from {from}")).collect(),
        Err(e) => {
            println!("  warning: libraries not checked: {e:#}");
            vec![]
        }
    };
    let cycle = runtime_cycle(tree, pkg);
    for u in &undeclared {
        println!("  links {u} without depending on it");
    }
    if let Some(c) = &cycle {
        println!("  dependency cycle: {c}");
    }
    let st = state.pkg(&pkg.base);
    st.undeclared = undeclared;
    st.cycle = cycle;
}

/// `buildbot check-links`, second part: (pkgbase, what is wrong) for every
/// published package that links a tree library without depending on its
/// package, or depends on itself. Settings that accept one leave it out.
pub fn check_deps(cfg: &Config, state: &State, only: &[String]) -> Result<Vec<(String, String)>> {
    let tree = Tree::load(cfg)?;
    let shipped = Shipped::load(cfg, state, &tree)?;
    let mut out = vec![];
    for p in tree.pkgs.values().filter(|p| only.is_empty() || only.contains(&p.base)) {
        for (lib, from) in undeclared_links(cfg, &tree, &shipped, p, &published_files(cfg, state, p))? {
            out.push((p.base.clone(), format!("links {lib} from {from} without depending on it")));
        }
        if !p.settings.cycle_ok
            && let Some(c) = runtime_cycle(&tree, p)
        {
            out.push((p.base.clone(), format!("dependency cycle: {c}")));
        }
    }
    Ok(out)
}

/// `buildbot check-links`: published packages that link another version of a
/// tree library than buildbot ships (stale_links), as (pkgbase, linked, dep, ships).
pub fn check_links(cfg: &Config, state: &State, only: &[String]) -> Result<Vec<(String, String, String, String)>> {
    let tree = Tree::load(cfg)?;
    let mut out = vec![];
    for p in tree.pkgs.values().filter(|p| only.is_empty() || only.contains(&p.base)) {
        for (linked, dep, ships) in stale_links(cfg, state, &tree, p, &published_files(cfg, state, p))? {
            out.push((p.base.clone(), linked, dep, ships));
        }
    }
    Ok(out)
}

/// "libjxl.so.0.12" -> "libjxl".
fn soname_stem(s: &str) -> &str {
    s.split_once(".so").map_or(s, |(stem, _)| stem)
}

/// Tree packages (other than `base`) whose published files link any of `sonames`.
pub fn linkers(cfg: &Config, state: &State, tree: &Tree, base: &str, sonames: &[String]) -> Result<BTreeSet<String>> {
    let mut cache = ElfCache::needed(cfg);
    let mut set = BTreeSet::new();
    for p in tree.pkgs.values().filter(|p| p.base != base) {
        for f in published_files(cfg, state, p) {
            if cache.get(cfg, &f)?.iter().any(|n| sonames.contains(n)) {
                set.insert(p.base.clone());
                break;
            }
        }
    }
    cache.save(cfg)?;
    Ok(set)
}

/// The first line of a build file that runs pacman (or pacman-key, expac),
/// comments aside.
pub fn calls_pacman(pkgbuild: &Path) -> Option<String> {
    let text = std::fs::read_to_string(pkgbuild).ok()?;
    text.lines().map(str::trim).filter(|l| !l.starts_with('#')).find(|l| {
        l.split(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_')).any(|w| w == "pacman" || w == "pacman-key" || w == "expac")
            && (l.contains("pacman -") || l.contains("pacman-key ") || l.contains("expac "))
    }).map(String::from)
}

/// "3.14" of "1:3.14.10-2".
fn series(v: &str) -> String {
    let v = v.split_once(':').map_or(v, |(_, v)| v);
    let v = v.split('-').next().unwrap_or(v);
    v.split('.').take(2).collect::<Vec<_>>().join(".")
}

/// DT_NEEDED (or SONAMEs) of published package files, cached on disk:
/// reading them means extracting every package. Keyed by file name, size and
/// mtime, since a same-version rebuild reuses the name.
struct ElfCache {
    map: BTreeMap<String, Vec<String>>,
    dirty: bool,
    path: PathBuf,
    read: fn(&Config, &Path) -> Result<Vec<String>>,
    /// Where the files are: one that's gone from there is forgotten.
    dir: PathBuf,
}

impl ElfCache {
    fn needed(cfg: &Config) -> ElfCache {
        Self::load(cfg.needed_cache(), build::needed, cfg.repo())
    }

    fn sonames(cfg: &Config) -> ElfCache {
        Self::load(cfg.sonames_cache(), |cfg, f| build::sonames(cfg, &[f.to_path_buf()]), cfg.repo())
    }

    fn load(path: PathBuf, read: fn(&Config, &Path) -> Result<Vec<String>>, dir: PathBuf) -> ElfCache {
        let map = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        ElfCache { map, dirty: false, path, read, dir }
    }

    fn key(f: &Path) -> Option<String> {
        let m = std::fs::metadata(f).ok()?;
        let mtime = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
        Some(format!("{}|{}|{mtime}", f.file_name()?.to_string_lossy(), m.len()))
    }

    fn get(&mut self, cfg: &Config, f: &Path) -> Result<Vec<String>> {
        let Some(k) = Self::key(f) else { return Ok(vec![]) };
        if let Some(v) = self.map.get(&k) {
            return Ok(v.clone());
        }
        let v = (self.read)(cfg, f)?;
        self.map.insert(k, v.clone());
        self.dirty = true;
        Ok(v)
    }

    fn save(&mut self, _cfg: &Config) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        // Forget files that are no longer there.
        let present: BTreeSet<String> = std::fs::read_dir(&self.dir)
            .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().to_string())).collect())
            .unwrap_or_default();
        self.map.retain(|k, _| k.split('|').next().is_some_and(|n| present.contains(n)));
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string(&self.map)?)?;
        std::fs::rename(&tmp, &self.path)?;
        self.dirty = false;
        Ok(())
    }
}

/// The staging engine. `bumps` maps pkgbase -> new upstream version; every
/// other package in `set` gets pkgrel+1. `base` names the run in messages
/// (and is the package marked held when there are no bumps).
/// How long a rebuild that failed in staging waits before it's tried again
/// (sooner when its build file changes).
const REBUILD_RETRY_SECS: u64 = 7 * 86400;

/// Can a staging run still publish anything after `failed` failed? Not when
/// it's all or nothing (`partial` is for related bumps), and not when another
/// package of the run is going to the same new version: those were released
/// together (a qt6 release) and stay together.
fn run_is_lost(failed: &str, bumps: &BTreeMap<String, String>, partial: bool) -> bool {
    let Some(v) = bumps.get(failed) else { return true };
    !partial || bumps.iter().any(|(b, w)| b != failed && w == v)
}

/// `partial`: the set is bumps that merely depend on each other. One that
/// fails is rolled back alone and the rest is published, unless that would
/// split a release (see run_is_lost) or strand what links a library.
#[allow(clippy::too_many_arguments)]
fn stage_set(
    cfg: &Config,
    state: &mut State,
    base: &str,
    bumps: &BTreeMap<String, String>,
    set: BTreeSet<String>,
    smoke: bool,
    seed: &[PathBuf],
    partial: bool,
) -> Result<bool> {
    let tree = Tree::load(cfg)?;
    let commits: BTreeMap<String, String> = set
        .iter()
        .map(|b| (b.clone(), util::pkgbuild_id(&tree.pkgs[b].dir)))
        .collect();
    let what: Vec<String> = bumps.iter().map(|(b, v)| format!("{b} -> {v}")).collect();
    println!(
        "staging {}: {} package(s) to rebuild together",
        if what.is_empty() { base.to_string() } else { what.join(", ") },
        set.len()
    );

    // 1. Back up and edit the tree: bump what has a new version, pkgrel+1 for
    //    the rest (so clients take the rebuilds).
    let backups: Vec<Backup> = set.iter().map(|b| Backup::take(cfg, &tree.pkgs[b].dir)).collect::<Result<_>>()?;
    let restore_all = |backups: &[Backup]| -> Result<()> {
        for b in backups {
            b.restore()?;
        }
        Ok(())
    };
    let base_version = tree.pkgs.get(base).map(|p| p.info.full_version()).unwrap_or_default();
    let hold = |state: &mut State, failed: Vec<String>, reason: String, why: BTreeMap<String, String>, logs: &BTreeMap<String, String>| {
        println!("  staging FAILED, nothing published, tree rolled back: {reason}");
        let held: Vec<(String, String)> = if bumps.is_empty() {
            vec![(base.to_string(), String::new())]
        } else {
            bumps.iter().map(|(b, v)| (b.clone(), v.clone())).collect()
        };
        for (b, v) in held {
            state.pkg(&b).held_major = Some(Held {
                upstream: v,
                failed: failed.clone(),
                reason: reason.clone(),
                at: util::now(),
                pkgbuild: commits.get(&b).cloned().unwrap_or_default(),
                why: why.clone(),
                ids: failed.iter().filter(|f| **f != b).filter_map(|f| Some((f.clone(), commits.get(f)?.clone()))).collect(),
                already: vec![],
            });
        }
        if bumps.is_empty() {
            // A rebuild, not a release: the tree's version stays unbuilt, and
            // would be built and staged again every cycle.
            state.pkg(base).build_failed = Some(Failure {
                version: base_version.clone(),
                reason: why.get(base).or_else(|| why.values().next()).cloned().unwrap_or_else(|| reason.clone()),
                log: logs.get(base).or_else(|| logs.values().next()).cloned().unwrap_or_default(),
                at: util::now(),
                pkgbuild: String::new(),
                retry_at: util::now() + REBUILD_RETRY_SECS,
            });
        }
    };
    let none = BTreeMap::new();
    for b in &set {
        let p = &tree.pkgs[b];
        let r = match bumps.get(b) {
            // The official tree's change brought it to that version.
            Some(v) if crate::follow::raised(cfg, b).is_some_and(|(_, to)| to == *v) => Ok(()),
            Some(v) => apply_bump(cfg, p, v),
            None => bump_pkgrel(cfg, p),
        };
        if let Err(e) = r {
            restore_all(&backups)?;
            hold(state, vec![b.clone()], format!("{b}: {e}"), BTreeMap::new(), &none);
            return Ok(false);
        }
    }

    // 2.-4. Build the set in its own chroot. An error there (the chroot
    //       can't be updated, say) rolls back and holds like a failed build.
    let run = match stage_build(cfg, &set, smoke, seed, bumps, partial, &commits) {
        Ok(r) => r,
        Err(e) => {
            restore_all(&backups)?;
            util::remove_dir(&cfg.staging())?;
            hold(state, vec![base.to_string()], format!("{e:#}"), BTreeMap::new(), &none);
            return Ok(false);
        }
    };
    let StageRun { failed, built, versions, why, logs, lost, broke } = run;
    let sdir = cfg.staging();

    // 5. All or nothing; related bumps: all that built, when that's safe.
    let ok = failed.is_empty();
    let rest = !ok && !lost && partial && !built.is_empty() && {
        let kept: BTreeSet<&String> = built.iter().map(|(b, _)| b).collect();
        // A package that only waited for a failed one can share its release
        // with one that built.
        let mut safe = !failed.iter().any(|f| bumps.get(f).is_some_and(|v| kept.iter().any(|k| bumps.get(*k) == Some(v))));
        for (b, res) in &built {
            let gone = dropped_sonames(cfg, state, &tree.pkgs[b], &res.files)?;
            if !gone.is_empty() && linkers(cfg, state, &tree, b, &gone)?.iter().any(|u| !kept.contains(u)) {
                println!("  {b} no longer ships {}, which packages outside what built link", gone.join(", "));
                safe = false;
            }
        }
        safe
    };
    if ok || rest {
        let files: Vec<PathBuf> = built.iter().flat_map(|(_, r)| r.files.clone()).collect();
        repo::publish(cfg, &files)?;
        repo::prune(cfg, &cfg.repo())?;
        for (name, b) in set.iter().zip(&backups) {
            if built.iter().any(|(x, _)| x == name) { b.discard()? } else { b.restore()? }
        }
        let tree = Tree::load(cfg)?;
        for (b, res) in &built {
            let st = state.pkg(b);
            st.built = Some(tree.pkgs[b].info.full_version());
            st.untested = res.untested;
            st.flags = res.flags.clone();
            st.portable = res.portable.then(|| tree.pkgs[b].info.full_version());
            note_autofixed(state, b, &res.autofixed);
            let st = state.pkg(b);
            st.build_failed = None;
            st.bump_failed = None;
            st.held_major = None;
            st.transient = 0;
        }
        // What failed stays on its old version; what only waited for it is
        // tried again at the next check.
        for b in &failed {
            let (Some(v), Some(log)) = (bumps.get(b), logs.get(b)) else { continue };
            let st = state.pkg(b);
            st.held_major = None;
            st.bump_failed = Some(Failure {
                version: v.clone(),
                reason: why.get(b).cloned().unwrap_or_default(),
                log: log.clone(),
                at: util::now(),
                pkgbuild: commits.get(b).cloned().unwrap_or_default(),
                retry_at: 0,
            });
        }
        state.save(cfg)?;
        Kept::clear(cfg);
        if ok {
            println!("  staging ok: published {} package(s) together", built.len());
        } else {
            println!("  staging: published {} package(s) together; rolled back {}", built.len(), failed.join(", "));
        }
    } else {
        restore_all(&backups)?;
        // The next attempt at this takes what built from here.
        if let Err(e) = Kept::save(cfg, bumps, &commits, &built, &versions, &sdir.join("repo")) {
            println!("  (what built couldn't be kept for the next attempt: {e:#})");
        } else if !built.is_empty() {
            println!("  kept the {} that built for the next attempt", built.len());
        }
        // Stopped says nothing about the release: it isn't held.
        if why.values().any(|w| w == build::STOPPED) {
            util::remove_dir(&sdir)?;
            println!("  stopped, nothing published, tree rolled back (not marked failed: it's tried again)");
            bail!(build::STOPPED);
        }
        let reason = if lost && failed.len() < set.len() {
            format!("{} failed, the run stopped there", failed.join(", "))
        } else {
            format!("{} of {} failed", failed.len(), set.len())
        };
        hold(state, failed.clone(), reason, why, &logs);
        util::remove_dir(&sdir)?;
        // The hold stands whatever comes of this.
        if let Some(b) = broke {
            state.save(cfg)?;
            if fails_already(cfg, &b)? {
                for v in bumps.keys() {
                    if let Some(h) = &mut state.pkg(v).held_major {
                        h.already = vec![b.clone()];
                    }
                }
            }
        }
    }
    util::remove_dir(&sdir)?;
    Ok(ok || rest)
}

/// Does a package that failed in a staging run fail as the tree has it too,
/// against what is published now? Then the new release didn't break it. An
/// error or network trouble says nothing, and counts as no.
fn fails_already(cfg: &Config, base: &str) -> Result<bool> {
    println!("  building {base} without the new version, to see whether that broke it");
    let run = || -> Result<Result<build::Built, build::Failed>> {
        let ch = main_chroot(cfg)?;
        let tree = Tree::load(cfg)?;
        build::build(cfg, &ch, tree.pkgs.get(base).context("it is not in the tree")?)
    };
    match run() {
        Ok(Ok(b)) => {
            for f in &b.files {
                let _ = std::fs::remove_file(f);
                let _ = std::fs::remove_file(format!("{}.sig", f.display()));
            }
            println!("    it builds: the new version breaks it");
            Ok(false)
        }
        Ok(Err(f)) if f.reason == build::STOPPED => bail!(build::STOPPED),
        Ok(Err(f)) if f.transient => {
            println!("    can't tell: {}", f.reason);
            Ok(false)
        }
        Ok(Err(f)) => {
            println!("    it fails without it too: {} (log: {})", f.reason, f.log.display());
            Ok(true)
        }
        Err(e) => {
            println!("    can't tell: {e:#}");
            Ok(false)
        }
    }
}

/// What a failed staging run built, kept so the next attempt at the same
/// releases builds only the rest (a 130-package run that fails at the 120th
/// is otherwise hours thrown away, every time).
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Kept {
    at: u64,
    bumps: BTreeMap<String, String>,
    pkgs: BTreeMap<String, KeptPkg>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct KeptPkg {
    version: String,
    /// util::pkgbuild_id of its build file before the run's edits.
    pkgbuild: String,
    files: Vec<String>,
    log: String,
    untested: bool,
    autofixed: Vec<String>,
    flags: BTreeMap<String, String>,
    portable: bool,
}

/// Kept builds older than this aren't used: too much around them has moved.
const KEPT_SECS: u64 = 7 * 86400;

impl Kept {
    fn dir(cfg: &Config) -> PathBuf {
        cfg.data_dir.join("staging-kept")
    }

    /// What the last failed attempt at exactly these releases left.
    fn load(cfg: &Config, bumps: &BTreeMap<String, String>) -> Kept {
        let k: Kept = std::fs::read_to_string(Self::dir(cfg).join("kept.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        if k.bumps != *bumps || util::now().saturating_sub(k.at) > KEPT_SECS { Kept::default() } else { k }
    }

    /// The kept build of `base`, if it is of this version and build file and
    /// its files are all there.
    fn take(&self, cfg: &Config, base: &str, version: &str, id: Option<&String>) -> Option<build::Built> {
        let k = self.pkgs.get(base).filter(|k| k.version == version && Some(&k.pkgbuild) == id)?;
        let files: Vec<PathBuf> = k.files.iter().map(|f| Self::dir(cfg).join(f)).collect();
        (!files.is_empty() && files.iter().all(|f| f.is_file())).then(|| build::Built {
            files,
            log: PathBuf::from(&k.log),
            untested: k.untested,
            autofixed: k.autofixed.clone(),
            flags: k.flags.clone(),
            portable: k.portable,
        })
    }

    /// Keep `built` (its files are in the staging repo `srepo`) in place of
    /// whatever was kept before.
    fn save(cfg: &Config, bumps: &BTreeMap<String, String>, ids: &BTreeMap<String, String>, built: &[(String, build::Built)], versions: &BTreeMap<String, String>, srepo: &Path) -> Result<()> {
        let (dir, new) = (Self::dir(cfg), cfg.data_dir.join("staging-kept.new"));
        util::remove_dir(&new)?;
        // Nothing built (the run didn't start): what was kept stays.
        if built.is_empty() {
            return Ok(());
        }
        std::fs::create_dir_all(&new)?;
        let mut k = Kept { at: util::now(), bumps: bumps.clone(), pkgs: BTreeMap::new() };
        for (b, res) in built {
            let (Some(version), Some(id)) = (versions.get(b), ids.get(b)) else { continue };
            let mut files = vec![];
            for f in &res.files {
                let name = f.file_name().unwrap().to_string_lossy().to_string();
                std::fs::copy(srepo.join(&name), new.join(&name)).with_context(|| format!("keeping {name}"))?;
                files.push(name);
            }
            k.pkgs.insert(b.clone(), KeptPkg {
                version: version.clone(),
                pkgbuild: id.clone(),
                files,
                log: res.log.display().to_string(),
                untested: res.untested,
                autofixed: res.autofixed.clone(),
                flags: res.flags.clone(),
                portable: res.portable,
            });
        }
        std::fs::write(new.join("kept.json"), serde_json::to_string(&k)?)?;
        util::remove_dir(&dir)?;
        std::fs::rename(&new, &dir)?;
        Ok(())
    }

    fn clear(cfg: &Config) {
        let _ = util::remove_dir(&Self::dir(cfg));
    }
}

/// Packages of a staging run that can't install what they need to build, in
/// the staging chroot as it starts, with native's reason. What the run itself
/// will provide (a package of the set, or a name one provides) doesn't count:
/// that comes as it builds.
pub fn unmet_deps(cfg: &Config, ch: &Chroot, tree: &Tree, order: &[String]) -> Vec<(String, String)> {
    let ours: BTreeSet<&str> = order
        .iter()
        .filter_map(|b| tree.pkgs.get(b))
        .flat_map(|p| p.info.pkgnames.iter().chain(&p.info.provides).map(String::as_str))
        .collect();
    let name = |d: &str| d.split(['<', '>', '=']).next().unwrap_or(d).trim().to_string();
    let mut out = vec![];
    for b in order {
        let Some(p) = tree.pkgs.get(b) else { continue };
        let deps = build::build_deps(p);
        if deps.is_empty() {
            continue;
        }
        let Ok(o) = build::native(cfg, &ch.root()).args(["install", "-n", "--asdeps", "--needed"]).args(&deps).stdin(std::process::Stdio::null()).output() else { continue };
        if o.status.success() {
            continue;
        }
        let text = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        // "native: A needs B, which no repo has" / "native: no repo has B"
        let Some(line) = text.lines().find(|l| l.contains("no repo has")) else { continue };
        let line = line.trim().trim_start_matches("native:").trim();
        let (who, what) = match line.split_once(" needs ") {
            Some((a, rest)) => (name(a), name(rest.split(',').next().unwrap_or(rest))),
            None => (String::new(), name(line.rsplit("no repo has").next().unwrap_or(""))),
        };
        if ours.contains(who.as_str()) || ours.contains(what.as_str()) {
            continue;
        }
        out.push((b.clone(), line.to_string()));
    }
    out
}

/// Why a staging run skipped a package.
pub const DEP_FAILED_FIRST: &str = "a package it needs failed first";

/// What a staging run's builds came to.
struct StageRun {
    failed: Vec<String>,
    built: Vec<(String, build::Built)>,
    /// The version each of `built` was built at.
    versions: BTreeMap<String, String>,
    /// Why each of `failed` failed, and its log.
    why: BTreeMap<String, String>,
    logs: BTreeMap<String, String>,
    /// It stopped at a failure: nothing of it could be published any more.
    lost: bool,
    /// The package that stopped it, when that only was rebuilt for the new
    /// version and its build itself failed.
    broke: Option<String>,
}

/// Staging steps 2-4: a copy of the main chroot with the staging repo on top,
/// the set built in dependency order (each result installed for the next), and
/// the toolchain smoke test. Stops at the first failure that leaves nothing to
/// publish (see run_is_lost): the rest would be hours of builds to throw away.
fn stage_build(cfg: &Config, set: &BTreeSet<String>, smoke: bool, seed: &[PathBuf], bumps: &BTreeMap<String, String>, partial: bool, ids: &BTreeMap<String, String>) -> Result<StageRun> {
    // 2. Separate chroot (copy of the main one) with the staging repo on top.
    let main = main_chroot(cfg)?;
    let sdir = cfg.staging();
    util::remove_dir(&sdir)?;
    let srepo = sdir.join("repo");
    let ch = Chroot { dir: sdir.join("chroot"), extra: vec![(cfg.staging_name(), srepo.clone())], slot: 0 };
    std::fs::create_dir_all(&ch.dir)?;
    util::run(Command::new("cp").args(["-a", "--reflink=auto"]).arg(main.root()).arg(ch.root()))?;
    // Signed like buildbot's repo: native in the chroot checks them.
    crate::index::ensure(cfg, &srepo, &cfg.staging_name(), cfg.sign)?;
    if !seed.is_empty() {
        repo::publish_to(cfg, &srepo, &cfg.staging_name(), seed, cfg.sign)?;
    }

    // 3. Build in order. Skip packages whose dependencies failed.
    let tree = Tree::load(cfg)?;
    let prov = tree.providers();
    let (order, _) = tree.build_order(set);
    let mut run = StageRun { failed: vec![], built: vec![], versions: BTreeMap::new(), why: BTreeMap::new(), logs: BTreeMap::new(), lost: false, broke: None };
    // Before hours of builds: can every one of them install what it needs?
    let unmet = unmet_deps(cfg, &ch, &tree, &order);
    if !unmet.is_empty() {
        for (b, why) in &unmet {
            println!("    {b} couldn't install what it needs to build: {why}");
            run.why.insert(b.clone(), why.clone());
            run.failed.push(b.clone());
        }
        println!("  not starting: {} of the {} would fail hours in", unmet.len(), order.len());
        run.lost = true;
        return Ok(run);
    }
    let kept = Kept::load(cfg, bumps);
    let mut reused: BTreeSet<String> = BTreeSet::new();
    for b in &order {
        if tree.deps_of(b, &prov).iter().any(|d| run.failed.contains(d)) {
            println!("  skip {b}: a dependency failed");
            run.why.insert(b.clone(), DEP_FAILED_FIRST.into());
            run.failed.push(b.clone());
            continue;
        }
        let p = &tree.pkgs[b];
        // The last attempt built it, from this build file, and what it needs
        // from the set was built then too, from the build files of now.
        let same = |d: &String| kept.pkgs.get(d).is_some_and(|k| Some(&k.version) == tree.pkgs.get(d).map(|p| p.info.full_version()).as_ref() && Some(&k.pkgbuild) == ids.get(d));
        // One that comes after it (a cycle) it never had.
        let on_kept = tree.deps_of(b, &prov).iter().filter(|d| set.contains(*d)).all(|d| reused.contains(d) || same(d) || !run.versions.contains_key(d) && !run.failed.contains(d));
        if let Some(res) = kept.take(cfg, b, &p.info.full_version(), ids.get(b)).filter(|_| on_kept) {
            println!("  {} {}: kept from the last attempt", b, p.info.full_version());
            let placed = repo::publish_to(cfg, &srepo, &cfg.staging_name(), &res.files, cfg.sign)?;
            force_install(cfg, &ch, &placed);
            run.versions.insert(b.clone(), p.info.full_version());
            run.built.push((b.clone(), res));
            reused.insert(b.clone());
            continue;
        }
        build::update_staging_chroot(cfg, &ch)?;
        // In a cycle, what its tests run on may come after it: the old
        // build of that can't run them, so they aren't run.
        let late: Vec<&String> = p.info.test_only.iter().filter_map(|d| prov.get(d)).filter(|d| set.contains(*d) && !run.versions.contains_key(*d)).collect();
        let untested;
        let p = if late.is_empty() || !build::runs_checks(cfg, p) {
            println!("  building {} {}", b, p.info.full_version());
            p
        } else {
            println!("  building {} {} (tests not run: {} is built after it)", b, p.info.full_version(), late[0]);
            untested = Pkg { settings: Settings { tests: Some(false), ..p.settings.clone() }, ..p.clone() };
            &untested
        };
        match build::build(cfg, &ch, p)? {
            Ok(res) => {
                let placed = repo::publish_to(cfg, &srepo, &cfg.staging_name(), &res.files, cfg.sign)?;
                // Same-version rebuilds don't upgrade; install them explicitly
                // where the chroot already has that package.
                force_install(cfg, &ch, &placed);
                run.versions.insert(b.clone(), p.info.full_version());
                run.built.push((b.clone(), res));
            }
            Err(f) => {
                if f.reason != build::STOPPED {
                    println!("    FAILED: {} (log: {})", f.reason, f.log.display());
                }
                run.why.insert(b.clone(), f.reason.clone());
                run.logs.insert(b.clone(), f.log.display().to_string());
                run.failed.push(b.clone());
                if f.reason == build::STOPPED {
                    run.lost = true;
                    break;
                }
                if run_is_lost(b, bumps, partial) {
                    let left = order.len() - run.built.len() - run.failed.len();
                    if left > 0 {
                        println!("  nothing of this run can be published now: not building the other {left}");
                    }
                    run.lost = true;
                    run.broke = (!f.transient && !bumps.is_empty() && !bumps.contains_key(b)).then(|| b.clone());
                    break;
                }
            }
        }
    }

    // 4. Smoke test (toolchain only).
    if run.failed.is_empty() && smoke {
        build::update_staging_chroot(cfg, &ch)?;
        if let Err(e) = smoke_test(cfg, &ch) {
            run.failed.push(format!("smoke test: {e}"));
        }
    }

    Ok(run)
}

/// Install package files whose names are installed in the chroot.
pub fn force_install(cfg: &Config, ch: &Chroot, files: &[PathBuf]) {
    let installed = build::installed(cfg, &ch.root());
    let todo: Vec<&PathBuf> = files
        .iter()
        .filter(|f| {
            repo::parse_filename(&f.file_name().unwrap().to_string_lossy())
                .is_some_and(|(n, _)| installed.contains(n.as_str()))
        })
        .collect();
    if !todo.is_empty() {
        let _ = util::output(build::native(cfg, &ch.root()).args(["install", "-y"]).args(todo));
    }
}

/// Compile and run C, C++, an autotools project and (if present) Rust in the
/// staging chroot with the freshly built toolchain.
pub fn smoke_test(cfg: &Config, ch: &Chroot) -> Result<()> {
    let script = r#"set -e
cd "$(mktemp -d)"
printf '#include <stdio.h>\nint main(void){puts("c ok");return 0;}\n' > t.c
gcc -O2 t.c -o tc && ./tc
printf '#include <iostream>\nint main(){std::cout<<"c++ ok\\n";}\n' > t.cpp
g++ -O2 t.cpp -o tcpp && ./tcpp
mkdir at && cd at && cp ../t.c .
printf 'AC_INIT([t],[1])\nAM_INIT_AUTOMAKE([foreign])\nAC_PROG_CC\nAC_CONFIG_FILES([Makefile])\nAC_OUTPUT\n' > configure.ac
printf 'bin_PROGRAMS = t\nt_SOURCES = t.c\n' > Makefile.am
autoreconf -i >/dev/null 2>&1 && ./configure >/dev/null && make >/dev/null && ./t
echo "autotools ok"
if command -v rustc >/dev/null; then
  printf 'fn main(){println!("rust ok");}\n' > r.rs && rustc r.rs -o r && ./r
fi
"#;
    let out = util::output(&mut build::in_chroot(cfg, &ch.root(), &[], "/tmp", &["bash", "-c", script])?)?;
    print!("{}", out.lines().map(|l| format!("    {l}\n")).collect::<String>());
    Ok(())
}

// ---------------------------------------------------------------------------
// Rust target fix
// ---------------------------------------------------------------------------

/// Rewrite cargo output paths so the build file works with an explicit
/// CARGO_BUILD_TARGET. `target/${CARGO_BUILD_TARGET:-.}/release` is
/// `target/./release` when no target is set, so the build file keeps working
/// everywhere. Returns the new text if anything changed.
pub fn rust_fix_text(text: &str) -> Option<String> {
    if !text.contains("cargo") {
        return None;
    }
    let t = "${CARGO_BUILD_TARGET:-.}";
    let mut out = text.to_string();
    for (from, to) in [
        ("target/release", format!("target/{t}/release")),
        ("target/debug", format!("target/{t}/debug")),
        ("$CARGO_TARGET_DIR/release", format!("$CARGO_TARGET_DIR/{t}/release")),
        ("${CARGO_TARGET_DIR}/release", format!("${{CARGO_TARGET_DIR}}/{t}/release")),
        ("\"$CARGO_TARGET_DIR\"/release", format!("\"$CARGO_TARGET_DIR\"/{t}/release")),
    ] {
        // Don't touch paths that already name a target.
        out = out.replace(&from.to_string(), &to).replace(&format!("{t}/{t}"), t);
    }
    (out != text).then_some(out)
}

/// Apply the Rust fix to tree packages. Returns the bases changed.
pub fn rust_fix(cfg: &Config, names: &[String], dry_run: bool) -> Result<Vec<String>> {
    let tree = Tree::load(cfg)?;
    let mut changed = vec![];
    for p in tree.pkgs.values() {
        if !names.is_empty() && !names.contains(&p.base) {
            continue;
        }
        if p.settings.local_changes.iter().any(|c| c == "rust-target") {
            continue;
        }
        let pb = util::build_file(&p.dir);
        let text = std::fs::read_to_string(&pb)?;
        let uses_cargo = text.contains("cargo build") || text.contains("cargo install") || text.contains("cargo auditable");
        if !uses_cargo {
            continue;
        }
        let new = rust_fix_text(&text);
        if dry_run {
            println!("{}: {}", p.base, if new.is_some() { "paths would be rewritten" } else { "no paths to rewrite (will still get target-cpu)" });
        } else {
            if let Some(n) = new {
                std::fs::write(&pb, n)?;
                srcinfo::generate(cfg, &p.dir)?;
            }
            let mut o = p.settings.clone();
            o.local_changes.push("rust-target".into());
            o.write(&p.dir)?;
        }
        changed.push(p.base.clone());
    }
    Ok(changed)
}

/// Names the build host's system has or should have that no tree package
/// provides (`host_system`).
pub fn host_missing(cfg: &Config) -> Result<Vec<String>> {
    let prov = Tree::load(cfg)?.providers();
    Ok(crate::track::host_names(cfg).into_iter().filter(|n| !prov.contains_key(n)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree_pkg(name: &str, deps: &[&str], alone: bool) -> (String, Pkg) {
        let mut settings = crate::settings::Settings::new();
        settings.alone = alone;
        let info = crate::srcinfo::SrcInfo { pkgbase: name.into(), pkgnames: vec![name.into()], deps: deps.iter().map(|d| d.to_string()).collect(), ..Default::default() };
        (name.into(), Pkg { base: name.into(), dir: PathBuf::new(), info, settings, host: false, target: None, first: false, beside_first: false })
    }

    #[test]
    fn pool_builds_side_by_side_but_after_dependencies_and_alone_ones_alone() {
        let tree = Tree { pkgs: [tree_pkg("a", &[], false), tree_pkg("b", &["a"], false), tree_pkg("c", &[], false), tree_pkg("d", &[], true), tree_pkg("e", &[], false)].into(), broken: BTreeMap::new(), clients: None };
        let cfg = Config { parallel_builds: 2, ..Config::default() };
        let ch = Chroot { dir: PathBuf::from("/nonexistent"), extra: vec![], slot: 0 };
        let log = std::sync::Mutex::new(Vec::<(String, bool, usize)>::new());
        let work = |ch: &Chroot, p: &Pkg| {
            log.lock().unwrap().push((p.base.clone(), true, ch.slot));
            std::thread::sleep(std::time::Duration::from_millis(60));
            log.lock().unwrap().push((p.base.clone(), false, ch.slot));
        };
        let order: Vec<String> = ["a", "b", "c", "d", "e"].map(String::from).to_vec();
        let mut done = vec![];
        pool(&cfg, &tree, &ch, order, &work, |ev| {
            if let Ev::Done(b, ()) = ev {
                done.push(b.to_string());
            }
            Ok(Flow::Go(None))
        })
        .unwrap();
        assert_eq!(done.len(), 5);
        let log = log.into_inner().unwrap();
        let (mut now, mut most) = (std::collections::BTreeSet::new(), 0);
        let pos = |b: &str, start: bool| log.iter().position(|e| e.0 == b && e.1 == start).unwrap();
        for (b, start, slot) in &log {
            assert!(*slot >= 1, "workers never use the main slot");
            if *start {
                now.insert(b.clone());
                most = most.max(now.len());
                assert!(!(now.len() > 1 && now.contains("d")), "d builds alone: {now:?}");
            } else {
                now.remove(b);
            }
        }
        assert_eq!(most, 2, "two at once, never more");
        assert!(pos("b", true) > pos("a", false), "b waits for a");
    }

    #[test]
    fn pool_waits_for_the_running_builds_when_asked() {
        let tree = Tree { pkgs: [tree_pkg("a", &[], false), tree_pkg("b", &[], false), tree_pkg("c", &[], false)].into(), broken: BTreeMap::new(), clients: None };
        let cfg = Config { parallel_builds: 2, ..Config::default() };
        let ch = Chroot { dir: PathBuf::from("/nonexistent"), extra: vec![], slot: 0 };
        let work = |_: &Chroot, _: &Pkg| std::thread::sleep(std::time::Duration::from_millis(40));
        let mut seen = vec![];
        pool(&cfg, &tree, &ch, ["a", "b", "c"].map(String::from).to_vec(), &work, |ev| {
            Ok(match ev {
                Ev::Start(b, running) => {
                    seen.push((b.to_string(), running));
                    if b == "b" && running > 0 { Flow::Wait } else { Flow::Go(None) }
                }
                Ev::Done(..) => Flow::Go(None),
            })
        })
        .unwrap();
        assert_eq!(seen, [("a".to_string(), 0), ("b".to_string(), 1), ("b".to_string(), 0), ("c".to_string(), 1)]);
    }

    #[test]
    fn pool_a_cycle_doesnt_hold_up_the_rest() {
        // x and y need each other; the order put x first. z needs neither.
        let tree = Tree { pkgs: [tree_pkg("x", &["y"], false), tree_pkg("y", &["x"], false), tree_pkg("z", &[], false)].into(), broken: BTreeMap::new(), clients: None };
        let cfg = Config { parallel_builds: 2, ..Config::default() };
        let ch = Chroot { dir: PathBuf::from("/nonexistent"), extra: vec![], slot: 0 };
        let started = std::sync::Mutex::new(Vec::<String>::new());
        let work = |_: &Chroot, p: &Pkg| {
            started.lock().unwrap().push(p.base.clone());
            std::thread::sleep(std::time::Duration::from_millis(60));
        };
        let mut first_done = None;
        pool(&cfg, &tree, &ch, ["x", "y", "z"].map(String::from).to_vec(), &work, |ev| {
            if let Ev::Done(b, ()) = ev {
                first_done.get_or_insert(b.to_string());
            }
            Ok(Flow::Go(None))
        })
        .unwrap();
        let mut started = started.into_inner().unwrap();
        started[..2].sort();
        assert_eq!(started, ["x", "z", "y"], "x and z side by side, y after x");
    }

    #[test]
    fn old_lists_are_told_from_what_a_repo_keeps() {
        for f in ["buildbot.db", "buildbot.db.tar.gz", "buildbot.db.tar.gz.sig", "buildbot.db.sig", "buildbot.db.tar.gz.old", "buildbot.files", "buildbot.files.tar.gz", "buildbot.files.tar.gz.lck"] {
            assert!(is_old_list(f, "buildbot"), "{f}");
        }
        for f in ["index.toml", "index.toml.sig", "flags.toml", "files.d", "buildbot.asc", "buildbot-host.db", "buildbot.dbx", "buildbot.database-1-1-any.native.tar.zst", "db-6.2-1-x86_64.native.tar.zst"] {
            assert!(!is_old_list(f, "buildbot"), "{f}");
        }
        assert!(is_old_list("buildbot-host.db", "buildbot-host"));
    }

    #[test]
    fn a_failed_run_keeps_what_built_for_the_same_releases() {
        let c = Config { data_dir: std::env::temp_dir().join(format!("buildbot-kept-{}", std::process::id())), ..Default::default() };
        let _ = std::fs::remove_dir_all(&c.data_dir);
        let srepo = c.data_dir.join("srepo");
        std::fs::create_dir_all(&srepo).unwrap();
        std::fs::write(srepo.join("a-1-2-any.native.tar.zst"), "x").unwrap();
        let built = vec![("a".to_string(), build::Built { files: vec![PathBuf::from("/gone/a-1-2-any.native.tar.zst")], log: PathBuf::from("/log"), untested: true, autofixed: vec![], flags: BTreeMap::new(), portable: false })];
        let bumps = BTreeMap::from([("python".to_string(), "3.15.3".to_string())]);
        let ids = BTreeMap::from([("a".to_string(), "id1".to_string())]);
        let versions = BTreeMap::from([("a".to_string(), "1-2".to_string())]);
        Kept::save(&c, &bumps, &ids, &built, &versions, &srepo).unwrap();
        let k = Kept::load(&c, &bumps);
        let got = k.take(&c, "a", "1-2", Some(&"id1".to_string())).unwrap();
        assert!(got.untested && got.files[0].is_file());
        assert!(k.take(&c, "a", "1-3", Some(&"id1".to_string())).is_none(), "another version");
        assert!(k.take(&c, "a", "1-2", Some(&"id2".to_string())).is_none(), "its build file changed");
        assert!(Kept::load(&c, &BTreeMap::from([("python".to_string(), "3.15.4".to_string())])).pkgs.is_empty(), "other releases");
        // A run that built nothing leaves it.
        Kept::save(&c, &bumps, &ids, &[], &versions, &srepo).unwrap();
        assert!(Kept::load(&c, &bumps).pkgs.contains_key("a"));
        let _ = std::fs::remove_dir_all(&c.data_dir);
    }

    #[test]
    fn a_new_series_takes_the_old_ones_modules() {
        let mut python = tree_pkg("python", &[], false).1;
        python.info.pkgver = "3.14.10".into();
        python.info.pkgrel = "3".into();
        let tree = Tree { pkgs: [("python".to_string(), python.clone()), tree_pkg("xcb-proto", &[], false), tree_pkg("zlib", &[], false)].into(), broken: BTreeMap::new(), clients: None };
        let f = |n: &str, p: &[&str]| (n.to_string(), p.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let files = [
            f("python", &["usr/bin/python3.14", "usr/lib/python3.14/os.py", "usr/lib/libpython3.14.so.1.0"]),
            f("xcb-proto", &["usr/lib/python3.14/site-packages/xcbgen/__init__.py"]),
            f("zlib", &["usr/lib/libz.so.1"]),
        ];
        assert_eq!(series_modules(&tree, &python, "3.15.3", &files), BTreeSet::from(["xcb-proto".to_string()]));
        assert!(series_modules(&tree, &python, "3.14.11", &files).is_empty(), "the same series keeps its modules");
    }

    #[test]
    fn series_of_versions() {
        assert_eq!(series("3.14.10-2"), "3.14");
        assert_eq!(series("1:5.40.2-1"), "5.40");
        assert_eq!(series("3.15.2"), "3.15");
        assert!(util::vercmp(&series("3.9.1"), &series("3.10.0")).is_lt());
    }

    #[test]
    fn source_filenames() {
        let f = |s| source_filename(s);
        assert_eq!(f("ruby-3.4.13.tar.xz::https://cache.ruby-lang.org/pub/ruby-3.4.13.tar.xz").as_deref(), Some("ruby-3.4.13.tar.xz"));
        assert_eq!(f("https://example.org/dl/yaml-0.2.5.tar.gz").as_deref(), Some("yaml-0.2.5.tar.gz"));
        assert_eq!(f("git+https://github.com/sched-ext/scx.git#tag=v1.1.5").as_deref(), Some("scx"));
        assert_eq!(f("git+https://gitlab.freedesktop.org/xorg/lib/libxi.git?signed#tag=libXi-1.8").as_deref(), Some("libxi"));
        assert_eq!(f("git+https://github.com/nodejs/llhttp#tag=v9.3.1").as_deref(), Some("llhttp"));
        assert_eq!(f("0001-Fix-file-paths.patch"), None);
    }

    #[test]
    fn rebuild_with_follows_new_versions() {
        let mut state = State::default();
        let wants = vec![("native-keyring".to_string(), vec!["gnupg".to_string(), "sequoia".to_string()])];
        state.pkg("gnupg").built = Some("20260909-1".into());
        state.pkg("sequoia").built = Some("20250105-1".into());
        assert!(rebuilds_due(&mut state, &wants).is_empty(), "the first time only notes the versions");
        assert!(rebuilds_due(&mut state, &wants).is_empty(), "nothing changed");
        state.pkg("gnupg").built = Some("20261201-1".into());
        assert_eq!(rebuilds_due(&mut state, &wants), [("native-keyring".to_string(), vec!["gnupg 20261201-1".to_string()])]);
        assert!(rebuilds_due(&mut state, &wants).is_empty(), "once per new version");
    }

    #[test]
    fn a_failure_ends_the_run_only_when_nothing_can_be_published() {
        let bumps: BTreeMap<String, String> =
            [("openssl", "4.1.1"), ("grpc", "1.86.0"), ("qt6-base", "6.13.0"), ("qt6-wayland", "6.13.0")].iter().map(|(b, v)| (b.to_string(), v.to_string())).collect();
        // Related bumps: grpc alone stays behind; a qt6 release stays whole.
        assert!(!run_is_lost("grpc", &bumps, true));
        assert!(run_is_lost("qt6-wayland", &bumps, true));
        // All or nothing (a major release and what uses it, a rebuild).
        assert!(run_is_lost("grpc", &bumps, false));
        assert!(run_is_lost("mpv", &BTreeMap::new(), false));
    }

    #[test]
    fn leftovers() {
        let alive = |pid: &str| pid == "100";
        assert!(is_leftover("build-electron39", alive));
        assert!(is_leftover("tmp-backup-icu", alive));
        assert!(is_leftover("elf-583294", alive));
        assert!(!is_leftover("elf-100", alive));
        assert!(!is_leftover("backup-icu", alive));
        assert!(is_leftover("trim-flatpak", alive));
        assert!(is_leftover("put-583294", alive));
        assert!(!is_leftover("out-openssl", alive));
    }

    #[test]
    fn name_versions() {
        assert_eq!(split_name_version("ffmpeg-2:9.1-1.1"), Some(("ffmpeg", "2:9.1-1.1")));
        assert_eq!(split_name_version("python-tqdm-4.70.1-1"), Some(("python-tqdm", "4.70.1-1")));
        assert_eq!(release("2:9.0.2-10"), "2:9.0.2");
        assert_ne!(release("2:9.0.2-10"), release("2:9.1-1.1"));
    }

    #[test]
    fn soname_stems() {
        assert_eq!(soname_stem("libjxl.so.0.12"), "libjxl");
        assert_eq!(soname_stem("libjxl_threads.so.0.13"), "libjxl_threads");
        assert_eq!(soname_stem("libfoo.so"), "libfoo");
    }

    #[test]
    fn stale_only_when_nobody_ships_what_is_linked() {
        let needed: BTreeSet<String> = ["libLLVM.so.23.1", "libLLVM.so.23.1@LLVM_23.1", "libjxl.so.0.12"].map(String::from).into();
        let rust = ("rust".to_string(), vec!["libLLVM.so.23.1-rust-1.100.1-stable".to_string()]);
        let jxl = ("libjxl".to_string(), vec!["libjxl.so.0.13".to_string()]);
        let llvm = |v: &str| ("llvm".to_string(), vec![format!("libLLVM.so.{v}"), format!("libLLVM.so.{v}@LLVM_{v}")]);
        let old = |l: &str, d: &str, s: &str| (l.to_string(), d.to_string(), s.to_string());
        assert_eq!(stale_among(&needed, &[rust.clone(), jxl, llvm("23.1")]), [old("libjxl.so.0.12", "libjxl", "libjxl.so.0.13")]);
        assert!(stale_among(&needed, &[rust, llvm("24.1")]).contains(&old("libLLVM.so.23.1", "llvm", "libLLVM.so.24.1")));
    }

    #[test]
    fn new_sums_replace_every_array_where_the_first_was() {
        let t = "pkgver=1\nsource=(a b)\nsha256sums=('old1'\n            'old2')\nb2sums=('x')\nsha256sums_x86_64=('y')\n\nbuild() {\n  :\n}\n";
        let got = splice_sums(t, "sha256sums=('n1'\n            'n2')\n").unwrap();
        assert_eq!(got, "pkgver=1\nsource=(a b)\nsha256sums=('n1'\n            'n2')\n\nbuild() {\n  :\n}\n");
        assert!(splice_sums("pkgver=1\n", "sha256sums=('n')").is_none());
        assert!(splice_sums(t, "").is_none());
    }

    #[test]
    fn set_var_replaces_first_top_level_line() {
        let t = "pkgname=x\npkgver=1.0\npkgrel=3\nbuild() {\n  pkgver=nope\n}\n";
        let t2 = set_var(t, "pkgver", "1.1").unwrap();
        assert!(t2.contains("pkgver=1.1\n") && t2.contains("  pkgver=nope"));
        assert!(set_var(t, "epoch", "1").is_none());
    }

    #[test]
    fn an_older_commit_raises_the_epoch() {
        let t = "pkgname=x\npkgver=r70.abc\npkgrel=1\npkgdesc=x\n";
        assert_eq!(never_lower(t, "", "r69.def", "r70.abc").unwrap(), t);
        assert_eq!(never_lower(t, "", "r75.def", "r70.abc").unwrap(), "pkgname=x\npkgver=r70.abc\npkgrel=1\nepoch=1\npkgdesc=x\n");
        assert_eq!(never_lower(&t.replace("pkgrel=1\n", "pkgrel=1\nepoch=3\n"), "3", "r75.def", "r70.abc").unwrap(), "pkgname=x\npkgver=r70.abc\npkgrel=1\nepoch=4\npkgdesc=x\n");
    }

    #[test]
    fn build_versions() {
        assert!(same_build_version("1.2-3", "1.2-3"));
        assert!(same_build_version("1.2-3.1", "1.2-3"));
        assert!(same_build_version("1:1.2-3.1", "1:1.2-3"));
        assert!(!same_build_version("1.2-4", "1.2-3"));
        assert!(!same_build_version("1.3-3", "1.2-3"));
    }

    #[test]
    fn unbumpable_cases() {
        assert!(unbumpable("pkgver=1.0\n").is_none());
        assert!(unbumpable("pkgver=${_v}.1\n").is_some());
        assert!(unbumpable("pkgver=1\npkgver() {\n}\n").is_some());
        assert!(unbumpable("pkgver=1\nsource=(git+https://x#commit=abc)\n").is_some());
        assert!(unbumpable("pkgver=1\n_commit=0123abcd\nsource=(x::https://x/${_commit}.tar.gz)\n").is_some());
        assert!(unbumpable("pkgver=1\nsource=(\"git+$url.git#commit=v$pkgver\")\n").is_none());
        assert!(unbumpable("pkgver=2.1.5+96f7b29\n_commit=${pkgver##*+}\nsource=(x::https://x/${_commit}.tar.gz)\n").is_none());
        assert!(unbumpable("pkgver=1\n_commit=${pkgver##*+}\nsource=(\"git+https://x#commit=${_commit}\")\n").is_none());
        assert!(unbumpable("pkgver=1\n_hash=abc\nsource=(\"git+https://x#commit=$_hash\")\n").is_some());
    }

    #[test]
    fn rust_fix_paths() {
        let t = "build(){ cargo build --release; }\npackage(){ install -Dm755 target/release/foo \"$pkgdir/usr/bin/foo\"; }\n";
        let n = rust_fix_text(t).unwrap();
        assert!(n.contains("target/${CARGO_BUILD_TARGET:-.}/release/foo"));
        // Idempotent.
        assert!(rust_fix_text(&n).is_none());
        assert!(rust_fix_text("no rust here target/release").is_none());
    }

}
