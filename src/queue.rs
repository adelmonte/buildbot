//! Requests that arrive while buildbot is busy (`build`, `drop`, `retry`, `bump`, `stage`): saved here instead of refused, and run in order between the
//! builds of whoever holds the lock, or as soon as the lock is free again.

use crate::config::Config;
use crate::state::State;
use anyhow::Result;
use std::collections::BTreeSet;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Set in the commands the runner starts: their lock's release mustn't start
/// another runner.
const IN_QUEUE: &str = "BUILDBOT_IN_QUEUE";

/// Set (to the lock holder's pid) in the commands the holder runs between
/// its own builds: they work under its lock.
pub const LOCK_HELD: &str = "BUILDBOT_LOCK_HELD";

/// The config file this buildbot was started with, for the ones it starts.
static CONFIG: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub fn set_config(p: PathBuf) {
    let _ = CONFIG.set(p);
}

pub fn config() -> PathBuf {
    CONFIG.get().cloned().unwrap_or_else(|| "/etc/buildbot.toml".into())
}

/// This program, for starting more of it. After an update replaced the
/// running binary, the kernel names the old one "<path> (deleted)": the new
/// one at that path is what to run.
pub fn exe() -> std::io::Result<PathBuf> {
    let p = std::env::current_exe()?;
    Ok(match p.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(s) => PathBuf::from(s),
        None => p,
    })
}

fn dir(cfg: &Config) -> PathBuf {
    cfg.data_dir.join("state/queue")
}

/// Flags a queued command carries that aren't part of what was typed.
const HIDDEN: &[&str] = &["--unless-built"];

/// What `save` did.
#[derive(Debug, PartialEq)]
pub enum Saved {
    Queued,
    /// The same command was waiting already (and stays where it was, unless
    /// asked to go first).
    Already,
}

/// Save a command line for later: last in line, or with `first` ahead of
/// everything waiting. A command that's waiting already isn't saved twice;
/// with `first` it moves to the front.
pub fn save(cfg: &Config, args: &[String], first: bool) -> Result<Saved> {
    let waiting = pending(cfg);
    if let Some(i) = waiting.iter().position(|p| read(p).as_deref() == Some(args)) {
        if first {
            to_front(cfg, &waiting, i)?;
        }
        return Ok(Saved::Already);
    }
    std::fs::create_dir_all(dir(cfg))?;
    let stamp = match waiting.first() {
        Some(p) if first => stamp_of(p).saturating_sub(1),
        _ => std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos(),
    };
    let name = format!("{stamp:020}-{}", std::process::id());
    let tmp = dir(cfg).join(format!(".{name}"));
    std::fs::write(&tmp, serde_json::to_string(args)?)?;
    std::fs::rename(tmp, dir(cfg).join(name))?;
    Ok(Saved::Queued)
}

fn read(p: &Path) -> Option<Vec<String>> {
    serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()
}

/// The time a queued file's name starts with, which orders the queue.
fn stamp_of(p: &Path) -> u128 {
    p.file_name().and_then(|n| n.to_str()).and_then(|n| n.split('-').next()).and_then(|n| n.parse().ok()).unwrap_or(0)
}

/// Move `waiting[i]` ahead of `waiting[0]`.
fn to_front(cfg: &Config, waiting: &[PathBuf], i: usize) -> Result<()> {
    if i == 0 {
        return Ok(());
    }
    let name = format!("{:020}-{}", stamp_of(&waiting[0]).saturating_sub(1), std::process::id());
    std::fs::rename(&waiting[i], dir(cfg).join(name))?;
    Ok(())
}

/// A command as typed: without the flags buildbot adds to queued ones.
fn shown(args: &[String]) -> String {
    args.iter().filter(|x| !HIDDEN.contains(&x.as_str())).cloned().collect::<Vec<_>>().join(" ")
}

/// `buildbot queue next <n>`: the n-th waiting command (from 1) goes first.
pub fn next(cfg: &Config, n: usize) -> Result<String> {
    let waiting = pending(cfg);
    let Some(p) = n.checked_sub(1).and_then(|i| waiting.get(i)) else { anyhow::bail!("nothing is waiting at {n}; `buildbot queue` lists what is") };
    let what = read(p).map(|a| shown(&a)).unwrap_or_default();
    to_front(cfg, &waiting, n - 1)?;
    Ok(what)
}

/// The subcommand of a queued command line and the names it was given.
fn words(args: &[String]) -> Option<(&str, Vec<&str>)> {
    let mut w = args.iter().map(String::as_str).filter(|a| !a.starts_with('-'));
    Some((w.next()?, w.collect()))
}

