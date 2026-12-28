//! Bringing an official change into this server's copy of a package.
//!
//! Three copies count: the official one this server's was taken from
//! (base), this server's (ours) and the new official one (theirs). A file
//! only one side changed is taken from that side, one both changed is
//! merged with `git merge-file`, and a clash means nothing is taken at all.
//!
//! The version, pkgrel and checksums of a build file are left out of that:
//! buildbot bumps them by itself, so they differ all the time and are
//! nobody's edit. They are settled afterwards, by rule:
//! - the higher version wins, and ours stays when they are the same;
//! - each source's checksum comes from the side that has this very source,
//!   and a file beside the build file is summed again. Only a new download
//!   neither side has at this version is fetched to be summed, as a bump
//!   does;
//! - a new version brings its own pkgrel; at the same version a change that
//!   can alter the package gets a pkgrel above ours, so it is built.

use crate::config::Config;
use crate::official::{self, File, Files};
use crate::srcinfo::{self, SrcInfo};
use crate::{ops, releases, settings, util};
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

const SUMS_HERE: &str = "@checksums@";

/// A build file with what buildbot itself changes taken out.
#[derive(Clone)]
struct Parts {
    /// With a mark where each thing was.
    body: String,
    pkgver: Option<String>,
    pkgrel: Option<String>,
    commit: Option<String>,
    /// The checksum arrays as they are written, by name.
    sums: BTreeMap<String, String>,
}

/// Is this value written out, not worked out from another variable?
fn literal(v: &str) -> bool {
    !v.contains(['$', '`'])
}

fn var<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
}

fn split(text: &str, with_ver: bool, with_rel: bool, with_commit: bool) -> Parts {
    let mut p = Parts { body: String::new(), pkgver: None, pkgrel: None, commit: None, sums: BTreeMap::new() };
    let mut in_sums: Option<String> = None;
    let mut depth = 0i32;
    for l in text.lines() {
        if let Some(name) = in_sums.clone().or_else(|| ops::sums_name(l).map(String::from)) {
            // All of them stand where the first one does: that is how a bump
            // writes them (`splice_sums`).
            if p.sums.is_empty() {
                p.body += &format!("{SUMS_HERE}\n");
            }
            depth += l.matches('(').count() as i32 - l.matches(')').count() as i32;
            let block = p.sums.entry(name.clone()).or_default();
            *block += l;
            *block += "\n";
            in_sums = (depth > 0).then_some(name);
            continue;
        }
        let mut masked = false;
        for (on, key, to) in [(with_ver, "pkgver=", &mut p.pkgver), (with_rel, "pkgrel=", &mut p.pkgrel), (with_commit, "_commit=", &mut p.commit)] {
            if on && to.is_none() && l.starts_with(key) {
                *to = Some(l.to_string());
                p.body += &format!("{key}@\n");
                masked = true;
            }
        }
        if !masked {
            p.body += l;
            p.body += "\n";
        }
    }
    p
}

/// The build file again, from a body and what goes at its marks.
fn join(body: &str, p: &Parts) -> String {
    let mut out = String::new();
    let (mut ver, mut rel, mut commit) = (p.pkgver.as_ref(), p.pkgrel.as_ref(), p.commit.as_ref());
    let mut sums = Some(p.sums.values().cloned().collect::<String>());
    for l in body.lines() {
        let line = match l {
            "pkgver=@" => ver.take(),
            "pkgrel=@" => rel.take(),
            "_commit=@" => commit.take(),
            SUMS_HERE => {
                out += &sums.take().unwrap_or_default();
                continue;
            }
            _ => None,
        };
        out += line.map_or(l, |x| x.as_str());
        out += "\n";
    }
    out
}

/// A body without the comments at its top: another maintainer line or year
/// builds the same package.
fn code(body: &str) -> String {
    body.lines().skip_while(|l| l.trim().is_empty() || l.starts_with('#')).collect::<Vec<_>>().join("\n")
}

/// Files of a package directory that are this server's own: they are never
/// compared, merged or replaced. (A key the official tree adds is the one
/// thing taken into `keys/`: a source may need it.)
fn ours_alone(path: &str, generated_check: bool) -> bool {
    let top = path.split('/').next().unwrap_or("");
    top.starts_with('.') || [settings::FILE, "src", "pkg", "keys"].contains(&top) || (path == releases::FILE && generated_check)
}

/// Files that say something about a package and change nothing in it.
fn builds_nothing(path: &str) -> bool {
    path == releases::FILE || path == "REUSE.toml" || path.starts_with("LICENSES/") || path.starts_with("keys/")
}

