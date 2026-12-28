//! Commands that can take long (`build`, `bump`, `cycle`...) run as a process
//! of their own, with their output in logs/jobs/. The terminal that asked only
//! follows that file: Ctrl+C or a lost ssh session ends the following, not the
//! work. `buildbot log` follows it again, `buildbot stop` ends it.

use crate::config::Config;
use crate::{build, queue, ui};
use anyhow::{Context, Result, bail};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Set in the process that does the work: the leader of its process group,
/// which `buildbot stop` ends.
pub const JOB: &str = "BUILDBOT_JOB";

/// Lines `buildbot log` shows of what came before.
const TAIL: usize = 100;

const LOOK_EVERY: Duration = Duration::from_millis(150);

static CTRL_C: AtomicBool = AtomicBool::new(false);

extern "C" fn on_ctrl_c(_: libc::c_int) {
    CTRL_C.store(true, Ordering::Relaxed);
}

extern "C" fn quit(_: libc::c_int) {
    // SAFETY: _exit may be called from a signal handler.
    unsafe { libc::_exit(130) }
}

/// Ctrl+C on a command that isn't a job ends it with status 130. Killed by
/// the signal, it would look like a lost connection to a client's ssh.
pub fn quit_on_ctrl_c() {
    // SAFETY: the handler only calls _exit.
    unsafe { libc::signal(libc::SIGINT, quit as *const () as libc::sighandler_t) };
}

/// Is this the process that does the work (a job, or a queued command)?
pub fn inside() -> bool {
    std::env::var_os(JOB).is_some() || queue::inside()
}

/// Is this process a job?
pub fn is_job() -> bool {
    std::env::var_os(JOB).is_some()
}

fn dir(cfg: &Config) -> PathBuf {
    cfg.logs().join("jobs")
}

/// The process that holds buildbot's lock.
fn holder(cfg: &Config) -> Option<u32> {
    let pid = std::fs::read_to_string(cfg.lock_file()).ok()?.trim().parse().ok()?;
    alive(pid).then_some(pid)
}

fn alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn interrupted() -> bool {
    CTRL_C.load(Ordering::Relaxed)
}

/// Run `buildbot <args>` as a job and follow it (or with `detach`, only see it
/// started). Returns its exit status.
pub fn start(cfg: &Config, args: &[String], detach: bool) -> Result<i32> {
    std::fs::create_dir_all(dir(cfg))?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
    let log = dir(cfg).join(format!("{stamp:020}-{}.log", std::process::id()));
    let out = std::fs::File::create(&log)?;
    // SAFETY: the handler only stores to an atomic.
    unsafe { libc::signal(libc::SIGINT, on_ctrl_c as *const () as libc::sighandler_t) };
    let mut cmd = Command::new(queue::exe()?);
    cmd.arg(format!("--color={}", if ui::on() { "always" } else { "never" }))
        .args(args)
        .env("BUILDBOT_CONFIG", queue::config())
        .env(JOB, "1")
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out);
    // SAFETY: setsid is async-signal-safe. Its own session: no terminal
    // reaches it with Ctrl+C or a hangup.
    unsafe {
        cmd.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    let mut child = cmd.spawn().context("could not start the job")?;
    if detach {
        return started(cfg, &mut child, &log);
    }
    let mut f = Follow::new(&log, None)?;
    loop {
        let done = child.try_wait()?;
        f.more()?;
        if let Some(status) = done {
            return Ok(status.code().unwrap_or(1));
        }
        if interrupted() {
            left(cfg, &mut child)?;
            return Ok(130);
        }
        std::thread::sleep(LOOK_EVERY);
    }
}

/// Ctrl+C while following: work goes on; what only waits its turn ends.
fn left(cfg: &Config, child: &mut Child) -> Result<()> {
    println!();
    if holder(cfg) == Some(child.id()) {
        println!("still running on the build server\n  {}  follow it again\n  {}  end it", ui::b("buildbot log "), ui::b("buildbot stop"));
    } else if child.try_wait()?.is_none() {
        term(child.id());
        println!("ended: it hadn't started working");
    }
    Ok(())
}

/// `--detach`: wait until the job works (or has said why it doesn't).
fn started(cfg: &Config, child: &mut Child, log: &Path) -> Result<i32> {
    for _ in 0..40 {
        if let Some(status) = child.try_wait()? {
            Follow::new(log, None)?.more()?;
            return Ok(status.code().unwrap_or(1));
        }
        if holder(cfg) == Some(child.id()) || interrupted() {
            break;
        }
        std::thread::sleep(LOOK_EVERY);
    }
    println!("running in the background: `buildbot log` follows it, `buildbot stop` ends it");
    Ok(0)
}

/// End a job's process group (its leader is the job).
fn term(pid: u32) {
    // SAFETY: a plain kill(2).
    unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGTERM) };
}

