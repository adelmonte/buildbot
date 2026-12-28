//! The published repo: signing key, publishing, keeping old versions.

use crate::config::Config;
use crate::util;
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn gpg(cfg: &Config) -> Command {
    let mut c = Command::new("gpg");
    c.arg("--homedir").arg(cfg.signing_gnupg()).args(["--batch", "--quiet"]);
    c
}

/// Fingerprint of buildbot's signing key, if one exists.
pub fn signing_key(cfg: &Config) -> Option<String> {
    let out = util::try_output(gpg(cfg).args(["--with-colons", "--list-secret-keys"]))?;
    out.lines().find(|l| l.starts_with("fpr:")).and_then(|l| l.split(':').nth(9)).map(String::from)
}

/// Create the signing key (no passphrase: the daemon signs unattended) and
/// export the public half next to the repo for clients.
pub fn init_signing(cfg: &Config) -> Result<String> {
    std::fs::create_dir_all(cfg.signing_gnupg())?;
    let _ = std::fs::set_permissions(cfg.signing_gnupg(), std::os::unix::fs::PermissionsExt::from_mode(0o700));
    if signing_key(cfg).is_none() {
        util::run(gpg(cfg).args([
            "--passphrase", "", "--quick-gen-key", "buildbot repo <buildbot@localhost>", "ed25519", "sign", "never",
        ]))?;
    }
    let fpr = signing_key(cfg).context("signing key was not created")?;
    let public = util::output(gpg(cfg).args(["--armor", "--export", &fpr]))?;
    std::fs::create_dir_all(cfg.repo())?;
    std::fs::write(cfg.repo().join(format!("{}.asc", cfg.repo_name)), public)?;
    Ok(fpr)
}

/// Copy package files into the main repo, sign them, and list them all in
/// its index.toml at once (clients see all of them or none).
/// Builds of `host_only` packages go to the host repo instead: clients
/// never see them.
pub fn publish(cfg: &Config, files: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let tree = if cfg.uses_host_system() { Some(crate::tree::Tree::load(cfg)?) } else { None };
    let host_only = tree.as_ref().map(|t| t.host_only_names()).unwrap_or_default();
    let name = |f: &PathBuf| f.file_name().and_then(|n| parse_filename(&n.to_string_lossy())).map(|(n, _)| n);
    let (host, clients): (Vec<PathBuf>, Vec<PathBuf>) = files.iter().cloned().partition(|f| name(f).is_some_and(|n| host_only.contains(&n)));
    let mut placed = vec![];
    if !clients.is_empty() {
        placed.extend(publish_to(cfg, &cfg.repo(), &cfg.repo_name, &clients, cfg.sign)?);
        // Split packages no client uses stay as files, unlisted.
        let unused: Vec<String> = clients.iter().filter_map(name).filter(|n| tree.as_ref().is_some_and(|t| !t.for_clients(n))).collect();
        remove(cfg, &unused)?;
    }
    if !host.is_empty() {
        placed.extend(publish_to(cfg, &cfg.host_repo_dir(), &cfg.host_repo_name(), &host, cfg.sign)?);
        prune(cfg, &cfg.host_repo_dir())?;
    }
    Ok(placed)
}

/// Whether a file name is a package file's (and not its signature's).
pub fn is_package_file(name: &str) -> bool {
    name.contains(".native.tar.") && !name.ends_with(".sig")
}

/// Whether a package file says it is a first build (`bootstrap = true` in
/// its package.toml, which comes first in it).
pub fn is_first_build(file: &Path) -> Result<bool> {
    let text = util::output(Command::new("bsdtar").arg("-xqOf").arg(file).arg("package.toml"))?;
    let t: toml::Table = text.parse().with_context(|| format!("reading package.toml of {}", file.display()))?;
    Ok(t.get("bootstrap").and_then(|v| v.as_bool()) == Some(true))
}

/// The files a package file holds, one path from / to a line: they are
/// under files/ in it, beside package.toml and scripts/.
pub fn listing(file: &Path) -> Result<String> {
    let all = util::output(Command::new("bsdtar").arg("-tf").arg(file))?;
    Ok(all.lines().filter_map(|l| l.trim_start_matches("./").strip_prefix("files/")).filter(|l| !l.is_empty()).map(|l| format!("{l}\n")).collect())
}