/// A waiting command's number (from 1): `which` is the number, or a package
/// the command builds (`build` or `retry`) or drops.
pub fn find(cfg: &Config, which: &str) -> Result<usize> {
    if let Ok(n) = which.parse::<usize>() {
        return Ok(n);
    }
    pending(cfg)
        .iter()
        .position(|p| read(p).is_some_and(|a| words(&a).is_some_and(|(cmd, names)| ["build", "retry", "drop"].contains(&cmd) && names.contains(&which))))
        .map(|i| i + 1)
        .ok_or_else(|| anyhow::anyhow!("no waiting command builds {which}; `buildbot queue` lists what is waiting"))
}

/// Take `names` out of the waiting builds (`build`, `retry`): a command left
/// with none is deleted, one that builds others too keeps its place for them.
/// Returns the commands changed, as they were.
pub fn strip(cfg: &Config, names: &[String]) -> Result<Vec<String>> {
    let mut out = vec![];
    for p in pending(cfg) {
        let Some(args) = read(&p) else { continue };
        let Some((cmd, given)) = words(&args) else { continue };
        if !["build", "retry"].contains(&cmd) || !given.iter().any(|n| names.iter().any(|m| m == n)) {
            continue;
        }
        let left: Vec<String> = args.iter().filter(|a| !names.contains(a)).cloned().collect();
        let still = words(&left).is_some_and(|(_, g)| !g.is_empty());
        if still {
            if !p.exists() {
                continue;
            }
            let tmp = dir(cfg).join(format!(".strip-{}", std::process::id()));
            std::fs::write(&tmp, serde_json::to_string(&left)?)?;
            std::fs::rename(tmp, &p)?;
        } else if std::fs::remove_file(&p).is_err() {
            continue;
        }
        out.push(shown(&args));
    }
    Ok(out)
}

/// `buildbot queue drop <n>...`: take waiting commands out (numbers from 1, as
/// `buildbot queue` lists them). Returns what was taken out.
pub fn remove(cfg: &Config, ns: &[usize]) -> Result<Vec<String>> {
    let waiting = pending(cfg);
    if let Some(n) = ns.iter().find(|&&n| n == 0 || n > waiting.len()) {
        anyhow::bail!("nothing is waiting at {n}; `buildbot queue` lists what is");
    }
    let mut out = vec![];
    for &n in ns {
        let p = &waiting[n - 1];
        let what = read(p).map(|a| shown(&a)).unwrap_or_default();
        if std::fs::remove_file(p).is_ok() {
            out.push(what);
        }
    }
    Ok(out)
}

/// `buildbot queue clear`: take every waiting command out. Returns how many.
pub fn clear(cfg: &Config) -> Result<usize> {
    let waiting = pending(cfg);
    Ok(waiting.iter().filter(|p| std::fs::remove_file(p).is_ok()).count())
}

fn claimed(cfg: &Config) -> Option<PathBuf> {
    let rd = std::fs::read_dir(dir(cfg)).ok()?;
    rd.filter_map(|e| e.ok()).map(|e| e.path()).find(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(CLAIMED)))
}

/// The queued command running now, if one is.
pub fn running(cfg: &Config) -> Option<String> {
    claimed(cfg).and_then(|p| read(&p)).map(|a| shown(&a))
}

/// Where its output goes.
pub fn running_log(cfg: &Config) -> Option<PathBuf> {
    let p = claimed(cfg)?;
    let name = p.file_name()?.to_str()?.strip_prefix(CLAIMED)?.to_string();
    Some(cfg.logs().join("queue").join(format!("{name}.log")))
}

/// Is this process a queued command?
pub fn inside() -> bool {
    std::env::var_os(IN_QUEUE).is_some()
}

/// A queued file the runner has taken to run: hidden from the queue, so
/// moving or dropping commands can't touch it.
const CLAIMED: &str = ".run-";

fn pending(cfg: &Config) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir(cfg)) else { return vec![] };
    let mut v: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| !p.file_name().unwrap().to_string_lossy().starts_with('.')).collect();
    v.sort();
    v
}

/// What's waiting, as command lines, in the order they'll run.
pub fn list(cfg: &Config) -> Vec<String> {
    pending(cfg).iter().filter_map(|p| read(p)).map(|a| shown(&a)).collect()
}

