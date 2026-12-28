//! Client side (any machine that installs from buildbot with native). With
//! `server = "root@homeserver"` under `[buildbot]` in /etc/native.toml, tree commands run on the
//! server over SSH, and these local helpers work with native:
//!
//!   buildbot add <dirs>       send package directories into the server's tree
//!   buildbot track            tell the server what's installed here

use crate::config::Config;
use crate::util;
use anyhow::{Context, Result, bail};
use std::process::Command;

/// Run `buildbot <args>` on the build server, with a terminal so output streams.
pub fn remote(cfg: &Config, args: &[String]) -> Result<()> {
    let mut c = Command::new("ssh");
    c.arg("-q");
    // A terminal for sudo's password prompt, only when there is one to give.
    if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        c.arg("-t");
    }
    c.arg(&cfg.server);
    c.args(cfg.remote_command.split_whitespace());
    // Quote each argument for the remote shell.
    c.args(args.iter().map(|a| format!("'{}'", a.replace('\'', "'\\''"))));
    let status = c.status().context("could not run ssh")?;
    match status.code() {
        Some(0) => Ok(()),
        Some(255) => bail!("couldn't reach {}, or lost the connection to it; work it had started goes on (`buildbot log`)", cfg.server),
        // It has said why.
        Some(code) => std::process::exit(code),
        None => bail!("ssh to {} ended ({status})", cfg.server),
    }
}

/// `buildbot status --all` on a client, after the server's part: what this
/// machine still has to take from buildbot, from native's latest refresh.
pub fn here() -> Result<()> {
    use crate::ui;
    let out = util::output(Command::new("native").args(["list", "--upgradable"]))?;
    let names: Vec<&str> = out.lines().filter_map(|l| l.split_whitespace().next()).collect();
    println!();
    if names.is_empty() {
        ui::section("This computer", &ui::c(ui::GREEN, "up to date"));
    } else {
        let shown = if names.len() > 6 { format!("{}, +{}", names[..6].join(", "), names.len() - 6) } else { names.join(", ") };
        ui::section("This computer", &ui::cb(ui::YELLOW, names.len()));
        println!("   {shown}");
        println!("   {}", ui::d("to install: sudo native update"));
    }
    Ok(())
}

/// Send each package directory to the server's tree (`buildbot receive`
/// there), as a tar on ssh's stdin. Build output in it stays behind.
pub fn add(cfg: &Config, dirs: &[std::path::PathBuf]) -> Result<()> {
    use std::process::Stdio;
    for d in dirs {
        if !util::build_file(d).is_file() {
            bail!("{} has no {}", d.display(), util::BUILD_FILE);
        }
        let mut tar = Command::new("bsdtar")
            .args(["-c", "-f", "-", "--exclude", "./src", "--exclude", "./pkg", "--exclude", "*.native.tar.*", "--exclude", ".git", "-C"])
            .arg(d)
            .arg(".")
            .stdout(Stdio::piped())
            .spawn()
            .context("could not run bsdtar")?;
        let status = Command::new("ssh")
            .arg("-q")
            .arg(&cfg.server)
            .args(cfg.remote_command.split_whitespace())
            .arg("receive")
            .stdin(tar.stdout.take().unwrap())
            .status()
            .context("could not run ssh")?;
        let packed = tar.wait()?;
        if !packed.success() || !status.success() {
            bail!("sending {} failed", d.display());
        }
    }
    Ok(())
}

/// `buildbot track`: just send the package list (contrib/buildbot-track.hook runs
/// this after every native transaction).
pub fn track(cfg: &Config) -> Result<()> {
    if !cfg.track_installed {
        println!("track_installed = false under [buildbot] in /etc/native.toml: not sending anything");
        return Ok(());
    }
    report(cfg, native_names(&["list"])?)
}

/// Installed package names from native's database.
fn native_names(args: &[&str]) -> Result<Vec<String>> {
    Ok(util::output(Command::new("native").args(args))?.lines().filter_map(|l| l.split_whitespace().next()).map(String::from).collect())
}

/// Send the server this machine's package list (see track.rs) and show
/// what that changes in the tree.
fn report(cfg: &Config, installed: Vec<String>) -> Result<()> {
    use std::io::Write;
    use std::process::Stdio;
    // The server drops what no client has: an empty list (native failing,
    // say) would drop everything.
    if installed.is_empty() {
        bail!("native lists no installed packages; not reporting that to the server");
    }
    let explicit = native_names(&["list", "--explicit"])?;
    // A native without apps fails this: no apps, then.
    let apps = native_names(&["apps", "--packages"]).unwrap_or_default();
    let body = serde_json::json!({ "explicit": explicit, "installed": installed, "apps": apps });
    let host = util::output(Command::new("uname").arg("-n"))?.trim().to_string();
    let mut child = Command::new("ssh")
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"])
        .arg(&cfg.server)
        .args(cfg.remote_command.split_whitespace())
        .args(["report", &host])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("could not run ssh")?;
    child.stdin.take().unwrap().write_all(body.to_string().as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("buildbot report failed ({})", out.status);
    }
    let plan: serde_json::Value = serde_json::from_slice(&out.stdout).context("reading the server's answer")?;
    let names = |k: &str| -> Vec<String> {
        plan[k].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default()
    };
    // The server's plan: it drops these on its next cycle.
    let drop = names("drop");
    if !drop.is_empty() {
        say(&format!("buildbot tree: drops {} (no client has it any more)", drop.join(", ")));
    }
    Ok(())
}

fn say(text: &str) {
    use std::io::IsTerminal;
    if std::io::stdout().is_terminal() {
        println!("\x1b[1;33m ->\x1b[0;1m {text}\x1b[0m");
    } else {
        println!(" -> {text}");
    }
}