/// A package directory's own files. A symlink is there with its target, so
/// it never passes for the official file.
pub fn read(dir: &Path) -> Result<Files> {
    let mut files = Files::new();
    let mut walk = vec![dir.to_path_buf()];
    while let Some(d) = walk.pop() {
        for e in std::fs::read_dir(&d).with_context(|| format!("reading {}", d.display()))? {
            let e = e?;
            let path = e.path();
            let name = path.strip_prefix(dir)?.to_string_lossy().into_owned();
            if ours_alone(&name, false) {
                continue;
            }
            let kind = e.file_type()?;
            if kind.is_dir() {
                walk.push(path);
            } else if kind.is_symlink() {
                files.insert(name, File { exec: true, bytes: [b"-> ", std::fs::read_link(&path)?.as_os_str().as_encoded_bytes()].concat() });
            } else if kind.is_file() && !crate::repo::is_package_file(&name) {
                let mode = std::os::unix::fs::PermissionsExt::mode(&e.metadata()?.permissions());
                files.insert(name, File { exec: mode & 0o100 != 0, bytes: std::fs::read(&path)? });
            }
        }
    }
    Ok(files)
}

fn text_of(files: &Files) -> Option<&str> {
    std::str::from_utf8(&files.get(util::BUILD_FILE)?.bytes).ok()
}

/// A fingerprint of a copy, version bumps left out: it only changes when
/// someone changes the package.
pub fn id(files: &Files) -> String {
    let mut all = vec![];
    for (path, f) in files.iter().filter(|(p, _)| !ours_alone(p, false)) {
        all.extend_from_slice(path.as_bytes());
        all.push(f.exec as u8);
        match (path == util::BUILD_FILE).then(|| text_of(files)).flatten() {
            Some(t) => all.extend_from_slice(split(t, var(t, "pkgver").is_some_and(literal), true, bumps_commit(t)).body.as_bytes()),
            None => all.extend_from_slice(&f.bytes),
        }
        all.push(0);
    }
    util::fingerprint(&all)
}

/// A checksum of a copy as it is, version and all.
pub fn exact(files: &Files, generated_check: bool) -> String {
    let mut h = Sha256::new();
    for (path, f) in files.iter().filter(|(p, _)| !ours_alone(p, generated_check)) {
        for part in [path.as_bytes(), &f.bytes] {
            h.update((part.len() as u64).to_be_bytes());
            h.update(part);
        }
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Does a bump of this build file move its `_commit=` too?
fn bumps_commit(text: &str) -> bool {
    text.contains("pkgver()") && var(text, "_commit").is_some_and(|c| releases::is_commit(c.trim_matches(['"', '\''])))
}

/// What became of an official change.
pub enum Outcome {
    /// This server's copy has everything in it already.
    Nothing,
    /// Both sides changed the same thing: these files, or why.
    Conflict(String),
    /// The official copy, or what a merge with it comes to, can't be taken.
    Refused(String),
    Ready(Box<Ready>),
}

/// A package directory ready to go into the tree.
pub struct Ready {
    pub dir: PathBuf,
    pub info: SrcInfo,
    /// Files that keep changes made on this server.
    pub merged: Vec<String>,
    /// It comes to another version than ours.
    pub raise: bool,
    /// Worth a look: where sources come from, who signs them, what runs
    /// as root.
    pub unusual: Vec<String>,
}

/// One side: its files, and its build file's text and metadata.
struct Side<'a> {
    text: &'a str,
    info: SrcInfo,
    lists: Lists,
}

/// epoch:pkgver, without the pkgrel.
fn version(i: &SrcInfo) -> String {
    let v = i.full_version();
    v.rsplit_once('-').map_or(v.clone(), |(v, _)| v.to_string())
}

fn write_file(dir: &Path, path: &str, f: Option<&File>) -> Result<()> {
    // Never through a symlink someone has in there.
    let mut at = dir.to_path_buf();
    let parts: Vec<&str> = path.split('/').collect();
    for p in &parts[..parts.len() - 1] {
        at.push(p);
        match at.symlink_metadata() {
            Ok(m) if m.is_dir() => {}
            Ok(_) => bail!("{} is in the way of {path}", at.display()),
            Err(_) if f.is_some() => std::fs::create_dir(&at)?,
            Err(_) => return Ok(()),
        }
    }
    at.push(parts[parts.len() - 1]);
    match at.symlink_metadata() {
        Ok(m) if m.is_dir() => bail!("{path} is a directory"),
        Ok(_) => std::fs::remove_file(&at)?,
        Err(_) => {}
    }
    if let Some(f) = f {
        std::fs::write(&at, &f.bytes)?;
        std::fs::set_permissions(&at, std::os::unix::fs::PermissionsExt::from_mode(if f.exec { 0o755 } else { 0o644 }))?;
    }
    Ok(())
}

/// Files as a directory.
pub fn lay_out_at(dir: &Path, files: &Files) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    files.iter().try_for_each(|(p, f)| write_file(dir, p, Some(f)))
}

