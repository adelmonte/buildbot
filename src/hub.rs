//! Build files other people share: `buildbot add <submission page>`.
//!
//! A hub lists a submission's newest revision at
//! `<hub>/api/submissions/<name>` and serves its files under it. buildbot
//! downloads them, shows how they differ from the tree's copy, and only puts
//! them there after a yes: a build file is a program, and its install script
//! runs as root on every machine that installs the package. Nothing here
//! ever updates a package without that question; `hub_updates` only says
//! that a newer revision is there.

use crate::config::Config;
use crate::settings::{self, Settings};
use crate::official::{self, Copy};
use crate::signed::{self, Signed};
use crate::tree::Tree;
use crate::{merge, releases, ui, util};
use anyhow::{Context, Result, bail};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

const MAX_FILES: usize = 200;
const MAX_BYTES: u64 = 8 << 20;

#[derive(serde::Deserialize)]
struct Submission {
    name: String,
    #[serde(default)]
    version: String,
    revision: u64,
    #[serde(default)]
    submitter: String,
    /// Seconds since 1970
    #[serde(default)]
    updated: Option<u64>,
    #[serde(default)]
    files: Vec<File>,
    /// community, proposed, accepted or declined; empty: the hub has no reviews
    #[serde(default)]
    status: String,
    #[serde(default)]
    accepted_revision: Option<u64>,
    /// Touches the system, as far as the hub's reading of the files goes.
    #[serde(default)]
    system: Option<bool>,
    /// signed, unsigned, unknown or bad
    #[serde(default)]
    signed: String,
    /// The account whose key it is, and the key's fingerprint. A hub may
    /// leave them out.
    #[serde(default)]
    signer: String,
    #[serde(default)]
    signing_key: String,
    #[serde(default)]
    flags: Vec<Flag>,
}

/// Something the hub noticed about a submission.
#[derive(serde::Deserialize)]
struct Flag {
    kind: String,
    code: String,
    #[serde(default)]
    detail: String,
}

/// The commit a revision is, and its signature as checked here.
struct Origin {
    commit: String,
    signed: Signed,
}

#[derive(serde::Deserialize)]
struct File {
    path: String,
    sha256: String,
    size: u64,
}

pub fn is_url(arg: &Path) -> bool {
    arg.to_str().is_some_and(|a| a.starts_with("https://") || a.starts_with("http://"))
}

/// The API address of a submission's page (`<hub>/submissions/<name>`).
fn api(page: &str) -> Result<String> {
    let page = page.split(['?', '#']).next().unwrap().trim_end_matches('/');
    let (hub, name) = page.split_once("/submissions/").with_context(|| format!("{page} isn't a submission's page (<hub>/submissions/<name>)"))?;
    if !name_ok(name) {
        bail!("{page} isn't a submission's page: {name:?} is no package name");
    }
    Ok(format!("{}/api/submissions/{name}", hub.trim_end_matches("/api")))
}

pub fn name_ok(n: &str) -> bool {
    !n.is_empty() && !n.starts_with(['.', '-']) && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"@._+-".contains(&b))
}

/// A file may only land inside the package's directory, in at most a few
/// levels, and not hidden. The names `diff` leaves out are buildbot's own
/// files, which only exist at the top.
pub fn path_ok(p: &str) -> bool {
    let parts: Vec<&str> = p.split('/').collect();
    let ours = |n: &str| n == settings::FILE || n == releases::FILE;
    parts.len() <= 4 && parts.iter().all(|n| name_ok(n)) && (parts.len() == 1 || !parts.iter().any(|n| ours(n)))
}

fn curl(url: &str) -> Command {
    curl_with(url, &[])
}

fn curl_with(url: &str, more: &[&str]) -> Command {
    let mut c = Command::new("curl");
    // Once over https, never without.
    let proto = if url.starts_with("https://") { "=https" } else { "=http,https" };
    c.args(["-fsSL", "--max-redirs", "3", "--max-time", "60", "--retry", "1", "-A", "buildbot", "--proto", proto, "--proto-redir", proto, "--max-filesize", &MAX_BYTES.to_string()]).args(more).args(["--", url]);
    c
}

