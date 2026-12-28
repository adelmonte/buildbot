//! Small helpers: running commands, comparing versions, fetching URLs, time.

use anyhow::{Context, Result, bail};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

/// Run a command, failing if it exits non-zero. Output goes to our terminal.
pub fn run(cmd: &mut Command) -> Result<()> {
    let status = cmd.status().with_context(|| format!("could not start {:?}", cmd))?;
    if !status.success() {
        bail!("command failed ({status}): {:?}", cmd);
    }
    Ok(())
}

/// Run a command and return its stdout. On failure the error includes stderr.
pub fn output(cmd: &mut Command) -> Result<String> {
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("could not start {:?}", cmd))?;
    if !out.status.success() {
        bail!(
            "command failed ({}): {:?}\n{}",
            out.status,
            cmd,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Like `output`, with `input` given to the command on its stdin.
pub fn output_with_stdin(cmd: &mut Command, input: &str) -> Result<String> {
    use std::io::Write;
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().with_context(|| format!("could not start {:?}", cmd))?;
    let mut stdin = child.stdin.take().unwrap();
    let out = std::thread::scope(|s| {
        s.spawn(move || {
            let _ = stdin.write_all(input.as_bytes());
        });
        child.wait_with_output()
    })?;
    if !out.status.success() {
        bail!("command failed ({}): {:?}\n{}", out.status, cmd, String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Like `output`, but returns None instead of an error when the command fails.
pub fn try_output(cmd: &mut Command) -> Option<String> {
    output(cmd).ok()
}

/// Is this process running as `user` already?
fn is_me(user: &str) -> bool {
    if am_root() {
        return user == "root";
    }
    let Ok(name) = std::ffi::CString::new(user) else { return false };
    let entry = unsafe { libc::getpwnam(name.as_ptr()) };
    !entry.is_null() && unsafe { (*entry).pw_uid == libc::geteuid() }
}

pub fn am_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

/// A command that runs as another user (builds don't run as root).
pub fn as_user(user: &str, program: &str) -> Command {
    if is_me(user) {
        return Command::new(program);
    }
    let mut c = Command::new("runuser");
    c.args(["-u", user, "--", program]);
    c
}

/// Compare two package versions, [epoch:]pkgver[-pkgrel], as native does.
pub fn vercmp(a: &str, b: &str) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    let (ea, va, ra) = version_parts(a);
    let (eb, vb, rb) = version_parts(b);
    version_segments(ea, eb).then_with(|| version_segments(va, vb)).then_with(|| match (ra, rb) {
        (Some(x), Some(y)) => version_segments(x, y),
        _ => Ordering::Equal,
    })
}

/// "2:1.0-3" -> ("2", "1.0", Some("3")). A missing epoch is "0".
fn version_parts(v: &str) -> (&str, &str, Option<&str>) {
    let digits = v.bytes().take_while(u8::is_ascii_digit).count();
    let (epoch, rest) = if digits > 0 && v.as_bytes().get(digits) == Some(&b':') {
        (&v[..digits], &v[digits + 1..])
    } else if let Some(rest) = v.strip_prefix(':') {
        ("0", rest)
    } else {
        ("0", v)
    };
    match rest.rsplit_once('-') {
        Some((ver, rel)) => (epoch, ver, Some(rel)),
        None => (epoch, rest, None),
    }
}

/// rpmvercmp: compare alternating runs of digits and letters.
fn version_segments(a: &str, b: &str) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let (si, sj) = (i, j);
        while i < a.len() && !a[i].is_ascii_alphanumeric() {
            i += 1;
        }
        while j < b.len() && !b[j].is_ascii_alphanumeric() {
            j += 1;
        }
        if i >= a.len() || j >= b.len() {
            break;
        }
        // More separators in a row means newer ("1..0" > "1.0").
        if i - si != j - sj {
            return (i - si).cmp(&(j - sj));
        }
        let numeric = a[i].is_ascii_digit();
        let class = |c: &u8| if numeric { c.is_ascii_digit() } else { c.is_ascii_alphabetic() };
        let (ei, ej) = (i + a[i..].iter().take_while(|c| class(c)).count(), j + b[j..].iter().take_while(|c| class(c)).count());
        // A number against letters: the number is newer.
        if ej == j {
            return if numeric { Ordering::Greater } else { Ordering::Less };
        }
        let (mut x, mut y) = (&a[i..ei], &b[j..ej]);
        let ord = if numeric {
            while x.len() > 1 && x[0] == b'0' {
                x = &x[1..];
            }
            while y.len() > 1 && y[0] == b'0' {
                y = &y[1..];
            }
            x.len().cmp(&y.len()).then_with(|| x.cmp(y))
        } else {
            x.cmp(y)
        };
        if ord != Ordering::Equal {
            return ord;
        }
        (i, j) = (ei, ej);
    }
    let (ra, rb) = (&a[i.min(a.len())..], &b[j.min(b.len())..]);
    if ra.is_empty() && rb.is_empty() {
        return Ordering::Equal;
    }
    // A leftover letter run never beats nothing ("1.0" > "1.0rc"); a leftover
    // number does ("1.0.1" > "1.0").
    let alpha = |s: &[u8]| s.first().is_some_and(u8::is_ascii_alphabetic);
    if (ra.is_empty() && !alpha(rb)) || alpha(ra) { Ordering::Less } else { Ordering::Greater }
}

/// Seconds since the Unix epoch.
pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Format epoch seconds as "YYYY-MM-DD HH:MM" (UTC).
pub fn fmt_time(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", rem / 3600, (rem % 3600) / 60)
}

/// The minute of the day (0 to 1439) at epoch seconds, in local time.
pub fn local_minute(secs: u64) -> u32 {
    // Not in this libc crate. It reads the time zone again when that changed.
    unsafe extern "C" {
        fn tzset();
    }
    let t = secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        tzset();
        libc::localtime_r(&t, &mut tm);
    }
    (tm.tm_hour * 60 + tm.tm_min) as u32
}

/// Copy a directory's contents into another directory (created if needed).
pub fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    run(Command::new("cp").arg("-a").arg(format!("{}/.", src.display())).arg(dst))
}