/// A copy on disk where the build user can read its metadata.
fn lay_out(cfg: &Config, name: &str, files: &Files) -> Result<PathBuf> {
    let dir = cfg.work().join(name);
    util::remove_dir(&dir)?;
    lay_out_at(&dir, files)?;
    util::chown(&cfg.build_user, &dir)?;
    Ok(dir)
}

fn side<'a>(cfg: &Config, dir: &Path, text: &'a str) -> Result<Side<'a>> {
    let info = srcinfo::generate(cfg, dir)?;
    Ok(Side { text, info, lists: srcinfo::lists(&std::fs::read_to_string(dir.join(".SRCINFO"))?) })
}

/// `git merge-file`: None when they clash (or aren't text).
fn merge3(cfg: &Config, base: &[u8], ours: &[u8], theirs: &[u8]) -> Result<Option<Vec<u8>>> {
    let dir = cfg.work().join("follow-merge");
    util::remove_dir(&dir)?;
    std::fs::create_dir_all(&dir)?;
    for (n, t) in [("ours", ours), ("base", base), ("theirs", theirs)] {
        std::fs::write(dir.join(n), t)?;
    }
    let out = official::git().current_dir(&dir).args(["merge-file", "-p", "-q", "ours", "base", "theirs"]).output().context("could not run git")?;
    util::remove_dir(&dir)?;
    Ok(out.status.success().then_some(out.stdout))
}

/// Merge the official change from `base` to `theirs` into the package in
/// `dir`. Nothing in `dir` is touched: the result is a directory in work/.
pub fn merge(cfg: &Config, name: &str, dir: &Path, base: &Files, theirs: &Files) -> Result<Outcome> {
    let out = cfg.work().join(format!("follow-{name}"));
    let scratch = [format!("follow-theirs-{name}"), format!("follow-base-{name}")];
    let r = merge_into(cfg, name, dir, base, theirs, &out, &scratch);
    for s in &scratch {
        util::remove_dir(&cfg.work().join(s))?;
    }
    if !matches!(r, Ok(Outcome::Ready(_))) {
        util::remove_dir(&out)?;
    }
    r
}