fn ask(page: &str) -> Result<Submission> {
    let url = api(page)?;
    let s: Submission = serde_json::from_str(&util::output(&mut curl(&url))?).with_context(|| format!("{url} didn't answer with a submission"))?;
    check(&s, page)?;
    Ok(s)
}

/// Whether the hub has a submission at that page.
pub fn exists(page: &str) -> bool {
    ask(&real_page(page)).is_ok()
}

fn check(s: &Submission, page: &str) -> Result<()> {
    if !api(page)?.ends_with(&format!("/{}", s.name)) {
        bail!("{page} answered with another package, {:?}", s.name);
    }
    if let Some(f) = s.files.iter().find(|f| !path_ok(&f.path)) {
        bail!("{page} has a file with a name buildbot doesn't take: {:?}", f.path);
    }
    if s.files.len() > MAX_FILES || s.files.iter().map(|f| f.size.min(MAX_BYTES + 1)).sum::<u64>() > MAX_BYTES {
        bail!("{page} is too big for a build file and its patches (at most {MAX_FILES} files, {} MiB)", MAX_BYTES >> 20);
    }
    Ok(())
}

/// Download a submission's files into `dir`, each checked against its sum.
fn download(page: &str, s: &Submission, dir: &Path) -> Result<()> {
    for f in &s.files {
        // How it is built here is this server's to say.
        if f.path == settings::FILE {
            continue;
        }
        let to = dir.join(&f.path);
        std::fs::create_dir_all(to.parent().unwrap())?;
        let url = format!("{}/{}/{}", api(page)?, s.revision, f.path);
        let got = curl(&url).output().context("could not run curl")?;
        if !got.status.success() {
            bail!("downloading {url} failed: {}", String::from_utf8_lossy(&got.stderr).trim());
        }
        std::fs::write(&to, &got.stdout)?;
        let sum = util::output(Command::new("sha256sum").arg(&to))?;
        if !sum.trim_start_matches('\\').starts_with(&f.sha256.to_lowercase()) || f.sha256.len() != 64 {
            bail!("{} doesn't match the checksum the hub gives for it", f.path);
        }
    }
    if !util::build_file(dir).is_file() {
        bail!("{page} has no {}", util::BUILD_FILE);
    }
    Ok(())
}

/// Where a submission's page really is: a hub's other sites lead to the one
/// with its repositories. The page itself when nothing answers.
fn real_page(page: &str) -> String {
    let plain = page.split(['?', '#']).next().unwrap().trim_end_matches('/').replacen("/api/submissions/", "/submissions/", 1);
    let led = util::output(&mut curl_with(&plain, &["-o", "/dev/null", "-w", "%{url_effective}"])).unwrap_or_default();
    let led = led.trim();
    let same = |a: &str, b: &str| a.rsplit('/').next() == b.rsplit('/').next();
    if api(led).is_ok() && same(led, &plain) && (led.starts_with("https://") || !plain.starts_with("https://")) { led.to_string() } else { plain }
}

/// Take the revision's commit from the submission's repository and check its
/// signature here. The commit has to hold the very files that were
/// downloaded: only then does the signature say anything about them.
fn origin(page: &str, s: &Submission, dir: &Path) -> Result<Origin> {
    let git = dir.with_file_name(".git-of-it");
    util::remove_dir(&git)?;
    let (commit, raw, files) = official::newest(page, &git, page.starts_with("http://"))?;
    util::remove_dir(&git)?;
    let files = match files {
        Copy::Files(f) => f,
        Copy::Refused(why) => bail!("its repository can't be taken: {why}"),
        Copy::Gone => bail!("its repository is empty"),
    };
    // (These two are never taken: see `download`.)
    let named: Vec<&str> = s.files.iter().map(|f| f.path.as_str()).filter(|p| ![settings::FILE, ".SRCINFO"].contains(p)).collect();
    let same = named.len() == files.len() && named.iter().all(|p| files.get(*p).is_some_and(|f| std::fs::read(dir.join(p)).is_ok_and(|b| b == f.bytes)));
    if !same {
        bail!("its repository holds other files than revision {} (a newer one just now? try again)", s.revision);
    }
    Ok(Origin { commit, signed: signed::check(&raw) })
}