/// "10G", "512M", "1T" or a plain number of bytes.
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, mult) = match s.chars().last()?.to_ascii_uppercase() {
        'K' => (&s[..s.len() - 1], 1u64 << 10),
        'M' => (&s[..s.len() - 1], 1 << 20),
        'G' => (&s[..s.len() - 1], 1 << 30),
        'T' => (&s[..s.len() - 1], 1 << 40),
        _ => (s, 1),
    };
    num.trim().parse::<f64>().ok().filter(|n| *n > 0.0).map(|n| (n * mult as f64) as u64)
}

/// MemAvailable from /proc/meminfo, in bytes.
pub fn mem_available() -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))
        .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
        .map_or(0, |kb| kb * 1024)
}

/// Whether something is mounted right on `p`.
pub fn is_mountpoint(p: &Path) -> bool {
    let want = p.to_string_lossy();
    std::fs::read_to_string("/proc/self/mounts").unwrap_or_default().lines().any(|l| l.split_whitespace().nth(1) == Some(&*want))
}

/// Remove a directory tree if it exists.
pub fn remove_dir(p: &Path) -> Result<()> {
    if p.exists() {
        std::fs::remove_dir_all(p).with_context(|| format!("removing {}", p.display()))?;
    }
    Ok(())
}

/// Give a path (recursively) to a user.
pub fn chown(user: &str, p: &Path) -> Result<()> {
    if !am_root() && is_me(user) {
        return Ok(());
    }
    run(Command::new("chown").args(["-R", &format!("{user}:{user}")]).arg(p))
}

/// Simple glob match supporting only `*` (any run of characters).
pub fn glob_match(pattern: &str, s: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == s;
    }
    let mut rest = s;
    for (i, part) in parts.iter().enumerate() {
        if i == 0 {
            if !rest.starts_with(part) {
                return false;
            }
            rest = &rest[part.len()..];
        } else if i == parts.len() - 1 {
            return rest.ends_with(part);
        } else if let Some(pos) = rest.find(part) {
            rest = &rest[pos + part.len()..];
        } else {
            return false;
        }
    }
    true
}

/// Last few meaningful lines of a build log, for a one-line failure reason.
pub fn failure_reason(log: &Path) -> String {
    reason_in(&std::fs::read_to_string(log).unwrap_or_default())
}

