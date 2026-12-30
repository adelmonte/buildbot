//! The official tree (`tree_upstream`): a git repository of build files,
//! one directory per package, that other people maintain. buildbot keeps a
//! bare copy of it in `<data_dir>/official` and only ever reads from that:
//! nothing of it is checked out, no hook, attribute or submodule of it is
//! used, and git runs without anyone's configuration.
//!
//! What comes from it is data until it has passed the checks here: the
//! transport (https with its certificate checked, or a local directory),
//! the history (the last commit seen is part of it), the signature (with
//! `tree_key`), and each package's names, file types and sizes.

use crate::config::Config;
use crate::hub;
use crate::state::{CheckFailure, State};
use crate::util;
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const MAX_FILES: usize = 200;
const MAX_BYTES: u64 = 8 << 20;
/// The largest file git may write while it fetches.
const MAX_PACK: u64 = 2 << 30;
/// How far back a signed commit, or the commit a copy is of, is looked for.
const LOOK_BACK: usize = 1000;

const NEW: &str = "refs/buildbot/new";
const SEEN: &str = "refs/buildbot/seen";

/// What buildbot knows of the official tree between runs.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Seen {
    /// The address it was fetched from.
    pub tree: String,
    /// The newest commit changes are taken from; the next one must descend
    /// from it.
    #[serde(default)]
    pub commit: String,
    /// The `tree_key` it was checked with (a fingerprint of the file).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    #[serde(default)]
    pub at: u64,
    /// What keeps newer commits from being taken (an unsigned head, say).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    /// The head of a history that no longer has `commit` in it: nothing is
    /// followed until `buildbot follow --history` accepts it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewritten: Option<String>,
    /// It can't be fetched, since when.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failing: Option<CheckFailure>,
}

/// A file of a package.
#[derive(Debug, Clone, PartialEq)]
pub struct File {
    pub exec: bool,
    pub bytes: Vec<u8>,
}

/// A package's files by their path in its directory.
pub type Files = BTreeMap<String, File>;

/// A package as the official tree has it at one commit.
pub enum Copy {
    Gone,
    /// It has something buildbot doesn't take, with what.
    Refused(String),
    Files(Files),
}

/// A commit that touched a package.
#[derive(Debug, Clone)]
pub struct Change {
    pub commit: String,
    pub subject: String,
    /// The message without its first line.
    pub body: String,
    /// It says so itself: a `Security: yes` trailer.
    pub security: bool,
}

/// An address `tree_upstream` can have: https, or a directory's whole path.
pub fn check_address(url: &str) -> Result<()> {
    if url.starts_with('-') || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("tree_upstream: {url:?} isn't an address");
    }
    if !url.starts_with('/') && url.strip_prefix("https://").is_none_or(str::is_empty) {
        bail!("tree_upstream: {url:?} isn't https://... or the whole path of a local directory: build files are only taken over a connection that can be checked");
    }
    Ok(())
}

/// Two spellings of one address.
pub fn same_tree(a: &str, b: &str) -> bool {
    let plain = |u: &str| u.trim_end_matches('/').trim_end_matches(".git").to_string();
    plain(a) == plain(b)
}

/// The package a page of the official tree is about
/// (`<tree_upstream>/.../<package>`, or the package list's
/// `https://<site>/packages/<package>/`, where the git host is `git.<site>`),
/// or None when it's another site's.
pub fn package_in(cfg: &Config, page: &str) -> Option<String> {
    if cfg.tree_upstream.is_empty() {
        return None;
    }
    let tree = cfg.tree_upstream.trim_end_matches('/').trim_end_matches(".git");
    let page = page.split(['?', '#']).next()?.trim_end_matches('/');
    let host = |u: &str| u.strip_prefix("https://").and_then(|r| r.split('/').next()).map(String::from);
    if let (Some(git), Some(site)) = (host(tree), host(page))
        && git.strip_prefix("git.") == Some(site.trim_start_matches("www."))
        && let Some(n) = page.split_once("/packages/").map(|(_, n)| n)
    {
        // A page in another language is under /<language>/.
        return Some(n).filter(|n| hub::name_ok(n)).map(String::from);
    }
    let rest = page.strip_prefix(tree)?.strip_prefix('/')?;
    let rest = rest.strip_suffix(&format!("/{}", util::BUILD_FILE)).unwrap_or(rest);
    rest.rsplit('/').next().filter(|n| hub::name_ok(n)).map(String::from)
}