/// What to say when the signature isn't by the key that signed what was last
/// added: that has to be asked about, however small the change.
fn other_key(before: &str, now: &Result<Origin>) -> Option<String> {
    let now = match now {
        _ if before.is_empty() => return None,
        Ok(Origin { signed: Signed::By(k), .. }) if k == before => return None,
        Ok(Origin { signed: Signed::By(k), .. }) => format!("this one is signed with another key, {k}"),
        Ok(Origin { signed: Signed::Bad, .. }) => "the signature of this one is wrong".into(),
        Ok(Origin { signed: Signed::Other, .. }) => "this one is signed with another key, of a kind buildbot doesn't check".into(),
        Ok(Origin { signed: Signed::No, .. }) => "this one isn't signed".into(),
        Err(_) => "the signature of this one couldn't be checked".into(),
    };
    Some(printable(&format!("its signature changed: it was signed with {before} when you last added it, {now}")))
}

/// Who signed it, in words, and whether that is something to look at.
fn signature(s: &Submission, now: &Result<Origin>) -> (String, bool) {
    let hub_says = |w: &str| if s.signed == "signed" { format!("{w}, though the hub says it is signed") } else { w.to_string() };
    let (text, odd) = match now {
        Err(e) => (hub_says(&format!("not checked: {}", format!("{e:#}").lines().next().unwrap_or(""))), true),
        Ok(o) => match &o.signed {
            Signed::No => (hub_says("not signed: nothing but the hub says who made it"), s.signed == "signed"),
            Signed::Other => (hub_says("signed with a kind of key buildbot doesn't check (only ed25519 ssh keys), so that says nothing"), s.signed == "signed"),
            Signed::Bad => ("WRONG: it doesn't fit the commit".into(), true),
            Signed::By(k) if !s.signing_key.is_empty() && s.signing_key != *k => (format!("signed with {k}, but the hub names another key, {}", s.signing_key), true),
            Signed::By(k) => match (s.signed.as_str(), s.signer.is_empty()) {
                ("signed", false) => (format!("signed by {} with {k} (checked here; that the key is theirs is the hub's word)", s.signer), false),
                ("signed", true) => (format!("signed with {k} (checked here; the hub says it's a maintainer's)"), false),
                _ => (format!("signed with {k}, which the hub doesn't know as a maintainer's"), true),
            },
        },
    };
    (printable(&text), odd)
}

/// Whether anyone looked at this very revision.
fn review_state(s: &Submission) -> (String, bool) {
    let other = match s.accepted_revision {
        Some(n) if n != s.revision => format!("; revision {n} was accepted"),
        _ => String::new(),
    };
    match s.status.as_str() {
        "accepted" if s.accepted_revision == Some(s.revision) => ("accepted: a reviewer of the hub took this very revision".into(), true),
        "accepted" => (format!("not this revision{other}"), false),
        "proposed" => (format!("community: proposed for the catalogue, nobody decided yet{other}"), false),
        "declined" => (format!("declined by a reviewer of the hub{other}"), false),
        "community" => (format!("community: nobody reviewed this revision{other}"), false),
        "" => ("the hub doesn't say".into(), false),
        s => (printable(s), false),
    }
}