/// What made a build fail, in one line: the cause, not package-build's
/// "build() failed".
pub fn reason_in(text: &str) -> String {
    let clip = |l: &str| l.trim().chars().take(200).collect::<String>();
    // Only the last attempt: earlier ones were retried with something changed.
    let text = text.rfind("\n===== buildbot").map_or(text, |i| &text[i..]);
    let lines: Vec<&str> = text.lines().collect();
    // package-build's own error names the step ("package-build: build()
    // failed"); the cause is further up.
    let step = lines.iter().rev().find_map(|l| l.strip_prefix("package-build: ")?.strip_suffix(" failed").filter(|s| s.ends_with("()")).map(String::from));
    if let Some(step) = step {
        if crate::build::is_illegal_instruction(text) {
            return format!("{step}: it runs a program it just built, and this server's CPU can't run that");
        }
        if step == "check()" {
            return "check(): its test suite fails here".into();
        }
        let is_cause = |l: &&&str| {
            let l = l.trim_start();
            l.contains(" error: ")
                || l.contains("fatal error:")
                || l.starts_with("error:")
                || l.starts_with("error[")
                || l.starts_with("CMake Error")
                || l.contains("undefined reference to")
                || l.contains("Configuring incomplete, errors occurred")
        };
        // The cause is in the failed step's own output, where the log marks
        // where steps start: an earlier step may print errors it gets past.
        let name = step.trim_end_matches("()");
        let start = lines.iter().rposition(|l| l.starts_with("==> ") && !l.contains("ERROR") && l.contains(name)).map_or(0, |i| i + 1);
        let own = &lines[start..];
        if let Some(cause) = own.iter().find(is_cause) {
            // Drop the build directory from a compiler's file path.
            let cause = cause.trim().trim_start_matches("-- ");
            let cause = cause.rsplit_once("/src/").filter(|_| cause.starts_with('/')).map_or(cause, |(_, r)| r);
            return clip(&format!("{step}: {cause}"));
        }
        // No compiler or configure error: what it last said before failing.
        let said = own.iter().rev().find(|l| !l.trim().is_empty() && !l.starts_with("package-build: ") && !l.starts_with("make"));
        return match said.filter(|_| start > 0) {
            Some(l) => clip(&format!("{step}: {}", l.trim())),
            None => format!("{step} failed"),
        };
    }
    if let Some(line) = lines.iter().find(|l| l.contains("ERROR:")) {
        return clip(line);
    }
    lines.iter().rev().find(|l| !l.trim().is_empty()).map_or("no output".into(), |l| clip(l))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare() {
        let cases = [
            ("1.5.0", "1.5.0", Ordering::Equal),
            ("1.5.1", "1.5.0", Ordering::Greater),
            ("1.5.1", "1.5", Ordering::Greater),
            ("1.5.0-1", "1.5.0-1", Ordering::Equal),
            ("1.5.0-1", "1.5.0-2", Ordering::Less),
            ("1.5.0-1", "1.5.1-1", Ordering::Less),
            ("1.5.0-2", "1.5.1-1", Ordering::Less),
            ("1.5-1", "1.5", Ordering::Equal),
            ("1.1-1", "1.1", Ordering::Equal),
            ("1.0-1", "1.1", Ordering::Less),
            ("1.1-1", "1.0", Ordering::Greater),
            ("1.5b-1", "1.5-1", Ordering::Less),
            ("1.5b", "1.5", Ordering::Less),
            ("1.5b-1", "1.5", Ordering::Less),
            ("1.5b", "1.5.1", Ordering::Less),
            ("1.0a", "1.0alpha", Ordering::Less),
            ("1.0alpha", "1.0b", Ordering::Less),
            ("1.0b", "1.0beta", Ordering::Less),
            ("1.0beta", "1.0rc", Ordering::Less),
            ("1.0rc", "1.0", Ordering::Less),
            ("1.5.a", "1.5", Ordering::Greater),
            ("1.5.b", "1.5.a", Ordering::Greater),
            ("1.5.1", "1.5.b", Ordering::Greater),
            ("1.5.b-1", "1.5.b", Ordering::Equal),
            ("1.5-1", "1.5.b", Ordering::Less),
            ("2.0", "2_0", Ordering::Equal),
            ("2.0_a", "2_0.a", Ordering::Equal),
            ("2.0a", "2.0.a", Ordering::Less),
            ("2___a", "2_a", Ordering::Greater),
            ("0:1.0", "0:1.0", Ordering::Equal),
            ("0:1.0", "0:1.1", Ordering::Less),
            ("1:1.0", "0:1.0", Ordering::Greater),
            ("1:1.0", "0:1.1", Ordering::Greater),
            ("1:1.0", "2:1.1", Ordering::Less),
            ("0:1.0", "1.0", Ordering::Equal),
            ("0:1.0", "1.1", Ordering::Less),
            ("0:1.1", "1.0", Ordering::Greater),
            ("1:1.0", "1.0", Ordering::Greater),
            ("1:1.0", "1.1", Ordering::Greater),
            ("1:1.1", "1.1", Ordering::Greater),
            ("1.0", "1.0.0", Ordering::Less),
            ("1.0.1", "1.0", Ordering::Greater),
            ("1.0.0.1", "1.0", Ordering::Greater),
            ("1.10", "1.9", Ordering::Greater),
            ("1.010", "1.9", Ordering::Greater),
            ("v1.1709823358.r486.6f4cb5c5", "build.cache.r59.ae7e32b0", Ordering::Greater),
            ("78.3-1.2", "78.3-1", Ordering::Greater),
            ("2:9.0.2-5.1", "2:9.0.2-5", Ordering::Greater),
        ];
        for (a, b, want) in cases {
            assert_eq!(vercmp(a, b), want, "{a} vs {b}");
            assert_eq!(vercmp(b, a), want.reverse(), "{b} vs {a}");
        }
    }

    #[test]
    fn failure_reasons() {
        let qt = "[491/2197] Generating qwayland-appmenu.h\nIncompatible processor. This Qt build requires the following features:\n    sha waitpkg\nninja: build stopped: subcommand failed.\npackage-build: build() failed";
        assert_eq!(reason_in(qt), "build(): it runs a program it just built, and this server's CPU can't run that");
        let cc = "==> build()\n/build/x/src/x-1.0/a.c:3:1: error: expected ';' before '}' token\nmake: *** [Makefile:2: a.o] Error 1\npackage-build: build() failed";
        assert_eq!(reason_in(cc), "build(): x-1.0/a.c:3:1: error: expected ';' before '}' token");
        assert_eq!(reason_in("not ok 3 - dns\npackage-build: check() failed"), "check(): its test suite fails here");
        assert_eq!(reason_in("-- Configuring incomplete, errors occurred!\npackage-build: build() failed"), "build(): Configuring incomplete, errors occurred!");
        assert_eq!(reason_in("==> build()\ncc1: error: probe\n==> package_bpf()\n  INSTALL bpftool\nmv: cannot move 'a'\npackage-build: package_bpf() failed"), "package_bpf(): mv: cannot move 'a'");
        assert_eq!(reason_in("==> buildbot: installing the build's dependencies\nfoo needs libbar.so=1-64\n==> ERROR: could not install the build's dependencies"), "==> ERROR: could not install the build's dependencies");
    }

    #[test]
    fn globs() {
        assert!(glob_match("*dinit*", "openssh-dinit"));
        assert!(glob_match("linux-cachyos*", "linux-cachyos-bore"));
        assert!(!glob_match("linux-cachyos*", "linux"));
        assert!(glob_match("gcc", "gcc"));
        assert!(glob_match("*-s6", "foo-s6"));
        assert!(!glob_match("*-s6", "foo-s6x"));
    }

    #[test]
    fn time_format() {
        assert_eq!(fmt_time(0), "1970-01-01 00:00");
        assert_eq!(fmt_time(1_762_819_200), "2025-11-11 00:00");
    }
}

/// The name of a package directory's build file.
pub const BUILD_FILE: &str = "package.build";

/// The build file of a package directory.
pub fn build_file(dir: &Path) -> PathBuf {
    dir.join(BUILD_FILE)
}

/// A short fingerprint of a package's build file (FNV-1a), to tell whether it
/// was edited since a failure.
pub fn pkgbuild_id(dir: &Path) -> String {
    fingerprint(&std::fs::read(build_file(dir)).unwrap_or_default())
}

/// FNV-1a: tells two texts apart, proves nothing.
pub fn fingerprint(text: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in text {
        h = (h ^ *b as u64).wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}