fn merge_into(cfg: &Config, name: &str, dir: &Path, base: &Files, theirs: &Files, out: &Path, scratch: &[String; 2]) -> Result<Outcome> {
    let generated = settings::Settings::read(dir)?.release_check_generated;
    let ours = read(dir)?;

    // Every file but the build file.
    let mut writes: Vec<(&String, Option<File>)> = vec![];
    let (mut merged, mut clash) = (vec![], vec![]);
    for path in base.keys().chain(theirs.keys()).collect::<BTreeSet<_>>() {
        if path == util::BUILD_FILE {
            continue;
        }
        let (b, t) = (base.get(path), theirs.get(path));
        if path.starts_with("keys/") {
            if t.is_some() && dir.join(path).symlink_metadata().is_err() {
                writes.push((path, t.cloned()));
            }
            continue;
        }
        let o = ours.get(path);
        if ours_alone(path, generated) || b == t || o == t {
            if o != b && o != t && !ours_alone(path, generated) {
                merged.push(path.clone());
            }
            continue;
        }
        if o == b {
            writes.push((path, t.cloned()));
            continue;
        }
        let both = match (b, o, t) {
            (Some(b), Some(o), Some(t)) => merge3(cfg, &b.bytes, &o.bytes, &t.bytes)?.map(|bytes| File { exec: if o.exec == b.exec { t.exec } else { o.exec }, bytes }),
            _ => None,
        };
        match both {
            Some(f) => {
                merged.push(path.clone());
                writes.push((path, Some(f)));
            }
            None => clash.push(path.clone()),
        }
    }
    // (Files only this server has are its changes too.)
    merged.extend(ours.keys().filter(|p| !base.contains_key(*p) && !theirs.contains_key(*p)).cloned());

    // The build file.
    let (Some(bt), Some(ot), Some(tt)) = (text_of(base), text_of(&ours), text_of(theirs)) else {
        return Ok(Outcome::Refused(format!("{} isn't text", util::BUILD_FILE)));
    };
    let their_dir = lay_out(cfg, &scratch[0], theirs)?;
    let t = match side(cfg, &their_dir, tt) {
        Ok(s) => s,
        Err(e) => return Ok(Outcome::Refused(format!("its {} can't be read: {}", util::BUILD_FILE, last_line(&e)))),
    };
    if t.info.pkgbase != name {
        return Ok(Outcome::Refused(format!("its {} builds {:?}", util::BUILD_FILE, t.info.pkgbase)));
    }
    let si = std::fs::read_to_string(dir.join(".SRCINFO")).unwrap_or_default();
    let o = Side { text: ot, info: srcinfo::parse(&si), lists: srcinfo::lists(&si) };
    let newer = util::vercmp(&version(&t.info), &version(&o.info));
    let plain = |k: &str| [bt, ot, tt].iter().all(|t| var(t, k).is_some_and(literal));
    let (with_ver, with_rel) = (plain("pkgver"), plain("pkgrel"));
    // At the same version another commit is a change like any other.
    let with_commit = with_ver && newer.is_ne() && [bt, ot, tt].iter().all(|t| bumps_commit(t));
    let parts = |t: &str| split(t, with_ver, with_rel, with_commit);
    let (bp, op, tp) = (parts(bt), parts(ot), parts(tt));
    let body = if op.body == bp.body || op.body == tp.body {
        Some(tp.body.clone())
    } else if tp.body == bp.body {
        Some(op.body.clone())
    } else {
        merge3(cfg, bp.body.as_bytes(), op.body.as_bytes(), tp.body.as_bytes())?.and_then(|m| String::from_utf8(m).ok())
    };
    if op.body != bp.body && op.body != tp.body {
        merged.insert(0, util::BUILD_FILE.to_string());
    }
    let Some(body) = body.filter(|_| clash.is_empty()) else {
        if op.body != bp.body && op.body != tp.body && merge3(cfg, bp.body.as_bytes(), op.body.as_bytes(), tp.body.as_bytes())?.is_none() {
            clash.insert(0, util::BUILD_FILE.to_string());
        }
        return Ok(Outcome::Conflict(clash.join(", ")));
    };

    // The version: the higher one, with what belongs to it.
    let from_theirs = with_ver && newer.is_gt();
    let win = if from_theirs { &tp } else { &op };
    let mut p = Parts { body, pkgver: win.pkgver.clone(), pkgrel: op.pkgrel.clone(), commit: win.commit.clone(), sums: op.sums.clone() };
    // Which kinds of checksum: the side that changed them says.
    let names = |p: &Parts| p.sums.keys().cloned().collect::<Vec<_>>();
    let kinds = if names(&op) == names(&bp) { names(&tp) } else { names(&op) };

    // What the build file comes to says which checksums it needs.
    util::remove_dir(out)?;
    util::copy_dir(dir, out)?;
    for (path, f) in &writes {
        if let Err(e) = write_file(out, path, f.as_ref()) {
            return Ok(Outcome::Conflict(format!("{path} ({e:#})")));
        }
    }
    let set = |text: &str| -> Result<()> {
        write_file(out, util::BUILD_FILE, Some(&File { exec: false, bytes: text.as_bytes().to_vec() }))?;
        util::chown(&cfg.build_user, out)
    };
    set(&join(&p.body, &p))?;
    let m = match side(cfg, out, "") {
        Ok(s) => s,
        Err(e) => return Ok(Outcome::Refused(format!("merged with yours, its {} can't be read: {}", util::BUILD_FILE, last_line(&e)))),
    };
    let old = || side(cfg, &lay_out(cfg, &scratch[1], base)?, bt).map(|b| b.lists);
    // New downloads are fetched and summed as a bump does it, by the build
    // file as it will be; it has to name every kind for that.
    let fetch = || -> Result<BTreeMap<String, String>> {
        let blank = |k: &String| {
            let n = m.lists.get(&k.replacen(k.split('_').next().unwrap_or(k), "source", 1)).map_or(0, Vec::len);
            (k.clone(), format!("{k}=({})\n", vec!["'SKIP'"; n].join(" ")))
        };
        let q = Parts { sums: kinds.iter().map(blank).collect(), ..p.clone() };
        set(&join(&q.body, &q))?;
        Ok(split(&ops::fresh_sums(cfg, name, out)?, false, false, false).sums)
    };
    let sums = match checksums(out, &kinds, &m.lists, &o, &t, old, fetch)? {
        Ok(s) => s,
        Err(what) => return Ok(Outcome::Conflict(what)),
    };
    let same_sums = kinds == names(&op) && kinds.iter().all(|k| array(&sums, k) == o.lists.get(k).cloned().unwrap_or_default());
    if !same_sums {
        p.sums = sums;
        // As the official file writes them, where that says the same.
        if kinds.iter().all(|k| t.lists.get(k).cloned().unwrap_or_default() == array(&p.sums, k)) {
            p.sums = tp.sums.clone();
        }
    }

    let builds = code(&p.body) != code(&op.body) || !same_sums || writes.iter().any(|(path, _)| !builds_nothing(path));
    let raise = version(&m.info) != version(&o.info);
    if !builds && !raise && p.body == op.body && writes.is_empty() {
        return Ok(Outcome::Nothing);
    }
    let number = |s: &Side| s.info.pkgrel.split('.').next().and_then(|r| r.parse::<u64>().ok()).unwrap_or(1);
    let rel = match (raise, builds) {
        (true, _) if version(&m.info) == version(&t.info) => t.info.pkgrel.clone(),
        (false, true) => (number(&o) + 1).max(if newer.is_eq() { number(&t) } else { 0 }).to_string(),
        _ => o.info.pkgrel.clone(),
    };
    p.pkgrel = [&tp, &op].into_iter().filter_map(|x| x.pkgrel.clone()).find(|l| var(l, "pkgrel") == Some(&rel)).or(p.pkgrel.map(|_| format!("pkgrel={rel}")));
    // The file as either side wrote it, when that is what it comes to.
    let same = |x: &Parts| p.body == x.body && p.pkgver == x.pkgver && p.pkgrel == x.pkgrel && p.commit == x.commit && p.sums == x.sums;
    let text = if same(&tp) {
        t.text.to_string()
    } else if same(&op) {
        o.text.to_string()
    } else {
        join(&p.body, &p)
    };
    set(&text)?;
    let mut info = srcinfo::generate(cfg, out)?;
    // A pkgrel that is worked out in the build file.
    if builds && info.full_version() == o.info.full_version() {
        set(&ops::set_var(&text, "pkgrel", &rel).context("no pkgrel= line")?)?;
        info = srcinfo::generate(cfg, out)?;
    }
    if info.pkgbase != name || util::vercmp(&version(&info), &version(&o.info)).is_lt() {
        return Ok(Outcome::Refused(format!("merged with yours it comes to {} {}", info.pkgbase, info.full_version())));
    }
    let after = srcinfo::lists(&std::fs::read_to_string(out.join(".SRCINFO"))?);
    let unusual = unusual(&o, &info, &after, &writes);
    Ok(Outcome::Ready(Box::new(Ready { dir: out.to_path_buf(), info, merged, raise, unusual })))
}