/// A flag's code in words. One buildbot doesn't know stays as it is.
fn flag_text(f: &Flag) -> String {
    let what = match f.code.trim_start_matches("new-") {
        "no-licence" => "names no licence",
        "unreadable" => "a source only running the file would tell",
        "hidden" => "sources or checksums set where no check can follow",
        "no-source" => "has no source",
        "no-checksum" => "a source without a checksum",
        "weak-checksum" => "a weak checksum",
        "unpinned" => "a source that can change under it",
        "not-https" => "a source without https",
        "missing-file" => "names a file that isn't there",
        "odd-version" => "an odd version",
        "install" => "an install script, which runs as root",
        "service" => "a service",
        "udev" => "udev rules",
        "pam" => "PAM (logging in)",
        "setuid" => "setuid programs",
        "rights" => "sudo or polkit rights",
        "boot" => "boot, kernel or session",
        "host" => "sources from a new place",
        "keys" => "other validpgpkeys",
        "install-changed" => "the install script changed",
        "checksum" => "another source or checksum for the same version",
        _ => &f.code,
    };
    let new = if f.code.starts_with("new-") && f.code != "new-host" { "new: " } else { "" };
    if f.detail.is_empty() { format!("{new}{what}") } else { format!("{new}{what} ({})", f.detail) }
}

/// What there is to know about a submission before saying yes to it.
fn facts(s: &Submission, now: &Result<Origin>) -> String {
    let of = |kind: &str| s.flags.iter().filter(|f| f.kind == kind).map(flag_text).collect::<Vec<_>>();
    let row = |name: &str, text: &str, color: Option<ui::Rgb>| {
        let text = printable(text).replace('\n', " ");
        format!("  {name:<10} {}\n", color.map_or(text.clone(), |c| ui::c(c, &text)))
    };
    let mut out = String::new();
    let (text, good) = review_state(s);
    out += &row("status", &text, good.then_some(ui::GREEN));
    let system = of("system");
    out += &match (s.system, system.is_empty()) {
        (_, false) => row("system", &format!("touches it: {}", system.join(", ")), Some(ui::YELLOW)),
        (Some(true), _) => row("system", "touches it", Some(ui::YELLOW)),
        (Some(false), _) => row("system", "nothing the hub noticed", None),
        (None, _) => row("system", "the hub doesn't say", None),
    };
    let flags = of("check").into_iter().chain(s.flags.iter().filter(|f| !["check", "system", "change"].contains(&f.kind.as_str())).map(flag_text)).collect::<Vec<_>>();
    out += &row("flags", &if flags.is_empty() { "none".into() } else { flags.join(", ") }, None);
    let changes = of("change");
    if !changes.is_empty() {
        out += &row("changed", &format!("since the revision before: {}", changes.join(", ")), Some(ui::YELLOW));
    }
    let (text, odd) = signature(s, now);
    out += &row("signature", &text, odd.then_some(ui::YELLOW));
    out
}

/// Text from a stranger, safe to print: control characters (terminal escape
/// codes could hide a line of the diff) and the Unicode ones that reorder
/// or hide text are shown as what they are.
pub fn printable(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\n' | '\t' => c.to_string(),
            '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}' => format!("<U+{:04X}>", c as u32),
            c if c.is_control() => format!("<{:02X}>", c as u32),
            c => c.to_string(),
        })
        .collect()
}

/// What the tree's copy and the submission differ in, as `diff` says it.
/// Settings, metadata and release checks buildbot wrote itself don't count.
fn diff(old: &Path, new: &Path) -> Result<String> {
    diff_named(old, new, "tree", "hub", &[])
}