/// One of a package file's files, by its path from /.
pub fn read_file(file: &Path, path: &str) -> Result<String> {
    util::output(Command::new("bsdtar").arg("-xOf").arg(file).arg(format!("files/{path}")))
}

/// bsdtar's arguments to unpack a package file's files with `--include` and
/// `--exclude` patterns given as paths from /.
pub fn unpack_args(patterns: &[&str]) -> Vec<String> {
    let mut out = vec!["--strip-components".to_string(), "1".to_string()];
    if !patterns.contains(&"--include") {
        out.extend(["--include".to_string(), "files/*".to_string()]);
    }
    out.extend(patterns.iter().map(|a| if a.starts_with("--") { a.to_string() } else { format!("files/{a}") }));
    out
}

/// The setuid and setgid files of a package file, by their paths from /.
pub fn setuid_files(file: &Path) -> Result<BTreeSet<String>> {
    let all = util::output(Command::new("bsdtar").arg("-tvf").arg(file))?;
    Ok(all
        .lines()
        .filter(|l| l.as_bytes().first() == Some(&b'-') && l.get(..10).is_some_and(|m| m.contains(['s', 'S'])))
        .filter_map(|l| l.split_whitespace().nth(8))
        .map(|p| p.trim_start_matches("./").trim_start_matches("files/").to_string())
        .collect())
}

/// Setuid and setgid programs that the repo's build of a package has and
/// the new file lacks though the file is still there: a build that lost
/// them would leave the program (sudo, passwd) unable to work.
fn lost_setuid(dir: &Path, new: &Path) -> Result<Vec<String>> {
    let Some((name, version)) = new.file_name().and_then(|n| parse_filename(&n.to_string_lossy())) else { return Ok(vec![]) };
    let old = std::fs::read_dir(dir)?.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| {
        let n = p.file_name().unwrap().to_string_lossy().to_string();
        is_package_file(&n) && parse_filename(&n).is_some_and(|(o, v)| o == name && v != version)
    });
    let Some(old) = old.max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok()) else { return Ok(vec![]) };
    let had = setuid_files(&old)?;
    if had.is_empty() {
        return Ok(vec![]);
    }
    let has = setuid_files(new)?;
    let still: BTreeSet<String> = listing(new)?.lines().map(|l| l.trim_start_matches("./").to_string()).collect();
    Ok(had.into_iter().filter(|f| !has.contains(f) && still.contains(f)).collect())
}

pub fn publish_to(cfg: &Config, dir: &Path, name: &str, files: &[PathBuf], sign: bool) -> Result<Vec<PathBuf>> {
    std::fs::create_dir_all(dir)?;
    for f in files {
        if name != cfg.first_name() && is_first_build(f)? {
            anyhow::bail!("{} is a first build, of packages that need each other: it is never published", f.file_name().unwrap().to_string_lossy());
        }
        let lost = lost_setuid(dir, f)?;
        let allowed = parse_filename(&f.file_name().unwrap().to_string_lossy()).is_some_and(|(n, _)| cfg.may_lose_setuid.iter().any(|g| util::glob_match(g, &n)));
        if !lost.is_empty() && !allowed {
            anyhow::bail!("{} is not published: {} lost setuid or setgid, which the build in {} has (may_lose_setuid allows it)", f.file_name().unwrap().to_string_lossy(), lost.join(", "), dir.display());
        }
    }
    let key = if sign { Some(signing_key(cfg).context("no signing key; run `buildbot init`")?) } else { None };
    let mut placed = vec![];
    for f in files {
        let dest = dir.join(f.file_name().unwrap());
        std::fs::copy(f, &dest).with_context(|| format!("copying {}", f.display()))?;
        if let Some(k) = &key {
            let sig = PathBuf::from(format!("{}.sig", dest.display()));
            let _ = std::fs::remove_file(&sig);
            util::run(gpg(cfg).args(["--local-user", k, "--detach-sign", "--no-armor", "--output"]).arg(&sig).arg(&dest))?;
        }
        placed.push(dest);
    }
    crate::index::add(cfg, dir, name, &placed, sign)?;
    Ok(placed)
}