fn last_line(e: &anyhow::Error) -> String {
    crate::hub::printable(format!("{e:#}").trim().lines().last().unwrap_or(""))
}

/// The values of an array as `checksums` or package-build writes it.
fn array(sums: &BTreeMap<String, String>, name: &str) -> Vec<String> {
    let Some((_, list)) = sums.get(name).and_then(|b| b.split_once('(')) else { return vec![] };
    list.split([' ', '\n', '\t', ')']).map(|v| v.trim_matches(['\'', '"'])).filter(|v| !v.is_empty()).map(String::from).collect()
}

fn is_local(source: &str) -> bool {
    !source.rsplit_once("::").map_or(source, |(_, u)| u).contains("://")
}

type Lists = BTreeMap<String, Vec<String>>;

/// The checksum arrays `kinds` for the merged build file in `dir`, whose
/// fields are `merged`. Err: what the two sides disagree on. `fetch` sums
/// everything again; of that only what neither side knows is used, so a
/// download that changed under a known checksum still fails its check.
fn checksums(dir: &Path, kinds: &[String], merged: &Lists, ours: &Side, theirs: &Side, base: impl Fn() -> Result<Lists>, fetch: impl Fn() -> Result<BTreeMap<String, String>>) -> Result<std::result::Result<BTreeMap<String, String>, String>> {
    let (mut before, mut fresh) = (None, None);
    let mut out = BTreeMap::new();
    for name in kinds {
        let (algo, arch) = name.split_once("sums").context("not a checksum array")?;
        let from = format!("source{arch}");
        let of = |lists: &Lists, s: &String| -> Option<String> {
            let i = lists.get(&from)?.iter().position(|x| x == s)?;
            lists.get(name)?.get(i).cloned()
        };
        let mut values = vec![];
        for (i, s) in merged.get(&from).into_iter().flatten().enumerate() {
            let (o, t) = (of(&ours.lists, s), of(&theirs.lists, s));
            values.push(match (o, t) {
                (o, t) if is_local(s) => {
                    if [&o, &t].into_iter().flatten().any(|v| v == "SKIP") {
                        "SKIP".to_string()
                    } else {
                        let file = s.rsplit_once("::").map_or(s.as_str(), |(_, f)| f);
                        if !crate::hub::path_ok(file) || !dir.join(file).symlink_metadata().is_ok_and(|m| m.is_file()) {
                            return Ok(Err(format!("the source {file:?}, which isn't there")));
                        }
                        let prog = if algo == "ck" { "cksum".to_string() } else { format!("{algo}sum") };
                        let sum = util::output(Command::new(&prog).current_dir(dir).arg("--").arg(file))?;
                        sum.split_whitespace().next().unwrap_or("").to_string()
                    }
                }
                (Some(o), Some(t)) if o != t => {
                    if before.is_none() {
                        before = Some(base()?);
                    }
                    match of(before.as_ref().unwrap(), s) {
                        Some(b) if b == o => t,
                        Some(b) if b == t => o,
                        // One download, two contents: that's for a person.
                        _ => return Ok(Err(format!("the checksum of {s}"))),
                    }
                }
                (Some(v), _) | (None, Some(v)) => v,
                (None, None) => {
                    if fresh.is_none() {
                        fresh = Some(fetch()?);
                    }
                    array(fresh.as_ref().unwrap(), name).get(i).cloned().with_context(|| format!("no checksum for {s}"))?
                }
            });
        }
        let quoted: Vec<String> = values.iter().map(|v| format!("'{v}'")).collect();
        out.insert(name.clone(), format!("{name}=({})\n", quoted.join(&format!("\n{}", " ".repeat(name.len() + 2)))));
    }
    Ok(Ok(out))
}