/// `diff`, with what to call the two sides and more names to leave out.
pub fn diff_named(old: &Path, new: &Path, old_name: &str, new_name: &str, without: &[&str]) -> Result<String> {
    let mut c = Command::new("diff");
    c.arg("-ruN");
    for n in [settings::FILE, ".SRCINFO", crate::srcinfo::HOST_FILE, crate::srcinfo::FIRST_FILE].iter().chain(without) {
        c.args(["--exclude", n]);
    }
    if !new.join(releases::FILE).exists() {
        c.args(["--exclude", releases::FILE]);
    }
    let out = c.arg("--").arg(old).arg(new).output().context("could not run diff")?;
    if out.status.code().is_none_or(|c| c > 1) {
        bail!("diff failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    // (Lines of the files themselves start with a space, + or -.)
    let text: String = String::from_utf8_lossy(&out.stdout).split_inclusive('\n').filter(|l| !l.starts_with("diff -ruN")).collect();
    Ok(printable(&text.replace(&format!("{}/", old.display()), &format!("{old_name}/")).replace(&format!("{}/", new.display()), &format!("{new_name}/"))))
}

pub fn colored(diff: &str) -> String {
    diff.lines()
        .map(|l| match l.as_bytes().first() {
            Some(b'+') => ui::c(ui::GREEN, l) + "\n",
            Some(b'-') => ui::c(ui::RED, l) + "\n",
            Some(b'@') => ui::d(l) + "\n",
            _ => format!("{l}\n"),
        })
        .collect()
}

/// Download the submission at `page`, show it against the tree's copy and
/// ask. The directory to put in the tree, or None after a no.
pub fn review(cfg: &Config, page: &str) -> Result<Option<PathBuf>> {
    review_with(cfg, page, &yes)
}

fn yes(question: &str) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!("not added: reading it is yours to do, and there is no terminal to ask on");
    }
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(matches!(line.trim().to_lowercase().as_str(), "y" | "yes"))
}

/// `review`, with who answers the question.
pub fn review_with(cfg: &Config, page: &str, yes: &dyn Fn(&str) -> Result<bool>) -> Result<Option<PathBuf>> {
    let page = &real_page(page);
    let s = ask(page)?;
    let dir = cfg.work().join(format!("hub-{}", std::process::id())).join(&s.name);
    util::remove_dir(dir.parent().unwrap())?;
    std::fs::create_dir_all(&dir)?;
    let from = match show(cfg, page, &s, &dir, yes) {
        Ok(Some(o)) => o,
        no => {
            util::remove_dir(dir.parent().unwrap())?;
            no?;
            return Ok(None);
        }
    };
    let mut set = Settings::read(&cfg.tree().join(&s.name))?;
    set.hub = Some(page.to_string());
    set.hub_revision = s.revision;
    set.hub_maintainer = s.submitter.clone();
    // An unsigned one doesn't make the key forgotten: the next that isn't
    // signed with it is pointed out as well.
    if let Ok(Origin { signed: Signed::By(k), .. }) = &from {
        let named = s.signed == "signed" && (s.signing_key.is_empty() || s.signing_key == *k);
        (set.hub_key, set.hub_signer) = (k.clone(), if named { printable(&s.signer) } else { String::new() });
    }
    set.hub_commit = from.map(|o| o.commit).unwrap_or_default();
    if dir.join(releases::FILE).exists() {
        set.release_check_generated = false;
    }
    set.local_changes.clear();
    set.hub_files = merge::exact(&merge::read(&dir)?, false);
    // It follows its submission now, not the official tree.
    (set.origin, set.origin_commit) = (None, String::new());
    set.write(&dir)?;
    Ok(Some(dir))
}

/// The package a review left behind is in the tree: its download can go.
pub fn done(dir: &Path) -> Result<()> {
    util::remove_dir(dir.parent().unwrap())
}

/// What to say when someone else maintains the submission than when it was
/// last added: a trusted name can change hands.
fn new_hands(before: &str, now: &str) -> Option<String> {
    if before.is_empty() || before == now {
        return None;
    }
    let now = if now.is_empty() { "nobody does now".into() } else { format!("now it's {now}") };
    Some(printable(&format!("its maintainer changed: it was {before} when you last added it, {now}")))
}