/// On the lock's release: start the runner in the background if anything waits.
pub fn kick(cfg: &Config) {
    if std::env::var_os(IN_QUEUE).is_some() || pending(cfg).is_empty() {
        return;
    }
    if let Ok(exe) = exe() {
        let _ = Command::new("setsid")
            .arg("-f")
            .arg(exe)
            .arg("queue-run")
            .env("BUILDBOT_CONFIG", config())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

/// Packages that queued `drop` commands name.
pub fn drops(cfg: &Config) -> BTreeSet<String> {
    pending(cfg)
        .iter()
        .filter_map(|p| serde_json::from_str::<Vec<String>>(&std::fs::read_to_string(p).ok()?).ok())
        .flat_map(|a| dropped_by(&a))
        .collect()
}

fn dropped_by(args: &[String]) -> Vec<String> {
    match args.iter().position(|a| a == "drop") {
        Some(i) if !args[..i].iter().any(|a| !a.starts_with('-')) => args[i + 1..].iter().filter(|a| !a.starts_with('-')).cloned().collect(),
        _ => vec![],
    }
}

/// Only one process runs the queue at a time: `.running` holds its pid.
struct Runner(PathBuf);

impl Runner {
    fn take(cfg: &Config) -> Option<Runner> {
        std::fs::create_dir_all(dir(cfg)).ok()?;
        let marker = dir(cfg).join(".running");
        if std::fs::OpenOptions::new().write(true).create_new(true).open(&marker).is_err() {
            let pid = std::fs::read_to_string(&marker).unwrap_or_default();
            let alive = pid.trim().parse::<u32>().is_ok_and(|p| Path::new(&format!("/proc/{p}")).exists());
            if alive {
                return None;
            }
        }
        std::fs::write(&marker, std::process::id().to_string()).ok()?;
        // A runner that died mid-command left it claimed: back in line, first.
        if let Ok(rd) = std::fs::read_dir(dir(cfg)) {
            for p in rd.filter_map(|e| e.ok()).map(|e| e.path()) {
                if let Some(name) = p.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_prefix(CLAIMED)) {
                    let _ = std::fs::rename(&p, dir(cfg).join(name));
                }
            }
        }
        Some(Runner(marker))
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Run every waiting request, oldest first, each as its own buildbot, with its
/// output in logs/queue/. A request stays queued until it has run. Returns
/// false when buildbot turned out to be busy: whoever holds the lock runs the
/// rest between its builds, or starts a runner when it lets go.
fn run_all(cfg: &Config, held: bool) -> Result<bool> {
    let logs = cfg.logs().join("queue");
    std::fs::create_dir_all(&logs)?;
    let exe = exe()?;
    while let Some(waiting) = pending(cfg).into_iter().next() {
        // Claimed while it runs, so `buildbot queue` edits leave it alone.
        let name = waiting.file_name().unwrap().to_string_lossy().to_string();
        let p = dir(cfg).join(format!("{CLAIMED}{name}"));
        if std::fs::rename(&waiting, &p).is_err() {
            continue;
        }
        let args: Vec<String> = read(&p).unwrap_or_default();
        if args.is_empty() {
            let _ = std::fs::remove_file(&p);
            continue;
        }
        let log_path = logs.join(format!("{name}.log"));
        let log = std::fs::File::create(&log_path)?;
        let mut cmd = Command::new(&exe);
        cmd.args(&args).env("BUILDBOT_CONFIG", config()).env(IN_QUEUE, "1").stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
        if held {
            cmd.env(LOCK_HELD, std::process::id().to_string());
        } else {
            // It takes the lock itself: `buildbot stop` can end it alone.
            cmd.env(crate::jobs::JOB, "1").process_group(0);
        }
        let out = cmd.status()?;
        let text = std::fs::read_to_string(&log_path).unwrap_or_default();
        if !out.success() && text.lines().last().is_some_and(|l| l.contains("buildbot is busy")) {
            let _ = std::fs::rename(&p, &waiting);
            return Ok(false);
        }
        let _ = std::fs::remove_file(&p);
    }
    Ok(true)
}

/// `buildbot queue-run`: what a released lock starts.
pub fn run(cfg: &Config) -> Result<()> {
    let Some(_runner) = Runner::take(cfg) else { return Ok(()) };
    run_all(cfg, false)?;
    Ok(())
}

/// Whether `drain` would run anything.
pub fn waiting(cfg: &Config) -> bool {
    std::env::var_os(IN_QUEUE).is_none() && !pending(cfg).is_empty()
}

/// For whoever holds the lock, between two builds: run what was asked for
/// meanwhile, under this lock. True when something ran: the tree and `state`
/// may have changed (state is read again here).
pub fn drain(cfg: &Config, state: &mut State) -> Result<bool> {
    if std::env::var_os(IN_QUEUE).is_some() || pending(cfg).is_empty() {
        return Ok(false);
    }
    let Some(_runner) = Runner::take(cfg) else { return Ok(false) };
    state.save(cfg)?;
    // What this buildbot changed so far gets its own commit; each request
    // commits its own changes.
    if cfg.tree_history
        && let Err(e) = crate::treegit::commit(&cfg.tree(), false)
    {
        println!("warning: tree history: {e:#}");
    }
    for c in list(cfg) {
        println!("running what was asked for meanwhile: buildbot {c}");
    }
    // Trouble starting them mustn't end what this buildbot is doing.
    if let Err(e) = run_all(cfg, true) {
        println!("queued commands: {e:#}");
    }
    *state = State::load(cfg)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        let d = std::env::temp_dir().join(format!("buildbot-queue-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&d);
        Config { data_dir: d, ..Default::default() }
    }

    fn a(s: &str) -> Vec<String> {
        s.split(' ').map(String::from).collect()
    }

    #[test]
    fn queue_editing() {
        let c = cfg();
        assert_eq!(save(&c, &a("build terminal"), false).unwrap(), Saved::Queued);
        assert_eq!(save(&c, &a("build network-tui"), false).unwrap(), Saved::Queued);
        assert_eq!(save(&c, &a("build terminal"), false).unwrap(), Saved::Already);
        assert_eq!(save(&c, &a("build native"), true).unwrap(), Saved::Queued);
        assert_eq!(list(&c), ["build native", "build terminal", "build network-tui"]);
        // Asked to go first while waiting already: moves up, isn't added.
        assert_eq!(save(&c, &a("build network-tui"), true).unwrap(), Saved::Already);
        assert_eq!(list(&c), ["build network-tui", "build native", "build terminal"]);
        assert_eq!(next(&c, 3).unwrap(), "build terminal");
        assert_eq!(list(&c), ["build terminal", "build network-tui", "build native"]);
        assert!(next(&c, 4).is_err() && next(&c, 0).is_err());
        assert_eq!(remove(&c, &[1, 3]).unwrap(), ["build terminal", "build native"]);
        assert_eq!(list(&c), ["build network-tui"]);
        assert!(remove(&c, &[2]).is_err(), "a number past the end changes nothing");
        assert_eq!(clear(&c).unwrap(), 1);
        assert!(list(&c).is_empty());
        let _ = std::fs::remove_dir_all(&c.data_dir);
    }

    #[test]
    fn a_claimed_command_is_out_of_reach_and_comes_back_if_its_runner_died() {
        let c = cfg();
        save(&c, &a("build foo"), false).unwrap();
        let p = pending(&c).remove(0);
        let claimed = dir(&c).join(format!("{CLAIMED}{}", p.file_name().unwrap().to_string_lossy()));
        std::fs::rename(&p, &claimed).unwrap();
        assert!(list(&c).is_empty());
        assert_eq!(running(&c).as_deref(), Some("build foo"));
        assert_eq!(clear(&c).unwrap(), 0);
        let _r = Runner::take(&c).unwrap();
        assert_eq!(list(&c), ["build foo"]);
        let _ = std::fs::remove_dir_all(&c.data_dir);
    }

    #[test]
    fn drop_requests() {
        let a = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert_eq!(dropped_by(&a("drop chromium blender")), ["chromium", "blender"]);
        assert_eq!(dropped_by(&a("--config=/etc/f.toml drop chromium")), ["chromium"]);
        assert!(dropped_by(&a("build drop")).is_empty());
        assert!(dropped_by(&a("retry chromium")).is_empty());
    }

    #[test]
    fn same_request_once() {
        let tmp = std::env::temp_dir().join(format!("buildbot-queue-test-{}", std::process::id()));
        let cfg = Config { data_dir: tmp.clone(), ..Config::default() };
        let a = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert_eq!(save(&cfg, &a("build native --unless-built"), false).unwrap(), Saved::Queued);
        assert_eq!(save(&cfg, &a("build native --unless-built"), false).unwrap(), Saved::Already);
        assert_eq!(save(&cfg, &a("build natvim"), false).unwrap(), Saved::Queued);
        assert_eq!(list(&cfg), ["build native", "build natvim"]);
        let _ = std::fs::remove_dir_all(tmp);
    }
}
