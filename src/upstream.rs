//! buildbot's own upstream check: what the newest release of a project is,
//! from a section of the package's `release-check.toml`. It covers the
//! sources the tree uses (git, github, gitlab, gitea, pypi, cratesio, npm,
//! regex, cpan, httpheader, jq, debianpkg, combiner, manual), with git, curl
//! and jq.

use crate::util;
use anyhow::{Context, Result, bail};
use regex::Regex;
use std::cmp::Ordering;
use std::process::Command;

/// The newest version the section `key` names. A combiner section joins the
/// answers of the sections it lists (`from`) as its `format` says ($1, $2…).
/// With `prereleases` an rc or beta newer than every release is taken.
pub fn latest_of(all: &toml::Table, key: &str, github_token: Option<&str>, prereleases: bool) -> Result<String> {
    let sec = all.get(key).and_then(|v| v.as_table()).with_context(|| format!("no section {key}"))?;
    section(all, sec, github_token, prereleases)
}

fn section(all: &toml::Table, sec: &toml::Table, github_token: Option<&str>, prereleases: bool) -> Result<String> {
    if text(sec, "source") != Some("combiner") {
        return latest(sec, github_token, prereleases);
    }
    let mut out = text(sec, "format").context("no format")?.to_string();
    let from: Vec<&str> = sec.get("from").and_then(|f| f.as_array()).context("no from")?.iter().filter_map(|v| v.as_str()).collect();
    for (i, part) in from.iter().enumerate().rev() {
        out = out.replace(&format!("${}", i + 1), &latest_of(all, part, github_token, prereleases)?);
    }
    Ok(out)
}

/// What a section and its fallbacks said.
pub struct Answer {
    /// The newest version, or why nothing gave one.
    pub version: Result<String>,
    /// Why the section's own source failed, when a fallback was asked.
    pub first_error: Option<String>,
}

/// As `latest_of`, but when the section's source fails, the section in its
/// `fallback` table is asked instead (and that one's own fallback after it).
/// A source that answers is never second-guessed, whatever version it gives.
pub fn answer(all: &toml::Table, key: &str, github_token: Option<&str>, prereleases: bool) -> Answer {
    let mut version = latest_of(all, key, github_token, prereleases);
    let mut first_error = None;
    let mut sec = all.get(key).and_then(|v| v.as_table());
    while let (Err(e), Some(next)) = (&version, sec.and_then(|s| s.get("fallback")).and_then(|f| f.as_table())) {
        first_error.get_or_insert_with(|| format!("{e:#}"));
        version = section(all, next, github_token, prereleases);
        sec = Some(next);
    }
    Answer { version, first_error }
}

