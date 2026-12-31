//! Building: the clean chroot (set up and kept current by native, from the
//! host), the compiler flags we inject, PGP keys for upstream sources, and
//! one build.
//!
//! Layout under data_dir/chroot/:
//!   root/          master chroot, kept up to date, never built in directly
//!   buildbot-build/   throwaway copy for each build: the package's
//!                  dependencies go in, then package-build runs in it
//!                  under bubblewrap
//! Staging uses its own chroot dir with the same layout.

use crate::config::{Config, Helper};
use crate::tree::Pkg;
use crate::util;
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Name of the per-build chroot copy.
const COPY_NAME: &str = "buildbot-build";
const FLAGS_MARK: &str = "# --- buildbot flags (rewritten before every build) ---";
/// Marks a chroot native finished setting up.
const MARKER: &str = ".buildbot-chroot";
/// Where the build sees its package directory, output, sources and keys.
const IN_BUILD: &str = "/build";
const IN_PKGDEST: &str = "/pkgdest";
const IN_SRCDEST: &str = "/srcdest";
const IN_GNUPG: &str = "/gnupg";
const IN_CACHE: &str = "/compiler-cache";
/// sccache's port for chroot slot 0; slot n uses this + n.
const SCCACHE_PORT: usize = 4290;

/// A chroot to build in, plus extra repos that sit above buildbot's repo
/// (used by staging).
#[derive(Clone)]
pub struct Chroot {
    pub dir: PathBuf,
    pub extra: Vec<(String, PathBuf)>,
    /// Which build this is for when several run at once (`parallel_builds`):
    /// each has its own copy of the chroot and its own "building" line.
    pub slot: usize,
}

impl Chroot {
    pub fn main(cfg: &Config) -> Chroot {
        Chroot { dir: cfg.chroot(), extra: vec![], slot: 0 }
    }
    pub fn root(&self) -> PathBuf {
        self.dir.join("root")
    }
    pub fn copy(&self) -> PathBuf {
        match self.slot {
            0 => self.dir.join(COPY_NAME),
            n => self.dir.join(format!("{COPY_NAME}-{n}")),
        }
    }
    pub fn in_slot(&self, slot: usize) -> Chroot {
        Chroot { slot, ..self.clone() }
    }
}

/// Builds copy the master chroot while a publish may be updating it: copies
/// share it, an update has it to itself.
pub static MASTER: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// native acting on the chroot at `root`, with the chroot's own settings.
pub fn native(cfg: &Config, root: &Path) -> Command {
    let mut c = Command::new(&cfg.native);
    c.arg("--root").arg(root).args(["--config", "/etc/native.toml"]);
    c
}

/// Package names installed in the chroot at `root`.
pub fn installed(cfg: &Config, root: &Path) -> BTreeSet<String> {
    util::try_output(native(cfg, root).arg("list")).unwrap_or_default().lines().filter_map(|l| l.split_whitespace().next()).map(String::from).collect()
}

/// The chroot's native.toml: optional extra repos first, then the host
/// repo (when the build host can't run target code: build tools like
/// glib2's, qt's moc or wayland-scanner get executed during other builds),
/// then buildbot's repo.
pub fn native_conf(cfg: &Config, ch: &Chroot) -> Result<String> {
    use toml::Value;
    let s = |v: &str| Value::String(v.to_string());
    let repo = |name: &str, server: String| {
        let mut t = toml::Table::new();
        t.insert("name".into(), s(name));
        t.insert("server".into(), Value::String(server));
        Value::Table(t)
    };
    let mut repos: Vec<Value> = ch.extra.iter().map(|(n, d)| repo(n, format!("file://{}", d.display()))).collect();
    // The host repo's builds come before the clients'.
    if cfg.uses_host_repo() {
        repos.push(repo(&cfg.host_repo_name(), format!("file://{}", cfg.host_repo_dir().display())));
    }
    let server = if cfg.chroot_repo_server.is_empty() { format!("file://{}", cfg.repo().display()) } else { cfg.chroot_repo_server.clone() };
    repos.push(repo(&cfg.repo_name, server));
    let mut t = toml::Table::new();
    t.insert("repos".into(), Value::Array(repos));
    t.insert("keyring".into(), s("/etc/native/keys/buildbot.gpg"));
    t.insert("verify".into(), Value::Boolean(cfg.sign));
    // A build dependency with only a systemd unit is fine here: nothing runs it.
    t.insert("services".into(), Value::Array(vec![]));
    t.insert("protect".into(), Value::Array(vec![]));
    t.insert("downloads".into(), Value::Integer(5));
    // The cache is buildbot's pkgcache (see finish_root), shared by every copy;
    // buildbot prunes it.
    t.insert("auto_clean".into(), Value::Boolean(false));
    for (k, v) in &cfg.chroot_native {
        t.insert(k.clone(), v.clone());
    }
    // Repos named there stand in for buildbot's own, not for those of a staging
    // run or of a loop, which hold what the build is waiting for.
    if cfg.chroot_native.contains_key("repos")
        && let Some(Value::Array(named)) = t.get_mut("repos")
    {
        named.splice(0..0, ch.extra.iter().map(|(n, d)| repo(n, format!("file://{}", d.display()))));
    }
    // Where several packages provide what a build needs, the one the
    // clients have (after chroot_native's own choices).
    let mut prefer: Vec<Value> = t.get("prefer").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let clients: BTreeSet<String> = crate::track::load_all(cfg).into_iter().flat_map(|r| r.installed).collect();
    for c in clients.into_iter().map(Value::String) {
        if !prefer.contains(&c) {
            prefer.push(c);
        }
    }
    if !prefer.is_empty() {
        t.insert("prefer".into(), Value::Array(prefer));
    }
    Ok(format!("# Written by buildbot before every use of this chroot.\n{}", toml::to_string(&t)?))
}

/// Everything native needs inside the chroot: its settings and the key
/// the repos are signed with. Rewritten each time.
pub fn prepare(cfg: &Config, ch: &Chroot) -> Result<()> {
    let root = ch.root();
    let write = |rel: &str, bytes: &[u8]| -> Result<()> {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap())?;
        if std::fs::read(&p).ok().as_deref() != Some(bytes) {
            std::fs::write(&p, bytes).with_context(|| format!("writing {}", p.display()))?;
        }
        Ok(())
    };
    write("etc/native.toml", native_conf(cfg, ch)?.as_bytes())?;
    let export = |home: &Path| -> Result<Vec<u8>> {
        let out = Command::new("gpg").arg("--homedir").arg(home).args(["--batch", "--quiet", "--export"]).stderr(Stdio::null()).output()?;
        if !out.status.success() || out.stdout.is_empty() {
            bail!("no public keys exported from {}", home.display());
        }
        Ok(out.stdout)
    };
    if cfg.sign {
        write("etc/native/keys/buildbot.gpg", &export(&cfg.signing_gnupg())?)?;
    }
    Ok(())
}

/// Create the master chroot if it doesn't exist.
pub fn ensure_chroot(cfg: &Config, ch: &Chroot) -> Result<()> {
    if ch.root().join(MARKER).exists() {
        return Ok(());
    }
    println!("Creating build chroot in {} (one time, a few minutes)...", ch.root().display());
    util::remove_dir(&ch.root())?;
    std::fs::create_dir_all(ch.root())?;
    prepare(cfg, ch)?;
    finish_root(cfg, ch)?;
    util::output(native(cfg, &ch.root()).args(["update", "-y"])).context("native could not read the repos for the build chroot")?;
    util::output(native(cfg, &ch.root()).args(["install", "-y"]).arg(&cfg.chroot_base).args(cfg.chroot_tools())).context("setting up the build chroot failed")?;
    finish_root(cfg, ch)?;
    std::fs::write(ch.root().join(MARKER), "")?;
    Ok(())
}

/// What every build expects in the chroot besides packages: the build user,
/// the directories builds are given, a resolver.
fn finish_root(cfg: &Config, ch: &Chroot) -> Result<()> {
    let root = ch.root();
    let (uid, gid) = user_ids(&cfg.build_user)?;
    let add_line = |file: &str, line: String| -> Result<()> {
        let p = root.join(file);
        let text = std::fs::read_to_string(&p).unwrap_or_default();
        let name = line.split(':').next().unwrap_or("");
        if !text.lines().any(|l| l.split(':').next() == Some(name)) {
            let sep = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
            std::fs::write(&p, format!("{text}{sep}{line}\n"))?;
        }
        Ok(())
    };
    // Only once the filesystem package has put its passwd and group there:
    // a file already in place would be kept instead of root's, nobody's...
    if root.join("etc/passwd").exists() {
        add_line("etc/passwd", format!("{}:x:{uid}:{gid}:buildbot build user:{IN_BUILD}:/bin/bash", cfg.build_user))?;
        add_line("etc/group", format!("{}:x:{gid}:", cfg.build_user))?;
        sysusers(&root)?;
    }
    for d in [IN_BUILD, IN_PKGDEST, IN_SRCDEST, IN_GNUPG, IN_CACHE] {
        std::fs::create_dir_all(root.join(&d[1..]))?;
    }
    // Downloads go to buildbot's own cache, not the copy each build throws away:
    // native runs on this host, so it follows the link.
    let cache = cfg.data_dir.join("pkgcache");
    std::fs::create_dir_all(&cache)?;
    let link = root.join("var/cache/native/pkg");
    if std::fs::read_link(&link).ok().as_deref() != Some(cache.as_path()) {
        std::fs::create_dir_all(link.parent().unwrap())?;
        if link.is_dir() && !link.is_symlink() {
            util::remove_dir(&link)?;
        } else {
            let _ = std::fs::remove_file(&link);
        }
        std::os::unix::fs::symlink(&cache, &link)?;
    }
    Ok(())
}

/// The system users and groups the packages' sysusers.d files ask for,
/// which systemd's hook would make, plus nobody (systemd's own file).
fn sysusers(root: &Path) -> Result<()> {
    let mut lines = vec!["g nobody 65534".to_string(), "u nobody 65534 \"Kernel Overflow User\" - -".to_string()];
    if let Ok(rd) = std::fs::read_dir(root.join("usr/lib/sysusers.d")) {
        let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "conf")).collect();
        files.sort();
        for f in files {
            lines.extend(std::fs::read_to_string(f).unwrap_or_default().lines().map(String::from));
        }
    }
    let read = |f: &str| std::fs::read_to_string(root.join(f)).unwrap_or_default();
    let (mut passwd, mut group) = (read("etc/passwd"), read("etc/group"));
    let ids = |text: &str, col: usize| -> std::collections::BTreeMap<String, u32> {
        text.lines().filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            Some((f.first()?.to_string(), f.get(col)?.parse().ok()?))
        }).collect()
    };
    let (mut users, mut groups) = (ids(&passwd, 2), ids(&group, 2));
    let mut members: Vec<(String, String)> = vec![];
    // An automatic id: free as a uid and as a gid, from 999 down.
    let free = |users: &std::collections::BTreeMap<String, u32>, groups: &std::collections::BTreeMap<String, u32>| {
        (100..1000).rev().find(|i| !users.values().chain(groups.values()).any(|v| v == i)).unwrap_or(999)
    };
    for l in &lines {
        let f = split_sysusers(l);
        let (Some(kind), Some(name)) = (f.first(), f.get(1)) else { continue };
        let id = f.get(2).map(String::as_str).unwrap_or("-");
        match kind.trim_end_matches('!') {
            "g" if !groups.contains_key(name) => {
                let gid = id.parse().unwrap_or_else(|_| free(&users, &groups));
                groups.insert(name.clone(), gid);
                group.push_str(&format!("{name}:x:{gid}:\n"));
            }
            "u" if !users.contains_key(name) => {
                let (u, g) = id.split_once(':').unwrap_or((id, id));
                let uid = u.parse().unwrap_or_else(|_| free(&users, &groups));
                let gid = match groups.get(name) {
                    Some(g) => *g,
                    None => {
                        let gid = g.parse().unwrap_or(uid);
                        groups.insert(name.clone(), gid);
                        group.push_str(&format!("{name}:x:{gid}:\n"));
                        gid
                    }
                };
                users.insert(name.clone(), uid);
                let gecos = f.get(3).filter(|v| *v != "-").cloned().unwrap_or_default();
                let home = f.get(4).filter(|v| *v != "-").cloned().unwrap_or_else(|| "/".into());
                let shell = f.get(5).filter(|v| *v != "-").cloned().unwrap_or_else(|| "/usr/bin/nologin".into());
                passwd.push_str(&format!("{name}:x:{uid}:{gid}:{gecos}:{home}:{shell}\n"));
            }
            "m" => members.push((name.clone(), id.to_string())),
            _ => {}
        }
    }
    for (user, g) in members {
        if !groups.contains_key(&g) {
            let gid = free(&users, &groups);
            groups.insert(g.clone(), gid);
            group.push_str(&format!("{g}:x:{gid}:\n"));
        }
        group = group
            .lines()
            .map(|l| {
                let mut f: Vec<String> = l.split(':').map(String::from).collect();
                if f.len() == 4 && f[0] == g && !f[3].split(',').any(|m| m == user) {
                    f[3] = if f[3].is_empty() { user.clone() } else { format!("{},{user}", f[3]) };
                }
                f.join(":") + "\n"
            })
            .collect();
    }
    std::fs::write(root.join("etc/passwd"), passwd)?;
    std::fs::write(root.join("etc/group"), group)?;
    Ok(())
}

/// A sysusers.d line's fields; a quoted field keeps its spaces.
fn split_sysusers(line: &str) -> Vec<String> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return vec![];
    }
    let (mut out, mut cur, mut quoted) = (vec![], String::new(), false);
    for c in line.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The build user's uid and gid on this host.
fn user_ids(user: &str) -> Result<(u32, u32)> {
    let id = |flag: &str| -> Result<u32> {
        util::output(Command::new("id").arg(flag).arg(user))?.trim().parse().with_context(|| format!("id {flag} {user}"))
    };
    Ok((id("-u")?, id("-g")?))
}

/// Bring the master chroot up to date (picks up newly published packages).
pub fn update_chroot(cfg: &Config, ch: &Chroot) -> Result<()> {
    let _alone = MASTER.write().unwrap_or_else(|e| e.into_inner());
    prepare(cfg, ch)?;
    // A new library (icu) can't replace the old one while packages here
    // need that one exactly: keep it aside.
    if util::output(native(cfg, &ch.root()).args(["update", "-y"])).is_err() {
        update_keeping_old_libs(cfg, ch).context("updating the build chroot failed")?;
    }
    let have = installed(cfg, &ch.root());
    let missing: Vec<String> = cfg.chroot_tools().into_iter().chain([cfg.chroot_base.clone()]).filter(|n| !have.contains(n)).collect();
    if !missing.is_empty() {
        util::output(native(cfg, &ch.root()).args(["install", "-y", "--needed"]).args(missing)).context("installing chroot_with failed")?;
    }
    finish_root(cfg, ch)
}

/// Where a staging chroot keeps the old libraries an update removed.
const OLD_LIBS: &str = "buildbot-old-libs";

/// Update a staging chroot. A new library version can't go in while the
/// chroot holds packages that require the old one exactly (libxml2 needing
/// libicuuc.so=78), yet those are what staging is about to rebuild: then skip
/// version checks, and put back the old shared libraries the update removed,
/// so what still links them (bsdtar, say) keeps working until rebuilt.
/// They go in a folder of their own the loader searches, not /usr/lib: a
/// build that installs the old package again (a tool still needing icu 78)
/// must not find its files already there. Staging chroots are thrown
/// away afterwards.
pub fn update_staging_chroot(cfg: &Config, ch: &Chroot) -> Result<()> {
    prepare(cfg, ch)?;
    let root = ch.root();
    if util::output(native(cfg, &root).args(["update", "-y"])).is_ok() {
        return Ok(());
    }
    update_keeping_old_libs(cfg, ch)
}

