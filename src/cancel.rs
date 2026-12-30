//! `buildbot cancel`: a package's build is called off at the version it has
//! now. state/cancelled holds "<pkgbase> <version>" lines: written without the
//! lock, read by every build (which ends at once when its own line is there)
//! and by `pending` (which leaves the package out). A newer version, `buildbot
//! build <pkg>` or `buildbot retry <pkg>` builds it again.

use crate::config::Config;
use anyhow::Result;
use std::path::PathBuf;

/// Why a build ended because it was cancelled: not a failure.
pub const CANCELLED: &str = "cancelled: buildbot cancel";

fn file(cfg: &Config) -> PathBuf {
    cfg.data_dir.join("state/cancelled")
}

pub fn list(cfg: &Config) -> Vec<(String, String)> {
    std::fs::read_to_string(file(cfg))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once(' ').map(|(b, v)| (b.to_string(), v.trim().to_string())))
        .collect()
}

pub fn is(cfg: &Config, base: &str, version: &str) -> bool {
    list(cfg).iter().any(|(b, v)| b == base && v == version)
}

fn write(cfg: &Config, all: &[(String, String)]) -> Result<()> {
    let p = file(cfg);
    if all.is_empty() {
        let _ = std::fs::remove_file(&p);
        return Ok(());
    }
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, all.iter().map(|(b, v)| format!("{b} {v}\n")).collect::<String>())?;
    std::fs::rename(tmp, p)?;
    Ok(())
}

pub fn add(cfg: &Config, base: &str, version: &str) -> Result<()> {
    let mut all: Vec<(String, String)> = list(cfg).into_iter().filter(|(b, _)| b != base).collect();
    all.push((base.to_string(), version.to_string()));
    write(cfg, &all)
}

/// Take packages' lines out: they build again.
pub fn clear(cfg: &Config, bases: &[String]) -> Result<()> {
    let all = list(cfg);
    let keep: Vec<(String, String)> = all.iter().filter(|(b, _)| !bases.contains(b)).cloned().collect();
    if keep.len() < all.len() { write(cfg, &keep) } else { Ok(()) }
}

/// Lines whose package is gone from the tree or has another version now say
/// nothing any more.
pub fn tidy(cfg: &Config, tree: &crate::tree::Tree) -> Result<()> {
    let all = list(cfg);
    let keep: Vec<(String, String)> = all.iter().filter(|(b, v)| tree.pkgs.get(b).is_some_and(|p| &p.info.full_version() == v)).cloned().collect();
    if keep.len() < all.len() { write(cfg, &keep) } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_per_package() {
        let dir = std::env::temp_dir().join(format!("buildbot-cancel-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("state")).unwrap();
        let cfg = Config { data_dir: dir.clone(), ..Config::default() };
        add(&cfg, "a", "1-1").unwrap();
        add(&cfg, "b", "2-1").unwrap();
        add(&cfg, "a", "1.1-1").unwrap();
        assert!(is(&cfg, "a", "1.1-1") && !is(&cfg, "a", "1-1") && is(&cfg, "b", "2-1"));
        clear(&cfg, &["a".into(), "b".into()]).unwrap();
        assert!(list(&cfg).is_empty() && !file(&cfg).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