/// The newest version one section of a `release-check.toml` names, after its
/// include/exclude filters, prefix and pattern options.
pub fn latest(sec: &toml::Table, github_token: Option<&str>, prereleases: bool) -> Result<String> {
    let source = text(sec, "source").context("no source")?;
    let found = match source {
        "manual" => vec![sec.get("manual").map(plain).context("no manual version")?],
        "git" => {
            let url = text(sec, "git").context("no git url")?;
            if flag(sec, "use_commit") {
                vec![commit(url, text(sec, "branch"))?]
            } else {
                tags(url)?
            }
        }
        "github" => {
            let repo = text(sec, "github").context("no github repository")?;
            let host = text(sec, "host").unwrap_or("github.com");
            if flag(sec, "use_commit") {
                vec![commit(&format!("https://{host}/{repo}.git"), text(sec, "branch"))?]
            } else if flag(sec, "use_latest_release") {
                let api = if host == "github.com" { "https://api.github.com".to_string() } else { format!("https://{host}/api/v3") };
                let j = json(&format!("{api}/repos/{repo}/releases/latest"), github_token)?;
                vec![j["tag_name"].as_str().context("no latest release")?.to_string()]
            } else if flag(sec, "use_max_tag") || flag(sec, "use_latest_tag") {
                tags(&format!("https://{host}/{repo}.git"))?
            } else {
                bail!("a github check needs use_max_tag, use_latest_release or use_commit");
            }
        }
        "gitlab" => {
            let repo = text(sec, "gitlab").context("no gitlab repository")?;
            let host = text(sec, "host").unwrap_or("gitlab.com");
            let url = format!("https://{host}/{repo}.git");
            if flag(sec, "use_commit") {
                vec![commit(&url, text(sec, "branch"))?]
            } else if flag(sec, "use_max_tag") {
                tags(&url)?
            } else {
                bail!("a gitlab check needs use_max_tag or use_commit");
            }
        }
        "gitea" => {
            let repo = text(sec, "gitea").context("no gitea repository")?;
            let host = text(sec, "host").unwrap_or("gitea.com");
            if flag(sec, "use_commit") {
                vec![commit(&format!("https://{host}/{repo}.git"), text(sec, "branch"))?]
            } else if flag(sec, "use_max_tag") {
                gitea_tags(&json(&format!("https://{host}/api/v1/repos/{repo}/tags?limit=50"), None)?)?
            } else {
                bail!("a gitea check needs use_max_tag or use_commit");
            }
        }
        "pypi" => {
            let name = text(sec, "pypi").context("no pypi project")?;
            let j = json(&format!("https://pypi.org/pypi/{name}/json"), None)?;
            vec![j["info"]["version"].as_str().context("pypi gave no version")?.to_string()]
        }
        "cratesio" => {
            let name = text(sec, "cratesio").context("no crate")?;
            crate_versions(&json(&format!("https://crates.io/api/v1/crates/{name}"), None)?)?
        }
        "npm" => {
            let name = text(sec, "npm").context("no npm package")?;
            // The short form of the answer: the full one lists every release's files.
            let body = fetch(&format!("https://registry.npmjs.org/{}", name.replace('/', "%2F")), &["-H", "Accept: application/vnd.npm.install-v1+json"])?;
            vec![npm_latest(&serde_json::from_str(&body).context("npm didn't answer with JSON")?)?]
        }
        "cpan" => {
            let name = text(sec, "cpan").context("no cpan distribution")?;
            let j = json(&format!("https://fastapi.metacpan.org/release/{name}"), None)?;
            vec![j["version"].as_str().map(str::to_string).or_else(|| j["version"].as_f64().map(|v| v.to_string())).context("cpan gave no version")?]
        }
        "regex" => {
            let url = text(sec, "url").context("no url")?;
            let re = Regex::new(text(sec, "regex").context("no regex")?).context("bad regex")?;
            matches(&re, &fetch(url, &[])?)
        }
        "httpheader" => {
            let url = text(sec, "url").context("no url")?;
            let re = Regex::new(text(sec, "regex").context("no regex")?).context("bad regex")?;
            let header = text(sec, "header").unwrap_or("Location").to_lowercase();
            let head = fetch(url, &["-I", "--max-redirs", "0"]).or_else(|_| fetch(url, &["-I"]))?;
            let value = head
                .lines()
                .filter_map(|l| l.split_once(':'))
                .find(|(k, _)| k.trim().to_lowercase() == header)
                .map(|(_, v)| v.trim().to_string())
                .with_context(|| format!("no {header} header"))?;
            matches(&re, &value)
        }
        "jq" => {
            let url = text(sec, "url").context("no url")?;
            let filter = text(sec, "filter").context("no filter")?;
            let token = github_token.filter(|_| url.starts_with("https://api.github.com/"));
            let auth = token.map(|t| format!("Authorization: Bearer {t}"));
            let more: Vec<&str> = auth.iter().flat_map(|a| ["-H", a.as_str()]).collect();
            let body = fetch(url, &more)?;
            let out = util::output_with_stdin(Command::new("jq").args(["-r", filter]), &body)?;
            out.lines().map(str::to_string).collect()
        }
        "debianpkg" => {
            let name = text(sec, "debianpkg").context("no debian package")?;
            let j = json(&format!("https://sources.debian.org/api/src/{name}/"), None)?;
            let strip = flag(sec, "strip_release");
            j["versions"]
                .as_array()
                .context("debian gave no versions")?
                .iter()
                .filter_map(|v| v["version"].as_str())
                .map(|v| if strip { v.rsplit_once('-').map_or(v, |(a, _)| a) } else { v }.to_string())
                .collect()
        }
        other => bail!("buildbot doesn't check the source \"{other}\""),
    };
    pick(sec, found, prereleases)
}

