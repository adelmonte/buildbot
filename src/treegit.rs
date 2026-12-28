//! The tree's history: a git repository in the tree directory with one commit
//! per buildbot command or daemon cycle that changed it. The message names the
//! command, then each package that changed (added, dropped, old -> new
//! version, which files) and any notes buildbot left on the way, such as an
//! automatic fix. Edits made by hand are committed on
//! their own the next time buildbot takes its lock. `tree_history = false` turns
//! it off.

use crate::srcinfo;
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

static NOTES: Mutex<Vec<String>> = Mutex::new(Vec::new());
static SUBJECT: Mutex<Option<String>> = Mutex::new(None);

/// Something worth saying in the next commit's message.
pub fn note(msg: impl Into<String>) {
    NOTES.lock().unwrap_or_else(|e| e.into_inner()).push(msg.into());
}

/// The next commit's first line (default: the buildbot command line).
pub fn subject(s: impl Into<String>) {
    *SUBJECT.lock().unwrap_or_else(|e| e.into_inner()) = Some(s.into());
}

pub(crate) fn git(tree: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(tree);
    for (k, v) in [
        ("GIT_AUTHOR_NAME", "buildbot"),
        ("GIT_AUTHOR_EMAIL", "buildbot@localhost"),
        ("GIT_COMMITTER_NAME", "buildbot"),
        ("GIT_COMMITTER_EMAIL", "buildbot@localhost"),
    ] {
        c.env(k, v);
    }
    c
}