/// List files already in the clients' repo (and signed there) in its index.toml.
pub fn list(cfg: &Config, files: &[PathBuf]) -> Result<()> {
    crate::index::add(cfg, &cfg.repo(), &cfg.repo_name, files, cfg.sign)
}

/// Write flags.toml beside the repo, signed like index.toml, when it
/// changed: for each published package, the flags its build used (as
/// recorded at build time), so clients can show them.
pub fn publish_flags(cfg: &Config, state: &crate::state::State, tree: &crate::tree::Tree) -> Result<()> {
    let mut t = toml::Table::new();
    for p in tree.pkgs.values() {
        let Some(st) = state.pkgs.get(&p.base) else { continue };
        let Some(ver) = st.built.as_ref().filter(|_| !st.flags.is_empty()) else { continue };
        let mut entry = toml::Table::new();
        entry.insert("version".into(), toml::Value::String(ver.clone()));
        for (k, v) in &st.flags {
            entry.insert(k.clone(), toml::Value::String(v.clone()));
        }
        for n in &p.info.pkgnames {
            t.insert(n.clone(), toml::Value::Table(entry.clone()));
        }
    }
    let text = format!("# What buildbot built each package with, recorded at build time.\n\n{}", toml::to_string(&t)?);
    let dir = cfg.repo();
    std::fs::create_dir_all(&dir)?;
    let (path, sig) = (dir.join("flags.toml"), dir.join("flags.toml.sig"));
    if std::fs::read_to_string(&path).ok().as_deref() == Some(text.as_str()) && (!cfg.sign || sig.exists()) {
        return Ok(());
    }
    let tmp = dir.join(".flags.toml.new");
    std::fs::write(&tmp, &text)?;
    std::fs::rename(&tmp, &path)?;
    let _ = std::fs::remove_file(&sig);
    if cfg.sign {
        let k = signing_key(cfg).context("no signing key; run `buildbot init`")?;
        util::run(gpg(cfg).args(["--local-user", &k, "--detach-sign", "--no-armor", "--output"]).arg(&sig).arg(&path))?;
    }
    Ok(())
}

/// Split "name-1:2.3-4-x86_64.native.tar.zst" into ("name", "1:2.3-4").
pub fn parse_filename(file: &str) -> Option<(String, String)> {
    let (stem, _) = file.split_once(".native.tar")?;
    let mut parts: Vec<&str> = stem.rsplitn(4, '-').collect();
    if parts.len() != 4 {
        return None;
    }
    parts.reverse(); // name, pkgver, pkgrel, arch
    Some((parts[0].to_string(), format!("{}-{}", parts[1], parts[2])))
}

/// Delete all but the newest `keep_versions` files of each package.
/// index.toml only lists the newest; older files stay for a downgrade.
pub fn prune(cfg: &Config, dir: &Path) -> Result<usize> {
    prune_to(dir, cfg.keep_versions.max(1))
}

/// Keep the newest `keep` versions of each package's files in `dir`.
pub fn prune_to(dir: &Path, keep: usize) -> Result<usize> {
    let mut by_name: BTreeMap<String, Vec<(String, PathBuf)>> = BTreeMap::new();
    for e in std::fs::read_dir(dir)? {
        let p = e?.path();
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        if !is_package_file(&name) {
            continue;
        }
        if let Some((n, v)) = parse_filename(&name) {
            by_name.entry(n).or_default().push((v, p));
        }
    }
    let mut removed = 0;
    for (_, mut versions) in by_name {
        versions.sort_by(|a, b| util::vercmp(&b.0, &a.0)); // newest first
        for (_, p) in versions.into_iter().skip(keep) {
            std::fs::remove_file(&p)?;
            let _ = std::fs::remove_file(format!("{}.sig", p.display()));
            removed += 1;
        }
    }
    Ok(removed)
}

/// Take packages off the repo's index.toml (buildbot drop). Files are left
/// for downgrade until pruned.
pub fn remove(cfg: &Config, names: &[String]) -> Result<()> {
    remove_in(cfg, &cfg.repo(), &cfg.repo_name, names)
}