/// Filter the candidates as the section says, apply its prefix and
/// from_pattern/to_pattern, and take the newest. A plain release (1.2.3,
/// R_1_2_3) wins over anything with a tail (1.2.3-rc1, 1.3.0-nightly.5),
/// which is only taken when upstream has nothing else, or with `prereleases`
/// when it is the newest (7.4-rc7 over 7.3.9).
pub fn pick(sec: &toml::Table, found: Vec<String>, prereleases: bool) -> Result<String> {
    let whole = |k: &str| -> Result<Option<Regex>> {
        text(sec, k).map(|r| Regex::new(&format!("^(?:{r})$")).with_context(|| format!("bad {k}"))).transpose()
    };
    let (include, exclude) = (whole("include_regex")?, whole("exclude_regex")?);
    let ignored: Vec<&str> = text(sec, "ignored").unwrap_or("").split_whitespace().collect();
    let prefix = text(sec, "prefix").unwrap_or("");
    let from = text(sec, "from_pattern").map(Regex::new).transpose().context("bad from_pattern")?;
    let to = text(sec, "to_pattern").map(python_template);
    let release = Regex::new(r"^[A-Za-z_-]*(\d+(\.\d+)*|\d+(_\d+)*)[a-z]?$").unwrap();
    let shape = |v: &str| -> String {
        let v = v.strip_prefix(prefix).unwrap_or(v);
        match (&from, &to) {
            (Some(f), Some(t)) => f.replace_all(v, t.as_str()).to_string(),
            _ => v.to_string(),
        }
    };
    found
        .iter()
        .filter(|v| !v.is_empty())
        .filter(|v| include.as_ref().is_none_or(|r| r.is_match(v)))
        .filter(|v| !exclude.as_ref().is_some_and(|r| r.is_match(v)))
        .filter(|v| !ignored.contains(&v.as_str()))
        .map(|v| shape(v))
        .filter(|v| !v.is_empty())
        .max_by(|a, b| {
            let plain = if prereleases { Ordering::Equal } else { release.is_match(a).cmp(&release.is_match(b)) };
            plain.then_with(|| util::vercmp(a, b))
        })
        .context("nothing upstream matches the check")
}

/// Python's `\1` and `\g<1>` in a replacement, as the regex crate spells them.
fn python_template(t: &str) -> String {
    let t = t.replace('$', "$$");
    let t = Regex::new(r"\\g<(\w+)>").unwrap().replace_all(&t, "$${$1}").to_string();
    Regex::new(r"\\(\d)").unwrap().replace_all(&t, "$${$1}").to_string()
}

/// Every match of the pattern: its first group if it has one.
fn matches(re: &Regex, body: &str) -> Vec<String> {
    re.captures_iter(body).filter_map(|c| c.get(if re.captures_len() > 1 { 1 } else { 0 })).map(|m| m.as_str().to_string()).collect()
}

/// The tag names in a Gitea (Forgejo, Codeberg) tag list.
fn gitea_tags(j: &serde_json::Value) -> Result<Vec<String>> {
    Ok(j.as_array().context("gitea gave no tags")?.iter().filter_map(|t| t["name"].as_str()).map(str::to_string).collect())
}

/// Every version of a crate that wasn't yanked; from an answer that lists
/// none, its newest release.
fn crate_versions(j: &serde_json::Value) -> Result<Vec<String>> {
    let listed: Vec<String> = j["versions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| v["yanked"].as_bool() != Some(true))
        .filter_map(|v| v["num"].as_str())
        .map(str::to_string)
        .collect();
    if !listed.is_empty() {
        return Ok(listed);
    }
    let c = &j["crate"];
    let newest = c["max_stable_version"].as_str().or(c["max_version"].as_str()).filter(|v| !v.is_empty());
    Ok(vec![newest.context("crates.io gave no version")?.to_string()])
}

/// What npm calls the package's latest release.
fn npm_latest(j: &serde_json::Value) -> Result<String> {
    j["dist-tags"]["latest"].as_str().map(str::to_string).context("npm gave no latest version")
}

fn text<'a>(sec: &'a toml::Table, key: &str) -> Option<&'a str> {
    sec.get(key).and_then(|v| v.as_str())
}

