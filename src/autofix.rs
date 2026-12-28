//! Automatic build fixes. When a build fails, buildbot reads the log against the
//! rules in `autofix_rules` (a TOML file). A rule pairs a pattern with one
//! build file edit; the first rule that matches and changes something is applied
//! and the build runs again. A build that then succeeds keeps the edits in
//! the tree's build file, each reason noted in the tree's history. buildbot itself knows no packages: what counts as
//! fixable, and how, is all in the rules file (see autofix.toml in the source).

use crate::config::Config;
use anyhow::{Context, Result};
use regex::Regex;
use serde::Deserialize;
use std::path::Path;

#[derive(Deserialize, Default)]
struct File {
    #[serde(default)]
    rule: Vec<Rule>,
}

#[derive(Deserialize, Clone)]
pub struct Rule {
    pub name: String,
    /// Regex over the failed attempt's log. `$1` in the other fields is its
    /// first capture group that matched.
    #[serde(rename = "match")]
    pub pattern: String,
    /// Captures this rule must leave alone.
    #[serde(default)]
    pub except: Vec<String>,
    /// The reason noted in the tree's history.
    pub why: String,
    /// Appended to CFLAGS and CXXFLAGS at the start of build().
    pub build_flags: Option<String>,
    /// `NAME=value`, exported for the whole build file.
    pub export: Option<String>,
    /// A regex for a file in the repos' file lists; its package becomes a makedepend.
    pub makedepend_file: Option<String>,
}

/// The rules buildbot comes with (autofix.toml in the source).
const BUILT_IN: &str = include_str!("../autofix.toml");

pub fn load(cfg: &Config) -> Result<Vec<Rule>> {
    let path = &cfg.autofix_rules;
    if path.as_os_str().is_empty() {
        return Ok(vec![]);
    }
    if !path.exists() {
        let file: File = toml::from_str(BUILT_IN).context("reading the built-in autofix rules")?;
        return Ok(file.rule);
    }
    let text = std::fs::read_to_string(path)?;
    let file: File = toml::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
    Ok(file.rule)
}

pub struct Fix {
    pub text: String,
    pub why: String,
    pub makedepend: Option<String>,
}

/// The first fix the rules offer for this log that changes the build file.
/// `owner` maps a file regex to the package that has such a file.
pub fn find(rules: &[Rule], log: &str, pkgbuild: &str, owner: &dyn Fn(&str) -> Option<String>) -> Option<Fix> {
    for rule in rules {
        let Ok(re) = Regex::new(&rule.pattern) else {
            println!("  autofix: rule {} has a bad pattern, skipped", rule.name);
            continue;
        };
        let mut seen: Vec<String> = vec![];
        for caps in re.captures_iter(log) {
            let cap = (1..caps.len()).find_map(|i| caps.get(i)).map_or("", |m| m.as_str()).to_string();
            if rule.except.contains(&cap) || seen.contains(&cap) {
                continue;
            }
            seen.push(cap.clone());
            let sub = |s: &str| s.replace("$1", &cap);
            let mut makedepend = None;
            let text = if let Some(f) = &rule.build_flags {
                add_build_flags(pkgbuild, &sub(f))
            } else if let Some(e) = &rule.export {
                add_export(pkgbuild, &sub(e))
            } else if let Some(f) = &rule.makedepend_file {
                owner(&f.replace("$1", &posix_escape(&cap))).and_then(|p| {
                    let t = add_to_array(pkgbuild, "makedepends", &p);
                    makedepend = Some(p);
                    t
                })
            } else {
                None
            };
            if let Some(text) = text {
                return Some(Fix { text, why: format!("{}: {}", rule.name, sub(&rule.why)), makedepend });
            }
        }
    }
    None
}

fn posix_escape(s: &str) -> String {
    s.chars().fold(String::new(), |mut o, c| {
        if r".[]()*+?{}|^$\".contains(c) {
            o.push('\\');
        }
        o.push(c);
        o
    })
}

fn insert_after(text: &str, at: impl Fn(&str) -> bool, line: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let i = lines.iter().position(|l| at(l))?;
    let mut out: Vec<&str> = lines[..=i].to_vec();
    out.push(line);
    out.extend(&lines[i + 1..]);
    Some(out.join("\n") + "\n")
}

fn add_build_flags(text: &str, flags: &str) -> Option<String> {
    let line = format!("  export CFLAGS+=\" {flags}\" CXXFLAGS+=\" {flags}\"");
    if text.contains(&line) {
        return None;
    }
    insert_after(text, |l| l.replace(' ', "").starts_with("build(){"), &line)
}

fn add_export(text: &str, kv: &str) -> Option<String> {
    let line = format!("export {kv}");
    if text.lines().any(|l| l.trim() == line) {
        return None;
    }
    insert_after(text, |l| l.starts_with("pkgrel="), &line)
}

