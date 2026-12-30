//! `buildbot new`: a build file from scratch. Given a project's page (GitHub,
//! GitLab and its self-hosted sites, Codeberg and other Gitea/Forgejo sites,
//! PyPI, crates.io, npm) or a direct download, it finds the newest release,
//! downloads it once to take its checksum and see what builds it (Cargo,
//! meson, CMake, autotools, Python, Go, npm), and writes <dir>/<name>/ with
//! a build file in that build system's usual shape and the release-check.toml
//! that follows the same site, so buildbot keeps it updated. The flags stay out
//! of it: buildbot adds them at build time. `buildbot add` puts it in the tree.

use crate::settings::Settings;
use crate::util;
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const KINDS: [&str; 8] = ["rust", "meson", "cmake", "autotools", "python", "go", "node", "bin"];

pub struct Opts {
    pub name: String,
    pub url: String,
    pub kind: Option<String>,
    pub version: Option<String>,
    pub into: PathBuf,
    pub maintainer: String,
    /// The git repository's newest commit, not a release...
    pub git: bool,
    /// ...of this branch...
    pub branch: Option<String>,
    /// ...or this commit, pinned.
    pub commit: Option<String>,
}

struct Project {
    /// The project's page, for url=.
    home: String,
    desc: String,
    license: String,
    pkgver: String,
    /// The download with the version written as $pkgver.
    source: String,
    /// The download itself.
    fetch: String,
    /// The release-check.toml section's body: how buildbot finds new releases.
    release_check: String,
    /// The build system the site itself implies (npm: node).
    kind: Option<&'static str>,
    /// The commit to build, of a git package.
    commit: Option<String>,
}

/// Where a URL points.
#[derive(Debug, PartialEq)]
enum Site {
    GitHub { owner: String, repo: String },
    GitLab { host: String, path: String },
    Gitea { host: String, owner: String, repo: String },
    PyPI(String),
    Crates(String),
    Npm(String),
    Download,
}

pub fn run(o: &Opts) -> Result<PathBuf> {
    if let Some(k) = &o.kind
        && !KINDS.contains(&k.as_str())
    {
        bail!("--type is one of {}", KINDS.join(", "));
    }
    let dir = o.into.join(&o.name);
    if util::build_file(&dir).exists() {
        bail!("{} already exists", util::build_file(&dir).display());
    }
    let bin = o.kind.as_deref() == Some("bin");
    let v = o.version.as_deref();
    let site = site(&o.url);
    if o.git {
        return git(o, site, &dir);
    }
    if bin && !matches!(site, Site::GitHub { .. } | Site::Download) {
        bail!("--type bin takes a GitHub project (its release downloads) or a direct download link");
    }
    let mut p = match site {
        Site::GitHub { owner, repo } => from_github(&owner, &repo, v, bin)?,
        Site::GitLab { host, path } => from_gitlab(&host, &path, v)?,
        Site::Gitea { host, owner, repo } => from_gitea(&host, &owner, &repo, v)?,
        Site::PyPI(name) => from_pypi(&name, v)?,
        Site::Crates(name) => from_crates(&name, v)?,
        Site::Npm(name) => from_npm(&name, v)?,
        Site::Download => from_url(&o.url, v)?,
    };
    std::fs::create_dir_all(&dir)?;
    let file = dir.join(p.fetch.rsplit('/').next().unwrap_or("source"));
    println!("downloading {}", p.fetch);
    util::run(Command::new("curl").args(["-fsSL", "--retry", "2", "-A", AGENT, "-o"]).arg(&file).arg(&p.fetch)).context("the download failed")?;
    let sum = util::output(Command::new("sha256sum").arg(&file))?.split_whitespace().next().unwrap_or_default().to_string();
    let listing = util::output(Command::new("bsdtar").arg("-tf").arg(&file)).unwrap_or_default();
    let appimage = p.fetch.ends_with(".AppImage");
    let top = listing.lines().next().and_then(|l| l.split('/').next()).unwrap_or_default().to_string();
    let kind = match (&o.kind, p.kind) {
        (Some(k), _) => k.clone(),
        (None, Some(k)) => k.to_string(),
        (None, None) => detect(&listing, &top).with_context(|| format!("couldn't tell what builds it; pass --type ({})", KINDS.join(", ")))?,
    };
    // A forge's guess can't tell GPL-3.0-only from -or-later; Cargo.toml says which.
    if kind == "rust"
        && let Some(l) = util::output(Command::new("bsdtar").arg("-xOf").arg(&file).arg(format!("{top}/Cargo.toml"))).ok().and_then(|c| cargo_license(&c))
    {
        p.license = l;
    }
    let _ = std::fs::remove_file(&file);
    // The source directory, with the version as $pkgver where it appears.
    let raw = p.pkgver.replace('_', "-");
    let var = if raw == p.pkgver { "$pkgver" } else { "${pkgver//_/-}" };
    let srcdir = top.replace(&raw, var);
    let local = p.source.split("::").next().filter(|_| p.source.contains("::")).map(String::from).unwrap_or_else(|| p.fetch.rsplit('/').next().unwrap_or("source").replace(&raw, var));
    let text = pkgbuild(&o.name, &kind, &p, &sum, &srcdir, &local, appimage, &o.maintainer);
    std::fs::write(dir.join(util::BUILD_FILE), text)?;
    if !p.release_check.is_empty() {
        std::fs::write(dir.join(crate::releases::FILE), format!("# Written by buildbot new: where buildbot looks for new releases.\n[{}]\n{}", toml::Value::String(o.name.clone()), p.release_check))?;
    }
    println!("{}: {kind}, {} {}", o.name, p.pkgver, if p.license.is_empty() { "(license unknown: fill in license=)".to_string() } else { p.license.clone() });
    Ok(dir)
}