/// `native update` without version checks, putting back the old shared
/// libraries it removed (see update_staging_chroot).
fn update_keeping_old_libs(cfg: &Config, ch: &Chroot) -> Result<()> {
    let root = ch.root();
    println!("    the new version breaks exact dependencies of packages in the chroot; updating without version checks, keeping the old libraries");
    let saved = ch.dir.join("old-libs");
    util::remove_dir(&saved)?;
    std::fs::create_dir_all(&saved)?;
    // Every shared library as it is now, hard-linked (no copying): the ones
    // the update removes are put back below. (native can't list what it
    // would upgrade here: that plan breaks dependencies.)
    let mut kept = vec![];
    for e in std::fs::read_dir(root.join("usr/lib"))?.filter_map(|e| e.ok()) {
        let name = e.file_name().to_string_lossy().to_string();
        if name.contains(".so.") && e.file_type().is_ok_and(|t| t.is_file()) && std::fs::hard_link(e.path(), saved.join(&name)).is_ok() {
            kept.push(name);
        }
    }
    // Links to them (libicuuc.so.78 -> libicuuc.so.78.3), so the loader finds the soname.
    for e in std::fs::read_dir(root.join("usr/lib"))?.filter_map(|e| e.ok()) {
        let name = e.file_name().to_string_lossy().to_string();
        if name.contains(".so.") && e.file_type().is_ok_and(|t| t.is_symlink())
            && let Ok(t) = std::fs::read_link(e.path())
            && kept.iter().any(|k| Path::new(k) == t)
        {
            let _ = std::os::unix::fs::symlink(&t, saved.join(&name));
            kept.push(name);
        }
    }
    let r = util::output(native(cfg, &root).args(["update", "-y", "--nodeps"])).map(|_| ()).context("updating the staging chroot failed");
    // Only what the update removed: a name still in /usr/lib would be
    // shadowed, since the loader searches this folder first.
    let old = root.join("usr/lib").join(OLD_LIBS);
    std::fs::create_dir_all(&old)?;
    for name in kept {
        let at = root.join("usr/lib").join(&name);
        if std::fs::symlink_metadata(&at).is_err() {
            let from = saved.join(&name);
            if let Ok(t) = std::fs::read_link(&from) {
                let _ = std::fs::remove_file(old.join(&name));
                std::os::unix::fs::symlink(t, old.join(&name))?;
            } else {
                std::fs::copy(&from, old.join(&name))?;
            }
        }
    }
    std::fs::create_dir_all(root.join("etc/ld.so.conf.d"))?;
    std::fs::write(root.join(format!("etc/ld.so.conf.d/{OLD_LIBS}.conf")), format!("/usr/lib/{OLD_LIBS}\n"))?;
    util::output(Command::new("chroot").arg(&root).arg("ldconfig"))?;
    util::remove_dir(&saved)?;
    r
}

/// A fresh copy of the master chroot for one build (a reflink copy where
/// the filesystem has them), with this host's resolver.
fn fresh_copy(ch: &Chroot) -> Result<PathBuf> {
    let copy = ch.copy();
    util::remove_dir(&copy)?;
    {
        let _shared = MASTER.read().unwrap_or_else(|e| e.into_inner());
        util::run(Command::new("cp").args(["-a", "--reflink=auto"]).arg(ch.root()).arg(&copy))?;
    }
    let resolv = copy.join("etc/resolv.conf");
    let _ = std::fs::remove_file(&resolv);
    if let Ok(text) = std::fs::read("/etc/resolv.conf") {
        std::fs::write(&resolv, text)?;
    }
    Ok(copy)
}

/// A command run inside the chroot at `root` as the build user, under
/// bubblewrap: the root as /, the given directories bound in, its own /tmp,
/// the host's network. bwrap runs as root without a user namespace and the
/// chroot's setpriv drops to the build user: user ids stay real, so a test
/// that may not switch to nobody gets "permission denied", as it expects,
/// not the "invalid argument" of an id the namespace doesn't map.
pub fn in_chroot(cfg: &Config, root: &Path, binds: &[(&Path, &str)], cwd: &str, args: &[&str]) -> Result<Command> {
    confined(cfg, root, binds, cwd, args, true)
}

/// in_chroot, or with `drop` off the same as root: for a command that drops
/// to the build user itself.
fn confined(cfg: &Config, root: &Path, binds: &[(&Path, &str)], cwd: &str, args: &[&str], drop: bool) -> Result<Command> {
    let (uid, gid) = user_ids(&cfg.build_user)?;
    let mut c = Command::new("bwrap");
    c.args(["--unshare-ipc", "--unshare-pid", "--unshare-uts", "--hostname", "buildbot", "--die-with-parent"]);
    c.arg("--bind").arg(root).arg("/");
    // /sys read-only: hwloc (under ccache's libblake3) and test suites read the CPU topology.
    c.args(["--ro-bind", "/sys", "/sys"]);
    c.args(["--dev", "/dev", "--proc", "/proc", "--perms", "1777", "--tmpfs", "/tmp", "--perms", "1777", "--tmpfs", "/dev/shm", "--tmpfs", "/run"]);
    for (host, inside) in binds {
        c.arg("--bind").arg(host).arg(inside);
    }
    c.args(["--chdir", cwd, "--"]);
    if drop {
        c.arg("setpriv").arg(format!("--reuid={uid}")).arg(format!("--regid={gid}")).args(["--clear-groups", "--inh-caps=-all", "--bounding-set=-all", "--no-new-privs", "--"]);
    }
    c.args(args);
    c.env_clear()
        .env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/bin:/usr/bin/site_perl:/usr/bin/vendor_perl:/usr/bin/core_perl")
        .env("HOME", IN_BUILD)
        .env("USER", &cfg.build_user)
        .env("LANG", "C.UTF-8")
        .env("TERM", "dumb");
    Ok(c)
}

/// How many compiler jobs a build runs at once on the build host.
fn local_jobs(cfg: &Config, pkg: &Pkg) -> usize {
    let cpus = || std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    match pkg.settings.jobs {
        Some(j) => j as usize,
        None if cfg.makeflags.is_empty() => cpus(),
        None => cfg.makeflags.split_whitespace().find_map(|w| w.strip_prefix("-j")?.parse().ok()).unwrap_or(1),
    }
    .max(1)
}

/// The MAKEFLAGS of a build whose package sets no `jobs`, with `jobs` jobs.
fn makeflags_with(cfg: &Config, jobs: usize) -> String {
    if cfg.makeflags.is_empty() {
        let load = if cfg.max_load > 0.0 { format!(" -l{}", cfg.max_load) } else { String::new() };
        return format!("-j{jobs}{load}");
    }
    let own = |w: &&str| !w.strip_prefix("-j").is_some_and(|n| n.parse::<usize>().is_ok());
    let rest: Vec<&str> = cfg.makeflags.split_whitespace().filter(own).collect();
    format!("-j{jobs} {}", rest.join(" ")).trim_end().to_string()
}

/// The build settings for one package, written into the master chroot just
/// before it is copied for the build. `no_lto` forces LTO off (the automatic
/// retry after an LTO link failure), `no_rust_cpu` drops the Rust target-cpu
/// a host that can't run target code would otherwise get (the retry after a
/// Always built with stock flags. buildbot's tuned glibc 2.44 passed its test
/// suite but made Firefox and Thunderbird abort at start ("free(): invalid
/// size"). Built once per tuning on top of the stock flags, only
/// -fno-semantic-interposition did it (-O3, x86-64-v3 and dropping frame
/// pointers were fine): glibc relies on its symbols staying interposable,
/// and Firefox replaces malloc.
const ALWAYS_STOCK: [&str; 2] = ["glibc", "lib32-glibc"];

/// Whether `pkg`'s check() runs: only where the build host can run what it
/// builds. Elsewhere its checkdepends aren't needed either.
pub fn runs_checks(cfg: &Config, pkg: &Pkg) -> bool {
    if pkg.first || pkg.settings.tests == Some(false) {
        return false;
    }
    cfg.host_can_run_target || cfg.is_host_tool(&pkg.base) || pkg.host || pkg.settings.stock_flags || ALWAYS_STOCK.contains(&pkg.base.as_str())
}

/// The -march the clients' build of a package gets; None with stock flags.
pub fn client_march(cfg: &Config, pkg: &Pkg) -> Option<String> {
    if pkg.settings.stock_flags || ALWAYS_STOCK.contains(&pkg.base.as_str()) {
        return None;
    }
    Some(pkg.settings.march.clone().unwrap_or_else(|| if cfg.is_host_tool(&pkg.base) { cfg.shared_march().to_string() } else { cfg.march.clone() }))
}

/// Whether the clients' build of a package runs on the build host as it is:
/// then the host repo takes the same files instead of a build of its own.
pub fn runs_on_host(cfg: &Config, pkg: &Pkg) -> bool {
    // With host_system the host gets its own -march build of host tools
    // too, unless the clients' one already is that.
    let tool_reused = cfg.is_host_tool(&pkg.base) && (!cfg.uses_host_system() || cfg.shared_march() == cfg.host_march);
    cfg.host_can_run_target
        || tool_reused
        || pkg.settings.stock_flags
        || ALWAYS_STOCK.contains(&pkg.base.as_str())
        || pkg.settings.march.as_deref().is_some_and(|m| m == cfg.host_march || m == cfg.shared_march() || ["generic", "x86-64", "x86-64-v2"].contains(&m))
}

/// build-time Rust program crashed with it).
fn flags_for(cfg: &Config, pkg: &Pkg, no_lto: bool, no_rust_cpu: bool) -> String {
    let o = &pkg.settings;
    let load = if cfg.max_load > 0.0 { format!(" -l{}", cfg.max_load) } else { String::new() };
    let jobs = match o.jobs {
        Some(j) => format!("-j{j}{load}"),
        None if cfg.makeflags.is_empty() => {
            format!("-j{}{load}", std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4))
        }
        None => cfg.makeflags.clone(),
    };
    let mut s = format!("{FLAGS_MARK}\nMAKEFLAGS=\"{jobs}\"\nPACKAGER=\"buildbot <buildbot@localhost>\"\n");
    let lto_off_listed = cfg.lto_off.iter().any(|g| util::glob_match(g, &pkg.base)) && o.lto != Some(true);
    if no_lto || o.lto == Some(false) || lto_off_listed {
        s += "OPTIONS+=(!lto)\n";
    }
    // No -debug packages unless asked for: faster packaging, half the repo size.
    s += if cfg.debug_packages { "OPTIONS+=(debug)\n" } else { "OPTIONS+=(!debug)\n" };
    if !o.strip_units.is_empty() {
        s += &format!("PURGE_TARGETS+=({})\n", o.strip_units.join(" "));
    }
    // Host tools get a -march the build host can run, and keep their tests.
    let host_tool = cfg.is_host_tool(&pkg.base) || pkg.host;
    let stock = o.stock_flags || ALWAYS_STOCK.contains(&pkg.base.as_str());
    if !runs_checks(cfg, pkg) {
        // The host can't run target code: skip test suites.
        s += "BUILDENV=(\"${BUILDENV[@]/#check/!check}\")\n";
    }
    // Build files with a profile-guided build look at NATIVE_PGO.
    s += &format!("export NATIVE_PGO={}\n", u8::from(o.pgo.unwrap_or(cfg.pgo)));
    // Stock flags: the generic base ones, for packages that misbehave when tuned.
    if stock {
        return s;
    }

    let march = if pkg.host { cfg.host_march.clone() } else { o.march.clone().unwrap_or_else(|| if host_tool { cfg.shared_march().to_string() } else { cfg.march.clone() }) };
    let generic = march == "generic" || march == "x86-64";
    // x86-64-v2/v3/v4 are ISA levels, valid for -march but not -mtune.
    let mtune = if march.starts_with("x86-64") { "generic" } else { march.as_str() };
    let level = o.opt_level.as_deref().unwrap_or(&cfg.opt_level);
    if !generic {
        // C, C++ and Fortran: swap the generic target for ours.
        for var in ["CFLAGS", "CXXFLAGS", "FFLAGS", "FCFLAGS"] {
            s += &format!("{var}=\"${{{var}/-march=x86-64 -mtune=generic/-march={march} -mtune={mtune}}}\"\n");
        }
        // Kernels ignore CFLAGS.
        s += &format!("export KCFLAGS=\" -march={march}\" KCPPFLAGS=\" -march={march}\"\n");
        // Their Rust code too: a config with CONFIG_X86_NATIVE_CPU otherwise
        // gives it -Ctarget-cpu=native, the build host's CPU.
        let kernel_rust_cpu = if host_tool || o.march.is_some() { march.as_str() } else { cfg.rust_cpu() };
        s += &format!("export KRUSTFLAGS=\" -Ctarget-cpu={kernel_rust_cpu}\"\n");
        // Go ignores CFLAGS too; it must be exported or the build doesn't get it.
        if !cfg.goamd64.is_empty() {
            let level = if host_tool { "v3".to_string() } else { cfg.goamd64.clone() };
            s += &format!("export GOAMD64={level}\n");
        }
    }
    // With LTO, GCC drops function alignment: put it back.
    s += "LTOFLAGS=\"$LTOFLAGS -falign-functions=32\"\n";
    for e in [&cfg.extra_cflags, &o.extra_flags].into_iter().filter(|e| !e.is_empty()) {
        s += &format!("CFLAGS=\"$CFLAGS {e}\"\nCXXFLAGS=\"$CXXFLAGS {e}\"\n");
    }
    if !cfg.frame_pointers {
        // The base flags keep frame pointers for profiling (~1-2% slower).
        for var in ["CFLAGS", "CXXFLAGS", "FFLAGS", "FCFLAGS"] {
            s += &format!("{var}=\"${{{var}/ -fno-omit-frame-pointer -mno-omit-leaf-frame-pointer/}}\"\n");
        }
        s += "RUSTFLAGS=\"${RUSTFLAGS/-C force-frame-pointers=yes/}\"\n";
    }
    if !cfg.perf_cflags.is_empty() {
        s += &format!("CFLAGS=\"$CFLAGS {p}\"\nCXXFLAGS=\"$CXXFLAGS {p}\"\n", p = cfg.perf_cflags);
    }
    if level != "-O2" {
        for var in ["CFLAGS", "CXXFLAGS", "FFLAGS", "FCFLAGS"] {
            s += &format!("{var}=\"${{{var}/-O2/{level}}}\"\n");
        }
        if let Some(rust) = level.strip_prefix("-O").filter(|l| ["1", "3", "s"].contains(l)) {
            s += &format!("RUSTFLAGS=\"$RUSTFLAGS -C opt-level={rust}\"\n");
        }
    }
    if !generic {
        let rust_cpu = if host_tool || o.march.is_some() { march.as_str() } else { cfg.rust_cpu() };
        if runs_checks(cfg, pkg) {
            s += &format!("RUSTFLAGS=\"$RUSTFLAGS -C target-cpu={rust_cpu}\"\n");
        } else if o.local_changes.iter().any(|c| c == "rust-target") {
            // Only packages fixed with `buildbot rust-fix` cope with an explicit
            // cargo target; build scripts and proc macros then stay generic
            // and can run on this host.
            s += &format!(
                "export CARGO_BUILD_TARGET=\"${{CARCH:-$(uname -m)}}-unknown-linux-gnu\"\n\
                 RUSTFLAGS=\"$RUSTFLAGS -C target-cpu={rust_cpu}\"\n"
            );
        } else if rust_cpu_allowed(o, no_rust_cpu) {
            // Without an explicit target, cargo gives RUSTFLAGS to build
            // scripts and proc macros too, and those run on this host.
            // target-applies-to-host=false keeps them generic (shared deps are
            // built twice). It's unstable: unlocked for cargo only, so rustc
            // doesn't see a nightly channel. If a cargo stops honouring this,
            // they crash, and the build is retried without target-cpu.
            s += &format!(
                "export __CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS=nightly\n\
                 export CARGO_UNSTABLE_TARGET_APPLIES_TO_HOST=true CARGO_UNSTABLE_HOST_CONFIG=true\n\
                 export CARGO_TARGET_APPLIES_TO_HOST=false\n\
                 RUSTFLAGS=\"$RUSTFLAGS -C target-cpu={rust_cpu}\"\n"
            );
        }
    }
    s
}

fn rust_cpu_allowed(o: &crate::settings::Settings, no_rust_cpu: bool) -> bool {
    !no_rust_cpu && o.rust_cpu != Some(false)
}

/// Log text that means a program run during the build died on an instruction
/// this host lacks: a build script, or rustc running a proc macro.
pub fn is_illegal_instruction(text: &str) -> bool {
    // The last three: Qt's own CPU check, a child's exit status as Python
    // reports signal 4, and as ninja reports it (128 + 4).
    ["SIGILL", "Illegal instruction", "illegal instruction", "Incompatible processor", "exit code -4", "[code=132]"]
        .iter()
        .any(|s| text.contains(s))
}

/// Whether a build that crashed on this host's CPU can be tried again with
/// `host_march`: only a package that got the target's -march by default.
fn can_use_host_march(cfg: &Config, pkg: &Pkg) -> bool {
    !cfg.host_can_run_target
        && !cfg.shared_march().is_empty()
        && cfg.shared_march() != cfg.march
        && pkg.settings.march.is_none()
        && !pkg.settings.stock_flags
        && !cfg.is_host_tool(&pkg.base)
        && !pkg.host
        && !ALWAYS_STOCK.contains(&pkg.base.as_str())
}

/// Whether the build involves cargo at all (a crash can then be a build
/// script's or proc macro's, which dropping Rust's target-cpu cures).
fn builds_rust(pkg: &Pkg) -> bool {
    pkg.info.deps.iter().any(|d| {
        let name = d.split(['<', '>', '=']).next().unwrap_or(d);
        matches!(name, "rust" | "cargo" | "rustup" | "rust-nightly" | "cargo-nightly")
    })
}