/// Everything about it, then the question. None after a no.
fn show(cfg: &Config, page: &str, s: &Submission, dir: &Path, yes: &dyn Fn(&str) -> Result<bool>) -> Result<Option<Result<Origin>>> {
    download(page, s, dir)?;
    let mut old = cfg.tree().join(&s.name);
    let known = old.exists();
    if !known {
        // diff wants a directory on both sides.
        old = dir.with_file_name(".nothing");
        std::fs::create_dir_all(&old)?;
    }
    let text = diff(&old, dir)?;
    let updated = s.updated.map(|u| format!(", {}", util::fmt_time(u))).unwrap_or_default();
    println!("{}", printable(&format!("{} {} · revision {} by {}{updated}", s.name, s.version, s.revision, s.submitter)));
    let from = origin(page, s, dir);
    let before = Settings::read(&cfg.tree().join(&s.name))?;
    let warnings: Vec<String> = [new_hands(&before.hub_maintainer, &s.submitter), other_key(&before.hub_key, &from)].into_iter().flatten().collect();
    let warn = || warnings.iter().for_each(|w| println!("{}", ui::c(ui::YELLOW, w)));
    if text.is_empty() {
        print!("{}", facts(s, &from));
        warn();
        println!("the tree has exactly this already");
        if warnings.is_empty() {
            return Ok(Some(from));
        }
    } else {
        println!();
        print!("{}", colored(&text));
        println!();
        // Below the difference, where the question is.
        print!("{}", facts(s, &from));
        println!("\nIts build file runs on this server (in the build chroot), and an install script runs as root wherever the package is installed.");
        warn();
    }
    let what = match (text.is_empty(), known) {
        (true, _) => "follow it all the same",
        (_, true) => "replace the tree's copy with it",
        _ => "put it in the tree",
    };
    Ok(yes(&format!("Read it all, and {what}?"))?.then_some(from))
}