/// Where a submission of that name would be, for a page of the package list
/// (`https://<site>/packages/<name>/`): the list has both the tree's packages
/// and what users submitted.
pub fn submission_page(cfg: &Config, page: &str) -> Option<String> {
    let plain = page.split(['?', '#']).next()?.trim_end_matches('/');
    let (site, _) = plain.split_once("/packages/")?;
    let name = package_in(cfg, page)?;
    let host = site.strip_prefix("https://")?.split('/').next()?.trim_start_matches("www.");
    Some(format!("https://git.{host}/submissions/{name}"))
}

/// Whether the official tree, as last fetched, has a package of that name.
pub fn has(cfg: &Config, state: &State, name: &str) -> bool {
    let Ok(at) = current(cfg, state) else { return false };
    let repo = Repo::of(cfg);
    repo.packages(&at).is_ok_and(|all| all.contains_key(name)) || repo.makers(&at).is_ok_and(|m| m.contains_key(name))
}

/// git without the user's or the system's configuration, hooks or prompts,
/// over https or from a local directory only.
pub fn git() -> Command {
    let mut c = Command::new("git");
    // A GIT_SSL_NO_VERIFY or GIT_CONFIG_* from outside must not reach it.
    c.env_clear();
    for k in ["PATH", "GIT_HTTP_LOW_SPEED_LIMIT", "GIT_HTTP_LOW_SPEED_TIME", "https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY", "no_proxy", "NO_PROXY"] {
        if let Some(v) = std::env::var_os(k) {
            c.env(k, v);
        }
    }
    c.envs([("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_TERMINAL_PROMPT", "0"), ("GIT_ATTR_NOSYSTEM", "1"), ("LC_ALL", "C")]);
    for set in [
        "core.hooksPath=/dev/null",
        "core.fsmonitor=false",
        "credential.helper=",
        "http.sslVerify=true",
        "protocol.allow=never",
        "protocol.https.allow=always",
        "protocol.file.allow=always",
        "fetch.fsckObjects=true",
        "gc.autoDetach=false",
        "maintenance.autoDetach=false",
        "gpg.format=openpgp",
        "gpg.program=gpg",
    ] {
        c.args(["-c", set]);
    }
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut c, || {
            let l = libc::rlimit { rlim_cur: MAX_PACK, rlim_max: MAX_PACK };
            libc::setrlimit(libc::RLIMIT_FSIZE, &l);
            Ok(())
        });
    }
    c
}

fn run(c: &mut Command) -> Result<Vec<u8>> {
    let out = c.stdin(std::process::Stdio::null()).output().context("could not run git")?;
    if !out.status.success() {
        let text = String::from_utf8_lossy(&out.stderr);
        bail!("{}", hub::printable(text.trim()));
    }
    Ok(out.stdout)
}

pub fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