/// Beside a build's packages: the flags buildbot's base ones and
/// its tuning over them come to.
const FLAGS_FILE: &str = ".buildbot-flags";

const FLAGS_SCRIPT: &str = r#"source /etc/buildbot-flags
printf 'CFLAGS=%s\n' "$CFLAGS"
printf 'CXXFLAGS=%s\n' "$CXXFLAGS"
printf 'LDFLAGS=%s\n' "$LDFLAGS"
printf 'LTOFLAGS=%s\n' "$LTOFLAGS"
printf 'RUSTFLAGS=%s\n' "$RUSTFLAGS"
printf 'GOAMD64=%s\n' "$GOAMD64"
printf 'OPTIONS=%s\n' "${OPTIONS[*]}"
printf 'BUILDENV=%s\n' "${BUILDENV[*]}"
"#;

fn record_flags(cfg: &Config, copy: &Path, out: &Path) {
    let Ok(mut c) = in_chroot(cfg, copy, &[], "/", &["bash", "-c", FLAGS_SCRIPT]) else { return };
    if let Some(text) = util::try_output(c.stdin(Stdio::null())) {
        let _ = std::fs::write(out.join(FLAGS_FILE), text);
    }
}

/// What a build's flags come to: those, with the build file's own
/// options (`!lto`) applied, as clients are shown them.
fn parse_flags(text: &str, dir: &Path) -> BTreeMap<String, String> {
    let mut m: BTreeMap<String, String> = text.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.trim().to_string())).collect();
    let pkgbuild_opts: Vec<String> = std::fs::read_to_string(dir.join(".SRCINFO"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().strip_prefix("options = ").map(String::from))
        .collect();
    let opts = m.remove("OPTIONS").unwrap_or_default();
    let has = |o: &str| {
        let mut on = None;
        for w in opts.split_whitespace().map(String::from).chain(pkgbuild_opts.iter().cloned()) {
            if w == o {
                on = Some(true);
            } else if w == format!("!{o}") {
                on = Some(false);
            }
        }
        on.unwrap_or(false)
    };
    let lto = has("lto");
    if !lto {
        m.remove("LTOFLAGS");
    }
    m.insert("lto".into(), if lto { "on" } else { "off" }.into());
    let env = m.remove("BUILDENV").unwrap_or_default();
    m.insert("tests".into(), if env.split_whitespace().any(|w| w == "!check") { "off" } else { "on" }.into());
    m.retain(|_, v| !v.is_empty());
    m
}

/// Where package-build and its settings are inside a build's chroot.
const IN_BUILDER: &str = "/usr/lib/buildbot/package-build";
const IN_BUILDER_CONF: &str = "/etc/package-build.toml";

/// What the build's flag settings come to, one `name=value` per NUL:
/// the variables package-build's settings are made of, then every exported one.
const SETTINGS_SCRIPT: &str = r#"before=$(compgen -e) path=$PATH
source /etc/buildbot-flags
for k in CFLAGS CXXFLAGS LDFLAGS LTOFLAGS DEBUG_CFLAGS RUSTFLAGS DEBUG_RUSTFLAGS MAKEFLAGS PACKAGER STRIP_BINARIES STRIP_SHARED STRIP_STATIC FFLAGS FCFLAGS; do
    printf '%s=%s\0' "$k" "${!k}"
done
printf 'OPTIONS=%s\0' "${OPTIONS[*]}"
printf 'BUILDENV=%s\0' "${BUILDENV[*]}"
printf 'MAN_DIRS=%s\0' "${MAN_DIRS[*]}"
printf 'DOC_DIRS=%s\0' "${DOC_DIRS[*]}"
printf 'PURGE_TARGETS=%s\0' "${PURGE_TARGETS[*]}"
for k in $(compgen -e); do
    [[ $'\n'$before$'\n' == *$'\n'$k$'\n'* ]] || printf 'export:%s=%s\0' "$k" "${!k}"
done
[[ $PATH == "$path" ]] || printf 'export:PATH=%s\0' "$PATH"
"#;

/// package-build's settings from what SETTINGS_SCRIPT printed, and whether
/// check() runs.
fn builder_settings(cfg: &Config, dump: &str) -> (String, bool) {
    let get = |name: &str| dump.split('\0').find_map(|l| l.strip_prefix(name).and_then(|r| r.strip_prefix('='))).unwrap_or("").to_string();
    let words = |name: &str| -> toml::Value { toml::Value::Array(get(name).split_whitespace().map(|w| toml::Value::String(w.to_string())).collect()) };
    let mut build = toml::Table::new();
    for (key, name) in [
        ("cflags", "CFLAGS"),
        ("cxxflags", "CXXFLAGS"),
        ("ldflags", "LDFLAGS"),
        ("ltoflags", "LTOFLAGS"),
        ("debug_cflags", "DEBUG_CFLAGS"),
        ("rustflags", "RUSTFLAGS"),
        ("debug_rustflags", "DEBUG_RUSTFLAGS"),
        ("makeflags", "MAKEFLAGS"),
        ("packager", "PACKAGER"),
        ("strip_binaries", "STRIP_BINARIES"),
        ("strip_shared", "STRIP_SHARED"),
        ("strip_static", "STRIP_STATIC"),
    ] {
        build.insert(key.into(), toml::Value::String(get(name)));
    }
    let buildenv = get("BUILDENV");
    let said = |word: &str| buildenv.split_whitespace().filter_map(|w| if w == word { Some(true) } else if w.strip_prefix('!') == Some(word) { Some(false) } else { None }).last();
    let mut options = get("OPTIONS").split_whitespace().map(|w| toml::Value::String(w.to_string())).collect::<Vec<_>>();
    if said("ccache") == Some(true) {
        options.push(toml::Value::String("ccache".into()));
    }
    build.insert("options".into(), toml::Value::Array(options));
    build.insert("man_dirs".into(), words("MAN_DIRS"));
    build.insert("doc_dirs".into(), words("DOC_DIRS"));
    build.insert("purge".into(), words("PURGE_TARGETS"));
    if let Some(inits) = &cfg.service_inits {
        build.insert("service_inits".into(), toml::Value::Array(inits.iter().cloned().map(toml::Value::String).collect()));
    }
    build.insert("debug_packages".into(), toml::Value::Boolean(cfg.debug_packages));
    if let Some(on) = cfg.bus_names {
        build.insert("bus_names".into(), toml::Value::Boolean(on));
    }
    let mut env = toml::Table::new();
    for name in ["FFLAGS", "FCFLAGS"] {
        if !get(name).is_empty() {
            env.insert(name.into(), toml::Value::String(get(name)));
        }
    }
    for (k, v) in dump.split('\0').filter_map(|l| l.strip_prefix("export:")).filter_map(|l| l.split_once('=')) {
        env.insert(k.into(), toml::Value::String(v.into()));
    }
    build.insert("env".into(), toml::Value::Table(env));
    let mut all = toml::Table::new();
    all.insert("build".into(), toml::Value::Table(build));
    (all.to_string(), said("check") != Some(false))
}

/// The two halves of a package-build build, run as root inside the chroot:
/// everything up to check() as the build user ($1:$2), then the package
/// functions and the packing as root over the id range starting at $3,
/// where the build user's files are root's.
const BUILDER_SCRIPT: &str = r#"set -e
uid=$1 gid=$2 ids=$3 check=$4 first=$5
common=(/build --work /build --out /pkgdest --config /etc/package-build.toml --no-sandbox)
setpriv --reuid=$uid --regid=$gid --clear-groups --inh-caps=-all --bounding-set=-all --no-new-privs -- \
    /usr/lib/buildbot/package-build build "${common[@]}" --sources /srcdest --only build $check $first
unshare --user --map-users=0:$uid:1 --map-users=1:$ids:65535 --map-groups=0:$gid:1 --map-groups=1:$ids:65535 --setuid 0 --setgid 0 -- \
    setpriv --no-new-privs -- /usr/lib/buildbot/package-build build "${common[@]}" --only package --as-root $first
"#;

fn write_flags(cfg: &Config, root: &Path, pkg: &Pkg, no_lto: bool, no_rust_cpu: bool, speed: Speed, slot: usize, helpers: &[Helper]) -> Result<()> {
    let dir = root.join("etc");
    std::fs::create_dir_all(&dir)?;
    // The base flags first: the tuning works on those.
    std::fs::write(dir.join("buildbot-flags"), cfg.base_flags.script() + &flags_for(cfg, pkg, no_lto, no_rust_cpu) + &speed_conf(cfg, pkg, speed, slot, helpers))?;
    Ok(())
}

/// What makes one attempt build faster without changing what it builds
/// (mold aside, which links the same code differently).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Speed {
    /// Work in RAM (`tmpfs_builds`).
    pub ram: bool,
    /// ccache, and sccache for Rust (`compiler_cache`).
    pub cache: bool,
    /// Link with mold (`mold`).
    pub mold: bool,
    /// Share C and C++ compiles with other machines (`distcc_hosts`).
    pub helpers: bool,
}

impl Speed {
    pub fn of(cfg: &Config, pkg: &Pkg) -> Speed {
        let o = &pkg.settings;
        let stock = o.stock_flags || ALWAYS_STOCK.contains(&pkg.base.as_str());
        Speed {
            ram: !cfg.tmpfs_builds.is_empty() && o.tmpfs != Some(false),
            cache: cfg.compiler_cache && o.cache != Some(false),
            mold: cfg.mold && o.mold != Some(false) && !stock,
            helpers: !cfg.distcc_hosts.is_empty() && o.distcc != Some(false),
        }
    }
}

/// Flag lines for `speed`. A build file's own options=(!ccache) still wins.
/// Builds share the host's network, so each chroot slot's sccache server
/// gets a port of its own: a build must never reach another's. `helpers`
/// are the compile helpers that passed this build's check (usable_helpers).
fn speed_conf(cfg: &Config, pkg: &Pkg, speed: Speed, slot: usize, helpers: &[Helper]) -> String {
    let mut s = String::new();
    let rust = builds_rust(pkg);
    if speed.cache {
        s += &format!(
            "BUILDENV+=(ccache)\nexport CCACHE_DIR={IN_CACHE}/ccache CCACHE_MAXSIZE={size} CCACHE_BASEDIR={IN_BUILD} CCACHE_NOHASHDIR=1\n",
            size = cfg.compiler_cache_size
        );
        // Meson uses sccache for C too when it finds it: every build gets its slot's port.
        s += &format!(
            "export SCCACHE_DIR={IN_CACHE}/sccache SCCACHE_CACHE_SIZE={size} SCCACHE_SERVER_PORT={port}\n",
            size = cfg.compiler_cache_size,
            port = SCCACHE_PORT + slot
        );
        if rust {
            s += "export RUSTC_WRAPPER=/usr/bin/sccache\n";
        }
    }
    if speed.helpers && !helpers.is_empty() {
        let local = local_jobs(cfg, pkg);
        let hosts: Vec<String> = helpers.iter().map(Helper::spec).collect();
        // No DISTCC_FALLBACK: distcc compiles here when a helper can't be
        // reached, so one that dies never fails a build.
        s += &format!("export DISTCC_HOSTS=\"localhost/{local} {}\" DISTCC_DIR={IN_BUILD}/{DISTCC_DIR}\n", hosts.join(" "));
        // With the cache, ccache hands distcc what it doesn't have; without, distcc's compiler links come first.
        s += if speed.cache { "export CCACHE_PREFIX=distcc\n" } else { "export PATH=\"/usr/lib/distcc/bin:$PATH\"\n" };
        // A package's own `jobs` stands: it is there for a build short of memory.
        if pkg.settings.jobs.is_none() {
            let slots: usize = helpers.iter().map(|h| h.slots as usize).sum();
            s += &format!("MAKEFLAGS=\"{}\"\n", makeflags_with(cfg, local + slots));
        }
    }
    if speed.mold {
        // mold warns when a version script names a symbol the link doesn't
        // define; meson's test for version scripts (an empty program, with
        // warnings fatal) then says "unsupported" and the library is built
        // with no symbol versions at all.
        s += "LDFLAGS=\"$LDFLAGS -fuse-ld=mold -Wl,--undefined-version\"\n";
        if rust {
            s += "RUSTFLAGS=\"$RUSTFLAGS -C link-arg=-fuse-ld=mold\"\n";
        }
    }
    s
}

/// distcc's own files (locks, its list of helpers that failed), in the
/// build's directory.
const DISTCC_DIR: &str = ".distcc";

/// Prints each compile helper ($@, as DISTCC_HOSTS names them) that
/// compiles an empty file with our compiler's version: the `.comment`
/// section of an object names the compiler that wrote it. The others get a
/// line on stderr. A helper has 10 seconds.
const HELPER_CHECK: &str = r#"command -v distcc >/dev/null || { echo "compile helpers: left out, the build chroot has no distcc" >&2; exit 0; }
cd "$(mktemp -d)" || exit 0
export DISTCC_DIR=$PWD DISTCC_FALLBACK=0
: > empty.c
compiler() { readelf -p .comment "$1" 2>/dev/null | sed -n 's/^ *\[ *[0-9a-f]*\]  //p' | paste -sd' '; }
gcc -c empty.c -o ours.o || { echo "compile helpers: left out, gcc compiled nothing here" >&2; exit 0; }
ours=$(compiler ours.o)
for helper; do
    name=${helper%%[:/]*}
    rm -f theirs.o
    if ! DISTCC_HOSTS=$helper timeout 10 distcc gcc -c empty.c -o theirs.o 2>/dev/null; then
        echo "compile helper $name: left out, a test compile on it failed (is it up, with distccd allowing this machine?)" >&2
    elif theirs=$(compiler theirs.o); [[ $theirs != "$ours" ]]; then
        echo "compile helper $name: left out, its compiler is \"$theirs\", ours is \"$ours\"" >&2
    else
        echo "$helper"
    fi
done
"#;

/// The compile helpers this build can use: those that answer and run our
/// compiler's version, asked from inside the build's chroot. Why one is
/// left out goes into the build log.
fn usable_helpers(cfg: &Config, copy: &Path, log: &std::fs::File) -> Vec<Helper> {
    let helpers = cfg.helpers();
    let specs: Vec<String> = helpers.iter().map(Helper::spec).collect();
    let mut args = vec!["bash", "-c", HELPER_CHECK, "check"];
    args.extend(specs.iter().map(String::as_str));
    let passed = (|| {
        let out = in_chroot(cfg, copy, &[], "/", &args).ok()?.stdin(Stdio::null()).stderr(log.try_clone().ok()?).output().ok()?;
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    })()
    .unwrap_or_default();
    helpers.into_iter().filter(|h| passed.lines().any(|l| l == h.spec())).collect()
}

/// The work directory in RAM: a tmpfs of `tmpfs_builds` mounted on it, when
/// the machine has that free besides RAM_RESERVE. It grows as the build
/// needs (grow_ram).
fn mount_ram(cfg: &Config, work: &Path) -> Result<bool> {
    let want = util::parse_size(&cfg.tmpfs_builds).with_context(|| format!("tmpfs_builds = {:?} isn't a size", cfg.tmpfs_builds))?;
    if util::mem_available() < want + RAM_RESERVE {
        return Ok(false);
    }
    std::fs::create_dir_all(work)?;
    util::run(Command::new("mount").args(["-t", "tmpfs", "-o"]).arg(format!("size={want},mode=0755,nodev,nosuid")).arg("buildbot-build").arg(work))?;
    Ok(true)
}

/// RAM kept free for everything else (k3s, the compilers) when a build's
/// tmpfs grows.
const RAM_RESERVE: u64 = 8 << 30;

/// Grow a build's tmpfs by 4G when it's more than three quarters full and
/// the machine still has that plus RAM_RESERVE free: it only falls back to
/// disk when memory really runs out. A tmpfs holds only what's written.
fn grow_ram(work: &Path) {
    let Ok(out) = Command::new("stat").args(["-f", "-c", "%b %a %S"]).arg(work).output() else { return };
    let v: Vec<u64> = String::from_utf8_lossy(&out.stdout).split_whitespace().filter_map(|x| x.parse().ok()).collect();
    let [blocks, avail, bsize] = v[..] else { return };
    let (size, free) = (blocks * bsize, avail * bsize);
    let step = 4u64 << 30;
    if free * 4 < size && util::mem_available() > step + RAM_RESERVE {
        let _ = Command::new("mount").args(["-o", &format!("remount,size={}", size + step)]).arg(work).status();
    }
}

/// Unmount a work directory's tmpfs, if it has one.
fn unmount_ram(work: &Path) {
    if util::is_mountpoint(work) {
        let _ = Command::new("umount").arg("-l").arg(work).status();
    }
}