/// Tree packages whose hub has a newer revision than the one taken, with
/// their page (`hub_updates`). A hub that doesn't answer is asked again at
/// the next check.
pub fn newer(tree: &Tree) -> Vec<(String, String)> {
    tree.pkgs
        .values()
        .filter_map(|p| {
            let page = p.settings.hub.as_ref()?;
            (ask(page).ok()?.revision > p.settings.hub_revision).then(|| (p.base.clone(), page.clone()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub(name: &str, path: &str, size: u64) -> Submission {
        serde_json::from_value(serde_json::json!({
            "name": name, "version": "1.0", "revision": 3, "submitter": "someone", "updated": 1797665073,
            "files": [{ "path": path, "sha256": "0".repeat(64), "size": size }]
        }))
        .unwrap()
    }

    #[test]
    fn a_page_leads_to_its_api() {
        assert_eq!(api("https://hub.example/submissions/foo").unwrap(), "https://hub.example/api/submissions/foo");
        assert_eq!(api("https://hub.example/x/submissions/foo-bar/?tab=files").unwrap(), "https://hub.example/x/api/submissions/foo-bar");
        assert_eq!(api("https://hub.example/api/submissions/foo").unwrap(), "https://hub.example/api/submissions/foo");
        for bad in ["https://hub.example/foo", "https://hub.example/submissions/", "https://hub.example/submissions/a/b", "https://hub.example/submissions/.."] {
            assert!(api(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn files_stay_inside_the_package() {
        let page = "https://hub.example/submissions/foo";
        for good in ["package.build", "keys/pgp/ABCD.asc", "0001-fix.patch"] {
            assert!(check(&sub("foo", good, 10), page).is_ok(), "{good}");
        }
        for bad in ["../x", "/etc/passwd", "a/../../x", ".hidden", "a//b", "", "a b", "x\ny", "-rf", "a/b/c/d/e", "x/SETTINGS", "x/release-check.toml"] {
            assert!(check(&sub("foo", bad, 10), page).is_err(), "{bad:?}");
        }
        assert!(check(&sub("bar", "package.build", 10), page).is_err(), "another package's answer");
        assert!(check(&sub("foo", "package.build", u64::MAX), page).is_err(), "too big");
    }

    #[test]
    fn a_new_maintainer_is_pointed_out() {
        assert_eq!(new_hands("", "ann"), None);
        assert_eq!(new_hands("ann", "ann"), None);
        assert!(new_hands("ann", "bob").unwrap().ends_with("now it's bob"));
        assert!(new_hands("ann", "").unwrap().ends_with("nobody does now"));
        assert!(!new_hands("ann", "\u{1b}[8mbob").unwrap().contains('\u{1b}'));
    }

    #[test]
    fn what_a_submission_is_said_to_be() {
        let mut s = sub("foo", "package.build", 10);
        let by = |k: &str| Ok(Origin { commit: "c".into(), signed: Signed::By(k.into()) });
        let no = || Ok(Origin { commit: "c".into(), signed: Signed::No });
        let text = facts(&s, &no());
        assert!(text.contains("status     the hub doesn't say") && text.contains("signature  not signed"), "{text}");
        s.status = "accepted".into();
        s.accepted_revision = Some(3);
        s.system = Some(true);
        s.flags = serde_json::from_str(r#"[{"kind":"system","code":"service","detail":"foo\u001b[2K.toml"},{"kind":"check","code":"no-checksum","detail":"a.tar"},{"kind":"change","code":"new-host","detail":"evil.example"},{"kind":"check","code":"brand-new"}]"#).unwrap();
        s.signed = "signed".into();
        let text = facts(&s, &by("SHA256:a"));
        for part in ["accepted: a reviewer", "touches it: a service (foo<1B>[2K.toml)", "a source without a checksum (a.tar), brand-new", "since the revision before: sources from a new place (evil.example)", "signed with SHA256:a (checked here"] {
            assert!(text.contains(part), "{part}: {text}");
        }
        // Accepted, but another revision; signed, says the hub alone.
        s.accepted_revision = Some(2);
        let text = facts(&s, &no());
        assert!(text.contains("not this revision; revision 2 was accepted") && text.contains("though the hub says it is signed"), "{text}");
        s.signing_key = "SHA256:b".into();
        assert!(signature(&s, &by("SHA256:a")).0.contains("the hub names another key, SHA256:b"));
        assert!(signature(&s, &Ok(Origin { commit: "c".into(), signed: Signed::Bad })).1);
    }

    #[test]
    fn another_key_is_pointed_out() {
        let now = |s: Signed| Ok(Origin { commit: "c".into(), signed: s });
        assert_eq!(other_key("", &now(Signed::No)), None);
        assert_eq!(other_key("SHA256:a", &now(Signed::By("SHA256:a".into()))), None);
        assert!(other_key("SHA256:a", &now(Signed::By("SHA256:b".into()))).unwrap().ends_with("another key, SHA256:b"));
        for s in [now(Signed::No), now(Signed::Bad), now(Signed::Other), Err(anyhow::anyhow!("no answer"))] {
            assert!(other_key("SHA256:a", &s).is_some());
        }
    }

    #[test]
    fn nothing_hides_in_the_diff() {
        let d = std::env::temp_dir().join(format!("buildbot-hub-{}", std::process::id()));
        let (old, new) = (d.join("old"), d.join("new"));
        for p in [&old, &new] {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(old.join("package.build"), "pkgver=1\n").unwrap();
        std::fs::write(old.join("SETTINGS"), "policy = \"auto\"\n").unwrap();
        std::fs::write(old.join("release-check.toml"), "[foo]\n").unwrap();
        std::fs::write(new.join("package.build"), "pkgver=2\nrm x\u{1b}[1A\u{1b}[2K\r\u{202e}\n").unwrap();
        std::fs::write(new.join("foo.install"), "post_install() { :; }\n").unwrap();
        let text = diff(&old, &new).unwrap();
        std::fs::remove_dir_all(&d).unwrap();
        assert!(text.contains("-pkgver=1\n+pkgver=2\n+rm x<1B>[1A<1B>[2K<0D><U+202E>\n"), "{text}");
        assert!(text.contains("+post_install()"), "a new file is shown whole: {text}");
        assert!(!text.contains("SETTINGS") && !text.contains("release-check.toml"), "{text}");
    }
}