fn is_commit(c: &str) -> bool {
    [40, 64].contains(&c.len()) && c.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Packages of the official tree that go together.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Bundle {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub packages: Vec<String>,
}

/// buildbot's copy of the official tree.
pub struct Repo {
    dir: PathBuf,
}

impl Repo {
    pub fn of(cfg: &Config) -> Repo {
        Repo { dir: cfg.data_dir.join("official") }
    }

    fn git(&self) -> Command {
        let mut c = git();
        c.arg("--literal-pathspecs").arg("--git-dir").arg(&self.dir);
        c
    }

    fn ask(&self, args: &[&str]) -> Result<Vec<u8>> {
        run(self.git().args(args))
    }

    fn line(&self, args: &[&str]) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.ask(args)?).trim().to_string())
    }

    pub fn has(&self, commit: &str) -> bool {
        is_commit(commit) && self.ask(&["cat-file", "-e", &format!("{commit}^{{commit}}")]).is_ok()
    }

    /// Is `old` part of the history of `new`? A commit that isn't here isn't.
    pub fn is_ancestor(&self, old: &str, new: &str) -> bool {
        is_commit(old) && is_commit(new) && self.git().args(["merge-base", "--is-ancestor", old, new]).output().is_ok_and(|o| o.status.success())
    }

    fn fetch(&self, url: &str) -> Result<String> {
        if !self.dir.join("HEAD").is_file() {
            run(git().args(["init", "-q", "--bare", "--template="]).arg(&self.dir))?;
        }
        self.ask(&["fetch", "-q", "--no-tags", "--no-recurse-submodules", "--no-write-fetch-head", "--", url, &format!("+HEAD:{NEW}")])?;
        self.line(&["rev-parse", "--verify", &format!("{NEW}^{{commit}}")])
    }

    /// The hash of every package's directory at `commit`.
    pub fn packages(&self, commit: &str) -> Result<BTreeMap<String, String>> {
        if !is_commit(commit) {
            bail!("{commit:?} isn't a commit");
        }
        Ok(self.entries(commit, false)?.into_iter().filter(|e| e.kind == "tree" && hub::name_ok(&e.path)).map(|e| (e.path, e.hash)).collect())
    }

    /// A file at the top of the tree, as TOML; empty when there is none.
    fn table(&self, commit: &str, file: &str) -> Result<toml::Table> {
        if !is_commit(commit) {
            bail!("{commit:?} isn't a commit");
        }
        let Some(e) = self.entries(commit, false)?.into_iter().find(|e| e.path == file && e.kind == "blob" && e.size <= 32 << 20) else { return Ok(toml::Table::new()) };
        let text = String::from_utf8(self.ask(&["cat-file", "blob", &e.hash])?).with_context(|| format!("the official tree's {file}"))?;
        text.parse().with_context(|| format!("the official tree's {file}"))
    }

    /// Which build file makes a package that goes by another name than it
    /// (`makes` in the tree's index.toml), or provides a library a build file
    /// may depend on by name (`libs`: libzmq.so).
    pub fn makers(&self, commit: &str) -> Result<BTreeMap<String, String>> {
        let index = self.table(commit, "index.toml")?;
        let mut out = BTreeMap::new();
        for key in ["makes", "libs"] {
            for p in index.get("package").and_then(|p| p.as_array()).into_iter().flatten() {
                let Some(base) = p.get("name").and_then(|n| n.as_str()) else { continue };
                for n in p.get(key).and_then(|m| m.as_array()).into_iter().flatten().filter_map(|n| n.as_str()) {
                    out.entry(n.to_string()).or_insert_with(|| base.to_string());
                }
            }
        }
        Ok(out)
    }

    /// The tree's bundles (bundles.toml): packages that go together, such as
    /// a desktop environment's.
    pub fn bundles(&self, commit: &str) -> Result<Vec<Bundle>> {
        let all = self.table(commit, "bundles.toml")?;
        let Some(list) = all.get("bundle") else { return Ok(vec![]) };
        let list: Vec<Bundle> = list.clone().try_into().context("the official tree's bundles.toml")?;
        if let Some(n) = list.iter().flat_map(|b| b.packages.iter().chain([&b.name])).find(|n| !hub::name_ok(n)) {
            bail!("the official tree's bundles.toml: {n:?} isn't a name");
        }
        Ok(list)
    }

    fn entries(&self, tree: &str, recursive: bool) -> Result<Vec<Entry>> {
        let mut args = vec!["ls-tree", "-z", "-l", "--full-tree"];
        if recursive {
            args.push("-r");
        }
        args.push(tree);
        let out = self.ask(&args)?;
        out.split(|b| *b == 0)
            .filter(|l| !l.is_empty())
            .map(|l| {
                // (A name that isn't UTF-8 fails the name check.)
                let l = String::from_utf8_lossy(l).into_owned();
                let (about, path) = l.split_once('\t').context("git ls-tree said something odd")?;
                let f: Vec<&str> = about.split_whitespace().collect();
                let [mode, kind, hash, size] = f[..] else { bail!("git ls-tree said something odd") };
                Ok(Entry { mode: mode.into(), kind: kind.into(), hash: hash.into(), size: size.parse().unwrap_or(0), path: path.into() })
            })
            .collect()
    }

    /// Package `base` at `commit`: every name, type and size is checked
    /// before anything is read.
    pub fn copy(&self, commit: &str, base: &str) -> Result<Copy> {
        if !is_commit(commit) || !hub::name_ok(base) {
            bail!("{base:?} at {commit:?} is nothing to look for");
        }
        let Some(hash) = self.packages(commit)?.remove(base) else { return Ok(Copy::Gone) };
        self.files(&hash)
    }

    /// The files of a directory's hash, or of a commit whose root is a package.
    fn files(&self, tree: &str) -> Result<Copy> {
        let mut all = self.entries(tree, true)?;
        // How it is built here is this server's to say; buildbot reads the
        // metadata from the build file itself.
        all.retain(|e| ![crate::settings::FILE, ".SRCINFO", ".gitignore"].contains(&e.path.as_str()));
        for e in &all {
            let what = match e.mode.as_str() {
                "100644" | "100755" => None,
                "120000" => Some("a symlink"),
                "160000" => Some("a submodule"),
                _ => Some("not a plain file"),
            };
            if let Some(what) = what {
                return Ok(Copy::Refused(format!("{:?} is {what}", e.path)));
            }
            if !hub::path_ok(&e.path) || ["src", "pkg"].contains(&e.path.split('/').next().unwrap_or("")) {
                return Ok(Copy::Refused(format!("a file has a name buildbot doesn't take: {:?}", e.path)));
            }
        }
        if all.len() > MAX_FILES || all.iter().map(|e| e.size.min(MAX_BYTES + 1)).sum::<u64>() > MAX_BYTES {
            return Ok(Copy::Refused(format!("it is too big for a build file and its patches (at most {MAX_FILES} files, {} MiB)", MAX_BYTES >> 20)));
        }
        let mut files = Files::new();
        for e in all {
            files.insert(e.path, File { exec: e.mode == "100755", bytes: self.ask(&["cat-file", "blob", &e.hash])? });
        }
        if !files.contains_key(util::BUILD_FILE) {
            return Ok(Copy::Refused(format!("it has no {}", util::BUILD_FILE)));
        }
        Ok(Copy::Files(files))
    }

    /// The commits after `from` (None: from the start) up to `to` that
    /// touched `base`, newest first.
    pub fn changes(&self, from: Option<&str>, to: &str, base: &str) -> Result<Vec<Change>> {
        let range = from.map_or(to.to_string(), |f| format!("{f}..{to}"));
        let max = LOOK_BACK.to_string();
        let out = self.ask(&["log", "-z", "-n", &max, "--format=%H%n%(trailers:key=Security,valueonly,separator=%x2C)%n%B", &range, "--", base])?;
        Ok(String::from_utf8_lossy(&out)
            .split('\0')
            .filter_map(|c| {
                let mut parts = c.trim_start().splitn(3, '\n');
                let (commit, security, text) = (parts.next()?, parts.next()?, parts.next().unwrap_or(""));
                // Text from elsewhere, for logs, terminals and the tree's history.
                let text: String = hub::printable(text.trim()).chars().take(4000).collect();
                let (subject, body) = text.split_once('\n').unwrap_or((&text, ""));
                is_commit(commit).then(|| Change {
                    commit: commit.into(),
                    subject: subject.trim().into(),
                    body: body.trim().into(),
                    security: security.split(',').any(|v| v.trim().eq_ignore_ascii_case("yes")),
                })
            })
            .collect())
    }

    /// The commit that removed `base`, and the name it went on under.
    pub fn removal(&self, to: &str, base: &str) -> Result<(Change, Option<String>)> {
        let c = self.changes(None, to, base)?.into_iter().next().with_context(|| format!("the official tree never had {base}"))?;
        let out = self.ask(&["diff-tree", "-r", "-z", "-M", "--no-commit-id", "--diff-filter=R", "--name-status", &c.commit])?;
        let text = String::from_utf8_lossy(&out).into_owned();
        let f: Vec<&str> = text.split('\0').collect();
        let now = f.chunks(3).find_map(|r| {
            let [_, old, new] = r else { return None };
            (*old == format!("{base}/{}", util::BUILD_FILE)).then(|| new.split('/').next()).flatten().filter(|n| hub::name_ok(n)).map(String::from)
        });
        Ok((c, now))
    }

    /// The newest commit from `head` back that `key` signed, and how many
    /// newer ones it didn't. One found good before (`known`) needs no
    /// second look. A signed commit names everything before it.
    fn newest_signed(&self, cfg: &Config, head: &str, known: &str) -> Result<(Option<String>, usize)> {
        let home = cfg.work().join("follow-gnupg");
        util::remove_dir(&home)?;
        std::fs::create_dir_all(&home)?;
        std::fs::set_permissions(&home, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        let r = self.look_for_signed(&home, &cfg.tree_key, head, known);
        util::remove_dir(&home)?;
        r
    }

    fn look_for_signed(&self, home: &Path, key: &Path, head: &str, known: &str) -> Result<(Option<String>, usize)> {
        let gpg = || {
            let mut c = Command::new("gpg");
            c.args(["--batch", "--no-autostart", "--homedir"]).arg(home);
            c
        };
        util::output(gpg().arg("--import").arg(key)).with_context(|| format!("tree_key: {} can't be read as a public key", key.display()))?;
        let listed = util::output(gpg().args(["--with-colons", "--list-keys"]))?;
        let mut mains = vec![];
        let mut lines = listed.lines();
        while let Some(l) = lines.next() {
            if l.starts_with("pub:") {
                mains.extend(lines.by_ref().find(|l| l.starts_with("fpr:")).and_then(|l| l.split(':').nth(9)).map(String::from));
            }
        }
        let [key] = &mains[..] else { bail!("tree_key: the file must hold exactly one key, it has {}", mains.len()) };
        let max = LOOK_BACK.to_string();
        let commits = self.line(&["rev-list", "--first-parent", "-n", &max, head])?;
        for (i, c) in commits.lines().enumerate() {
            if c == known {
                return Ok((Some(c.into()), i));
            }
            let out = self.git().env("GNUPGHOME", home).args(["verify-commit", "--raw", c]).output().context("could not run git")?;
            if out.status.success() && is_good(&String::from_utf8_lossy(&out.stderr), key) {
                return Ok((Some(c.into()), i));
            }
        }
        Ok((None, commits.lines().count()))
    }
}