/// `run` for a git package: the repository's history says the version and
/// what builds it, and the build file names the commit.
fn git(o: &Opts, site: Site, dir: &Path) -> Result<PathBuf> {
    if o.kind.as_deref() == Some("bin") {
        bail!("--type bin packages a release's download: not with --git, --branch or --commit");
    }
    let page = o.url.trim().trim_end_matches('/').trim_end_matches(".git").to_string();
    // What the site says about the project is a help, not needed.
    let api = |url: String| get(&url, &[]).unwrap_or_default();
    let (home, url, desc, license) = match site {
        Site::GitHub { owner, repo } => {
            let home = format!("https://github.com/{owner}/{repo}");
            let i = api(format!("https://api.github.com/repos/{owner}/{repo}"));
            (home.clone(), format!("{home}.git"), s(&i["description"]), s(&i["license"]["spdx_id"]))
        }
        Site::GitLab { host, path } => {
            let home = format!("https://{host}/{path}");
            let i = api(format!("https://{host}/api/v4/projects/{}", path.replace('/', "%2F")));
            (home.clone(), format!("{home}.git"), s(&i["description"]), String::new())
        }
        Site::Gitea { host, owner, repo } => {
            let home = format!("https://{host}/{owner}/{repo}");
            let i = api(format!("https://{host}/api/v1/repos/{owner}/{repo}"));
            let license = i["licenses"].as_array().and_then(|l| l.first()).map(s).unwrap_or_default();
            (home.clone(), format!("{home}.git"), s(&i["description"]), license)
        }
        Site::Download => (page, o.url.trim().to_string(), String::new(), String::new()),
        _ => bail!("a git package needs the address of its git repository"),
    };
    println!("reading {url}");
    let repo = crate::pin::Repo::clone(&url, &std::env::temp_dir().join(format!("buildbot-new-{}", std::process::id())))?;
    let head = o.branch.as_ref().map_or("HEAD".to_string(), |b| format!("refs/heads/{b}"));
    let newest = repo.commit(&head).with_context(|| o.branch.as_ref().map_or("the repository is empty".into(), |b| format!("no branch {b}")))?;
    let commit = o.commit.as_ref().map_or(Ok(newest), |c| repo.commit(c))?;
    let files = repo.ask(&["ls-tree", "--name-only", &commit])?;
    if files.lines().any(|f| f == ".gitmodules") {
        println!("warning: it has git submodules: add each as a source and point the submodule at it in prepare()");
    }
    let kind = match &o.kind {
        Some(k) => k.clone(),
        None => detect(&files.lines().map(|f| format!("x/{f}\n")).collect::<String>(), "x").with_context(|| format!("couldn't tell what builds it; pass --type ({})", KINDS.join(", ")))?,
    };
    let quoted = |v: &str| toml::Value::String(v.to_string());
    let p = Project {
        home,
        desc,
        license: if license == "NOASSERTION" { String::new() } else { license },
        pkgver: format!("r{}.{}", repo.ask(&["rev-list", "--count", &commit])?, &commit[..7]),
        source: format!("$pkgname::git+{url}#commit=$_commit"),
        fetch: String::new(),
        release_check: format!("source = \"git\"\ngit = {}\n{}use_commit = true\n", quoted(&url), o.branch.as_ref().map(|b| format!("branch = {}\n", quoted(b))).unwrap_or_default()),
        kind: None,
        commit: Some(commit),
    };
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join(util::BUILD_FILE), pkgbuild(&o.name, &kind, &p, "SKIP", "$pkgname", "$pkgname", false, &o.maintainer))?;
    std::fs::write(dir.join(crate::releases::FILE), format!("# Written by buildbot new: the branch it follows.\n[{}]\n{}", quoted(&o.name), p.release_check))?;
    // Always written: `buildbot add` would keep an older copy's pin otherwise.
    Settings { pinned: o.commit.is_some(), ..Settings::new() }.write(dir)?;
    println!("{}: {kind}, {} {}{}", o.name, p.pkgver, if p.license.is_empty() { "(license unknown: fill in license=)" } else { &p.license }, if o.commit.is_some() { ", pinned" } else { "" });
    Ok(dir.to_path_buf())
}

const AGENT: &str = "buildbot-new (package.build generator)";