/// Same, for any repo (the sandboxed one).
pub fn remove_in(cfg: &Config, dir: &Path, name: &str, names: &[String]) -> Result<()> {
    if names.is_empty() || !crate::index::path(dir).exists() {
        return Ok(());
    }
    crate::index::remove(cfg, dir, name, names, cfg.sign && signing_key(cfg).is_some())
}

/// What the repo's index.toml lists, as (name, version).
pub fn entries(cfg: &Config) -> Result<Vec<(String, String)>> {
    crate::index::entries(&cfg.repo())
}

/// Listed packages no client could install: their file is gone, or no tree
/// package builds that name any more (a split package the build file dropped
/// stays listed otherwise, pinned to libraries buildbot has moved past).
pub fn stale(cfg: &Config, names: &BTreeSet<&str>) -> Result<Vec<String>> {
    let files: Vec<String> = std::fs::read_dir(cfg.repo())?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|f| is_package_file(f))
        .collect();
    Ok(entries(cfg)?
        .into_iter()
        .filter(|(n, v)| !names.contains(n.as_str()) || !files.iter().any(|f| f.starts_with(&format!("{n}-{v}-"))))
        .map(|(n, _)| n)
        .collect())
}

/// Total size of a directory's files, in bytes.
pub fn size(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok()?.metadata().ok()).map(|m| m.len()).sum())
        .unwrap_or(0)
}

pub fn check_tools(cfg: &Config) -> Result<()> {
    if Command::new(&cfg.native).arg("--version").output().map(|o| !o.status.success()).unwrap_or(true) {
        bail!("native ({}) doesn't run here: the build chroots are native's (set `native` in buildbot.toml)", cfg.native.display());
    }
    if Command::new(&cfg.package_build).arg("--version").output().map(|o| !o.status.success()).unwrap_or(true) {
        bail!("package-build ({}) doesn't run here: it runs every build (set `package_build` in buildbot.toml)", cfg.package_build.display());
    }
    for t in ["bwrap", "setpriv", "bsdtar", "curl", "git", "gpg"] {
        if Command::new("which").arg(t).output().map(|o| !o.status.success()).unwrap_or(true) {
            bail!("'{t}' is missing (buildbot needs bubblewrap, util-linux, libarchive, curl, git and gnupg)");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filenames() {
        assert_eq!(
            parse_filename("zstd-1.5.7-2-x86_64.native.tar.zst"),
            Some(("zstd".into(), "1.5.7-2".into()))
        );
        assert_eq!(
            parse_filename("lib32-foo-bar-1:2.0-1.1-any.native.tar.zst"),
            Some(("lib32-foo-bar".into(), "1:2.0-1.1".into()))
        );
        assert_eq!(parse_filename("zstd-1.5.7-2-x86_64.pkg.tar.zst"), None);
        assert!(is_package_file("zstd-1.5.7-2-x86_64.native.tar.zst"));
        assert!(!is_package_file("zstd-1.5.7-2-x86_64.native.tar.zst.sig"));
        assert!(!is_package_file("zstd-1.5.7-2-x86_64.pkg.tar.zst"));
    }
}

#[cfg(test)]
mod setuid_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_build_that_lost_setuid_is_seen() {
        let d = std::env::temp_dir().join(format!("buildbot-setuid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let make = |ver: &str, mode: u32| {
            let src = d.join(format!("src-{ver}"));
            let bin = src.join("files/usr/bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::write(bin.join("tool"), "x").unwrap();
            std::fs::set_permissions(bin.join("tool"), std::fs::Permissions::from_mode(mode)).unwrap();
            let out = d.join(format!("tool-{ver}-x86_64.native.tar.zst"));
            assert!(Command::new("bsdtar").arg("--zstd").arg("-cf").arg(&out).arg("-C").arg(&src).arg("files").status().unwrap().success());
            out
        };
        let repo = d.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let old = make("1-1", 0o4755);
        std::fs::copy(&old, repo.join(old.file_name().unwrap())).unwrap();
        assert_eq!(lost_setuid(&repo, &make("1-2", 0o755)).unwrap(), ["usr/bin/tool"]);
        assert!(lost_setuid(&repo, &make("1-3", 0o4755)).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }
}