/// The newest commit of the repository at `url`, whose root is one package:
/// its hash, the commit as git keeps it, and its files. `dir` is for git.
/// `http` allows an address without TLS.
pub fn newest(url: &str, dir: &Path, http: bool) -> Result<(String, Vec<u8>, Copy)> {
    let repo = Repo { dir: dir.into() };
    run(git().args(["init", "-q", "--bare", "--template="]).arg(dir))?;
    let mut c = git();
    c.args(["-c", "http.followRedirects=false", "-c", "http.lowSpeedLimit=1000", "-c", "http.lowSpeedTime=20"]);
    if http {
        c.args(["-c", "protocol.http.allow=always"]);
    }
    c.arg("--git-dir").arg(dir).args(["fetch", "-q", "--depth=1", "--no-tags", "--no-recurse-submodules", "--no-write-fetch-head", "--", url, &format!("+HEAD:{NEW}")]);
    run(&mut c)?;
    let commit = repo.line(&["rev-parse", "--verify", &format!("{NEW}^{{commit}}")])?;
    let raw = repo.ask(&["cat-file", "commit", &commit])?;
    let files = repo.files(&commit)?;
    Ok((commit, raw, files))
}

struct Entry {
    mode: String,
    kind: String,
    hash: String,
    size: u64,
    path: String,
}