/// What a URL is the page (or clone URL) of.
fn site(url: &str) -> Site {
    let u = url.trim().trim_end_matches('/').trim_end_matches(".git");
    let u = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://")).unwrap_or(u);
    let (host, rest) = u.split_once('/').unwrap_or((u, ""));
    let host = host.trim_start_matches("www.").to_string();
    let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
    let two = || (parts.len() == 2).then(|| (parts[0].to_string(), parts[1].to_string()));
    match host.as_str() {
        "github.com" => two().map(|(owner, repo)| Site::GitHub { owner, repo }).unwrap_or(Site::Download),
        "pypi.org" if parts.len() >= 2 && parts[0] == "project" => Site::PyPI(parts[1].to_string()),
        "crates.io" if parts.len() >= 2 && parts[0] == "crates" => Site::Crates(parts[1].to_string()),
        "npmjs.com" if parts.len() >= 2 && parts[0] == "package" => Site::Npm(parts[1..].join("/")),
        "codeberg.org" | "gitea.com" => two().map(|(owner, repo)| Site::Gitea { host: host.clone(), owner, repo }).unwrap_or(Site::Download),
        h if h.contains("gitea") || h.contains("forgejo") => two().map(|(owner, repo)| Site::Gitea { host: host.clone(), owner, repo }).unwrap_or(Site::Download),
        h if (h == "gitlab.com" || h.starts_with("gitlab.") || h == "invent.kde.org" || h == "salsa.debian.org") && parts.len() >= 2 && !rest.contains("/-/") => {
            Site::GitLab { host: host.clone(), path: parts.join("/") }
        }
        _ => Site::Download,
    }
}

