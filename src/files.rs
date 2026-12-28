//! Which package has a file, for the automatic build fixes: buildbot's own
//! lists beside the repo (files.d/<package>), written from the package files.

use crate::config::Config;
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Package names with the paths they ship (no leading slash).
pub struct Files(Vec<(String, Vec<String>)>);

static LOADED: OnceLock<Files> = OnceLock::new();

impl Files {
    /// Loaded once per run.
    pub fn get(cfg: &Config) -> &'static Files {
        LOADED.get_or_init(|| Files::load(cfg))
    }

    fn load(cfg: &Config) -> Files {
        Files(of_repo(&cfg.repo()))
    }

    /// The first package with a file whose whole path matches `re`.
    pub fn owner(&self, re: &str) -> Option<String> {
        let re = regex::Regex::new(&format!("^(?:{re})$")).ok()?;
        self.0
            .iter()
            .filter(|(n, _)| !n.ends_with("-debug") && !n.starts_with("lib32-"))
            .find(|(_, paths)| paths.iter().any(|p| re.is_match(p)))
            .map(|(n, _)| n.clone())
    }

    /// The paths a package ships.
    pub fn of(&self, name: &str) -> &[String] {
        self.0.iter().find(|(n, _)| n == name).map(|(_, p)| p.as_slice()).unwrap_or(&[])
    }
}

/// buildbot's own packages with the paths they ship: the clients' repo and,
/// with one, the host repo (a package in both is listed twice).
pub fn of_buildbot(cfg: &Config) -> Vec<(String, Vec<String>)> {
    let mut all = of_repo(&cfg.repo());
    if cfg.uses_host_repo() {
        all.extend(of_repo(&cfg.host_repo_dir()));
    }
    all
}

/// Where buildbot keeps what each of a repo's packages ships: a file of paths for each.
pub fn lists_dir(dir: &Path) -> PathBuf {
    dir.join("files.d")
}

/// A repo's packages with the paths they ship, from buildbot's own lists.
pub fn of_repo(dir: &Path) -> Vec<(String, Vec<String>)> {
    let Ok(rd) = std::fs::read_dir(lists_dir(dir)) else { return vec![] };
    let mut out: Vec<(String, Vec<String>)> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| Some((e.file_name().to_string_lossy().to_string(), std::fs::read_to_string(e.path()).ok()?.lines().map(String::from).collect())))
        .collect();
    out.sort();
    out
}

/// The paths a package file ships, one to a line, as a list keeps them.
fn paths_of(file: &Path) -> Result<String> {
    Ok(crate::repo::listing(file)?.lines().map(|l| l.trim_start_matches("./")).filter(|l| !l.is_empty() && !l.ends_with('/')).map(|l| format!("{l}\n")).collect())
}

/// Note what these package files ship, each under its package's name.
/// The first time, every package the repo's index.toml already lists is
/// noted too, from its package file.
pub fn note(dir: &Path, files: &[(String, PathBuf)]) -> Result<()> {
    let lists = lists_dir(dir);
    if !lists.exists() {
        let tmp = dir.join("files.d.new");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp)?;
        for p in crate::index::load(dir)? {
            let (Some(pkg), Some(file)) = (p.get("name").and_then(|v| v.as_str()), p.get("file").and_then(|v| v.as_str())) else { continue };
            if pkg.contains('/') {
                continue;
            }
            if let Ok(paths) = paths_of(&dir.join(file)) {
                std::fs::write(tmp.join(pkg), paths)?;
            }
        }
        std::fs::rename(&tmp, &lists)?;
    }
    for (pkg, file) in files {
        std::fs::write(lists.join(pkg), paths_of(file)?)?;
    }
    Ok(())
}

/// Forget what these packages ship.
pub fn forget(dir: &Path, names: &[String]) {
    for n in names.iter().filter(|n| !n.contains('/')) {
        let _ = std::fs::remove_file(lists_dir(dir).join(n));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_package_with_a_file() {
        let f = Files(vec![("zlib".into(), vec!["usr/lib/libz.so.1".into()]), ("foo".into(), vec!["usr/bin/foo".into()])]);
        assert_eq!(f.of("zlib"), ["usr/lib/libz.so.1"]);
        assert_eq!(f.owner(r"usr/lib/libz\.so(\.[0-9]+)*").as_deref(), Some("zlib"));
        assert_eq!(f.owner("usr/bin/foo").as_deref(), Some("foo"));
        assert_eq!(f.owner("usr/bin/fo"), None);
    }
}