/// Leaves the work directory's tmpfs however the build ends.
struct RamGuard<'a>(&'a Path);

impl Drop for RamGuard<'_> {
    fn drop(&mut self) {
        unmount_ram(self.0);
    }
}

/// Unmount every build tmpfs a killed buildbot left behind.
pub fn release_ram(cfg: &Config) {
    let work = cfg.work();
    for line in std::fs::read_to_string("/proc/self/mounts").unwrap_or_default().lines() {
        let mut w = line.split_whitespace();
        if let (Some("buildbot-build"), Some(at)) = (w.next(), w.next())
            && Path::new(at).starts_with(&work)
        {
            let _ = Command::new("umount").arg("-l").arg(at).status();
        }
    }
}

/// Whether a built package tree holds no machine code: no ELF file, static
/// archive, PE or kernel image, and nothing compressed (a .ko.zst) outside
/// the manuals and docs.
fn no_machine_code(dir: &Path) -> bool {
    use std::io::Read;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { return false };
        for e in rd.filter_map(|e| e.ok()) {
            let p = e.path();
            let Ok(ft) = e.file_type() else { return false };
            if ft.is_dir() {
                stack.push(p);
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let mut head = [0u8; 0x206];
            let n = std::fs::File::open(&p).and_then(|mut f| f.read(&mut head)).unwrap_or(0);
            let h = &head[..n];
            let docs = ["usr/share/man/", "usr/share/info/", "usr/share/doc/"].iter().any(|m| p.to_string_lossy().contains(m));
            let compressed = h.starts_with(&[0x1f, 0x8b]) || h.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) || h.starts_with(&[0xfd, b'7', b'z', b'X', b'Z']) || h.starts_with(b"BZh");
            if h.starts_with(b"\x7fELF") || h.starts_with(b"!<arch>") || h.starts_with(b"MZ") || h.get(0x202..0x206) == Some(b"HdrS") || (compressed && !docs) {
                return false;
            }
        }
    }
    true
}

/// Whether gpg runs in a chroot copy.
fn chroot_gpg_runs(cfg: &Config, copy: &Path) -> bool {
    in_chroot(cfg, copy, &[], "/", &["gpg", "--version"]).map(|mut c| c.stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())).unwrap_or(false)
}

/// Check a package's source signatures with this host's package-build and
/// gpg, against the build user's keyring, in a fresh copy of its build file.
fn host_verify(cfg: &Config, pkg: &Pkg, work: &Path, log: &std::fs::File) -> Result<bool> {
    let dir = work.with_file_name(format!("verify-{}", pkg.base));
    util::remove_dir(&dir)?;
    util::copy_dir(&pkg.dir, &dir)?;
    util::chown(&cfg.build_user, &dir)?;
    let ok = util::as_user(&cfg.build_user, cfg.package_build.to_str().unwrap_or("package-build"))
        .arg("fetch")
        .arg("--sources")
        .arg(cfg.sources())
        .current_dir(&dir)
        .env("GNUPGHOME", cfg.build_gnupg())
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?)
        .status()
        .is_ok_and(|s| s.success());
    util::remove_dir(&dir)?;
    Ok(ok)
}

/// package-build's words for a signature it couldn't check at all (gpg gave
/// it nothing to go by), as opposed to one that is wrong.
fn is_signature_failure(text: &str) -> bool {
    text.lines().any(|l| l.ends_with(": no signature found") || l.ends_with(": the signature can't be checked") || l.contains("running gpg"))
}

fn is_ram_full(text: &str) -> bool {
    text.contains("No space left on device")
}

fn is_cache_failure(text: &str) -> bool {
    text.lines().any(|l| l.contains("ccache: error") || l.contains("sccache: error") || l.contains("sccache: encountered fatal error") || l.contains("Cannot find the ccache binary") || l.contains("is a symbolic link to ccache"))
}

fn is_mold_failure(text: &str) -> bool {
    text.lines().any(|l| {
        l.contains("mold: fatal") || l.contains("mold: error") || (l.contains("fuse-ld=mold") && ["invalid", "unrecognized", "unknown", "error"].iter().any(|w| l.contains(w)))
    })
}

/// Make sure the build user's keyring has the keys a build file's sources are
/// signed with: from its keys/pgp/ when they're there, otherwise from each keyserver.
fn import_pgp_keys(cfg: &Config, pkg: &Pkg) -> Vec<String> {
    let mut missing = vec![];
    let home = cfg.build_gnupg();
    let gpg = || {
        let mut c = util::as_user(&cfg.build_user, "gpg");
        c.arg("--homedir").arg(&home).args(["--batch", "--quiet"]).stdout(Stdio::null()).stderr(Stdio::null());
        c
    };
    for fpr in &pkg.info.validpgpkeys {
        if gpg().args(["--list-keys", fpr]).status().is_ok_and(|s| s.success()) {
            continue;
        }
        let file = pkg.dir.join("keys/pgp").join(format!("{fpr}.asc"));
        let ok = (file.exists() && gpg().arg("--import").arg(&file).status().is_ok_and(|s| s.success()))
            || cfg.keyservers.iter().any(|ks| {
                gpg().args(["--keyserver", ks, "--recv-keys", fpr]).status().is_ok_and(|s| s.success())
            });
        if !ok {
            missing.push(fpr.clone());
        }
    }
    missing
}