fn get(url: &str, headers: &[&str]) -> Result<Value> {
    let mut c = Command::new("curl");
    c.args(["-fsSL", "-A", AGENT]);
    for h in headers {
        c.args(["-H", h]);
    }
    let out = util::output(c.arg(url)).with_context(|| format!("asking {url}"))?;
    Ok(serde_json::from_str(&out)?)
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

/// A release tag's version: what's left once the leading letters ("v",
/// "release-", the project's name) are gone.
fn version_of(tag: &str) -> String {
    let v = tag.trim_start_matches(|c: char| !c.is_ascii_digit());
    v.replace('-', "_")
}

/// A tag's parts: its prefix (for the release check), its version as written, the
/// pkgver, and how the version is written in the build file.
struct Tag {
    prefix: String,
    raw: String,
    pkgver: String,
    var: &'static str,
}

fn tag_parts(tag: &str) -> Tag {
    let raw = tag.trim_start_matches(|c: char| !c.is_ascii_digit()).to_string();
    let pkgver = version_of(tag);
    let var = if raw == pkgver { "$pkgver" } else { "${pkgver//_/-}" };
    Tag { prefix: tag[..tag.len() - raw.len()].to_string(), raw, pkgver, var }
}

fn prefix_line(t: &Tag) -> String {
    if t.prefix.is_empty() { String::new() } else { format!("prefix = {}\n", toml::Value::String(t.prefix.clone())) }
}

/// The tag for `version` among `tags` (newest first), or the newest.
fn pick_tag(tags: &[String], version: Option<&str>) -> Option<String> {
    match version {
        Some(v) => tags.iter().find(|t| version_of(t) == v.replace('-', "_")).cloned().or_else(|| Some(format!("v{v}"))),
        None => tags.first().cloned(),
    }
}

fn from_github(owner: &str, repo: &str, version: Option<&str>, bin: bool) -> Result<Project> {
    let api = |path: &str| get(&format!("https://api.github.com/{path}"), &["Accept: application/vnd.github+json"]);
    let info = api(&format!("repos/{owner}/{repo}"))?;
    let release = match version {
        Some(v) => api(&format!("repos/{owner}/{repo}/releases/tags/v{v}")).or_else(|_| api(&format!("repos/{owner}/{repo}/releases/tags/{v}"))).ok(),
        None => api(&format!("repos/{owner}/{repo}/releases/latest")).ok(),
    };
    let tag = match &release {
        Some(r) => s(&r["tag_name"]),
        None => {
            let tags = api(&format!("repos/{owner}/{repo}/tags"))?;
            let names: Vec<String> = tags.as_array().into_iter().flatten().map(|t| s(&t["name"])).collect();
            pick_tag(&names, version).context("the project has no releases or tags; pass --pkgver")?
        }
    };
    let t = tag_parts(&tag);
    let home = format!("https://github.com/{owner}/{repo}");
    let (fetch, source) = if bin {
        let assets: Vec<String> = release.as_ref().and_then(|r| r["assets"].as_array()).into_iter().flatten().map(|a| s(&a["browser_download_url"])).collect();
        let pick = assets
            .iter()
            .find(|u| {
                let n = u.rsplit('/').next().unwrap_or_default().to_lowercase();
                (n.contains("linux") || n.ends_with(".appimage"))
                    && (n.contains("x86_64") || n.contains("amd64") || n.contains("x64") || n.ends_with(".appimage"))
                    && [".tar.gz", ".tar.xz", ".tar.zst", ".tar.bz2", ".tgz", ".zip", ".appimage"].iter().any(|e| n.ends_with(e))
            })
            .cloned()
            .with_context(|| format!("no Linux x86_64 download among the release's files:\n  {}", assets.join("\n  ")))?;
        let templ = pick.replace(&t.raw, t.var);
        let name = pick.rsplit('/').next().unwrap_or_default().replace(&t.raw, t.var);
        (pick, format!("{name}::{templ}"))
    } else {
        let tag_t = if t.raw.is_empty() { tag.clone() } else { tag.replace(&t.raw, t.var) };
        (format!("{home}/archive/refs/tags/{tag}.tar.gz"), format!("$pkgname-$pkgver.tar.gz::{home}/archive/refs/tags/{tag_t}.tar.gz"))
    };
    let how = if release.is_some() { "use_latest_release = true\n" } else { "use_max_tag = true\n" };
    let license = s(&info["license"]["spdx_id"]);
    Ok(Project {
        home,
        desc: s(&info["description"]),
        license: if license == "NOASSERTION" { String::new() } else { license },
        pkgver: t.pkgver.clone(),
        source,
        fetch,
        release_check: format!("source = \"github\"\ngithub = \"{owner}/{repo}\"\n{how}{}", prefix_line(&t)),
        kind: None,
        commit: None,
    })
}

fn from_gitlab(host: &str, path: &str, version: Option<&str>) -> Result<Project> {
    let id = path.replace('/', "%2F");
    let api = |p: &str| get(&format!("https://{host}/api/v4/projects/{id}{p}"), &[]);
    let info = api("")?;
    let releases: Vec<String> = api("/releases?per_page=20").ok().and_then(|v| v.as_array().cloned()).unwrap_or_default().iter().map(|r| s(&r["tag_name"])).collect();
    let tags: Vec<String> = api("/repository/tags?order_by=version&per_page=100")
        .or_else(|_| api("/repository/tags?per_page=100"))
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .map(|t| s(&t["name"]))
        .collect();
    let tag = pick_tag(if version.is_none() && !releases.is_empty() { &releases } else { &tags }, version).context("the project has no releases or tags; pass --pkgver")?;
    let t = tag_parts(&tag);
    let repo = path.rsplit('/').next().unwrap_or(path);
    let home = format!("https://{host}/{path}");
    let tag_t = tag.replace(&t.raw, t.var);
    let host_line = if host == "gitlab.com" { String::new() } else { format!("host = \"{host}\"\n") };
    Ok(Project {
        home: home.clone(),
        desc: s(&info["description"]),
        license: String::new(),
        pkgver: t.pkgver.clone(),
        source: format!("$pkgname-$pkgver.tar.gz::{home}/-/archive/{tag_t}/{repo}-{tag_t}.tar.gz"),
        fetch: format!("{home}/-/archive/{tag}/{repo}-{tag}.tar.gz"),
        release_check: format!("source = \"gitlab\"\ngitlab = \"{path}\"\n{host_line}use_max_tag = true\n{}", prefix_line(&t)),
        kind: None,
        commit: None,
    })
}

fn from_gitea(host: &str, owner: &str, repo: &str, version: Option<&str>) -> Result<Project> {
    let api = |p: &str| get(&format!("https://{host}/api/v1/repos/{owner}/{repo}{p}"), &[]);
    let info = api("")?;
    let latest = if version.is_none() { api("/releases/latest").ok().map(|r| s(&r["tag_name"])).filter(|t| !t.is_empty()) } else { None };
    let tag = match latest {
        Some(t) => t,
        None => {
            let tags: Vec<String> = api("/tags?limit=50").ok().and_then(|v| v.as_array().cloned()).unwrap_or_default().iter().map(|t| s(&t["name"])).collect();
            pick_tag(&tags, version).context("the project has no releases or tags; pass --pkgver")?
        }
    };
    let t = tag_parts(&tag);
    let home = format!("https://{host}/{owner}/{repo}");
    let tag_t = tag.replace(&t.raw, t.var);
    let host_line = if host == "gitea.com" { String::new() } else { format!("host = \"{host}\"\n") };
    let license = info["licenses"].as_array().and_then(|l| l.first()).map(s).unwrap_or_default();
    Ok(Project {
        home: home.clone(),
        desc: s(&info["description"]),
        license,
        pkgver: t.pkgver.clone(),
        source: format!("$pkgname-$pkgver.tar.gz::{home}/archive/{tag_t}.tar.gz"),
        fetch: format!("{home}/archive/{tag}.tar.gz"),
        release_check: format!("source = \"gitea\"\ngitea = \"{owner}/{repo}\"\n{host_line}use_max_tag = true\n{}", prefix_line(&t)),
        kind: None,
        commit: None,
    })
}

fn from_pypi(name: &str, version: Option<&str>) -> Result<Project> {
    let url = match version {
        Some(v) => format!("https://pypi.org/pypi/{name}/{v}/json"),
        None => format!("https://pypi.org/pypi/{name}/json"),
    };
    let j = get(&url, &[])?;
    let info = &j["info"];
    let ver = s(&info["version"]);
    let sdist = j["urls"].as_array().into_iter().flatten().find(|u| s(&u["packagetype"]) == "sdist").context("PyPI has no source release (sdist) of it")?;
    let fetch = s(&sdist["url"]);
    let file = s(&sdist["filename"]);
    let real = s(&info["name"]);
    let first = real.chars().next().unwrap_or('_');
    let license = [s(&info["license_expression"]), s(&info["license"])].into_iter().find(|l| !l.is_empty() && l.len() < 40 && !l.contains('\n')).unwrap_or_default();
    let home = info["project_urls"].as_object().and_then(|m| m.iter().find(|(k, _)| k.eq_ignore_ascii_case("homepage") || k.eq_ignore_ascii_case("source")).map(|(_, v)| s(v))).unwrap_or_else(|| format!("https://pypi.org/project/{real}"));
    Ok(Project {
        home,
        desc: s(&info["summary"]),
        license,
        pkgver: ver.replace('-', "_"),
        source: format!("https://files.pythonhosted.org/packages/source/{first}/{real}/{}", file.replace(&ver, "$pkgver")),
        fetch,
        release_check: format!("source = \"pypi\"\npypi = \"{real}\"\n"),
        kind: Some("python"),
        commit: None,
    })
}

fn from_crates(name: &str, version: Option<&str>) -> Result<Project> {
    let j = get(&format!("https://crates.io/api/v1/crates/{name}"), &[])?;
    let c = &j["crate"];
    let ver = version.map(String::from).unwrap_or_else(|| [s(&c["max_stable_version"]), s(&c["newest_version"])].into_iter().find(|v| !v.is_empty()).unwrap_or_default());
    if ver.is_empty() {
        bail!("crates.io has no version of {name}");
    }
    let license = j["versions"].as_array().into_iter().flatten().find(|v| s(&v["num"]) == ver).map(|v| s(&v["license"])).unwrap_or_default();
    let home = [s(&c["repository"]), s(&c["homepage"])].into_iter().find(|h| !h.is_empty()).unwrap_or_else(|| format!("https://crates.io/crates/{name}"));
    Ok(Project {
        home,
        desc: s(&c["description"]).trim().to_string(),
        license,
        pkgver: ver.replace('-', "_"),
        source: format!("$pkgname-$pkgver.tar.gz::https://static.crates.io/crates/{name}/{name}-$pkgver.crate"),
        fetch: format!("https://static.crates.io/crates/{name}/{name}-{ver}.crate"),
        release_check: format!("source = \"cratesio\"\ncratesio = \"{name}\"\n"),
        kind: Some("rust"),
        commit: None,
    })
}

fn from_npm(name: &str, version: Option<&str>) -> Result<Project> {
    let j = get(&format!("https://registry.npmjs.org/{}/{}", name.replace('/', "%2F"), version.unwrap_or("latest")), &[])?;
    let ver = s(&j["version"]);
    let fetch = s(&j["dist"]["tarball"]);
    let base = name.rsplit('/').next().unwrap_or(name);
    let license = match &j["license"] {
        Value::String(l) => l.clone(),
        v => s(&v["type"]),
    };
    Ok(Project {
        home: [s(&j["homepage"])].into_iter().find(|h| !h.is_empty()).unwrap_or_else(|| format!("https://www.npmjs.com/package/{name}")),
        desc: s(&j["description"]),
        license,
        pkgver: ver.replace('-', "_"),
        source: format!("https://registry.npmjs.org/{name}/-/{base}-$pkgver.tgz"),
        fetch,
        release_check: format!("source = \"npm\"\nnpm = \"{name}\"\n"),
        kind: Some("node"),
        commit: None,
    })
}

/// A direct download: the version is given, and buildbot watches the folder it
/// sits in for newer files of the same name.
fn from_url(url: &str, version: Option<&str>) -> Result<Project> {
    let v = version.context("for a direct download, pass --pkgver (as it's written in the URL)")?;
    if !url.contains(v) {
        bail!("the URL doesn't contain version {v}");
    }
    let pkgver = v.replace('-', "_");
    let var = if v == pkgver { "$pkgver" } else { "${pkgver//_/-}" };
    let (folder, file) = url.rsplit_once('/').context("not a download link")?;
    let name = file.replace(v, var);
    let (before, after) = file.split_once(v).unwrap_or((file, ""));
    let re = format!("{}([\\d.]+){}", regex::escape(before), regex::escape(after));
    Ok(Project {
        home: folder.to_string(),
        desc: String::new(),
        license: String::new(),
        pkgver,
        source: format!("{name}::{}", url.replace(v, var)),
        fetch: url.to_string(),
        release_check: format!("source = \"regex\"\nurl = {}\nregex = {}\n", toml::Value::String(format!("{folder}/")), toml::Value::String(re)),
        kind: None,
        commit: None,
    })
}

/// What builds a source tree, from the files at its top.
/// The SPDX expression a Cargo.toml gives as its package's (or workspace's) license.
fn cargo_license(cargo: &str) -> Option<String> {
    let t: toml::Table = cargo.parse().ok()?;
    let l = t.get("package").and_then(|p| p.get("license")).and_then(|l| l.as_str()).or_else(|| t.get("workspace")?.get("package")?.get("license")?.as_str())?;
    (!l.is_empty() && l.len() < 80).then(|| l.to_string())
}

fn detect(listing: &str, top: &str) -> Option<String> {
    let has = |f: &str| listing.lines().any(|l| l.trim_end_matches('/') == format!("{top}/{f}"));
    let kind = if has("Cargo.toml") {
        "rust"
    } else if has("meson.build") {
        "meson"
    } else if has("CMakeLists.txt") {
        "cmake"
    } else if has("configure") || has("configure.ac") {
        "autotools"
    } else if has("pyproject.toml") || has("setup.py") {
        "python"
    } else if has("go.mod") {
        "go"
    } else if has("package.json") {
        "node"
    } else {
        return None;
    };
    Some(kind.to_string())
}

fn pkgbuild(name: &str, kind: &str, p: &Project, sum: &str, src: &str, local: &str, appimage: bool, maintainer: &str) -> String {
    let q = |s: &str| s.replace('\'', "'\\''");
    // What the project itself is called.
    let plain = if p.commit.is_some() { name.trim_end_matches("-git") } else { name };
    let (depends, makedepends, options) = match kind {
        "rust" => ("'glibc' 'libgcc'", "'cargo'", ""),
        "meson" => ("", "'meson'", ""),
        "cmake" => ("", "'cmake'", ""),
        "autotools" => ("", "", ""),
        "python" => ("'python'", "'python-build' 'python-installer' 'python-wheel'", ""),
        "go" => ("'glibc'", "'go'", ""),
        "node" => ("'nodejs'", "'npm'", ""),
        _ => ("", "", "options=('!strip' '!debug')\n"),
    };
    let body = match kind {
        "rust" => format!(
            r#"prepare() {{
  cd "{src}"
  cargo fetch --locked --target "$(rustc -vV | sed -n 's/host: //p')"
}}

build() {{
  cd "{src}"
  cargo build --frozen --release
}}

check() {{
  cd "{src}"
  cargo test --frozen
}}

package() {{
  cd "{src}"
  # The binary may be named differently from the package: see Cargo.toml.
  install -Dm755 "target/${{CARGO_BUILD_TARGET:-.}}/release/{plain}" -t "$pkgdir/usr/bin"
}}
"#
        ),
        "meson" => format!(
            r#"build() {{
  buildbot-meson "{src}" build
  meson compile -C build
}}