/// Add `pkg` to the top-level array `name` (creating it after pkgrel=).
/// None if it's already there.
pub fn add_to_array(text: &str, name: &str, pkg: &str) -> Option<String> {
    let start = format!("{name}=(");
    let mut in_array = false;
    for l in text.lines() {
        if l.starts_with(&start) {
            in_array = true;
        }
        if in_array {
            let body = l.split('#').next().unwrap_or("");
            if body.split(|c: char| c.is_whitespace() || "()'\"=".contains(c)).any(|w| w == pkg) {
                return None;
            }
            if body.contains(')') {
                break;
            }
        }
    }
    if text.lines().any(|l| l.starts_with(&start)) {
        let mut done = false;
        let out: Vec<String> = text
            .lines()
            .map(|l| {
                if !done && l.starts_with(&start) {
                    done = true;
                    format!("{start}{pkg} {}", &l[start.len()..])
                } else {
                    l.to_string()
                }
            })
            .collect();
        return Some(out.join("\n") + "\n");
    }
    insert_after(text, |l| l.starts_with("pkgrel="), &format!("{start}{pkg})"))
}

/// Whether the build file builds more than one package (then depends live in
/// the package_*() functions and buildbot can't tell which one to change).
pub fn is_split(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join(".SRCINFO")).map(|s| s.lines().filter(|l| l.starts_with("pkgname = ")).count() > 1).unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules() -> Vec<Rule> {
        let f: File = toml::from_str(BUILT_IN).unwrap();
        f.rule
    }

    const PB: &str = "pkgname=x\npkgver=1\npkgrel=1\nmakedepends=('cmake' git)\nbuild() {\n  cmake -B build\n}\n";

    #[test]
    fn warning_made_fatal() {
        let log = "Formatting.cpp:317:25: error: writing 32 bytes into a region of size 31 [-Werror=stringop-overflow=]\n";
        let f = find(&rules(), log, PB, &|_| None).unwrap();
        assert!(f.text.contains("build() {\n  export CFLAGS+=\" -Wno-error=stringop-overflow\" CXXFLAGS+=\" -Wno-error=stringop-overflow\"\n"), "{}", f.text);
        // Applied once only.
        assert!(find(&rules(), log, &f.text, &|_| None).is_none());
        // Hardening warnings stay errors.
        assert!(find(&rules(), "x.c:1: error: format not a string literal [-Werror=format-security]", PB, &|_| None).is_none());
        // clang's spelling.
        let f = find(&rules(), "a.c:3:1: error: unused variable 'x' [-Werror,-Wunused-variable]", PB, &|_| None).unwrap();
        assert!(f.text.contains("-Wno-error=unused-variable"));
    }

    #[test]
    fn old_cmake() {
        let log = "CMake Error at CMakeLists.txt:1 (cmake_minimum_required):\n  Compatibility with CMake < 3.5 has been removed from CMake.\n";
        let f = find(&rules(), log, PB, &|_| None).unwrap();
        assert!(f.text.contains("pkgrel=1\nexport CMAKE_POLICY_VERSION_MINIMUM=3.5\n"));
    }

    #[test]
    fn missing_dependency() {
        let owner = |re: &str| {
            assert_eq!(re, r"usr/(lib|share)/pkgconfig/libzip\.pc");
            Some("libzip".to_string())
        };
        let f = find(&rules(), "meson.build:3:0: ERROR: Dependency \"libzip\" not found, tried pkgconfig\n", PB, &owner).unwrap();
        assert!(f.text.contains("makedepends=(libzip 'cmake' git)"), "{}", f.text);
        assert_eq!(f.makedepend.as_deref(), Some("libzip"));
        // Already a makedepend: nothing to do.
        assert!(find(&rules(), "ERROR: Dependency \"libzip\" not found", &f.text, &owner).is_none());
        // Optional checks aren't failures.
        let none = |_: &str| -> Option<String> { panic!("optional check looked up") };
        assert!(find(&rules(), "Run-time dependency libzip found: NO (tried pkgconfig)\n-- Could NOT find GTest (missing: GTEST_LIBRARY)\n", PB, &none).is_none());
        // A REQUIRED CMake package is.
        let gtest = |re: &str| { assert!(re.contains("GTest")); Some("gtest".to_string()) };
        assert!(find(&rules(), "CMake Error at /usr/share/cmake/Modules/FindPackageHandleStandardArgs.cmake:290 (message):\n  Could NOT find GTest (missing: GTEST_LIBRARY)\n", PB, &gtest).is_some());
        // No makedepends array yet.
        let t = add_to_array("pkgname=x\npkgrel=1\n", "makedepends", "boost").unwrap();
        assert_eq!(t, "pkgname=x\npkgrel=1\nmakedepends=(boost)\n");
        // A multi-line array.
        assert!(add_to_array("pkgrel=1\nmakedepends=(\n  'boost'\n)\n", "makedepends", "boost").is_none());
    }
}