/// gpg's own words: one good signature (not by an expired or revoked key),
/// made by `key` or a subkey of it.
fn is_good(status: &str, key: &str) -> bool {
    let of = |what: &str| status.lines().filter_map(|l| l.strip_prefix("[GNUPG:] ")).filter(|l| l.split(' ').next() == Some(what)).collect::<Vec<_>>();
    let valid = of("VALIDSIG");
    of("GOODSIG").len() == 1 && valid.len() == 1 && valid[0].split(' ').next_back() == Some(key)
}

/// What `tree_key` is now, to notice another one.
fn key_id(cfg: &Config) -> Result<String> {
    if cfg.tree_key.as_os_str().is_empty() {
        return Ok(String::new());
    }
    let key = std::fs::read(&cfg.tree_key).with_context(|| format!("tree_key: {} can't be read", cfg.tree_key.display()))?;
    Ok(util::fingerprint(&key))
}

/// The commit changes are taken from: the newest one that passed every
/// check. An error says why there is none.
pub fn current(cfg: &Config, state: &State) -> Result<String> {
    if cfg.tree_upstream.is_empty() {
        bail!("no official tree: name one with tree_upstream in /etc/buildbot.toml");
    }
    let Some(s) = state.official.as_ref().filter(|s| same_tree(&s.tree, &cfg.tree_upstream)) else {
        bail!("the official tree hasn't been fetched yet: the next cycle does it");
    };
    if s.rewritten.is_some() {
        bail!("{}", trouble(s).unwrap_or_default());
    }
    if s.commit.is_empty() || s.key != key_id(cfg)? {
        bail!("{}", s.problem.clone().unwrap_or("the official tree hasn't been checked with this tree_key yet: the next cycle does it".into()));
    }
    Ok(s.commit.clone())
}