check() {{
  meson test -C build --print-errorlogs
}}

package() {{
  meson install -C build --destdir "$pkgdir"
}}
"#
        ),
        "cmake" => format!(
            r#"build() {{
  cmake -B build -S "{src}" -DCMAKE_BUILD_TYPE=None -DCMAKE_INSTALL_PREFIX=/usr -Wno-dev
  cmake --build build
}}

check() {{
  ctest --test-dir build --output-on-failure
}}

package() {{
  DESTDIR="$pkgdir" cmake --install build
}}
"#
        ),
        "autotools" => format!(
            r#"prepare() {{
  cd "{src}"
  [[ -x configure ]] || autoreconf -fi
}}

build() {{
  cd "{src}"
  ./configure --prefix=/usr --sysconfdir=/etc --localstatedir=/var
  make
}}

check() {{
  cd "{src}"
  make check
}}

package() {{
  cd "{src}"
  make DESTDIR="$pkgdir" install
}}
"#
        ),
        "python" => format!(
            r#"build() {{
  cd "{src}"
  python -m build --wheel --no-isolation
}}

package() {{
  cd "{src}"
  python -m installer --destdir="$pkgdir" dist/*.whl
}}
"#
        ),
        "go" => format!(
            r#"build() {{
  cd "{src}"
  export CGO_CPPFLAGS="$CPPFLAGS" CGO_CFLAGS="$CFLAGS" CGO_CXXFLAGS="$CXXFLAGS" CGO_LDFLAGS="$LDFLAGS"
  export GOFLAGS="-buildmode=pie -trimpath -ldflags=-linkmode=external -mod=readonly -modcacherw"
  go build -o {plain} .
}}

package() {{
  install -Dm755 "{src}/{plain}" -t "$pkgdir/usr/bin"
}}
"#
        ),
        // Of a directory npm would only install a link to it.
        "node" if p.commit.is_some() => format!(
            r#"package() {{
  npm install -g --install-links --cache "$srcdir/npm-cache" --prefix "$pkgdir/usr" "$srcdir/{src}"
}}
"#
        ),
        "node" => format!(
            r#"package() {{
  npm install -g --cache "$srcdir/npm-cache" --prefix "$pkgdir/usr" "$srcdir/{local}"
}}
"#
        ),
        _ if appimage => format!(
            r#"prepare() {{
  chmod +x "{local}"
  "./{local}" --appimage-extract >/dev/null
}}

package() {{
  install -d "$pkgdir/opt/$pkgname" "$pkgdir/usr/bin"
  cp -a squashfs-root/. "$pkgdir/opt/$pkgname/"
  ln -s "/opt/$pkgname/AppRun" "$pkgdir/usr/bin/{prog}"
  # A launcher: copy the AppImage's .desktop file and icon, if it has them.
}}
"#,
            prog = name.trim_end_matches("-bin")
        ),
        _ => format!(
            r#"package() {{
  install -d "$pkgdir/opt/$pkgname" "$pkgdir/usr/bin"
  cp -a "{src}"/. "$pkgdir/opt/$pkgname/"
  # Point this at the program in the download.
  ln -s "/opt/$pkgname/{prog}" "$pkgdir/usr/bin/{prog}"
}}
"#,
            prog = name.trim_end_matches("-bin")
        ),
    };
    let noextract = if appimage || kind == "node" && p.commit.is_none() { format!("noextract=(\"{local}\")\n") } else { String::new() };
    let (commit, others, pkgver) = match &p.commit {
        Some(c) => (
            format!("_commit={c}\n"),
            if plain == name { String::new() } else { format!("provides=('{plain}')\nconflicts=('{plain}')\n") },
            format!("pkgver() {{\n  cd \"{src}\"\n  printf 'r%s.%s' \"$(git rev-list --count HEAD)\" \"$(git rev-parse --short=7 HEAD)\"\n}}\n\n"),
        ),
        None => Default::default(),
    };
    let makedepends = match (&p.commit, makedepends) {
        (None, m) => m.to_string(),
        (Some(_), "") => "'git'".to_string(),
        (Some(_), m) => format!("'git' {m}"),
    };
    let maintainer = if maintainer.is_empty() { String::new() } else { format!("# Maintainer: {maintainer}\n\n") };
    format!(
        "{maintainer}\
         pkgname={name}\n\
         pkgver={ver}\n\
         pkgrel=1\n\
         {commit}\
         pkgdesc='{desc}'\n\
         arch=('x86_64')\n\
         url='{home}'\n\
         license=({license})\n\
         depends=({depends})\n\
         makedepends=({makedepends})\n\
         {others}\
         {options}\
         source=(\"{source}\")\n\
         {noextract}\
         sha256sums=('{sum}')\n\n\
         {pkgver}\
         {body}",
        ver = p.pkgver,
        desc = q(&p.desc),
        home = p.home,
        license = if p.license.is_empty() { String::new() } else { format!("'{}'", q(&p.license.replace('/', " OR "))) },
        source = p.source,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sites() {
        assert_eq!(site("https://github.com/BurntSushi/ripgrep"), Site::GitHub { owner: "BurntSushi".into(), repo: "ripgrep".into() });
        assert_eq!(site("https://github.com/a/b.git/"), Site::GitHub { owner: "a".into(), repo: "b".into() });
        assert_eq!(site("https://github.com/a/b/releases"), Site::Download);
        assert_eq!(site("https://gitlab.freedesktop.org/mesa/drm"), Site::GitLab { host: "gitlab.freedesktop.org".into(), path: "mesa/drm".into() });
        assert_eq!(site("https://gitlab.com/a/sub/b"), Site::GitLab { host: "gitlab.com".into(), path: "a/sub/b".into() });
        assert_eq!(site("https://codeberg.org/dnkl/foot"), Site::Gitea { host: "codeberg.org".into(), owner: "dnkl".into(), repo: "foot".into() });
        assert_eq!(site("https://pypi.org/project/httpie/"), Site::PyPI("httpie".into()));
        assert_eq!(site("https://crates.io/crates/hexyl"), Site::Crates("hexyl".into()));
        assert_eq!(site("https://www.npmjs.com/package/@scope/tool"), Site::Npm("@scope/tool".into()));
        assert_eq!(site("https://ftp.gnu.org/gnu/hello/hello-2.12.tar.gz"), Site::Download);
    }

    #[test]
    fn tags() {
        let t = tag_parts("release-1.4-2");
        assert_eq!((t.prefix.as_str(), t.raw.as_str(), t.pkgver.as_str(), t.var), ("release-", "1.4-2", "1.4_2", "${pkgver//_/-}"));
        assert_eq!(pick_tag(&["v2.0".into(), "v1.9".into()], Some("1.9")).as_deref(), Some("v1.9"));
        assert_eq!(pick_tag(&["v2.0".into()], None).as_deref(), Some("v2.0"));
    }

    #[test]
    fn versions_from_tags() {
        assert_eq!(version_of("v1.2.3"), "1.2.3");
        assert_eq!(version_of("ripgrep-14.1.0"), "14.1.0");
        assert_eq!(version_of("2.0.0-rc1"), "2.0.0_rc1");
    }

    #[test]
    fn build_systems() {
        let l = "x-1/\nx-1/Cargo.toml\nx-1/src/main.rs\n";
        assert_eq!(detect(l, "x-1").as_deref(), Some("rust"));
        assert_eq!(detect("x-1/\nx-1/meson.build\nx-1/CMakeLists.txt\n", "x-1").as_deref(), Some("meson"));
        assert_eq!(detect("x-1/\nx-1/README\n", "x-1"), None);
    }

    #[test]
    fn a_git_package_names_its_commit() {
        let dir = std::env::temp_dir().join(format!("buildbot-new-git-{}", std::process::id()));
        let (url, commits) = crate::pin::tests::repository_of_three(&dir.join("r"), &[("Cargo.toml", "")]);
        let opts = |name: &str, branch: Option<&str>, commit: Option<&str>| Opts { name: name.into(), url: url.clone(), kind: None, version: None, into: dir.join("out"), maintainer: String::new(), git: true, branch: branch.map(String::from), commit: commit.map(String::from) };
        let read = |d: &Path, f: &str| std::fs::read_to_string(d.join(f)).unwrap();

        let d = run(&opts("foo-git", None, None)).unwrap();
        let text = read(&d, util::BUILD_FILE);
        assert!(text.contains(&format!("pkgver=r3.{}\npkgrel=1\n_commit={}\n", &commits[2][..7], commits[2])), "{text}");
        assert!(text.contains(&format!("source=(\"$pkgname::git+{url}#commit=$_commit\")")) && text.contains("sha256sums=('SKIP')"), "{text}");
        assert!(text.contains("provides=('foo')\nconflicts=('foo')\n") && text.contains("release/foo\"") && text.contains("makedepends=('git' 'cargo')"), "{text}");
        assert!(!read(&d, crate::releases::FILE).contains("branch =") && !Settings::read(&d).unwrap().pinned);

        let d = run(&opts("bar", Some("dev"), Some("v1"))).unwrap();
        let text = read(&d, util::BUILD_FILE);
        assert!(text.contains(&format!("pkgver=r2.{}\n", &commits[1][..7])) && !text.contains("provides"), "{text}");
        assert!(read(&d, crate::releases::FILE).contains("branch = \"dev\"\nuse_commit = true") && Settings::read(&d).unwrap().pinned);

        assert!(run(&opts("baz", Some("gone"), None)).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn license_from_cargo() {
        assert_eq!(cargo_license("[package]\nname = \"a\"\nlicense = \"GPL-3.0-or-later\"\n").as_deref(), Some("GPL-3.0-or-later"));
        assert_eq!(cargo_license("[workspace.package]\nlicense = \"MIT OR Apache-2.0\"\n").as_deref(), Some("MIT OR Apache-2.0"));
        assert_eq!(cargo_license("[package]\nlicense.workspace = true\n"), None);
        assert_eq!(cargo_license("[package]\nname = \"a\"\n"), None);
    }

    #[test]
    fn written_pkgbuild_parses() {
        let p = Project { home: "https://github.com/a/b".into(), desc: "it's b".into(), license: "MIT".into(), pkgver: "1.0".into(), source: "$pkgname-$pkgver.tar.gz::https://github.com/a/b/archive/refs/tags/v${pkgver//_/-}.tar.gz".into(), fetch: String::new(), release_check: String::new(), kind: None, commit: None };
        for kind in KINDS {
            let text = pkgbuild("b", kind, &p, "abc", "b-$pkgver", "b-1.0.tar.gz", false, "");
            let out = Command::new("bash").args(["-n", "-c", &text]).status().unwrap();
            assert!(out.success(), "{kind}:\n{text}");
            if kind != "bin" {
                let p = Project { commit: Some("b35605ace3ddf7c1a5d67a2eb553f034aef41d55".into()), home: String::new(), desc: String::new(), license: String::new(), pkgver: "r1.b35605a".into(), source: "$pkgname::git+https://e.org/b.git#commit=$_commit".into(), fetch: String::new(), release_check: String::new(), kind: None };
                let text = pkgbuild("b-git", kind, &p, "SKIP", "$pkgname", "$pkgname", false, "");
                assert!(Command::new("bash").args(["-n", "-c", &text]).status().unwrap().success(), "{kind}:\n{text}");
            }
        }
    }
}

/// `new`: show the build file, open it in the editor as often as asked,
/// and put the directory in the tree with `buildbot add` once the answer is
/// yes (at once with `yes`).
pub fn review_and_add(dir: &Path, config: &Path, native_config: &Path, yes: bool) -> Result<bool> {
    use std::io::Write;
    let file = util::build_file(dir);
    while !yes {
        println!("\n{}", std::fs::read_to_string(&file)?);
        print!("Add it to the tree? [y/N/e to edit] ");
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        match line.trim().to_lowercase().as_str() {
            "e" | "edit" => {
                let editor = std::env::var("VISUAL").or_else(|_| std::env::var("EDITOR")).unwrap_or_else(|_| "vi".into());
                let ok = Command::new("sh").arg("-c").arg(format!("{editor} \"$1\"")).arg("sh").arg(&file).status().context("couldn't start the editor ($VISUAL, $EDITOR)")?;
                if !ok.success() {
                    bail!("the editor ended with {ok}");
                }
            }
            "y" | "yes" => break,
            _ => {
                println!("not added");
                return Ok(false);
            }
        }
    }
    let me = std::env::current_exe().context("couldn't find buildbot itself")?;
    let ok = Command::new(me).arg("--config").arg(config).arg("--native-config").arg(native_config).arg("add").arg(dir).status()?;
    if !ok.success() {
        bail!("buildbot add failed");
    }
    Ok(true)
}

/// Where `buildbot new` writes when no --into is given: here.
pub fn default_into() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf())
}
