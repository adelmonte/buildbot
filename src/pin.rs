//! Git packages: finding a commit in a repository, and `buildbot pin` and
//! `unpin`, which hold a package at one commit or let it follow its branch.
//!
//! The commit is always written in the build file (`_commit=`, which the
//! source's `#commit=` uses), so a rebuild is of the same code. `pinned` in
//! SETTINGS says that only a person moves it.

use crate::config::Config;
use crate::ops::{self, BumpOutcome};
use crate::releases::{self, Kind};
use crate::state::State;
use crate::tree::{Pkg, Tree};
use crate::util;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;

/// A repository's history without its files' contents, gone when dropped.
pub struct Repo(PathBuf);

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Repo {
    pub fn clone(url: &str, work: &Path) -> Result<Repo> {
        if !url.contains("://") {
            bail!("{url} isn't a repository's address");
        }
        std::fs::create_dir_all(work)?;
        let repo = Repo(work.join(format!("git-{}", std::process::id())));
        util::remove_dir(&repo.0)?;
        util::output(Command::new("git").args(["-c", "credential.helper=", "clone", "--quiet", "--bare", "--filter=blob:none", "--"]).arg(url).arg(&repo.0).env("GIT_TERMINAL_PROMPT", "0"))
            .with_context(|| format!("{url} couldn't be cloned"))?;
        Ok(repo)
    }

    pub fn ask(&self, args: &[&str]) -> Result<String> {
        Ok(util::output(Command::new("git").args(["-c", "safe.bareRepository=all", "-C"]).arg(&self.0).args(args).env("GIT_TERMINAL_PROMPT", "0"))?.trim().to_string())
    }

    /// The full id of what `name` (a commit, shortened or not, a tag or a
    /// branch) stands for.
    pub fn commit(&self, name: &str) -> Result<String> {
        self.ask(&["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{name}^{{commit}}")])
            .ok()
            .filter(|c| releases::is_commit(c))
            .with_context(|| format!("the repository has no commit {name} (or more than one that starts like it)"))
    }
}

/// The commit a build file names in its `_commit=` line.
fn commit_of(text: &str) -> Option<String> {
    let v = text.lines().find_map(|l| l.strip_prefix("_commit="))?;
    let v = v.split('#').next().unwrap_or("").trim().trim_matches(['"', '\'']);
    releases::is_commit(v).then(|| v.to_string())
}

/// The repository a package's `commit` is taken from.
fn repository(sources: &[String], commit: &str) -> Option<String> {
    sources.iter().find_map(|s| {
        let (url, fragment) = s.split_once('#')?;
        let url = url.split_once("::").map_or(url, |(_, u)| u);
        let git = url.strip_prefix("git+").or_else(|| url.starts_with("git://").then_some(url))?;
        (fragment.split('?').next() == Some(&format!("commit={commit}"))).then(|| git.split('?').next().unwrap_or(git).to_string())
    })
}

fn set(cfg: &Config, base: &str, pinned: bool) -> Result<()> {
    let tree = Tree::load(cfg)?;
    let p = tree.get(base).with_context(|| format!("'{base}' left the tree"))?;
    let mut s = p.settings.clone();
    s.pinned = pinned;
    s.write(&p.dir)
}

/// What to say when something would move a pinned package.
pub fn refuse(p: &Pkg) -> Result<()> {
    if p.settings.pinned {
        bail!("{0} is pinned to a commit: `buildbot pin {0} <commit>` moves it, `buildbot unpin {0}` lets it follow its branch again", p.base);
    }
    Ok(())
}

pub fn pin(cfg: &Config, state: &mut State, name: &str, to: Option<&str>) -> Result<()> {
    let tree = Tree::load(cfg)?;
    let p = tree.get(name).with_context(|| format!("'{name}' is not in the tree"))?;
    let base = p.base.clone();
    let file = util::build_file(&p.dir);
    let now = commit_of(&std::fs::read_to_string(&file)?)
        .with_context(|| format!("{base} can't be pinned: {} has no _commit= line with a commit in it (`buildbot set {base} policy manual` stops its updates)", file.display()))?;
    let commit = match to {
        None => now.clone(),
        Some(c) if releases::is_commit(c) => c.to_lowercase(),
        Some(c) => {
            let url = repository(&p.info.sources, &now).with_context(|| format!("{base} takes its commit from no git source: give the full commit"))?;
            Repo::clone(&url, &cfg.work())?.commit(c)?
        }
    };
    if commit != now {
        let before = state.pkgs.get(&base).cloned().unwrap_or_default();
        let r = ops::bump(cfg, state, &base, &commit, Kind::Patch);
        // Not a release that failed: nothing for the daemon to try again.
        if !matches!(r, Ok(BumpOutcome::Published | BumpOutcome::Staged(true))) {
            let log = state.pkg(&base).bump_failed.as_ref().map(|f| f.log.clone()).filter(|l| !l.is_empty()).map(|l| format!(" (log: {l})")).unwrap_or_default();
            let st = state.pkg(&base);
            (st.bump_failed, st.held_major) = (before.bump_failed, before.held_major);
            match r? {
                BumpOutcome::Failed(why) => bail!("{base} stays at {}: {why}{log}", &now[..7]),
                _ => bail!("{base} stays at {}: staging failed", &now[..7]),
            }
        }
    }
    set(cfg, &base, true)?;
    crate::treegit::note(format!("{base}: pinned to {}", &commit[..7]));
    println!("{base}: pinned to {} (buildbot unpin {base} follows its branch again)", &commit[..7]);
    Ok(())
}