fn flag(sec: &toml::Table, key: &str) -> bool {
    sec.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}

fn plain(v: &toml::Value) -> String {
    v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())
}

fn git(args: &[&str]) -> Result<String> {
    util::output(Command::new("timeout").args(["60", "git", "-c", "credential.helper=", "ls-remote"]).args(args).env("GIT_TERMINAL_PROMPT", "0"))
}

fn tags(url: &str) -> Result<Vec<String>> {
    Ok(git(&["--tags", "--refs", url])?.lines().filter_map(|l| l.split_once("refs/tags/")).map(|(_, t)| t.to_string()).collect())
}

fn commit(url: &str, branch: Option<&str>) -> Result<String> {
    let r = branch.map(|b| format!("refs/heads/{b}")).unwrap_or_else(|| "HEAD".into());
    let out = git(&[url, &r])?;
    out.split_whitespace().next().map(str::to_string).with_context(|| format!("{url} has no {r}"))
}

fn fetch(url: &str, more: &[&str]) -> Result<String> {
    util::output(Command::new("curl").args(["-fsSL", "--compressed", "--max-time", "40", "--retry", "1", "-A", "buildbot"]).args(more).arg("--").arg(url))
}

fn json(url: &str, token: Option<&str>) -> Result<serde_json::Value> {
    let auth = token.map(|t| format!("Authorization: Bearer {t}"));
    let more: Vec<&str> = auth.iter().flat_map(|a| ["-H", a.as_str()]).collect();
    serde_json::from_str(&fetch(url, &more)?).with_context(|| format!("{url} didn't answer with JSON"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sec(t: &str) -> toml::Table {
        toml::from_str(t).unwrap()
    }

    fn js(t: &str) -> serde_json::Value {
        serde_json::from_str(t).unwrap()
    }

    #[test]
    fn a_fallback_is_asked_only_when_the_source_fails() {
        // A manual source with no version is a source that fails.
        let all = sec("[works]\nsource = 'manual'\nmanual = '1.0'\n[works.fallback]\nsource = 'manual'\nmanual = '9.0'\n\
            [dead]\nsource = 'manual'\n[dead.fallback]\nsource = 'manual'\nmanual = '2.0'\n\
            [alone]\nsource = 'manual'\n");
        let a = answer(&all, "works", None, false);
        assert_eq!((a.version.unwrap().as_str(), a.first_error), ("1.0", None));
        let a = answer(&all, "dead", None, false);
        assert_eq!((a.version.unwrap().as_str(), a.first_error.as_deref()), ("2.0", Some("no manual version")));
        let a = answer(&all, "alone", None, false);
        assert!(a.version.is_err() && a.first_error.is_none());
    }

    #[test]
    fn a_fallback_can_have_its_own() {
        let all = sec("[a]\nsource = 'nowhere'\n[a.fallback]\nsource = 'manual'\n[a.fallback.fallback]\nsource = 'manual'\nmanual = '3.1'\n\
            [b]\nsource = 'nowhere'\n[b.fallback]\nsource = 'manual'\n[b.fallback.fallback]\nsource = 'manual'\n\
            [part]\nsource = 'manual'\nmanual = '7'\n\
            [c]\nsource = 'manual'\n[c.fallback]\nsource = 'combiner'\nfrom = ['part', 'part']\nformat = '$1.$2'\n");
        let a = answer(&all, "a", None, false);
        assert_eq!(a.version.unwrap(), "3.1");
        assert!(a.first_error.unwrap().contains("nowhere"));
        // All three failed: the last one's reason, and the first one's.
        let b = answer(&all, "b", None, false);
        assert_eq!(format!("{:#}", b.version.unwrap_err()), "no manual version");
        assert!(b.first_error.unwrap().contains("nowhere"));
        assert_eq!(answer(&all, "c", None, false).version.unwrap(), "7.7");
    }

    #[test]
    fn gitea_tag_lists() {
        let j = js(r#"[{"name":"v1.9.0","id":"abc"},{"name":"v1.10.0"},{"name":"v2.0.0-rc1"},{"name":"nightly"}]"#);
        let s = sec("prefix = 'v'\nexclude_regex = 'nightly'");
        assert_eq!(pick(&s, gitea_tags(&j).unwrap(), false).unwrap(), "1.10.0");
        assert!(gitea_tags(&js(r#"{"message":"not found"}"#)).is_err());
    }

    #[test]
    fn crate_versions_leave_out_the_yanked() {
        let j = js(r#"{"crate":{"max_version":"2.0.0-beta.1","max_stable_version":"1.4.0"},
            "versions":[{"num":"2.0.0-beta.1","yanked":false},{"num":"1.5.0","yanked":true},{"num":"1.4.0","yanked":false},{"num":"1.3.9","yanked":false}]}"#);
        assert_eq!(pick(&sec(""), crate_versions(&j).unwrap(), false).unwrap(), "1.4.0");
        assert_eq!(pick(&sec(""), crate_versions(&j).unwrap(), true).unwrap(), "2.0.0-beta.1");
        let short = js(r#"{"crate":{"max_version":"0.3.0-rc.1","max_stable_version":"0.2.7"}}"#);
        assert_eq!(crate_versions(&short).unwrap(), ["0.2.7"]);
        assert_eq!(crate_versions(&js(r#"{"crate":{"max_version":"0.3.0-rc.1","max_stable_version":null}}"#)).unwrap(), ["0.3.0-rc.1"]);
        assert!(crate_versions(&js(r#"{"errors":[{"detail":"no such crate"}]}"#)).is_err());
    }

    #[test]
    fn npm_latest_release() {
        let j = js(r#"{"name":"@scope/tool","dist-tags":{"latest":"4.2.1","next":"5.0.0-beta.2"},"versions":{}}"#);
        assert_eq!(pick(&sec(""), vec![npm_latest(&j).unwrap()], false).unwrap(), "4.2.1");
        assert!(npm_latest(&js(r#"{"error":"Not found"}"#)).is_err());
    }

    #[test]
    fn the_newest_tag_that_passes_the_filters() {
        let s = sec("prefix = 'v'\ninclude_regex = 'v\\d+\\.\\d+(\\.\\d+)?'\nexclude_regex = 'v9\\..*'");
        let found = ["v1.2.0", "v1.10.0", "v1.9", "v9.0.0", "v1.11.0-rc1", "nightly"].map(String::from).to_vec();
        assert_eq!(pick(&s, found, false).unwrap(), "1.10.0");
    }

    #[test]
    fn patterns_rewrite_the_version() {
        let s = sec("from_pattern = 'R_(\\d+)_(\\d+)_(\\d+)'\nto_pattern = '\\1.\\2.\\3'");
        assert_eq!(pick(&s, vec!["R_2_7_1".into(), "R_2_6_4".into()], false).unwrap(), "2.7.1");
        assert!(pick(&sec("include_regex = 'x'"), vec!["1.0".into()], false).is_err());
    }

    #[test]
    fn a_plain_release_wins_over_a_tagged_one() {
        let found = ["0.20.0", "0.20.0-nightly.20261213.1.g607466f", "0.21.0-rc1", "2014-02-21", "20110104_5.3.0.0035"].map(String::from).to_vec();
        assert_eq!(pick(&sec(""), found, false).unwrap(), "0.20.0");
        assert_eq!(pick(&sec(""), vec!["1.0-rc1".into(), "1.0-rc2".into()], false).unwrap(), "1.0-rc2");
        let kernel = || vec!["7.4-rc7".to_string(), "7.3.9".to_string()];
        let s = sec("from_pattern = '-rc'\nto_pattern = 'rc'");
        assert_eq!(pick(&s, kernel(), false).unwrap(), "7.3.9");
        assert_eq!(pick(&s, kernel(), true).unwrap(), "7.4rc7");
        assert_eq!(pick(&s, vec!["7.4-rc7".into(), "7.4".into()], true).unwrap(), "7.4");
    }
}