/// Fetch a build file's signing keys again from the keyservers. True if any
/// keyserver answered.
fn refresh_pgp_keys(cfg: &Config, pkg: &Pkg) -> bool {
    if pkg.info.validpgpkeys.is_empty() {
        return false;
    }
    let home = cfg.build_gnupg();
    cfg.keyservers.iter().any(|ks| {
        util::as_user(&cfg.build_user, "gpg")
            .arg("--homedir")
            .arg(&home)
            .args(["--batch", "--quiet", "--keyserver", ks, "--recv-keys"])
            .args(&pkg.info.validpgpkeys)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

pub struct Built {
    /// Package files (*.native.tar.zst) produced.
    pub files: Vec<PathBuf>,
    pub log: PathBuf,
    /// The test suite didn't run.
    pub untested: bool,
    /// Automatic fixes this build needed (kept in the tree's build file).
    pub autofixed: Vec<String>,
    /// The flags it was built with (see `effective_flags`).
    pub flags: BTreeMap<String, String>,
    /// No machine code in it: the same files serve every CPU.
    pub portable: bool,
}

pub struct Failed {
    pub reason: String,
    pub log: PathBuf,
    /// Network trouble, not the package's fault: retry later instead of
    /// recording a failure.
    pub transient: bool,
}

/// Log text that means "the network/mirror/upstream server had a bad moment".
pub fn is_transient(text: &str) -> bool {
    [
        "failed retrieving file",
        "error: could not rename",
        "Failure while downloading",
        "Could not resolve host",
        "Connection timed out",
        "Connection reset by peer",
        "The requested URL returned error: 5",
        "The requested URL returned error: 429",
        "Address already in use",
        "TLS connection was non-properly terminated",
        "early EOF",
        "RPC failed",
    ]
    .iter()
    .any(|p| text.contains(p))
}

/// Log text that means "the LTO link failed" (ALHP's two patterns, plus GCC's
/// LTO driver dying). Retrying without LTO usually works.
fn is_lto_failure(text: &str) -> bool {
    text.contains("lto-wrapper: fatal error")
        || text.contains("lto1: internal compiler error")
        || text.contains("lto1: fatal error")
        || (text.contains("and `-C lto` are incompatible"))
        || (text.contains("collect2: error: ld returned") && text.contains("-flto"))
}

/// Why a build stopped because its package is on its way out of the tree.
pub const DROPPED: &str = "stopped: the package was dropped while it built";
/// A build ended by `buildbot stop`, Ctrl+C, a closed ssh session or SIGTERM:
/// not a failure, so the package isn't marked failed.
pub const STOPPED: &str = "stopped: buildbot stop or an interrupt";

static INTERRUPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_interrupt(_: libc::c_int) {
    INTERRUPTED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// While a build runs, an interrupt stops it. The build has its own
/// process group, so without this Ctrl+C or a closed ssh session would end
/// buildbot and leave the build running with nobody to publish it.
struct Interrupts(Vec<(libc::c_int, libc::sighandler_t)>);

impl Interrupts {
    fn catch() -> Interrupts {
        INTERRUPTED.store(false, std::sync::atomic::Ordering::Relaxed);
        let mut old = vec![];
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: the handler only stores to an atomic.
            let prev = unsafe { libc::signal(sig, on_interrupt as *const () as libc::sighandler_t) };
            if prev == libc::SIG_IGN {
                // Ignored on purpose (nohup): keep it that way.
                unsafe { libc::signal(sig, libc::SIG_IGN) };
            } else {
                old.push((sig, prev));
            }
        }
        Interrupts(old)
    }
}

impl Drop for Interrupts {
    fn drop(&mut self) {
        for (sig, h) in &self.0 {
            // SAFETY: putting back what was there.
            unsafe { libc::signal(*sig, *h) };
        }
    }
}

/// `buildbot stop` asks the running build to stop by creating this file.
pub fn stop_file(cfg: &Config) -> PathBuf {
    cfg.data_dir.join("state/stop")
}

/// Did an interrupt stop the last build (rather than `buildbot stop`)?
pub fn interrupted() -> bool {
    INTERRUPTED.load(std::sync::atomic::Ordering::Relaxed)
}

fn stop_asked(cfg: &Config) -> bool {
    INTERRUPTED.load(std::sync::atomic::Ordering::Relaxed) || stop_file(cfg).exists()
}

/// TERM a process group, then KILL it if it's still there after `grace`.
fn kill_group(pgid: u32, grace: u64, mut gone: impl FnMut() -> bool) {
    let pg = format!("-{pgid}");
    let _ = Command::new("kill").args(["-TERM", "--", &pg]).status();
    for _ in 0..grace {
        if gone() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    let _ = Command::new("kill").args(["-KILL", "--", &pg]).status();
}

/// Builds no buildbot runs any more (one killed with SIGKILL): their bubblewrap
/// process groups in buildbot's chroots. Call with the lock held. Returns how
/// many were stopped.
pub fn kill_leftovers(cfg: &Config) -> usize {
    let dirs = [cfg.chroot(), cfg.staging().join("chroot")];
    let mut groups = BTreeSet::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().filter_map(|e| e.ok()) {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else { continue };
        let Ok(raw) = std::fs::read(e.path().join("cmdline")) else { continue };
        let args: Vec<String> = raw.split(|b| *b == 0).map(|a| String::from_utf8_lossy(a).to_string()).collect();
        let ours = args.iter().any(|a| dirs.iter().any(|d| Path::new(a).starts_with(d)));
        if ours && args.iter().take(6).any(|a| a.ends_with("bwrap")) {
            // SAFETY: plain syscall on a pid.
            let pgid = unsafe { libc::getpgid(pid) };
            if pgid > 0 {
                groups.insert(pgid as u32);
            }
        }
    }
    for pg in &groups {
        let pg = *pg;
        kill_group(pg, 15, || !Path::new(&format!("/proc/{pg}")).exists());
    }
    groups.len()
}

/// A build that's no longer running leaves no "building" line behind.
pub fn clear_building(cfg: &Config) {
    for e in std::fs::read_dir(cfg.data_dir.join("state")).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with("building") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Was the package being built dropped meanwhile: by a queued `buildbot drop`,
/// or because the last client that had it removed it (`since`: when the
/// client reports were last looked at)?
fn dropped_meanwhile(cfg: &Config, pkg: &Pkg, since: &mut u64) -> bool {
    let asked = crate::queue::drops(cfg);
    if asked.contains(&pkg.base) || pkg.info.pkgnames.iter().any(|n| asked.contains(n)) {
        return true;
    }
    if !crate::track::changed_since(cfg, *since) {
        return false;
    }
    *since = util::now();
    let (Ok(tree), Ok(state)) = (crate::tree::Tree::load(cfg), crate::state::State::load(cfg)) else { return false };
    crate::track::plan(cfg, &tree, &state).drop.contains(&pkg.base)
}

/// The dependencies a build installs: what it needs to build (check
/// dependencies only when its tests run, see Tree::load), not its own names
/// unless its makedepends name them: a compiler written in itself (go), a
/// tool the build needs to fetch its source (git), gcc's gcc-ada for GNAT.
pub fn build_deps(pkg: &Pkg) -> Vec<String> {
    let bare = |d: &String| d.split(['<', '>', '=']).next().unwrap_or(d).to_string();
    let own = |d: &String| pkg.info.pkgnames.contains(&bare(d)) && !pkg.info.make_deps.iter().any(|m| bare(m) == bare(d));
    pkg.info.build_deps.iter().filter(|d| !own(d)).cloned().collect()
}

/// A build's copy of the chroot gets buildbot's native (this host runs it):
/// package-build asks it what is installed, for the package's build record.
fn lend_native(cfg: &Config, copy: &Path) -> Result<()> {
    let bin = copy.join("usr/local/bin/native");
    std::fs::create_dir_all(bin.parent().unwrap())?;
    std::fs::copy(&cfg.native, &bin).with_context(|| format!("copying {} into the build", cfg.native.display()))?;
    Ok(())
}

/// Fetch a git source's pinned tag or commit into its cached clone when the
/// clone lacks it (a build file moved by hand to a newer ref).
fn fetch_pinned_refs(cfg: &Config, pkg: &Pkg, log: &std::fs::File) {
    for src in &pkg.info.sources {
        let Some((url, frag)) = src.split_once('#') else { continue };
        if !url.split("::").last().is_some_and(|u| u.starts_with("git+") || u.starts_with("git://")) {
            continue;
        }
        let frag = frag.split('?').next().unwrap_or(frag);
        let rev = match frag.split_once('=') {
            Some(("tag", t)) => format!("refs/tags/{t}"),
            Some(("commit", c)) => format!("{c}^{{commit}}"),
            _ => continue,
        };
        let Some(dir) = crate::ops::source_filename(src).map(|n| cfg.sources().join(n)) else { continue };
        if !dir.join("HEAD").exists() {
            continue;
        }
        let git = || {
            let mut c = util::as_user(&cfg.build_user, "git");
            c.arg("-C").arg(&dir).stdin(Stdio::null());
            c
        };
        let has = git().args(["rev-parse", "--verify", "--quiet", &rev]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        if !has && let (Ok(o), Ok(e)) = (log.try_clone(), log.try_clone()) {
            let _ = git().args(["fetch", "--all", "-p"]).stdout(o).stderr(e).status();
        }
    }
}

/// Build in a fresh copy of the chroot: native installs the dependencies,
/// then package-build runs. Killed if the log stays silent for
/// silence_timeout_secs, the whole build exceeds build_timeout_secs, or the
/// package is dropped meanwhile. Returns (succeeded, why it was killed).
#[allow(clippy::too_many_arguments)]
fn run_build(cfg: &Config, ch: &Chroot, pkg: &Pkg, flags_pkg: &Pkg, no_lto: bool, no_rust_cpu: bool, speed: Speed, work: &Path, out: &Path, log: &Path) -> Result<(bool, Option<String>)> {
    use std::os::unix::process::CommandExt;
    let logf = std::fs::OpenOptions::new().append(true).open(log)?;
    let copy = fresh_copy(ch)?;
    let helpers = if speed.helpers { usable_helpers(cfg, &copy, &logf) } else { vec![] };
    if !helpers.is_empty() {
        std::fs::create_dir_all(work.join(DISTCC_DIR))?;
        util::chown(&cfg.build_user, &work.join(DISTCC_DIR))?;
    }
    write_flags(cfg, &copy, flags_pkg, no_lto, no_rust_cpu, speed, ch.slot, &helpers)?;
    record_flags(cfg, &copy, out);
    let deps = build_deps(pkg);
    if !deps.is_empty() {
        use std::io::Write;
        writeln!(&logf, "==> buildbot: installing the build's dependencies")?;
        let install = |assume: &[String]| -> Result<(bool, String)> {
            let mut c = native(cfg, &copy);
            c.args(["install", "-y", "--asdeps", "--needed"]).args(&deps);
            for a in assume {
                c.arg("--assume-installed").arg(a);
            }
            let out = c.stdin(Stdio::null()).output().context("could not run native")?;
            let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            (&logf).write_all(text.as_bytes())?;
            Ok((out.status.success(), text))
        };
        let (mut ok, text) = install(&[])?;
        // The old build of this very package needs an older library than the
        // new one is to be built with (a newer icu): it goes from this
        // copy, the build replaces it.
        let own: Vec<&String> = pkg.info.pkgnames.iter().filter(|n| text.lines().any(|l| l.trim_start().starts_with(&format!("{n} needs ")))).collect();
        if !ok && !own.is_empty() {
            writeln!(&logf, "==> buildbot: the installed {} needs older libraries; removing it from this build's chroot", own.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" "))?;
            // Its libraries stay loadable from the old-libs folder: programs
            // the build runs (bsdtar) may link them.
            let old = copy.join("usr/lib").join(OLD_LIBS);
            std::fs::create_dir_all(&old)?;
            for n in &own {
                for f in util::try_output(native(cfg, &copy).args(["files", n.as_str()])).unwrap_or_default().lines() {
                    let f = f.trim().trim_start_matches('/');
                    let name = f.rsplit('/').next().unwrap_or("");
                    if f.starts_with("usr/lib/") && !f[8..].contains('/') && name.contains(".so.") {
                        let _ = std::fs::copy(copy.join(f), old.join(name));
                    }
                }
            }
            std::fs::create_dir_all(copy.join("etc/ld.so.conf.d"))?;
            std::fs::write(copy.join(format!("etc/ld.so.conf.d/{OLD_LIBS}.conf")), format!("/usr/lib/{OLD_LIBS}\n"))?;
            let _ = native(cfg, &copy).args(["remove", "-y", "-dd"]).args(&own).stdin(Stdio::null()).stdout(logf.try_clone()?).stderr(logf.try_clone()?).status();
            let _ = Command::new("chroot").arg(&copy).arg("ldconfig").status();
            let (again, text) = install(&[])?;
            ok = again;
            // What needed the removed package counts it as there: this build makes it.
            let assume: Vec<String> = text
                .lines()
                .filter_map(|l| l.split_once(" needs ").map(|(_, w)| w.trim().to_string()))
                .filter(|w| own.iter().any(|n| w == *n || w.starts_with(&format!("{n}.so")) || w.starts_with(&format!("{n}="))))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if !ok && !assume.is_empty() {
                ok = install(&assume)?.0;
            }
        }
        if !ok {
            writeln!(&logf, "==> ERROR: could not install the build's dependencies")?;
            return Ok((false, None));
        }
    }
    lend_native(cfg, &copy)?;
    fetch_pinned_refs(cfg, pkg, &logf);
    // Each build gets its own copy of the keyring: gpg's daemons talk over
    // sockets in it, and a build mustn't reach another's (they die with it).
    let gnupg = cfg.work().join(format!("gnupg-{}", ch.slot));
    util::remove_dir(&gnupg)?;
    util::copy_dir(&cfg.build_gnupg(), &gnupg)?;
    for e in std::fs::read_dir(&gnupg)?.filter_map(|e| e.ok()) {
        if e.file_name().to_string_lossy().starts_with("S.") || e.file_type().is_ok_and(|t| std::os::unix::fs::FileTypeExt::is_socket(&t)) {
            let _ = std::fs::remove_file(e.path());
        }
    }
    util::chown(&cfg.build_user, &gnupg)?;
    let (sources, cache) = (cfg.sources(), cfg.data_dir.join("cache"));
    let mut binds = vec![(work, IN_BUILD), (out, IN_PKGDEST), (sources.as_path(), IN_SRCDEST), (gnupg.as_path(), IN_GNUPG)];
    if speed.cache {
        for d in ["ccache", "sccache"] {
            std::fs::create_dir_all(cache.join(d))?;
        }
        util::chown(&cfg.build_user, &cache)?;
        binds.push((cache.as_path(), IN_CACHE));
    }
    let (uid, gid) = user_ids(&cfg.build_user)?;
    let (uid, gid, ids) = (uid.to_string(), gid.to_string(), cfg.package_ids_start.to_string());
    let dump = util::output(in_chroot(cfg, &copy, &[], "/", &["bash", "-c", SETTINGS_SCRIPT])?.stdin(Stdio::null())).context("reading the build's settings")?;
    let (settings, check) = builder_settings(cfg, &dump);
    std::fs::write(copy.join(IN_BUILDER_CONF.trim_start_matches('/')), settings)?;
    let bin = copy.join(IN_BUILDER.trim_start_matches('/'));
    std::fs::create_dir_all(bin.parent().unwrap())?;
    std::fs::copy(&cfg.package_build, &bin).with_context(|| format!("copying {} into the build", cfg.package_build.display()))?;
    {
        use std::io::Write;
        writeln!(&logf, "==> buildbot: building with package-build")?;
    }
    let mut child = confined(cfg, &copy, &binds, IN_BUILD, &["bash", "-c", BUILDER_SCRIPT, "build", &uid, &gid, &ids, if check { "" } else { "--no-check" }, if pkg.first { "--bootstrap" } else { "" }], false)?
        .env("PKGDEST", IN_PKGDEST)
        .env("SRCDEST", IN_SRCDEST)
        .env("GNUPGHOME", IN_GNUPG)
        // The repo the build is for: a build file may differ by it.
        .env("BUILD_FOR", match (&pkg.target, pkg.host) {
            (Some(t), _) => t.clone(),
            (None, true) => cfg.host_repo_name(),
            (None, false) => cfg.repo_name.clone(),
        })
        .stdin(Stdio::null())
        .stdout(logf.try_clone()?)
        .stderr(logf)
        // Own process group, so a kill reaches every process of the build.
        .process_group(0)
        .spawn()
        .context("could not start the build (bwrap installed?)")?;
    let _interrupts = Interrupts::catch();
    let start = util::now();
    let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    // The packages growing in `out` count as activity too; watch everything.
    let activity = || -> u64 {
        let mut n = size(log);
        if let Ok(rd) = std::fs::read_dir(out) {
            n += rd.filter_map(|e| e.ok()).map(|e| size(&e.path())).sum::<u64>();
        }
        n
    };
    let (mut last_size, mut last_change) = (activity(), start);
    let mut reports_seen = start;
    let mut tick = 0u64;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok((status.success(), None));
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
        tick += 1;
        if speed.ram && tick % 5 == 0 {
            grow_ram(work);
        }
        // A stop is looked for every second, the rest every ten.
        let why = if stop_asked(cfg) {
            Some(STOPPED.to_string())
        } else if crate::cancel::is(cfg, &pkg.base, &pkg.info.full_version()) {
            Some(crate::cancel::CANCELLED.to_string())
        } else if tick % 10 != 0 {
            None
        } else {
            let now = util::now();
            let cur = activity();
            if cur != last_size {
                last_size = cur;
                last_change = now;
            }
            if dropped_meanwhile(cfg, pkg, &mut reports_seen) {
                Some(DROPPED.to_string())
            } else if cfg.silence_timeout_secs > 0 && now - last_change > cfg.silence_timeout_secs {
                Some(format!("killed: no output for {}", human_secs(cfg.silence_timeout_secs)))
            } else if cfg.build_timeout_secs > 0 && now - start > cfg.build_timeout_secs {
                Some(format!("killed: build took over {}", human_secs(cfg.build_timeout_secs)))
            } else {
                None
            }
        };
        if let Some(why) = why {
            kill_group(child.id(), 30, || child.try_wait().is_ok_and(|s| s.is_some()));
            let _ = child.wait();
            return Ok((false, Some(why)));
        }
    }
}

fn human_secs(s: u64) -> String {
    match s {
        0..=119 => format!("{s}s"),
        120..=7199 => format!("{}m", s / 60),
        _ => format!("{}h", s / 3600),
    }
}

/// Build one tree package in a clean copy of the chroot. The package files
/// land in data_dir/work/out-<base>/; nothing is published here. If the LTO
/// link fails, it is retried once without LTO, and on success the package is
/// marked `lto = false` in its SETTINGS.
/// While a build runs, state/building says what it is (for `buildbot status`).
struct Building(PathBuf);

fn building_file(cfg: &Config, slot: usize) -> PathBuf {
    match slot {
        0 => cfg.data_dir.join("state/building"),
        n => cfg.data_dir.join(format!("state/building-{n}")),
    }
}

impl Building {
    fn start(cfg: &Config, ch: &Chroot, pkg: &Pkg) -> Building {
        let p = building_file(cfg, ch.slot);
        let _ = std::fs::write(&p, format!("{} {} {}{}", pkg.base, pkg.info.full_version(), util::now(), if pkg.host { " host" } else { "" }));
        Building(p)
    }
}

impl Drop for Building {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What's building now: (pkgbase, version, started at), the longest-running first.
pub fn building(cfg: &Config) -> Vec<(String, String, u64)> {
    building_for(cfg).into_iter().map(|(b, v, t, _)| (b, v, t)).collect()
}

/// The same, with whether each is a build for the host repo.
pub fn building_for(cfg: &Config) -> Vec<(String, String, u64, bool)> {
    let mut all: Vec<(String, String, u64, bool)> = std::fs::read_dir(cfg.data_dir.join("state"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("building"))
        .filter_map(|e| {
            let t = std::fs::read_to_string(e.path()).ok()?;
            let mut w = t.split_whitespace();
            Some((w.next()?.to_string(), w.next()?.to_string(), w.next()?.parse().ok()?, w.next() == Some("host")))
        })
        .collect();
    all.sort_by_key(|b| b.2);
    all
}

pub fn build(cfg: &Config, ch: &Chroot, pkg: &Pkg) -> Result<std::result::Result<Built, Failed>> {
    let _building = Building::start(cfg, ch, pkg);
    let ts = util::fmt_time(util::now()).replace([' ', ':'], "-");
    let log_dir = cfg.logs().join(&pkg.base);
    std::fs::create_dir_all(&log_dir)?;
    let host = if pkg.host { "host-".to_string() } else { pkg.target.as_ref().map(|t| format!("{t}-")).unwrap_or_default() };
    let host = if pkg.first { format!("first-{host}") } else { host };
    let log = log_dir.join(format!("{host}{ts}.log"));
    std::fs::write(&log, "")?;

    // Work on a copy owned by the build user; the tree stays root-owned.
    let work = cfg.work().join(format!("build-{host}{}", pkg.base));
    let out = cfg.work().join(format!("out-{host}{}", pkg.base));
    for d in [&cfg.sources(), &cfg.build_gnupg()] {
        std::fs::create_dir_all(d)?;
        util::chown(&cfg.build_user, d)?;
    }
    let _ = std::fs::set_permissions(cfg.build_gnupg(), std::os::unix::fs::PermissionsExt::from_mode(0o700));
    let missing = import_pgp_keys(cfg, pkg);
    if !missing.is_empty() {
        std::fs::write(&log, format!("buildbot: could not import PGP keys: {}\n", missing.join(" ")))?;
    }

    let mut no_lto = false;
    let mut no_rust_cpu = false;
    // The package with `march = host_march`, once a build needed that.
    let mut on_host_march: Option<Pkg> = None;
    let rules = crate::autofix::load(cfg).unwrap_or_else(|e| {
        println!("  autofix: {e:#}");
        vec![]
    });
    let original = std::fs::read_to_string(util::build_file(&pkg.dir))?;
    let mut fixed: Option<String> = None;
    let mut fixes: Vec<String> = vec![];
    let mut added: Vec<String> = vec![];
    let mut dropped: Vec<String> = vec![];
    let mut links_checked = false;
    // Whether the first attempt gets the host-unsafe Rust target-cpu at all.
    let rust_cpu_tried = builds_rust(pkg) && flags_for(cfg, pkg, false, false).contains("CARGO_TARGET_APPLIES_TO_HOST");
    let mut speed = Speed::of(cfg, pkg);
    // Why the signature check can't pass however good the signatures are:
    // the chroot's gpg can't run (a library it needs changed under it).
    let mut gpg_broken: Option<String> = None;
    // What failed with a speedup and built without it: remembered in SETTINGS.
    let mut slower: Vec<&str> = vec![];
    let _ram = RamGuard(&work);
    let (ok, killed) = loop {
        unmount_ram(&work);
        util::remove_dir(&work)?;
        util::remove_dir(&out)?;
        let in_ram = speed.ram && mount_ram(cfg, &work)?;
        util::copy_dir(&pkg.dir, &work)?;
        if let Some(text) = &fixed {
            std::fs::write(util::build_file(&work), text)?;
        }
        std::fs::create_dir_all(&out)?;
        util::chown(&cfg.build_user, &work)?;
        util::chown(&cfg.build_user, &out)?;
        if !missing.is_empty() && cfg.skip_pgp_on_missing_key && !no_lto && !no_rust_cpu {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&log)?;
            writeln!(f, "buildbot: skip_pgp_on_missing_key can't apply: package-build has no option to build without checking signatures, so they are checked")?;
        }
        let attempt_start = std::fs::metadata(&log).map(|m| m.len() as usize).unwrap_or(0);
        let (ok, killed) = run_build(cfg, ch, pkg, on_host_march.as_ref().unwrap_or(pkg), no_lto, no_rust_cpu, Speed { ram: in_ram, ..speed }, &work, &out, &log)?;
        use std::io::Write;
        if ok && !added.is_empty() && !links_checked {
            // A dependency added for the build may be linked by the result.
            links_checked = true;
            if let Some((text, why)) = runtime_deps(cfg, pkg, &out, fixed.as_deref().unwrap_or(&original), &added) {
                let mut f = std::fs::OpenOptions::new().append(true).open(&log)?;
                writeln!(f, "\n===== buildbot autofix: {why}, rebuilding =====\n")?;
                fixes.push(why);
                fixed = Some(text);
                continue;
            }
        }
        if ok || killed.is_some() {
            break (ok, killed);
        }
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        {
            let tail = text.get(attempt_start..).unwrap_or(&text);
            let tail = &tail[tail.char_indices().rev().filter(|(_, c)| *c == '\n').nth(AUTOFIX_TAIL_LINES).map_or(0, |(i, _)| i + 1)..];
            let retry = if in_ram && is_ram_full(tail) {
                speed.ram = false;
                Some(("tmpfs", "it filled its RAM, building again on disk"))
            } else if speed.cache && is_cache_failure(tail) {
                speed.cache = false;
                Some(("cache", "the compiler cache failed, building again without it"))
            } else if speed.mold && is_mold_failure(tail) {
                speed.mold = false;
                Some(("mold", "linking with mold failed, building again with the default linker"))
            } else {
                None
            };
            if retry.is_none() && is_signature_failure(tail) && !chroot_gpg_runs(cfg, &ch.copy()) {
                let mut f = std::fs::OpenOptions::new().append(true).open(&log)?;
                writeln!(f, "\n===== buildbot: the chroot's gpg can't run; checking the signatures with this host's gpg =====\n")?;
                // Good signatures don't get it built: package-build checks
                // them again in the chroot and has no option not to.
                let good = host_verify(cfg, pkg, &work, &f)?;
                let why = format!(
                    "the build chroot's gpg can't run, so the source signatures can't be checked there ({}); package-build has no option to build with signatures already checked: gpg in the chroot has to work again",
                    if good { "this host's gpg finds them good" } else { "this host's gpg doesn't pass them either" }
                );
                writeln!(f, "\n===== buildbot: {why} =====\n")?;
                println!("    {}: {why}", pkg.base);
                gpg_broken = Some(why);
                break (ok, killed);
            }
            if let Some((key, why)) = retry {
                let mut f = std::fs::OpenOptions::new().append(true).open(&log)?;
                writeln!(f, "\n===== buildbot: {why} =====\n")?;
                println!("    {}: {why}", pkg.base);
                slower.push(key);
                continue;
            }
        }
        if fixes.len() < 6 {
            let attempt = text.get(attempt_start..).unwrap_or(&text);
            // Only the end of the log: what made the build fail is there, while
            // earlier lines are full of harmless probes ("Could NOT find X"
            // for an optional X).
            let tail_from = attempt.char_indices().rev().filter(|(_, c)| *c == '\n').nth(AUTOFIX_TAIL_LINES).map_or(0, |(i, _)| i + 1);
            let attempt = &attempt[tail_from..];
            let current = fixed.clone().unwrap_or_else(|| original.clone());
            // A package the build already has (or makes) can't be what's missing.
            let owner = |re: &str| {
                crate::files::Files::get(cfg).owner(re).filter(|p| !pkg.info.pkgnames.contains(p) && !installed(cfg, &ch.copy()).contains(p))
            };
            if let Some((text, patch)) = drop_merged_patch(attempt, &current) {
                let why = format!("patch {patch} is already in this release: dropped");
                let mut f = std::fs::OpenOptions::new().append(true).open(&log)?;
                writeln!(f, "\n===== buildbot autofix: {why}, retrying =====\n")?;
                println!("    autofix: {why}");
                fixes.push(why);
                dropped.push(patch);
                fixed = Some(text);
                continue;
            }
            // A first build does without some of its dependencies on purpose:
            // a rule would put them back.
            if let Some(fix) = crate::autofix::find(&rules, attempt, &current, &owner).filter(|_| !pkg.first) {
                let mut f = std::fs::OpenOptions::new().append(true).open(&log)?;
                writeln!(f, "\n===== buildbot autofix: {}, retrying =====\n", fix.why)?;
                println!("    autofix: {}", fix.why);
                added.extend(fix.makedepend);
                fixes.push(fix.why);
                fixed = Some(fix.text);
                continue;
            }
        }
        let crashed = is_illegal_instruction(text.get(attempt_start..).unwrap_or(&text));
        if rust_cpu_tried && !no_rust_cpu && on_host_march.is_none() && crashed {
            let mut f = std::fs::OpenOptions::new().append(true).open(&log)?;
            writeln!(f, "\n===== buildbot: a build-time program crashed (illegal instruction), retrying without Rust target-cpu =====\n")?;
            no_rust_cpu = true;
            continue;
        }
        if on_host_march.is_none() && crashed && can_use_host_march(cfg, pkg) {
            // The build runs something it just compiled, and this host's CPU
            // can't: the shared march runs on both machines. Rust gets it too.
            let mut f = std::fs::OpenOptions::new().append(true).open(&log)?;
            writeln!(f, "\n===== buildbot: the build runs its own programs, which this host can't run as -march={}; retrying with -march={} =====\n", cfg.march, cfg.shared_march())?;
            println!("    the build runs its own programs: retrying with -march={}", cfg.shared_march());
            let mut p = pkg.clone();
            p.settings.march = Some(cfg.shared_march().to_string());
            on_host_march = Some(p);
            no_rust_cpu = false;
            continue;
        }
        if no_lto || pkg.settings.lto == Some(false) || !is_lto_failure(&text) {
            break (ok, killed);
        }
        let mut f = std::fs::OpenOptions::new().append(true).open(&log)?;
        writeln!(f, "\n===== buildbot: LTO link failed, retrying without LTO =====\n")?;
        no_lto = true;
    };
    let portable = ok && (pkg.info.arch.iter().all(|a| a == "any") || no_machine_code(&work.join("pkg")));
    unmount_ram(&work);
    util::remove_dir(&work)?;

    if !ok {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        let mut transient = killed.is_none() && is_transient(&text);
        // A key we already had can still be stale (a new signing subkey, an
        // extended expiry): refresh it, and the next attempt may verify.
        if missing.is_empty() && (is_signature_failure(&text) || text.contains("signed with a key that isn't in the keyring")) && refresh_pgp_keys(cfg, pkg) {
            transient = true;
        }
        let mut reason = killed.or(gpg_broken).unwrap_or_else(|| util::failure_reason(&log));
        if !missing.is_empty() && (reason.contains("signature") || reason.contains("signed with")) {
            reason = format!("missing PGP key(s) {}: {reason}", missing.join(" "));
        }
        return Ok(Err(Failed { reason, log, transient }));
    }
    if no_lto || no_rust_cpu || on_host_march.is_some() || !slower.is_empty() {
        // Remember, so the next build skips the failing attempt.
        let mut o = pkg.settings.clone();
        for key in &slower {
            match *key {
                "tmpfs" => o.tmpfs = Some(false),
                "cache" => o.cache = Some(false),
                _ => o.mold = Some(false),
            }
            println!("  note: built without {key} and marked {key} = false");
        }
        if on_host_march.is_some() {
            o.march = Some(cfg.shared_march().to_string());
            println!("  note: the build runs its own programs; built with -march={m} and marked march = \"{m}\"", m = cfg.shared_march());
        }
        if no_lto {
            o.lto = Some(false);
            println!("  note: LTO link failed; built without LTO and marked lto = false");
        }
        if no_rust_cpu {
            o.rust_cpu = Some(false);
            println!("  note: a build-time program crashed with Rust target-cpu; built without it and marked rust_cpu = false");
        }
        o.write(&pkg.dir)?;
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(&out)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| crate::repo::is_package_file(&p.to_string_lossy()))
        .collect();
    files.sort();
    if files.is_empty() {
        bail!("{}: build succeeded but produced no packages (see {})", pkg.base, log.display());
    }
    let bad = truncated_files(&files);
    if !bad.is_empty() {
        let reason = format!("empty file(s) in package (interrupted strip/link?): {}", bad.join(", "));
        return Ok(Err(Failed { reason, log, transient: false }));
    }
    let unrun = unserviced(&files, &cfg.service_dirs);
    let strip = unit_paths(&unrun);
    if cfg.strip_unserviced_units && !strip.is_empty() && !strip.iter().all(|u| pkg.settings.strip_units.contains(u)) {
        let why = format!("systemd unit left out, no service here runs it: {}", unrun.join(", "));
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&log)?;
        writeln!(f, "\n===== buildbot: {why}; building again =====")?;
        println!("    {why}: building again");
        let mut p = pkg.clone();
        for u in &strip {
            if !p.settings.strip_units.contains(u) {
                p.settings.strip_units.push(u.clone());
            }
        }
        p.settings.write(&p.dir)?;
        if let Some(text) = &fixed {
            std::fs::write(util::build_file(&p.dir), text)?;
            crate::srcinfo::generate(cfg, &p.dir)?;
        }
        return Ok(build(cfg, ch, &p)?.map(|mut b| {
            b.autofixed.splice(0..0, fixes.into_iter().chain([why]));
            b
        }));
    }
    if !unrun.is_empty() {
        let reason = format!(
            "systemd unit with no service here: {}; patch the build file to ship a service or job (in {}), or leave the unit out",
            unrun.join(", "),
            cfg.service_dirs.join(" or ")
        );
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&log)?;
        writeln!(f, "\n===== buildbot: {reason} =====")?;
        return Ok(Err(Failed { reason, log, transient: false }));
    }
    let untested = !runs_checks(cfg, pkg);
    if let Some(text) = &fixed {
        std::fs::write(util::build_file(&pkg.dir), text)?;
        for f in &dropped {
            let _ = std::fs::remove_file(pkg.dir.join(f));
        }
        crate::srcinfo::generate(cfg, &pkg.dir)?;
        crate::treegit::note(format!("{}: autofix: {}", pkg.base, fixes.join("; ")));
        println!("  autofixed: {}", fixes.join("; "));
    }
    let flags = std::fs::read_to_string(out.join(FLAGS_FILE)).map(|t| parse_flags(&t, &pkg.dir)).unwrap_or_default();
    Ok(Ok(Built { files, log, untested, autofixed: fixes, flags, portable }))
}

/// How much of a failed attempt's log the autofix rules look at.
const AUTOFIX_TAIL_LINES: usize = 400;

/// After a build that needed added makedepends: if the result links one of
/// their libraries, it has to be a dependency too.
fn runtime_deps(cfg: &Config, pkg: &Pkg, out: &Path, text: &str, added: &[String]) -> Option<(String, String)> {
    let files: Vec<PathBuf> = std::fs::read_dir(out).ok()?.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| crate::repo::is_package_file(&p.to_string_lossy())).collect();
    let needed: Vec<String> = files.iter().flat_map(|f| needed(cfg, f).unwrap_or_default()).map(|n| n.split('@').next().unwrap_or("").to_string()).collect();
    for dep in added {
        let libs = crate::files::Files::get(cfg).of(dep);
        let linked = libs.iter().filter_map(|l| l.rsplit('/').next()).any(|f| f.contains(".so") && needed.iter().any(|n| n == f));
        if !linked {
            continue;
        }
        if crate::autofix::is_split(&pkg.dir) {
            println!("    autofix: {} links {dep}; add it to the right package's depends by hand (its build file makes several packages)", pkg.base);
            continue;
        }
        if let Some(t) = crate::autofix::add_to_array(text, "depends", dep) {
            return Some((t, format!("runtime: the package links {dep}, so it depends on it")));
        }
    }
    None
}

/// The SONAMEs of every shared library in some package files, read from the
/// ELF headers themselves: package metadata (`provides = libfoo.so=1-64`) is
/// only there when the build file declares it. Used to spot ABI changes.
pub fn sonames(cfg: &Config, files: &[PathBuf]) -> Result<Vec<String>> {
    let mut v = vec![];
    for f in files {
        // Only shared libraries the dynamic linker finds by name. Private ones
        // in subdirectories (thunderbird's libxul.so) are loaded by path, so a
        // same-named library elsewhere (firefox's) isn't a user of them.
        v.extend(dynamic_entries(cfg, f, &["--include", "*.so", "--include", "*.so.*"], "(SONAME)", is_linker_path)?);
    }
    v.sort();
    v.dedup();
    Ok(v)
}

/// The shared libraries (DT_NEEDED) that the ELF files in a package link.
pub fn needed(cfg: &Config, file: &Path) -> Result<Vec<String>> {
    let skip = ["--exclude", "usr/share/*", "--exclude", "usr/include/*", "--exclude", "*.py", "--exclude", "*.pyc"];
    let mut v = dynamic_entries(cfg, file, &skip, "(NEEDED)", |_| true)?;
    v.sort();
    v.dedup();
    Ok(v)
}

/// A library directly in usr/lib or usr/lib32 (or lib, lib32): where
/// sonames are looked up without a path.
fn is_linker_path(rel: &str) -> bool {
    let dir = rel.rsplit_once('/').map_or("", |(d, _)| d);
    matches!(dir, "usr/lib" | "usr/lib32" | "lib" | "lib32")
}

/// Extract `file` (filtered by `args`) and collect one dynamic-section tag
/// (`(SONAME)`, `(NEEDED)`) from every ELF file in it whose path `keep` accepts.
fn dynamic_entries(cfg: &Config, file: &Path, args: &[&str], tag: &str, keep: fn(&str) -> bool) -> Result<Vec<String>> {
    let tmp = cfg.work().join(format!("elf-{}", std::process::id()));
    util::remove_dir(&tmp)?;
    std::fs::create_dir_all(&tmp)?;
    let _ = Command::new("bsdtar").arg("-xf").arg(file).arg("-C").arg(&tmp).args(crate::repo::unpack_args(args)).stderr(Stdio::null()).status();
    let found = util::output(Command::new("find").arg(&tmp).args(["-type", "f"]))?;
    let mut v = vec![];
    for path in found.lines() {
        let mut magic = [0u8; 4];
        let is_elf = std::fs::File::open(path).and_then(|mut f| std::io::Read::read_exact(&mut f, &mut magic)).is_ok()
            && magic == *b"\x7fELF";
        let rel = path.strip_prefix(tmp.to_str().unwrap_or_default()).unwrap_or(path).trim_start_matches('/');
        if !is_elf || !keep(rel) {
            continue;
        }
        let Ok(out) = util::output(Command::new("readelf").args(["-d", "-V", "--wide", path])) else { continue };
        v.extend(parse_dynamic(&out, tag));
    }
    util::remove_dir(&tmp)?;
    Ok(v)
}

/// The `tag` entries of `readelf -d -V` output, plus symbol versions as
/// "soname@VERSION": those a library defines (with `(SONAME)`) or a file
/// needs (with `(NEEDED)`). libassuan 3.0.1 kept its soname but renamed
/// LIBASSUAN_1.0 to LIBASSUAN_2.0; only the versions show that.
fn parse_dynamic(out: &str, tag: &str) -> Vec<String> {
    let mut v = vec![];
    let (mut defs, mut needs) = (false, false);
    let mut owner = String::new();
    let field = |line: &str, key: &str| line.split(key).nth(1).and_then(|r| r.split_whitespace().next()).map(String::from);
    for line in out.lines() {
        if line.starts_with("Version definition section") || line.starts_with("Version needs section") || line.starts_with("Version symbols section") {
            defs = line.starts_with("Version definition");
            needs = line.starts_with("Version needs");
            continue;
        }
        if line.contains(tag) {
            if let Some(name) = line.split('[').nth(1).and_then(|r| r.split(']').next()) {
                v.push(name.to_string());
            }
        } else if defs && tag == "(SONAME)" {
            if let Some(name) = field(line, "Name: ") {
                if line.contains("Flags: BASE") {
                    owner = name;
                } else if !owner.is_empty() {
                    v.push(format!("{owner}@{name}"));
                }
            }
        } else if needs && tag == "(NEEDED)" {
            if let Some(file) = field(line, "File: ") {
                owner = file;
            } else if let Some(name) = field(line, "Name: ") {
                v.push(format!("{owner}@{name}"));
            }
        }
    }
    v
}

/// Empty executables or libraries in a package mean an interrupted strip or
/// link. Returns the offending paths (empty = fine).
pub fn truncated_files(files: &[PathBuf]) -> Vec<String> {
    let mut bad = vec![];
    for f in files {
        let Ok(listing) = util::output(Command::new("bsdtar").arg("-tvf").arg(f)) else { continue };
        for line in listing.lines() {
            // -rwxr-xr-x  0 root   root       0 Jan  1  2026 usr/bin/foo
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 9 || !cols[0].starts_with('-') || cols[4] != "0" {
                continue;
            }
            let path = cols[8..].join(" ");
            let path = path.strip_prefix("files/").unwrap_or(&path).to_string();
            let is_lib = path.contains(".so") && path.starts_with("usr/lib");
            if path.starts_with("usr/bin/") || is_lib {
                bad.push(path);
            }
        }
    }
    bad
}

/// Units in the built packages whose program no service file or job in them
/// (under `dirs`) runs, as "unit (program)": native won't install those, and
/// nothing here would start them. The packages of one base are checked
/// together. No `dirs`: no check.
pub fn unserviced(files: &[PathBuf], dirs: &[String]) -> Vec<String> {
    if dirs.is_empty() {
        return vec![];
    }
    let dirs: Vec<String> = dirs.iter().map(|d| format!("{}/", d.trim_matches('/'))).collect();
    let mut units: Vec<(String, String)> = vec![];
    let mut services = String::new();
    for f in files {
        let Ok(listing) = crate::repo::listing(f) else { continue };
        for path in listing.lines().map(|l| l.trim_start_matches("./")) {
            let unit = (path.starts_with("usr/lib/systemd/system/") || path.starts_with("usr/lib/systemd/user/")) && (path.ends_with(".service") || path.ends_with(".timer"));
            let service = path.ends_with(".toml") && dirs.iter().any(|d| path.starts_with(d.as_str()));
            if !unit && !service {
                continue;
            }
            let Ok(text) = crate::repo::read_file(f, path) else { continue };
            if unit {
                units.push((path.to_string(), text));
            } else {
                services.push_str(&text);
                services.push('\n');
            }
        }
    }
    unrun(&units, &services)
}

/// A local patch that GNU patch found already applied ("Reversed (or
/// previously applied) patch detected"): upstream merged it. Which one is
/// told by the usual "Applying patch X" line before it, or by there being
/// only one. Returns the build file without it in source=(), its checksums
/// and the `patch` lines that apply it, and the patch's name; None unless
/// that's unambiguous (one source array, the name nowhere else).
fn drop_merged_patch(log: &str, pkgbuild: &str) -> Option<(String, String)> {
    let at = log.find("Reversed (or previously applied) patch detected")?;
    let told = log[..at].lines().rev().find_map(|l| {
        let rest = &l[l.find("Applying patch ")? + "Applying patch ".len()..];
        let n = rest.split_whitespace().next()?.trim_end_matches("...").trim_matches(['\'', '"']);
        n.rsplit('/').next().map(String::from)
    });
    let is_patch = |n: &str| n.ends_with(".patch") || n.ends_with(".diff");
    if told.as_ref().is_some_and(|n| !is_patch(n)) || pkgbuild.contains("source+=") || pkgbuild.contains("source_") {
        return None;
    }
    // The array starting at `head` (e.g. "sha256sums=("): its byte range
    // and its entries' ranges.
    let array = |text: &str, head: &str| -> Option<(usize, Vec<(usize, usize)>)> {
        let start = text.lines().scan(0, |pos, l| {
            let here = *pos;
            *pos += l.len() + 1;
            Some((here, l))
        }).find(|(_, l)| l.starts_with(head))?.0 + head.len();
        let mut entries = vec![];
        let (mut i, b) = (start, text.as_bytes());
        while i < b.len() {
            match b[i] {
                b')' => return Some((i, entries)),
                b'#' => i += text[i..].find('\n').unwrap_or(text.len() - i),
                c if c.is_ascii_whitespace() => i += 1,
                q @ (b'\'' | b'"') => {
                    let end = i + 1 + text[i + 1..].find(q as char)?;
                    entries.push((i, end + 1));
                    i = end + 1;
                }
                _ => {
                    let end = i + text[i..].find(|c: char| c.is_ascii_whitespace() || c == ')').unwrap_or(text.len() - i);
                    entries.push((i, end));
                    i = end;
                }
            }
        }
        None
    };
    let (_, srcs) = array(pkgbuild, "source=(")?;
    let unquote = |t: &str| t.trim_matches(['\'', '"']).to_string();
    let name = match told {
        Some(n) => n,
        None => {
            let mut patches = srcs.iter().map(|&(a, b)| unquote(&pkgbuild[a..b])).filter(|e| is_patch(e));
            let only = patches.next().filter(|e| !e.contains(['$', '/', ':']))?;
            if patches.next().is_some() {
                return None;
            }
            only
        }
    };
    let idx = srcs.iter().position(|&(a, b)| {
        let e = unquote(&pkgbuild[a..b]);
        e == name || e.rsplit("::").next() == Some(&name)
    })?;
    // Cut entry `idx` of each array, back to front so ranges stay valid.
    let mut cuts = vec![srcs[idx]];
    for head in ["b2sums=(", "sha512sums=(", "sha384sums=(", "sha256sums=(", "sha224sums=(", "sha1sums=(", "md5sums=(", "cksums=("] {
        if let Some((_, e)) = array(pkgbuild, head) {
            if e.len() != srcs.len() {
                return None;
            }
            cuts.push(e[idx]);
        }
    }
    cuts.sort();
    let mut text = pkgbuild.to_string();
    for &(a, b) in cuts.iter().rev() {
        // With the whitespace before it, so no blank entry line is left.
        let a = text[..a].trim_end_matches([' ', '\t']).len();
        let a = if text[..a].ends_with('\n') && !text[..a].trim_end().ends_with('(') { a - 1 } else { a };
        text.replace_range(a..b, "");
    }
    let text = without_patch_lines(&text, &name)?;
    Some((text, name))
}

/// A build file without the lines that only apply patch `name`, and without
/// prepare() if that was all it did. None when the name is on any other line,
/// or when such a line can't go by itself.
fn without_patch_lines(text: &str, name: &str) -> Option<String> {
    let mut lines: Vec<&str> = text.lines().collect();
    let blank = |l: &str| l.trim().is_empty() || l.trim().starts_with('#');
    while let Some(i) = lines.iter().position(|l| l.contains(name)) {
        let l = lines[i].trim();
        let reversed = l.split_whitespace().any(|w| w == "--reverse" || w.starts_with('-') && !w.starts_with("--") && w.contains('R'));
        if !l.starts_with("patch ") || reversed || l.contains([';', '&', '|', '`', '\\']) || l.contains("$(") || i > 0 && lines[i - 1].ends_with('\\') {
            return None;
        }
        let before = lines[..i].iter().rposition(|l| !blank(l))?;
        let after = i + 1 + lines[i + 1..].iter().position(|l| !blank(l))?;
        let opens = lines[before].trim();
        if opens == "prepare() {" && lines[after] == "}" {
            let end = after + 1 + usize::from(lines.get(after + 1).is_some_and(|l| l.trim().is_empty()));
            lines.drain(before..end);
        } else if opens.ends_with('{') || opens.ends_with('(') || opens.split_whitespace().last().is_some_and(|w| ["then", "do", "else"].contains(&w)) {
            return None;
        } else {
            lines.remove(i);
        }
    }
    Some(lines.join("\n") + if text.ends_with('\n') { "\n" } else { "" })
}

/// Package paths (globs) of `unserviced`'s units ("x.timer (/usr/bin/x)"):
/// a timer goes with its service.
fn unit_paths(unrun: &[String]) -> Vec<String> {
    let mut out = vec![];
    for u in unrun {
        let name = u.split(" (").next().unwrap_or(u);
        out.push(format!("usr/lib/systemd/*/{name}"));
        if let Some(stem) = name.strip_suffix(".timer") {
            out.push(format!("usr/lib/systemd/*/{stem}.service"));
        }
    }
    out
}

/// `unserviced` on the files' contents: (path, text) of each unit, and the
/// service files' text.
fn unrun(units: &[(String, String)], services: &str) -> Vec<String> {
    let words: std::collections::HashSet<&str> = services.split(|c: char| !(c.is_alphanumeric() || "._-@+".contains(c))).filter(|w| !w.is_empty()).collect();
    let file_name = |p: &str| p.rsplit('/').next().unwrap_or(p).to_string();
    let key = |text: &str, section: &str, key: &str| -> Option<String> {
        let mut cur = "";
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') && line.ends_with(']') {
                cur = &line[1..line.len() - 1];
            } else if cur == section
                && let Some((k, v)) = line.split_once('=')
                && k.trim() == key
                && !v.trim().is_empty()
            {
                return Some(v.trim().to_string());
            }
        }
        None
    };
    let timers: Vec<(String, String)> = units
        .iter()
        .filter(|(p, _)| p.ends_with(".timer"))
        .map(|(p, text)| {
            let name = file_name(p);
            let service = key(text, "Timer", "Unit").unwrap_or_else(|| name.trim_end_matches(".timer").to_string() + ".service");
            (name, service)
        })
        .collect();
    let mut out: Vec<String> = vec![];
    let mut seen: Vec<String> = vec![];
    for (p, text) in units.iter().filter(|(p, _)| p.ends_with(".service")) {
        let Some(exec) = key(text, "Service", "ExecStart") else { continue };
        let program = exec.split_whitespace().next().unwrap_or("").trim_start_matches(['-', '@', ':', '+', '!']).to_string();
        if program.is_empty() || program.starts_with("/usr/lib/systemd/") || words.contains(file_name(&program).as_str()) || seen.contains(&program) {
            continue;
        }
        seen.push(program.clone());
        let name = file_name(p);
        let unit = timers.iter().find(|(_, s)| *s == name).map(|(t, _)| t.clone()).unwrap_or(name);
        out.push(format!("{unit} ({program})"));
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn machine_code_found_or_not() {
        let d = std::env::temp_dir().join(format!("buildbot-mc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("usr/share/man/man1")).unwrap();
        std::fs::create_dir_all(d.join("usr/bin")).unwrap();
        std::fs::write(d.join("usr/bin/tool"), "#!/bin/sh\necho hi\n").unwrap();
        std::fs::write(d.join("usr/share/man/man1/tool.1.gz"), [0x1f, 0x8b, 8, 0]).unwrap();
        assert!(no_machine_code(&d), "a script and a gzipped manual");
        std::fs::write(d.join("usr/bin/real"), b"\x7fELF\x02\x01").unwrap();
        assert!(!no_machine_code(&d), "an ELF program");
        std::fs::remove_file(d.join("usr/bin/real")).unwrap();
        std::fs::create_dir_all(d.join("usr/lib/modules/x")).unwrap();
        std::fs::write(d.join("usr/lib/modules/x/m.ko.zst"), [0x28, 0xb5, 0x2f, 0xfd]).unwrap();
        assert!(!no_machine_code(&d), "a compressed kernel module");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_loops_repos_stay_beside_the_named_ones() {
        let d = std::env::temp_dir().join(format!("buildbot-nc-{}", std::process::id()));
        let named = r#"repos = [{ name = "other", server = "file:///srv/other" }]"#;
        let cfg = crate::config::Config { data_dir: d.clone(), chroot_native: named.parse().unwrap(), ..Default::default() };
        let names = |ch: &Chroot| -> Vec<String> {
            let t: toml::Table = native_conf(&cfg, ch).unwrap().parse().unwrap();
            t["repos"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap().to_string()).collect()
        };
        assert_eq!(names(&Chroot::main(&cfg)), ["other"]);
        let ch = Chroot { extra: vec![("first".into(), d.join("first")), ("staging".into(), d.join("staging"))], ..Chroot::main(&cfg) };
        assert_eq!(names(&ch), ["first", "staging", "other"]);
    }

    #[test]
    fn each_slot_its_own_sccache() {
        let cfg = crate::config::Config { compiler_cache: true, mold: true, ..Default::default() };
        let mut p = crate::tree::Pkg { base: "x".into(), dir: std::path::PathBuf::new(), info: Default::default(), settings: crate::settings::Settings::new(), host: false, target: None, first: false, beside_first: false };
        p.info.build_deps = vec!["cargo".into()];
        p.info.deps = vec!["cargo".into()];
        let sp = Speed::of(&cfg, &p);
        let (a, b) = (speed_conf(&cfg, &p, sp, 1, &[]), speed_conf(&cfg, &p, sp, 2, &[]));
        assert!(a.contains("SCCACHE_SERVER_PORT=4291\n") && b.contains("SCCACHE_SERVER_PORT=4292\n"));
        let mut c = p.clone();
        c.info.deps.clear();
        assert!(speed_conf(&cfg, &c, sp, 3, &[]).contains("SCCACHE_SERVER_PORT=4293\n"), "C builds too: meson picks sccache");
        assert!(a.contains("BUILDENV+=(ccache)\n") && a.contains("-fuse-ld=mold"));
        p.settings.mold = Some(false);
        assert!(!speed_conf(&cfg, &p, Speed::of(&cfg, &p), 1, &[]).contains("mold"));
    }

    #[test]
    fn distcc_hosts_in_the_build_environment() {
        let on = crate::config::Config { compiler_cache: true, makeflags: "-j16".into(), distcc_hosts: vec!["xps/8".into(), "mini:3633".into()], ..Default::default() };
        let mut p = crate::tree::Pkg { base: "x".into(), dir: std::path::PathBuf::new(), info: Default::default(), settings: crate::settings::Settings::new(), host: false, target: None, first: false, beside_first: false };
        p.info.deps = vec!["cargo".into()];
        let conf = |cfg: &Config, p: &Pkg, helpers: &[Helper]| speed_conf(cfg, p, Speed::of(cfg, p), 1, helpers);
        let off = crate::config::Config { distcc_hosts: vec![], ..on.clone() };
        let plain = conf(&off, &p, &[]);
        // With the cache: ccache first, distcc for what it doesn't have. Rust stays with sccache.
        assert_eq!(
            conf(&on, &p, &on.helpers()),
            plain.clone() + "export DISTCC_HOSTS=\"localhost/16 xps/8 mini:3633/4\" DISTCC_DIR=/build/.distcc\nexport CCACHE_PREFIX=distcc\nMAKEFLAGS=\"-j28\"\n"
        );
        assert!(plain.ends_with("export RUSTC_WRAPPER=/usr/bin/sccache\n") && !plain.contains("DISTCC") && !plain.contains("MAKEFLAGS"));
        // Without it: distcc's compiler links first in PATH.
        let uncached = crate::config::Config { compiler_cache: false, max_load: 12.0, makeflags: String::new(), ..on.clone() };
        let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        assert_eq!(
            conf(&uncached, &p, &uncached.helpers()),
            format!("export DISTCC_HOSTS=\"localhost/{cpus} xps/8 mini:3633/4\" DISTCC_DIR=/build/.distcc\nexport PATH=\"/usr/lib/distcc/bin:$PATH\"\nMAKEFLAGS=\"-j{} -l12\"\n", cpus + 12)
        );
        // Only the helpers that passed the check, and none is as good as the setting off.
        assert!(conf(&on, &p, &on.helpers()[1..]).contains("DISTCC_HOSTS=\"localhost/16 mini:3633/4\"") && conf(&on, &p, &on.helpers()[1..]).contains("MAKEFLAGS=\"-j20\""));
        assert_eq!(conf(&on, &p, &[]), plain);
        // A package's own jobs stand.
        p.settings.jobs = Some(3);
        let pinned = conf(&on, &p, &on.helpers());
        assert!(pinned.contains("DISTCC_HOSTS=\"localhost/3 xps/8 mini:3633/4\"") && !pinned.contains("MAKEFLAGS"));
        // A package that switched them off.
        p.settings.jobs = None;
        p.settings.distcc = Some(false);
        assert!(!Speed::of(&on, &p).helpers);
        assert_eq!(conf(&on, &p, &on.helpers()), plain);
        assert_eq!(makeflags_with(&crate::config::Config { makeflags: "-l8 -j4 -k".into(), ..Default::default() }, 9), "-j9 -l8 -k");
    }

    #[test]
    fn the_helper_check_compares_compilers_and_never_falls_back() {
        assert!(HELPER_CHECK.contains("DISTCC_FALLBACK=0") && HELPER_CHECK.contains("DISTCC_HOSTS=$helper timeout 10 distcc gcc -c empty.c"));
        assert!(HELPER_CHECK.contains("readelf -p .comment") && HELPER_CHECK.contains("[[ $theirs != \"$ours\" ]]"));
        assert!(HELPER_CHECK.contains("compile helper $name: left out, its compiler is \\\"$theirs\\\", ours is \\\"$ours\\\""));
        // A changed PATH reaches package-build's settings.
        assert!(SETTINGS_SCRIPT.contains("printf 'export:PATH=%s\\0' \"$PATH\""));
        let t: toml::Table = builder_settings(&Config::default(), "export:PATH=/usr/lib/distcc/bin:/usr/bin\0").0.parse().unwrap();
        assert_eq!(t["build"]["env"]["PATH"].as_str(), Some("/usr/lib/distcc/bin:/usr/bin"));
    }

    #[test]
    fn sizes() {
        assert_eq!(crate::util::parse_size("10G"), Some(10 << 30));
        assert_eq!(crate::util::parse_size("512m"), Some(512 << 20));
        assert_eq!(crate::util::parse_size("1.5G"), Some(3 << 29));
        assert_eq!(crate::util::parse_size("x"), None);
    }

    #[test]
    fn merged_patch_dropped() {
        let pkgbuild = "pkgname=x\nsource=(\"https://e.org/x-$pkgver.tar.gz\"\n        0001-fix.patch\n        0002-other.patch)\nsha256sums=('aaa'\n            'bbb'\n            'ccc')\nprepare() {\n  for p in *.patch; do patch -Np1 -i ../$p; done\n}\n";
        let log = "  -> Applying patch 0001-fix.patch...\npatching file a.c\nReversed (or previously applied) patch detected!  Skipping patch.\n";
        let (text, name) = super::drop_merged_patch(log, pkgbuild).unwrap();
        assert_eq!(name, "0001-fix.patch");
        assert!(text.contains("source=(\"https://e.org/x-$pkgver.tar.gz\"\n        0002-other.patch)"), "{text}");
        assert!(text.contains("sha256sums=('aaa'\n            'ccc')"), "{text}");
        // Named again in prepare(): not ours to drop.
        assert!(super::drop_merged_patch(log, &pkgbuild.replace("*.patch", "0001-fix.patch")).is_none());
    }

    #[test]
    fn merged_patch_dropped_with_its_line() {
        let log = "patching file meson.build\nReversed (or previously applied) patch detected!  Skipping patch.\n";
        let pkgbuild = "pkgname=x\nsource=(\n  \"git+https://e.org/x.git#tag=${pkgver}\"\n  x-sysusers.patch)\nsha256sums=('aaa'\n            'bbb')\n\nprepare() {\n  patch -d X -Np1 < \"$srcdir/x-sysusers.patch\"\n}\n\nbuild() {\n  make\n}\n";
        let (text, name) = super::drop_merged_patch(log, pkgbuild).unwrap();
        assert_eq!(name, "x-sysusers.patch");
        assert_eq!(text, "pkgname=x\nsource=(\n  \"git+https://e.org/x.git#tag=${pkgver}\")\nsha256sums=('aaa')\n\nbuild() {\n  make\n}\n");
        // prepare() does more: only the line goes.
        let more = pkgbuild.replace("prepare() {\n", "prepare() {\n  cd X\n");
        assert!(super::drop_merged_patch(log, &more).unwrap().0.contains("prepare() {\n  cd X\n}\n"));
        // Lines that can't go by themselves, and a patch taken back out.
        for with in ["  true && patch -Np1 -i ../", "  patch -Rp1 -i ../", "  patch -Np1 \\\n    -i ../"] {
            let other = pkgbuild.replace("  patch -d X -Np1 < \"$srcdir/", with).replace(".patch\"\n}", ".patch\n}");
            assert!(super::drop_merged_patch(log, &other).is_none(), "{other}");
        }
        let cond = pkgbuild.replace("  patch -d", "  if true; then\n  patch -d").replace(".patch\"\n}", ".patch\"\n  fi\n}");
        assert!(super::drop_merged_patch(log, &cond).is_none());
        // Two patches and no word on which.
        let two = pkgbuild.replace("x-sysusers.patch)", "x-sysusers.patch\n  y.patch)").replace("'bbb')", "'bbb'\n            'ccc')");
        assert!(super::drop_merged_patch(log, &two).is_none());
    }

    #[test]
    fn unit_paths_of_timers() {
        let p = super::unit_paths(&["fstrim.timer (/usr/bin/fstrim)".into(), "cpupower.service (/usr/libexec/cpupower)".into()]);
        assert_eq!(p, vec!["usr/lib/systemd/*/fstrim.timer", "usr/lib/systemd/*/fstrim.service", "usr/lib/systemd/*/cpupower.service"]);
    }
    use super::*;

    /// A Panther Lake client built on a server that can't run its code: the
    /// case most of these flags exist for.
    fn panther() -> Config {
        Config { march: "pantherlake".into(), host_can_run_target: false, ..Config::default() }
    }
    use crate::settings::Settings;

    #[test]
    fn sysusers_lines() {
        assert_eq!(split_sysusers(r#"u! uuidd - "UUID generator helper daemon" /var/lib/libuuid"#), ["u!", "uuidd", "-", "UUID generator helper daemon", "/var/lib/libuuid"]);
        assert!(split_sysusers("# comment").is_empty());
    }

    #[test]
    fn units_need_a_service_of_their_own() {
        let u = |p: &str, t: &str| (format!("usr/lib/systemd/system/{p}"), t.to_string());
        let units = [
            u("bluetooth.service", "[Service]\nExecStart=/usr/lib/bluetooth/bluetoothd\n"),
            u("foo.service", "[Service]\nExecStart=-/usr/bin/food --flag\n"),
            u("clean.service", "[Service]\nType=oneshot\nExecStart=/usr/bin/foo-clean\n"),
            u("clean.timer", "[Timer]\nOnCalendar=daily\n"),
            u("helper.service", "[Service]\nExecStart=/usr/lib/systemd/systemd-helper\n"),
        ];
        assert_eq!(unrun(&units, "run = \"/usr/lib/bluetooth/bluetoothd -n\"\n"), ["foo.service (/usr/bin/food)", "clean.timer (/usr/bin/foo-clean)"]);
        assert!(unrun(&[], "").is_empty());
    }
    use crate::srcinfo::SrcInfo;

    fn pkg(changes: &[&str], march: Option<&str>) -> Pkg {
        Pkg {
            base: "x".into(),
            dir: "/nonexistent".into(),
            info: SrcInfo::default(),
            settings: Settings {
                local_changes: changes.iter().map(|s| s.to_string()).collect(),
                march: march.map(String::from),
                ..Settings::new()
            },
            host: false,
            target: None,
            first: false,
            beside_first: false,
        }
    }

    #[test]
    fn the_chroots_settings_become_package_builds() {
        let dump = "CFLAGS=-march=skylake -O2\0MAKEFLAGS=-j12\0OPTIONS=strip !debug lto\0BUILDENV=!distcc ccache !check\0PURGE_TARGETS=usr/share/info/dir *.pod\0FFLAGS=-O2\0export:CCACHE_DIR=/compiler-cache/ccache\0export:KCFLAGS= -march=skylake\0";
        let (text, check) = builder_settings(&Config::default(), dump);
        let t: toml::Table = text.parse().unwrap();
        let b = t["build"].as_table().unwrap();
        assert_eq!(b["cflags"].as_str(), Some("-march=skylake -O2"));
        assert_eq!(b["options"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect::<Vec<_>>(), ["strip", "!debug", "lto", "ccache"]);
        assert_eq!(b["purge"].as_array().unwrap().len(), 2);
        assert_eq!(b["env"]["KCFLAGS"].as_str(), Some(" -march=skylake"));
        assert_eq!(b["env"]["FFLAGS"].as_str(), Some("-O2"));
        assert!(!check);
        assert!(!b.contains_key("service_inits") && !b.contains_key("bus_names"));
        assert!(builder_settings(&Config::default(), "BUILDENV=check\0").1);
        let cfg = Config { service_inits: Some(vec![]), bus_names: Some(false), ..Config::default() };
        let t: toml::Table = builder_settings(&cfg, dump).0.parse().unwrap();
        assert_eq!(t["build"]["service_inits"].as_array().map(Vec::len), Some(0));
        assert_eq!(t["build"]["bus_names"].as_bool(), Some(false));
    }

    fn flags_for_t(cfg: &Config, p: &Pkg) -> String {
        flags_for(cfg, p, false, false)
    }

    #[test]
    fn flags_as_clients_see_them() {
        let dir = std::env::temp_dir().join(format!("buildbot-flags-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let text = "CFLAGS=-march=pantherlake -O3\nLTOFLAGS=-flto=auto\nGOAMD64=\nOPTIONS=strip lto !debug\nBUILDENV=!distcc color !check\n";
        let m = parse_flags(text, &dir);
        assert_eq!((m["lto"].as_str(), m["tests"].as_str(), m["LTOFLAGS"].as_str()), ("on", "off", "-flto=auto"));
        assert!(!m.contains_key("GOAMD64") && !m.contains_key("OPTIONS"));
        std::fs::write(dir.join(".SRCINFO"), "pkgbase = x\n\toptions = !lto\n").unwrap();
        let m = parse_flags(text, &dir);
        assert!(m["lto"] == "off" && !m.contains_key("LTOFLAGS"), "the build file's !lto wins");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn host_builds_get_host_march_and_tests() {
        let cfg = panther();
        let mut p = pkg(&[], None);
        assert!(!runs_on_host(&cfg, &p));
        p.host = true;
        let f = flags_for(&cfg, &p, false, false);
        assert!(f.contains(&format!("-march={}", cfg.host_march)) && !f.contains("pantherlake") && !f.contains("!check"));
        assert!(runs_on_host(&cfg, &pkg(&[], Some("x86-64-v3"))));
    }

    #[test]
    fn host_system_gets_its_own_march_and_clients_keep_the_shared_one() {
        let cfg = Config { host_repo: true, host_system: true, host_march: "skylake".into(), host_tools_march: "x86-64-v3".into(), ..panther() };
        let mut tool = pkg(&[], None);
        tool.base = "gcc".into();
        assert!(flags_for(&cfg, &tool, false, false).contains("-march=x86-64-v3 "), "clients' host tools stay on the shared march");
        assert!(!runs_on_host(&cfg, &tool), "the host gets its own build of them");
        tool.host = true;
        assert!(flags_for(&cfg, &tool, false, false).contains("-march=skylake"));
        assert!(runs_on_host(&cfg, &pkg(&[], Some("x86-64-v3"))), "a package marked with the shared march runs on the host");
        assert!(can_use_host_march(&cfg, &pkg(&[], None)), "crashing builds fall back to the shared march");
        let same = Config { host_tools_march: String::new(), ..cfg.clone() };
        tool.host = false;
        assert!(runs_on_host(&same, &tool) && flags_for(&same, &tool, false, false).contains("-march=skylake "));
        let off = Config { host_system: false, ..cfg };
        assert!(runs_on_host(&off, &tool), "without host_system, host tools go in as built");
    }

    #[test]
    fn glibc_always_stock() {
        let cfg = panther();
        let mut p = pkg(&[], None);
        p.base = "glibc".into();
        let f = flags_for(&cfg, &p, false, false);
        assert!(!f.contains("semantic-interposition") && !f.contains("-march=") && !f.contains("!check"));
    }

    #[test]
    fn flags_extra() {
        let cfg = panther();
        let f = flags_for(&cfg, &pkg(&[], None), false, false);
        assert!(f.contains("export GOAMD64=v3") && f.contains("KCFLAGS=\" -march=pantherlake\""));
        assert!(f.contains("KRUSTFLAGS=\" -Ctarget-cpu=pantherlake\""));
        assert!(f.contains("FFLAGS=") && f.contains("-O3") && !f.contains("OPTIONS+=(!lto)"));
        assert!(f.contains("-fno-semantic-interposition") && f.contains("force-frame-pointers") && f.contains("!debug"));
        let mut llvm = pkg(&[], None);
        llvm.base = "llvm".into();
        assert!(flags_for(&cfg, &llvm, false, false).contains("OPTIONS+=(!lto)"));
        assert!(flags_for(&cfg, &pkg(&[], None), true, false).contains("OPTIONS+=(!lto)"));
        let mut stock = pkg(&[], None);
        stock.settings.stock_flags = true;
        let f = flags_for(&cfg, &stock, false, false);
        assert!(!f.contains("-march") && !f.contains("!check"));
        let o2 = Config { opt_level: "-O2".into(), ..panther() };
        assert!(!flags_for(&o2, &pkg(&[], None), false, false).contains("${CFLAGS/-O2/-O3}"));
    }

    #[test]
    fn flags_per_package() {
        let cfg = panther();
        let mut p = pkg(&[], None);
        assert!(flags_for(&cfg, &p, false, false).contains("export NATIVE_PGO=1"));
        p.settings.opt_level = Some("-Os".into());
        p.settings.extra_flags = "-fno-plt".into();
        p.settings.pgo = Some(false);
        let f = flags_for(&cfg, &p, false, false);
        assert!(f.contains("${CFLAGS/-O2/-Os}") && f.contains("opt-level=s") && !f.contains("-O2/-O3"));
        assert!(f.contains("CFLAGS=\"$CFLAGS -fno-plt\"") && f.contains("export NATIVE_PGO=0"));
        let off = Config { pgo: false, ..panther() };
        let mut q = pkg(&[], None);
        assert!(flags_for(&off, &q, false, false).contains("export NATIVE_PGO=0"));
        q.settings.pgo = Some(true);
        q.settings.stock_flags = true;
        assert!(flags_for(&off, &q, false, false).contains("export NATIVE_PGO=1"));
    }

    #[test]
    fn reads_real_packages() {
        // Uses this machine's package cache when the files are there.
        let cache = std::path::Path::new("/var/cache/native/pkg");
        let pick = |prefix: &str| {
            std::fs::read_dir(cache).ok()?.filter_map(|e| e.ok().map(|e| e.path())).find(|p| {
                let n = p.file_name().unwrap().to_string_lossy().to_string();
                n.starts_with(prefix) && crate::repo::is_package_file(&n)
            })
        };
        let cfg = Config { data_dir: std::env::temp_dir().join("buildbot-unit"), ..panther() };
        if let Some(f) = pick("openssl-4.") {
            let so = sonames(&cfg, std::slice::from_ref(&f)).unwrap();
            assert!(so.iter().any(|s| s.starts_with("libssl.so.")), "{so:?}");
            assert!(truncated_files(&[f]).is_empty());
        }
        if let Some(f) = pick("which-") {
            assert!(sonames(&cfg, &[f]).unwrap().is_empty());
        }
    }

    #[test]
    fn symbol_versions() {
        let out = "\
Dynamic section at offset 0x2d90 contains 30 entries:
 0x0000000000000001 (NEEDED)             Shared library: [libassuan.so.9]
 0x000000000000000e (SONAME)             Library soname: [libfoo.so.1]

Version symbols section '.gnu.version' contains 87 entries:
 Addr: 0x0000000000001a30  Offset: 0x00001a30  Link: 6 (.dynsym)
  000:   0 (*local*)       5 (LIBASSUAN_2.0)

Version definition section '.gnu.version_d' contains 2 entries:
 Addr: 0x00000000000026b8  Offset: 0x000026b8  Link: 4 (.dynstr)
  000000: Rev: 1  Flags: BASE  Index: 1  Cnt: 1  Name: libfoo.so.1
  0x001c: Rev: 1  Flags: none  Index: 2  Cnt: 1  Name: FOO_2.0

Version needs section '.gnu.version_r' contains 1 entries:
 Addr: 0x0000000000001ae0  Offset: 0x00001ae0  Link: 5 (.dynstr)
  0x0020: Version: 1  File: libassuan.so.9  Cnt: 1
  0x0030:   Name: LIBASSUAN_1.0  Flags: none  Version: 5
";
        assert_eq!(parse_dynamic(out, "(SONAME)"), ["libfoo.so.1", "libfoo.so.1@FOO_2.0"]);
        assert_eq!(parse_dynamic(out, "(NEEDED)"), ["libassuan.so.9", "libassuan.so.9@LIBASSUAN_1.0"]);
    }

    #[test]
    fn linker_paths() {
        assert!(is_linker_path("usr/lib/libxml2.so.16.1.0"));
        assert!(is_linker_path("usr/lib32/libz.so.1"));
        assert!(!is_linker_path("usr/lib/thunderbird/libxul.so"));
        assert!(!is_linker_path("usr/lib/python3.14/site-packages/foo.so"));
    }

    #[test]
    fn failure_kinds() {
        assert!(is_transient("error: failed retrieving file 'x' from y : The requested URL returned error: 502"));
        assert!(!is_transient("make: *** [Makefile:12: all] Error 2"));
        assert!(is_mold_failure("mold: error: undefined symbol: foo"));
        assert!(is_mold_failure("gcc: error: unrecognized command-line option '-fuse-ld=mold'"));
        assert!(!is_mold_failure("collect2: error: ld returned 1 exit status"));
        assert!(is_cache_failure("sccache: error: failed to execute compile"));
        assert!(is_ram_full("cp: error writing 'x.o': No space left on device"));
        assert!(is_signature_failure("package-build: foo-1.0.tar.xz.sig: no signature found"));
        assert!(!is_signature_failure("package-build: foo-1.0.tar.xz.sig: the signature doesn't match"));
        assert!(is_lto_failure("lto-wrapper: fatal error: gcc returned 1 exit status"));
        assert!(!is_lto_failure("error: expected ';'"));
        assert!(is_illegal_instruction("process didn't exit successfully: `/build/x/target/release/build/foo-1/build-script-build` (signal: 4, SIGILL: illegal instruction)"));
        assert!(!is_illegal_instruction("error[E0308]: mismatched types"));
        assert!(is_illegal_instruction("Incompatible processor. This Qt build requires the following features:\n    sha waitpkg gfni vaes"));
        assert!(is_illegal_instruction("./v8_context_snapshot_generator failed with exit code -4"));
        assert!(is_illegal_instruction("FAILED: [code=132] gen/foo.h"));
    }

    #[test]
    fn host_march_fallback() {
        let cfg = panther();
        assert!(can_use_host_march(&cfg, &pkg(&[], None)));
        // Already off the target's -march: nothing left to fall back to.
        assert!(!can_use_host_march(&cfg, &pkg(&[], Some("x86-64-v3"))));
        let mut gcc = pkg(&[], None);
        gcc.base = "gcc".into();
        assert!(!can_use_host_march(&cfg, &gcc));
        assert!(!can_use_host_march(&Config { host_can_run_target: true, ..panther() }, &pkg(&[], None)));
        // A host tool's tests run, unless turned off for it.
        assert!(runs_checks(&cfg, &gcc));
        gcc.settings.tests = Some(false);
        assert!(!runs_checks(&cfg, &gcc) && flags_for_t(&cfg, &gcc).contains("!check"));
    }

    #[test]
    fn flags() {
        let cfg = Config { makeflags: "-j8".into(), ..panther() };
        let f = flags_for_t(&cfg, &pkg(&[], None));
        assert!(f.contains("-march=pantherlake -mtune=pantherlake"));
        assert!(f.contains("!check"));
        // Build scripts and proc macros stay generic; only target code is tuned.
        assert!(f.contains("CARGO_TARGET_APPLIES_TO_HOST=false") && f.contains("-C target-cpu=pantherlake"));
        assert!(f.contains("KRUSTFLAGS=\" -Ctarget-cpu=pantherlake\"") && !f.contains("CARGO_BUILD_TARGET"));
        let f = flags_for(&cfg, &pkg(&[], None), false, true);
        assert!(!f.contains("-C target-cpu") && !f.contains("CARGO_TARGET_APPLIES_TO_HOST"));
        let mut off = pkg(&[], None);
        off.settings.rust_cpu = Some(false);
        assert!(!flags_for_t(&cfg, &off).contains("-C target-cpu"));
        let f = flags_for_t(&cfg, &pkg(&["rust-target"], None));
        assert!(f.contains("CARGO_BUILD_TARGET") && f.contains("target-cpu=pantherlake"));
        let f = flags_for_t(&cfg, &pkg(&[], Some("generic")));
        assert!(!f.contains("-march"));
        let mut gcc = pkg(&[], None);
        gcc.base = "gcc".into();
        let f = flags_for_t(&cfg, &gcc);
        assert!(f.contains("-march=x86-64-v3 -mtune=generic") && !f.contains("!check") && f.contains("target-cpu=x86-64-v3"));
        let cfg = Config { host_can_run_target: true, ..cfg };
        let f = flags_for_t(&cfg, &pkg(&[], None));
        assert!(!f.contains("!check") && f.contains("target-cpu=pantherlake"));
    }
}


#[cfg(test)]
mod own_deps {
    #[test]
    fn a_compiler_built_with_itself_gets_its_previous_release() {
        let info = crate::srcinfo::parse("pkgbase = go\n\tpkgver = 1\n\tpkgrel = 1\n\tmakedepends = git\n\tmakedepends = go\n\npkgname = go\n");
        let p = crate::tree::Pkg { base: "go".into(), dir: std::path::PathBuf::new(), info, settings: crate::settings::Settings::new(), host: false, target: None, first: false, beside_first: false };
        assert_eq!(super::build_deps(&p), ["git", "go"]);
        let split = crate::srcinfo::parse("pkgbase = a\n\tpkgver = 1\n\tpkgrel = 1\n\tmakedepends = cmake\n\npkgname = a\n\npkgname = b\n\tdepends = a\n");
        let p = crate::tree::Pkg { base: "a".into(), dir: std::path::PathBuf::new(), info: split, settings: crate::settings::Settings::new(), host: false, target: None, first: false, beside_first: false };
        assert_eq!(super::build_deps(&p), ["cmake"]);
    }
}