/// What a person has to know about the official tree as a whole.
pub fn trouble(s: &Seen) -> Option<String> {
    match &s.rewritten {
        Some(new) => Some(format!("its history was rewritten: {}, the last commit seen, isn't in {} any more; nothing is taken from it", short(&s.commit), short(new))),
        None => s.problem.clone(),
    }
}

/// Fetch the official tree and check it. The commit to take changes from,
/// or None when there is nothing to trust (the reason is in `state`).
pub fn sync(cfg: &Config, state: &mut State) -> Result<Option<String>> {
    let repo = Repo::of(cfg);
    let mut s = state.official.take().filter(|s| same_tree(&s.tree, &cfg.tree_upstream)).unwrap_or_default();
    s.tree = cfg.tree_upstream.clone();
    let r = check(cfg, &repo, &mut s);
    let at = util::now();
    let answer = match r {
        Ok(c) => {
            s.failing = None;
            s.at = at;
            Ok(c)
        }
        Err(e) => {
            let before = s.failing.take().unwrap_or_default();
            s.failing = Some(CheckFailure { since: if before.checks == 0 { at } else { before.since }, error: format!("{e:#}"), checks: before.checks + 1, fallback: false });
            Err(e)
        }
    };
    state.official = Some(s);
    state.save(cfg)?;
    answer
}

fn check(cfg: &Config, repo: &Repo, s: &mut Seen) -> Result<Option<String>> {
    check_address(&s.tree)?;
    let head = repo.fetch(&s.tree)?;
    // Never backwards, and never sideways, without a person saying so.
    if !s.commit.is_empty() && !repo.is_ancestor(&s.commit, &head) {
        s.rewritten = Some(head);
        return Ok(None);
    }
    s.rewritten = None;
    let key = key_id(cfg)?;
    if key.is_empty() {
        s.problem = None;
        s.commit = head;
    } else {
        let known = if s.key == key { s.commit.as_str() } else { "" };
        let (signed, newer) = repo.newest_signed(cfg, &head, known)?;
        let Some(signed) = signed else {
            s.problem = Some(format!("none of its last {newer} commits is signed with tree_key: nothing is taken from it"));
            return Ok(None);
        };
        s.problem = (newer > 0).then(|| format!("its newest {newer} commit{} (up to {}) {} signed with tree_key: only what comes before is taken", if newer == 1 { "" } else { "s" }, short(&head), if newer == 1 { "isn't" } else { "aren't" }));
        s.commit = signed;
    }
    s.key = key;
    repo.ask(&["update-ref", SEEN, &s.commit])?;
    Ok(Some(s.commit.clone()))
}

