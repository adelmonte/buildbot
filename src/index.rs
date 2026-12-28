//! index.toml: what a repo offers, one `[[package]]` for each package, signed
//! beside it. buildbot keeps it itself, from the package files.

use crate::config::Config;
use crate::{repo, util};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;
use toml::{Table, Value};

pub fn path(dir: &Path) -> PathBuf {
    dir.join("index.toml")
}

fn text(v: &str) -> Value {
    Value::String(v.to_string())
}

/// What the index says of a package file: what the file says of itself,
/// and its name, size and checksum.
pub fn entry_of(file: &Path) -> Result<Table> {
    let name = file.file_name().unwrap_or_default().to_string_lossy().to_string();
    let read = |inner: &str| util::output(Command::new("bsdtar").arg("-xOf").arg(file).arg(inner));
    if !repo::is_package_file(&name) {
        bail!("{name} is not a package file (.native.tar.zst)");
    }
    let all: Table = read("package.toml")?.parse().with_context(|| format!("reading package.toml of {name}"))?;
    // Its own description only: not its files, and of how it was built, when and by whom.
    let mut t: Table = all.iter().filter(|(k, v)| !v.is_table() && *k != "format" && *k != "backup").map(|(k, v)| (k.clone(), v.clone())).collect();
    if let Some(b) = all.get("build").and_then(|b| b.as_table()) {
        for (from, to) in [("date", "build_date"), ("packager", "packager")] {
            if let Some(v) = b.get(from) {
                t.insert(to.into(), v.clone());
            }
        }
    }
    if !t.contains_key("name") || !t.contains_key("version") {
        bail!("{name} doesn't say what package it is");
    }
    let sum = util::output(Command::new("sha256sum").arg(file))?;
    t.insert("file".into(), text(&name));
    t.insert("sha256".into(), text(sum.split_whitespace().next().unwrap_or("")));
    t.insert("download_size".into(), Value::Integer(file.metadata()?.len() as i64));
    Ok(t)
}

fn name_of(t: &Table) -> &str {
    t.get("name").and_then(|v| v.as_str()).unwrap_or("")
}

/// The packages a repo's index lists; none when it has no index yet.
pub fn load(dir: &Path) -> Result<Vec<Table>> {
    let Ok(text) = std::fs::read_to_string(path(dir)) else { return Ok(vec![]) };
    let t: Table = text.parse().with_context(|| format!("reading {}", path(dir).display()))?;
    Ok(t.get("package").and_then(|v| v.as_array()).into_iter().flatten().filter_map(|v| v.as_table().cloned()).collect())
}

/// The listed packages as (name, version).
pub fn entries(dir: &Path) -> Result<Vec<(String, String)>> {
    Ok(load(dir)?.iter().map(|t| (name_of(t).to_string(), t.get("version").and_then(|v| v.as_str()).unwrap_or("").to_string())).collect())
}

fn save(cfg: &Config, dir: &Path, name: &str, mut packages: Vec<Table>, sign: bool) -> Result<()> {
    packages.sort_by(|a, b| name_of(a).cmp(name_of(b)));
    let mut t = Table::new();
    t.insert("format".into(), Value::Integer(1));
    t.insert("repo".into(), text(name));
    t.insert("package".into(), Value::Array(packages.into_iter().map(Value::Table).collect()));
    let file = path(dir);
    let tmp = dir.join("index.toml.new");
    std::fs::write(&tmp, toml::to_string(&t)?)?;
    let sig = dir.join("index.toml.sig");
    if sign {
        let key = repo::signing_key(cfg).context("no signing key; run `buildbot init`")?;
        let new_sig = dir.join("index.toml.sig.new");
        let _ = std::fs::remove_file(&new_sig);
        util::run(repo::gpg(cfg).args(["--local-user", &key, "--detach-sign", "--no-armor", "--output"]).arg(&new_sig).arg(&tmp))?;
        // The signature first: a reader between the two renames sees the
        // old index fail its check, never a new one unchecked.
        std::fs::rename(&new_sig, &sig)?;
    }
    std::fs::rename(&tmp, &file)?;
    for f in [&file, &sig] {
        let _ = std::fs::set_permissions(f, std::os::unix::fs::PermissionsExt::from_mode(0o644));
    }
    Ok(())
}

/// List these package files (already in `dir`), each in place of the same package's older entry.
pub fn add(cfg: &Config, dir: &Path, name: &str, files: &[PathBuf], sign: bool) -> Result<()> {
    let mut packages = load(dir)?;
    let mut shipped = vec![];
    for f in files {
        let e = entry_of(f)?;
        if name != cfg.first_name() && e.get("bootstrap").and_then(|v| v.as_bool()) == Some(true) {
            bail!("{} is a first build: it is never listed", name_of(&e));
        }
        packages.retain(|p| name_of(p) != name_of(&e));
        shipped.push((name_of(&e).to_string(), f.clone()));
        packages.push(e);
    }
    crate::files::note(dir, &shipped)?;
    save(cfg, dir, name, packages, sign)
}

/// Take packages off the list. Their files stay.
pub fn remove(cfg: &Config, dir: &Path, name: &str, names: &[String], sign: bool) -> Result<()> {
    let mut packages = load(dir)?;
    let before = packages.len();
    packages.retain(|p| !names.iter().any(|n| n == name_of(p)));
    if crate::files::lists_dir(dir).exists() {
        crate::files::forget(dir, names);
    }
    if packages.len() == before && path(dir).exists() {
        return Ok(());
    }
    save(cfg, dir, name, packages, sign)
}

/// Write the index of a repo that has none yet (an empty one for a new repo).
pub fn ensure(cfg: &Config, dir: &Path, name: &str, sign: bool) -> Result<()> {
    if path(dir).exists() && (!sign || dir.join("index.toml.sig").exists()) {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    let packages = load(dir)?;
    save(cfg, dir, name, packages, sign)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_repo_gets_an_index_with_no_packages() {
        let d = std::env::temp_dir().join(format!("buildbot-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let repo = d.join("repo/new");
        ensure(&Config::default(), &repo, "new", false).unwrap();
        let t: Table = std::fs::read_to_string(path(&repo)).unwrap().parse().unwrap();
        assert_eq!(t["repo"].as_str(), Some("new"));
        assert!(t["package"].as_array().unwrap().is_empty());
        assert!(entries(&repo).unwrap().is_empty());
        assert!(entry_of(&repo.join("zlib-1.3-1-x86_64.tar.zst")).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