pub fn unpin(cfg: &Config, name: &str) -> Result<()> {
    let tree = Tree::load(cfg)?;
    let p = tree.get(name).with_context(|| format!("'{name}' is not in the tree"))?;
    if !p.settings.pinned {
        bail!("{} isn't pinned", p.base);
    }
    set(cfg, &p.base, false)?;
    crate::treegit::note(format!("{}: unpinned", p.base));
    match p.settings.policy.as_str() {
        "manual" => println!("{0}: unpinned, but its policy is manual: `buildbot bump {0}` takes the newest commit", p.base),
        _ => println!("{0}: follows its branch again from the next check (now: buildbot bump {0})", p.base),
    }
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A repository with three commits: the second tagged v1, the third on
    /// both main and dev.
    pub fn repository_of_three(dir: &Path, files: &[(&str, &str)]) -> (String, Vec<String>) {
        let git = |args: &[&str]| {
            let mut c = Command::new("git");
            c.arg("-C").arg(dir).args(args).envs([("GIT_AUTHOR_NAME", "t"), ("GIT_AUTHOR_EMAIL", "t@t"), ("GIT_COMMITTER_NAME", "t"), ("GIT_COMMITTER_EMAIL", "t@t"), ("GIT_CONFIG_GLOBAL", "/dev/null")]);
            util::output(&mut c).unwrap().trim().to_string()
        };
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        git(&["init", "-q", "-b", "main"]);
        for (n, t) in files {
            std::fs::write(dir.join(n), t).unwrap();
        }
        git(&["add", "-A"]);
        let mut all = vec![];
        for n in ["one", "two", "three"] {
            git(&["commit", "-q", "--allow-empty", "-m", n]);
            all.push(git(&["rev-parse", "HEAD"]));
            if n == "two" {
                git(&["tag", "-a", "-m", "v1", "v1"]);
            }
        }
        git(&["branch", "dev"]);
        (format!("file://{}", dir.display()), all)
    }

    #[test]
    fn names_of_a_commit() {
        let dir = std::env::temp_dir().join(format!("buildbot-pin-{}", std::process::id()));
        let (url, commits) = repository_of_three(&dir.join("r"), &[("f", "x")]);
        let r = Repo::clone(&url, &dir.join("work")).unwrap();
        assert_eq!(r.commit(&commits[0][..8]).unwrap(), commits[0]);
        assert_eq!(r.commit("v1").unwrap(), commits[1]);
        assert_eq!(r.commit("dev").unwrap(), commits[2]);
        assert!(r.commit("nothing").is_err());
        assert!(r.commit("--all").is_err());
        assert!(Repo::clone("--upload-pack=x", &dir).is_err());
        let at = r.0.clone();
        drop(r);
        assert!(!at.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn where_the_commit_comes_from() {
        let c = "b35605ace3ddf7c1a5d67a2eb553f034aef41d55";
        assert_eq!(commit_of(&format!("pkgver=1\n_commit={c}\n")).as_deref(), Some(c));
        assert_eq!(commit_of(&format!("_commit='{c}' # stable\n")).as_deref(), Some(c));
        assert_eq!(commit_of("_commit=${pkgver##*.g}\n"), None);
        let from = |s: &str| repository(&["fix.patch".into(), s.to_string()], c);
        assert_eq!(from(&format!("x::git+https://e.org/x.git#commit={c}")).as_deref(), Some("https://e.org/x.git"));
        assert_eq!(from(&format!("git+https://e.org/x.git?signed#commit={c}")).as_deref(), Some("https://e.org/x.git"));
        assert_eq!(from(&format!("git+https://e.org/x#commit={c}?signed")).as_deref(), Some("https://e.org/x"));
        assert_eq!(from("git+https://e.org/x.git#tag=v1"), None);
        assert_eq!(from(&format!("https://e.org/{c}.tar.gz")), None);
    }
}