/// `buildbot follow --history <commit>`: go on with a rewritten history,
/// named by its head so it's clear which one was looked at.
pub fn accept_history(cfg: &Config, state: &mut State, head: &str) -> Result<()> {
    let s = state.official.as_mut().filter(|s| same_tree(&s.tree, &cfg.tree_upstream));
    let Some((s, new)) = s.and_then(|s| s.rewritten.clone().map(|n| (s, n))) else { bail!("the official tree's history wasn't rewritten") };
    if head.len() < 7 || !new.starts_with(head) {
        bail!("the rewritten history's head is {}, not {head}", short(&new));
    }
    // The commits packages were taken at stay readable: merges start there.
    let repo = Repo::of(cfg);
    if repo.has(&s.commit) {
        repo.ask(&["update-ref", &format!("refs/buildbot/before/{}", s.commit), &s.commit])?;
    }
    s.commit = String::new();
    s.rewritten = None;
    state.save(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_addresses_that_can_be_checked() {
        for good in ["https://git.example.org/native/tree", "/srv/tree"] {
            assert!(check_address(good).is_ok(), "{good}");
        }
        for bad in ["http://git.example.org/native/tree", "git://x/y", "ssh://x/y", "me@x:y", "file:///srv/tree", "ext::sh -c id", "tree", "../tree", "--upload-pack=x", "https://", "https://x/a b"] {
            assert!(check_address(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_page_of_the_tree_names_a_package() {
        let c = Config { tree_upstream: "https://git.example.org/native/tree.git".into(), ..Config::default() };
        let of = |p: &str| package_in(&c, p);
        for page in ["https://git.example.org/native/tree/hexyl", "https://git.example.org/native/tree/-/tree/main/hexyl/", "https://git.example.org/native/tree/src/branch/main/hexyl/package.build?x=1", "https://example.org/packages/hexyl/", "https://example.org/de/packages/hexyl"] {
            assert_eq!(of(page).as_deref(), Some("hexyl"), "{page}");
        }
        for page in ["https://git.example.org/native/tree", "https://git.example.org/native/treehouse/hexyl", "https://hub.example/submissions/hexyl", "https://git.example.org/native/tree/..", "https://other.example/packages/hexyl", "https://example.org/packages/", "http://example.org/packages/hexyl/"] {
            assert_eq!(of(page), None, "{page}");
        }
        assert_eq!(package_in(&Config::default(), "https://git.example.org/native/tree/hexyl"), None);
        assert_eq!(submission_page(&c, "https://example.org/de/packages/hexyl/?x=1").as_deref(), Some("https://git.example.org/submissions/hexyl"));
        assert_eq!(submission_page(&c, "https://git.example.org/native/tree/hexyl"), None);
    }

    #[test]
    fn a_signature_is_good_only_from_that_key() {
        let ok = "[GNUPG:] NEWSIG\n[GNUPG:] GOODSIG 1122 tree\n[GNUPG:] VALIDSIG SUB 2026-12-22 1 0 4 0 22 10 00 MAIN\n";
        assert!(is_good(ok, "MAIN"));
        assert!(!is_good(ok, "OTHER") && !is_good(ok, "SUB"));
        assert!(!is_good(&ok.replace("GOODSIG", "EXPKEYSIG"), "MAIN"));
        assert!(!is_good(&ok.replace("GOODSIG", "REVKEYSIG"), "MAIN"));
        assert!(!is_good(&format!("{ok}{ok}"), "MAIN"));
        assert!(!is_good("", ""));
    }
}