/// `https://host` of a source, None for a file beside the build file.
fn site(source: &str) -> Option<String> {
    let url = source.rsplit_once("::").map_or(source, |(_, u)| u);
    let (scheme, rest) = url.split_once("://")?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or("").rsplit('@').next().unwrap_or("");
    let scheme = scheme.split_once('+').map_or(scheme, |(_, s)| s);
    Some(format!("{scheme}://{}", host.to_lowercase()))
}

fn unusual(ours: &Side, info: &SrcInfo, after: &Lists, writes: &[(&String, Option<File>)]) -> Vec<String> {
    let mut out = vec![];
    let sites = |l: &Lists| -> BTreeSet<String> { l.iter().filter(|(k, _)| *k == "source" || k.starts_with("source_")).flat_map(|(_, v)| v).filter_map(|s| site(s)).collect() };
    let (old, new) = (sites(&ours.lists), sites(after));
    let list = |s: &mut dyn Iterator<Item = &String>| s.cloned().collect::<Vec<_>>().join(", ");
    if new.difference(&old).next().is_some() {
        out.push(format!("sources now come from {} (before: {})", list(&mut new.difference(&old)), if old.is_empty() { "nowhere".into() } else { list(&mut old.iter()) }));
    }
    let keys = |i: &SrcInfo| i.validpgpkeys.iter().cloned().collect::<BTreeSet<_>>();
    let (old, new) = (keys(&ours.info), keys(info));
    if new.difference(&old).next().is_some() {
        out.push(format!("validpgpkeys: {} added", list(&mut new.difference(&old))));
    }
    if old.difference(&new).next().is_some() {
        out.push(format!("validpgpkeys: {} removed", list(&mut old.difference(&new))));
    }
    let none = vec![];
    let (old, new) = (ours.lists.get("install").unwrap_or(&none), after.get("install").unwrap_or(&none));
    for i in new {
        if !old.contains(i) {
            out.push(format!("adds an install script, which runs as root on every machine: {i}"));
        } else if writes.iter().any(|(p, _)| *p == i) {
            out.push(format!("changes the install script, which runs as root on every machine: {i}"));
        }
    }
    out.into_iter().map(|l| crate::hub::printable(&l)).collect()
}