/// `buildbot stop` with nothing building: end the job that holds the lock
/// (checking for releases, say). False when it isn't a job's.
pub fn stop(cfg: &Config) -> Result<bool> {
    let Some(pid) = holder(cfg) else { return Ok(false) };
    let env = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
    if !env.split(|b| *b == 0).any(|v| v.starts_with(format!("{JOB}=").as_bytes())) {
        return Ok(false);
    }
    term(pid);
    for _ in 0..100 {
        if holder(cfg) != Some(pid) {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("the running command (pid {pid}) didn't end within 10 seconds")
}

/// Prints a file as it grows.
struct Follow {
    file: std::fs::File,
    /// The start of a character or line that isn't all there yet.
    part: Vec<u8>,
}

impl Follow {
    /// From the start, or from its last `tail` lines.
    fn new(path: &Path, tail: Option<usize>) -> Result<Follow> {
        let mut file = std::fs::File::open(path).with_context(|| format!("could not read {}", path.display()))?;
        if let Some(n) = tail {
            let mut text = vec![];
            file.read_to_end(&mut text)?;
            file.seek(SeekFrom::Start(tail_at(&text, n) as u64))?;
        }
        Ok(Follow { file, part: vec![] })
    }

    /// Print the whole lines added since the last look.
    fn more(&mut self) -> Result<()> {
        self.file.read_to_end(&mut self.part)?;
        let Some(end) = self.part.iter().rposition(|b| *b == b'\n') else { return Ok(()) };
        let lines: Vec<u8> = self.part.drain(..=end).collect();
        let text = String::from_utf8_lossy(&lines);
        let mut out = std::io::stdout().lock();
        out.write_all(if ui::on() { text.into_owned() } else { ui::plain(&text) }.as_bytes())?;
        out.flush()?;
        Ok(())
    }

    /// The rest, a last line without its newline too.
    fn finish(mut self) -> Result<()> {
        self.file.read_to_end(&mut self.part)?;
        if self.part.last().is_some_and(|b| *b != b'\n') {
            self.part.push(b'\n');
        }
        self.more()
    }
}

/// Where the last `n` lines of `text` start.
fn tail_at(text: &[u8], n: usize) -> usize {
    let body = text.strip_suffix(b"\n").unwrap_or(text);
    body.iter().enumerate().rev().filter(|(_, b)| **b == b'\n').nth(n.saturating_sub(1)).map_or(0, |(i, _)| i + 1)
}

fn follow_while(path: &Path, tail: Option<usize>, mut going: impl FnMut() -> bool) -> Result<()> {
    let mut f = Follow::new(path, tail)?;
    while going() {
        f.more()?;
        std::thread::sleep(LOOK_EVERY);
    }
    f.finish()
}

fn newest(dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flat_map(|rd| rd.flatten().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "log"))
        .max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
}

/// The log of what runs now, and the process that writes it. None: nothing
/// runs, or it's the daemon, which logs elsewhere.
fn running(cfg: &Config) -> Option<(PathBuf, u32)> {
    let pid = holder(cfg)?;
    // A queued command the daemon runs between its builds.
    if let Some(log) = queue::running_log(cfg).filter(|l| l.exists()) {
        return Some((log, pid));
    }
    let out = std::fs::read_link(format!("/proc/{pid}/fd/1")).ok()?;
    (out.starts_with(dir(cfg)) || out.starts_with(cfg.logs().join("queue"))).then_some((out, pid))
}

/// `buildbot log`: what runs now, followed to its end, or what ran last.
pub fn log(cfg: &Config, all: bool) -> Result<()> {
    let tail = (!all).then_some(TAIL);
    if let Some((path, pid)) = running(cfg) {
        return follow_while(&path, tail, || holder(cfg) == Some(pid) && running(cfg).is_some_and(|(p, _)| p == path));
    }
    if holder(cfg).is_some() {
        // The daemon's own work: the package it builds.
        if let Some((base, ..)) = build::building(cfg).into_iter().next() {
            return log_of(cfg, &base, all);
        }
        println!("buildbot is busy: {}", crate::state::current_phase(cfg).unwrap_or_else(|| "between builds".into()));
        return Ok(());
    }
    let Some(path) = newest(&[dir(cfg), cfg.logs().join("queue")]) else {
        println!("nothing is running, and nothing was run by hand yet");
        return Ok(());
    };
    let at = std::fs::metadata(&path)?.modified()?.duration_since(std::time::UNIX_EPOCH)?.as_secs();
    println!("{}", ui::d(format!("nothing is running; the last command run by hand, {}:", crate::state::ago(at))));
    Follow::new(&path, tail)?.finish()
}

/// `buildbot log <pkg>`: its newest build log, followed while it builds.
pub fn log_of(cfg: &Config, base: &str, all: bool) -> Result<()> {
    let Some(path) = newest(&[cfg.logs().join(base)]) else { bail!("{base} has no build log") };
    println!("{}", ui::d(path.display()));
    let builds = || build::building(cfg).iter().any(|(b, ..)| b == base);
    follow_while(&path, (!all).then_some(TAIL), || builds() && newest(&[cfg.logs().join(base)]).as_ref() == Some(&path))
}

/// `buildbot check`'s progress, on a terminal only.
pub struct Progress {
    on: bool,
    total: usize,
    done: std::sync::Mutex<usize>,
}

impl Progress {
    pub fn new(total: usize) -> Progress {
        use std::io::IsTerminal;
        let p = Progress { on: !inside() && std::io::stdout().is_terminal(), total, done: std::sync::Mutex::new(0) };
        p.show(0);
        p
    }

    fn show(&self, n: usize) {
        if self.on {
            print!("\r\x1b[Kchecking upstream: {n} of {}", self.total);
            let _ = std::io::stdout().flush();
        }
    }

    pub fn one_more(&self) {
        let mut n = self.done.lock().unwrap();
        *n += 1;
        self.show(*n);
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        if self.on {
            print!("\r\x1b[K");
            let _ = std::io::stdout().flush();
        }
    }
}

/// The package's directory name under logs/, from any name it goes by.
pub fn base_of(cfg: &Config, pkg: &str) -> Result<String> {
    if let Some(p) = crate::tree::Tree::load(cfg)?.get(pkg) {
        return Ok(p.base.clone());
    }
    // Dropped since, its logs still there.
    if crate::hub::name_ok(pkg) && cfg.logs().join(pkg).is_dir() {
        return Ok(pkg.to_string());
    }
    bail!("'{pkg}' is not in the tree")
}

/// When this was asked for with a terminal's options, without those.
pub fn without_own_flags(args: impl Iterator<Item = String>) -> Vec<String> {
    let mut out = vec![];
    let mut args = args;
    while let Some(a) = args.next() {
        if a == "--color" {
            args.next();
        } else if a != "--detach" && !a.starts_with("--color=") {
            out.push(a);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> Config {
        let d = std::env::temp_dir().join(format!("buildbot-jobs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("state")).unwrap();
        Config { data_dir: d, ..Default::default() }
    }

    #[test]
    fn the_last_lines() {
        assert_eq!(tail_at(b"a\nb\nc\n", 2), 2);
        assert_eq!(tail_at(b"a\nb\nc", 1), 4);
        assert_eq!(tail_at(b"a\nb\n", 9), 0);
        assert_eq!(tail_at(b"", 3), 0);
    }

    #[test]
    fn own_flags_stay_here() {
        let a = |s: &str| without_own_flags(s.split(' ').map(String::from));
        assert_eq!(a("--color=always bump mailcraft --detach"), ["bump", "mailcraft"]);
        assert_eq!(a("--color never build --force x"), ["build", "--force", "x"]);
    }

    #[test]
    fn a_line_is_printed_once_its_all_there() {
        let c = scratch("follow");
        let p = c.data_dir.join("x.log");
        std::fs::write(&p, "one\ntw").unwrap();
        let mut f = Follow::new(&p, None).unwrap();
        f.more().unwrap();
        assert_eq!(f.part, b"tw");
        let mut w = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        w.write_all(b"o\n").unwrap();
        f.more().unwrap();
        assert!(f.part.is_empty());
        let _ = std::fs::remove_dir_all(&c.data_dir);
    }

    #[test]
    fn stop_leaves_what_isnt_a_job_alone() {
        let c = scratch("stop");
        let hold = |job: bool| {
            let mut cmd = Command::new("sleep");
            cmd.arg("30").env_remove(JOB).process_group(0);
            if job {
                cmd.env(JOB, "1");
            }
            let child = cmd.spawn().unwrap();
            // Its environment is this test's until it runs sleep, then
            // empty for a moment.
            let of = |f: &str| std::fs::read(format!("/proc/{}/{f}", child.id())).unwrap();
            while of("comm") != b"sleep\n" || of("environ").is_empty() {
                std::thread::sleep(Duration::from_millis(1));
            }
            std::fs::write(c.lock_file(), child.id().to_string()).unwrap();
            child
        };
        let mut daemon = hold(false);
        assert!(!stop(&c).unwrap());
        assert!(daemon.try_wait().unwrap().is_none());
        daemon.kill().unwrap();
        daemon.wait().unwrap();
        let mut job = hold(true);
        // Reaped as init would.
        let reaper = std::thread::spawn(move || job.wait().unwrap());
        assert!(stop(&c).unwrap());
        assert!(!reaper.join().unwrap().success());
        let _ = std::fs::remove_dir_all(&c.data_dir);
    }
}