fn run(c: &mut Command) -> Result<String> {
    let out = c.output().context("running git")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Commit whatever changed in the tree, if anything. `outside`: changes buildbot
/// didn't make (hand edits), committed under their own subject.
pub fn commit(tree: &Path, outside: bool) -> Result<()> {
    if !tree.exists() {
        return Ok(());
    }
    let fresh = !tree.join(".git").exists();
    if fresh {
        run(git(tree).args(["init", "-q", "-b", "main"]))?;
    }
    run(git(tree).args(["add", "-A"]))?;
    if git(tree).args(["diff", "--cached", "--quiet"]).status()?.success() {
        if !outside {
            NOTES.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        return Ok(());
    }
    let subject = if fresh {
        "The tree when its history started".to_string()
    } else if outside {
        "Changes made outside buildbot".to_string()
    } else {
        SUBJECT.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_else(|| {
            let args: Vec<String> = std::env::args().skip(1).collect();
            format!("buildbot {}", args.join(" "))
        })
    };
    let subject = one_line(&subject);
    let mut msg = subject;
    if !fresh {
        let summary = summary(tree)?;
        if !summary.is_empty() {
            msg += "\n\n";
            msg += &summary.join("\n");
        }
        if !outside {
            let notes = std::mem::take(&mut *NOTES.lock().unwrap_or_else(|e| e.into_inner()));
            if !notes.is_empty() {
                msg += "\n\n";
                msg += &notes.join("\n");
            }
        }
    }
    run(git(tree).args(["commit", "-q", "--no-verify", "-m", &msg]))?;
    Ok(())
}

/// Commit one change under a message of its own: `about` goes below the
/// list of what changed. What was done before it is committed first.
pub fn commit_one(tree: &Path, subject: &str, body: &str, about: &str) -> Result<()> {
    run(git(tree).args(["add", "-A"]))?;
    if git(tree).args(["diff", "--cached", "--quiet"]).status()?.success() {
        return Ok(());
    }
    let parts = [one_line(subject), body.trim().to_string(), summary(tree)?.join("\n"), about.trim().to_string()];
    let msg = parts.iter().filter(|p| !p.is_empty()).cloned().collect::<Vec<_>>().join("\n\n");
    run(git(tree).args(["commit", "-q", "--no-verify", "-m", &msg]))?;
    Ok(())
}

/// A subject fit for `git log --oneline`: its first line, at most 72 chars.
fn one_line(s: &str) -> String {
    let first = s.lines().next().unwrap_or("");
    if first.chars().count() <= 72 && !s.contains('\n') {
        return first.to_string();
    }
    format!("{}...", first.chars().take(69).collect::<String>().trim_end())
}

/// One line per package in the staged change.
fn summary(tree: &Path) -> Result<Vec<String>> {
    let status = run(git(tree).args(["diff", "--cached", "--name-status", "--no-renames"]))?;
    let mut files: BTreeMap<String, Vec<(char, String)>> = BTreeMap::new();
    for line in status.lines() {
        let Some((st, path)) = line.split_once('\t') else { continue };
        let Some((base, file)) = path.split_once('/') else { continue };
        files.entry(base.to_string()).or_default().push((st.chars().next().unwrap_or('M'), file.to_string()));
    }
    let version = |rev: Option<&str>, base: &str| -> Option<String> {
        let text = match rev {
            Some(r) => run(git(tree).args(["show", &format!("{r}:{base}/.SRCINFO")])).ok()?,
            None => std::fs::read_to_string(tree.join(base).join(".SRCINFO")).ok()?,
        };
        Some(srcinfo::parse(&text).full_version())
    };
    let mut out = vec![];
    for (base, changed) in files {
        let added = !crate::util::build_file(&tree.join(&base)).exists() || changed.iter().all(|(s, _)| *s == 'A');
        let gone = !tree.join(&base).exists();
        let names: Vec<&str> = changed.iter().map(|(_, f)| f.as_str()).filter(|f| *f != ".SRCINFO").collect();
        let line = if gone {
            format!("-{base}: dropped")
        } else if added && changed.iter().all(|(s, _)| *s == 'A') {
            format!("+{base} {}: added", version(None, &base).unwrap_or_default())
        } else {
            let (old, new) = (version(Some("HEAD"), &base), version(None, &base));
            let ver = match (old, new) {
                (Some(o), Some(n)) if o != n => format!(" {o} -> {n}"),
                (_, Some(n)) => format!(" {n}"),
                _ => String::new(),
            };
            format!("{base}{ver}: {}", if names.is_empty() { ".SRCINFO".to_string() } else { names.join(", ") })
        };
        out.push(line);
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The notes and the subject are the whole process's: tests that commit
    /// take turns.
    pub static TURN: Mutex<()> = Mutex::new(());

    fn write(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn log(tree: &Path) -> String {
        run(git(tree).args(["log", "--format=%B%x00"])).unwrap()
    }

    #[test]
    fn commits_say_what_changed() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let t = std::env::temp_dir().join(format!("buildbot-treegit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let si = |v: &str| format!("pkgbase = a\n\tpkgver = {v}\n\tpkgrel = 1\n\npkgname = a\n");
        write(&t.join("a/package.build"), "pkgver=1\n");
        write(&t.join("a/.SRCINFO"), &si("1"));
        commit(&t, false).unwrap();
        assert!(log(&t).starts_with("The tree when its history started"));

        // Nothing changed: no commit.
        commit(&t, false).unwrap();
        assert_eq!(log(&t).matches('\0').count(), 1);

        write(&t.join("a/package.build"), "pkgver=2\n");
        write(&t.join("a/.SRCINFO"), &si("2"));
        // A directory still on the older name is a package all the same.
        write(&t.join("b/package.build"), "pkgver=5\n");
        write(&t.join("b/.SRCINFO"), &si("5").replace("= a", "= b"));
        subject("buildbot bump a");
        note("a: upstream's 2");
        commit(&t, false).unwrap();
        let l = log(&t);
        assert!(l.starts_with("buildbot bump a\n\na 1-1 -> 2-1: package.build\n+b 5-1: added\n\na: upstream's 2"), "{l}");

        assert_eq!(one_line("buildbot add a b\ntwo"), "buildbot add a b...");

        write(&t.join("b/package.build"), "pkgver=6\n");
        write(&t.join("b/.SRCINFO"), &si("6").replace("= a", "= b"));
        commit(&t, false).unwrap();
        assert!(log(&t).contains("\n\nb 5-1 -> 6-1: package.build\n"), "{}", log(&t));

        std::fs::remove_dir_all(t.join("b")).unwrap();
        commit(&t, true).unwrap();
        assert!(log(&t).starts_with("Changes made outside buildbot\n\n-b: dropped"));
        let _ = std::fs::remove_dir_all(&t);
    }
}
