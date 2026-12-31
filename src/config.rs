//! /etc/buildbot.toml — every setting has a default, so an empty file works.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// One more CPU to build every package for.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub name: String,
    /// Its -march (a CPU name, or a level such as x86-64-v3).
    pub march: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Client only: SSH target of the build server (e.g. "root@homeserver").
    /// When set, tree commands run there; `install` and `track` run here.
    /// The client settings belong in native.toml's `[buildbot]` section (see
    /// `with_client`); here they're still read.
    pub server: String,
    /// Client only: how to run buildbot on the server.
    pub remote_command: String,
    /// Client only: `buildbot track` sends the server this machine's package
    /// list, so the tree drops what no client has any more.
    pub track_installed: bool,
    /// Where the tree, repo, chroot, logs and state live.
    pub data_dir: PathBuf,
    /// Name of the published repo.
    pub repo_name: String,
    /// Unprivileged user that builds run as.
    pub build_user: String,
    /// GCC -march / -mtune for C and C++.
    pub march: String,
    /// Rust target-cpu. Empty means "same as march".
    pub rust_target_cpu: String,
    /// Can the build host run code built for `march`? If not, test suites are
    /// skipped and Rust's target-cpu is only applied to packages fixed with
    /// `buildbot rust-fix` (see docs/HOW-IT-WORKS.md).
    pub host_can_run_target: bool,
    /// When the host can't run target code: -march for `host_tools`, the
    /// packages that get executed during other builds (compilers,
    /// interpreters, build tools). Must run on both the build host and client.
    pub host_march: String,
    /// Globs of packages built with `host_march` instead of `march` when the
    /// host can't run target code. Their test suites still run.
    pub host_tools: Vec<String>,
    /// When the host can't run target code: keep a second repo
    /// (`<repo_name>-host`, never published to clients) of `host_march`
    /// builds of everything the build chroot installs, so builds run on
    /// builds the host can run.
    pub host_repo: bool,
    /// The host repo's name. Empty: `<repo_name>-host`.
    pub host_repo_name: String,
    /// With `host_repo`: the host repo is also the build host's own system.
    /// What the host installs (its native database, plus `host_packages`)
    /// joins the host repo's set and counts as a client for dropping.
    pub host_system: bool,
    /// Package names the build host's system should have, one per line
    /// (`#` comments): with `host_system`, kept and built for the host even
    /// before the host installs them.
    pub host_packages: PathBuf,
    /// -march for `host_tools` in the clients' repo, and for builds that
    /// crash running their own programs: it must run on the build host and
    /// every client. Empty means `host_march`.
    pub host_tools_march: String,
    /// Packages whose every new version goes through staging, because even
    /// minor releases break dependents (new module/ABI paths).
    pub always_stage: Vec<String>,
    /// MAKEFLAGS for builds. Empty means -j<number of CPUs>, with `max_load`.
    pub makeflags: String,
    /// How many packages build at once. Each gets its own copy of the
    /// chroot; a package waits while one it needs is still building, and one
    /// with `alone = true` in its SETTINGS builds with nothing beside it.
    pub parallel_builds: usize,
    /// Builds start no new compiler jobs while the load average is above
    /// this (make's -l). 0: no limit.
    pub max_load: f32,
    /// CPU and disk priority of buildbot and everything it builds: "idle"
    /// (builds only take what nothing else on the machine wants) or "normal".
    pub build_priority: String,
    /// Daemon: start builds only inside this window of the day, local time:
    /// "22:00-07:00" (past midnight) or "09:00-17:00". Empty: any time. A
    /// build that runs always finishes; commands run by hand aren't held.
    pub build_hours: String,
    /// Daemon: "wait" starts no build while the machine runs on battery,
    /// "build" builds anyway. Held like `build_hours`.
    pub on_battery: String,
    /// `buildbot new`: the name on the `# Maintainer:` line of the build
    /// files it writes. Empty: no such line.
    pub maintainer: String,
    /// Daemon: at each release check, also look for newer revisions of
    /// packages added from a hub, and list them under "Needs you". They are
    /// never taken without `buildbot add` showing the difference.
    pub hub_updates: bool,
    /// The official tree: the git repository of build files (one directory
    /// per package) whose changes come into the packages here that were
    /// taken from it. https, or the path of a local repository. Empty:
    /// nothing is followed.
    pub tree_upstream: String,
    /// The public OpenPGP key (a file with exactly one) the official tree is
    /// signed with: only what a commit signed by it covers is taken. Empty:
    /// whoever can push to `tree_upstream` is trusted.
    pub tree_key: PathBuf,
    /// `buildbot add` asks before it puts more than this many packages of
    /// the official tree in at once (a package with all it needs that the
    /// tree lacks); 0: never asks.
    pub add_ask_over: usize,
    /// RAM (tmpfs) each build starts with, e.g. "10G"; empty: on disk. It
    /// grows while the machine has memory to spare (8G stays free); a build
    /// that fills it anyway builds again on disk and gets `tmpfs = false`.
    pub tmpfs_builds: String,
    /// Compiler caches: ccache for C and C++, sccache for Rust, kept in
    /// `<data_dir>/cache`. Rebuilds (a pkgrel bump, an autofix retry) then
    /// skip most compiling.
    pub compiler_cache: bool,
    /// Largest size of each compiler cache, e.g. "50G".
    pub compiler_cache_size: String,
    /// Link with mold, which links much faster than ld. A build that fails
    /// at the link builds again with the default linker and gets `mold = false`.
    pub mold: bool,
    /// Packages that need each other to be built: build some of them once
    /// without the others (`bootstrap_without` in their build files), the
    /// rest with those, then the first ones again in full. Off: they are
    /// built in order like any other, and fail for what isn't there yet.
    pub first_builds: bool,
    /// Machines that take C and C++ compiles off this one, through distcc:
    /// `host`, `host:port`, each with `/N` for how many at once (4 without).
    /// Empty: every compile runs here.
    pub distcc_hosts: Vec<String>,
    /// How many old versions of each package to keep in the repo.
    pub keep_versions: usize,
    /// Days to keep the files of a package that left the tree (and source
    /// downloads nothing uses any more) before deleting them.
    pub dropped_retention_days: u64,
    /// Daemon: seconds between upstream checks.
    pub check_interval_secs: u64,
    /// Keep the tree's history in git: a commit for every change buildbot makes
    /// (and one for hand edits), saying what changed and why.
    pub tree_history: bool,
    /// Your own rules for automatic build fixes, in place of the built-in
    /// ones (autofix.toml in the source). A missing file means the built-in
    /// rules; an empty path turns automatic fixes off.
    pub autofix_rules: PathBuf,
    /// Kill a build whose log shows no output for this long (0 = never).
    /// A big LTO link can be silent for about an hour.
    pub silence_timeout_secs: u64,
    /// Kill a build that runs longer than this in total (0 = never).
    pub build_timeout_secs: u64,
    /// "-O3" or "-O2" (the base flags'). A few packages misbehave with -O3:
    /// `buildbot set <pkg> flags stock` for those.
    pub opt_level: String,
    /// Profile-guided builds, where a build file has one (Firefox, Python...):
    /// they build twice and run a workload between. `buildbot set <pkg> pgo`
    /// overrides it for one package.
    pub pgo: bool,
    /// GOAMD64 level for Go builds ("" = leave Go alone). Panther Lake: v3.
    pub goamd64: String,
    /// Extra speed flags for tuned builds.
    pub perf_cflags: String,
    /// Keep the base flags' frame pointers (for profiling; costs ~1-2%).
    pub frame_pointers: bool,
    /// Build -debug packages.
    pub debug_packages: bool,
    /// Packages built with LTO off from the start (known LTO trouble).
    pub lto_off: Vec<String>,
    /// Packages that may lose a setuid or setgid program from one build to
    /// the next. Any other package that does isn't published.
    pub may_lose_setuid: Vec<String>,
    /// When a source's PGP key can't be fetched from anywhere, build without
    /// its signature check (checksums still verified). No effect yet:
    /// package-build has no option to leave the check out, so such a build
    /// fails at it.
    pub skip_pgp_on_missing_key: bool,
    /// Where packages put init-sv's services and schedule-daemon's jobs. A
    /// build whose systemd unit runs a program none of its files there runs
    /// is rejected, not published. Empty: no check.
    pub service_dirs: Vec<String>,
    /// Such a unit is left out instead (the package's strip_units setting)
    /// and the build runs again: the program then doesn't start at boot.
    pub strip_unserviced_units: bool,
    /// Appended to CFLAGS/CXXFLAGS for every tuned build. Off by default.
    /// For old C code that newer GCC rejects:
    /// "-Wno-error=incompatible-pointer-types -Wno-error=discarded-qualifiers -Wno-error=implicit-function-declaration"
    pub extra_cflags: String,
    /// `[base_flags]`: the flags every build starts from, before tuning.
    pub base_flags: crate::baseflags::BaseFlags,
    /// Delete build logs older than this many days (0 = keep forever).
    pub log_retention_days: u64,
    /// How many upstream checks run at once (buildbot asks with git, curl
    /// and jq). Keep this low: ftp.gnu.org returns nothing when hit hard.
    pub release_check_concurrency: usize,
    /// A package whose release check has failed for this many days is listed
    /// under "Needs you" in `buildbot status` (0 = never).
    pub release_check_alert_days: u64,
    /// Optional file with a GitHub token for upstream checks, as TOML:
    /// `[keys]` then `github = "<token>"`.
    pub release_check_keyfile: Option<PathBuf>,
    /// Keyservers for PGP keys of upstream sources, tried in order.
    pub keyservers: Vec<String>,
    /// Sign packages and each repo's index.toml with buildbot's key.
    pub sign: bool,
    /// How the build chroot reaches buildbot's own repo. Empty = the repo
    /// directory as file://; or a server, e.g. "http://127.0.0.1:8081/buildbot".
    pub chroot_repo_server: String,
    /// Installed in every build chroot besides base-devel.
    pub chroot_with: Vec<String>,
    /// The build chroot's base: the tree package that brings the build
    /// tools.
    pub chroot_base: String,
    /// The native that sets up and updates the build chroots (it runs here,
    /// on the build host, with --root).
    pub native: PathBuf,
    /// The package-build that runs every build, copied into each build's
    /// chroot.
    pub package_build: PathBuf,
    /// The inits package-build makes a package's services for, `[]` for
    /// none (unset: its own default).
    pub service_inits: Option<Vec<String>>,
    /// Whether package-build makes names for bus-daemon (unset: its own
    /// default).
    pub bus_names: Option<bool>,
    /// Further CPU targets (`[[target]]`): each gets a repo of its own, named
    /// as the target is, with every package of the clients' repo, built for
    /// its `march`.
    pub target: Vec<Target>,
    /// Where the range of 65536 user and group ids starts that a package's
    /// files may belong to while package-build packs them. Nothing else on
    /// the build host should use it.
    pub package_ids_start: u32,
    /// More settings for the chroot's native.toml, over buildbot's own: e.g.
    /// `stand_in = { systemd = [] }` so a build that asks for systemd
    /// (for its .pc file) goes on without it.
    pub chroot_native: toml::Table,
    /// Built first, in this order, and smoke-tested before anything else.
    pub toolchain: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            server: String::new(),
            remote_command: "buildbot".into(),
            track_installed: true,
            data_dir: "/var/lib/buildbot".into(),
            repo_name: "buildbot".into(),
            build_user: "buildbot".into(),
            march: "x86-64-v3".into(),
            rust_target_cpu: String::new(),
            host_can_run_target: true,
            host_march: "x86-64-v3".into(),
            host_tools: [
                "gcc", "glibc", "binutils", "linux-api-headers", "make", "cmake", "meson", "ninja",
                "python", "perl", "ruby", "lua*", "tcl", "nodejs*", "go", "rust", "llvm*", "clang",
                "bash", "coreutils", "sed", "grep", "gawk", "findutils", "diffutils", "patch", "tar",
                "gzip", "xz", "zstd", "bzip2", "m4", "bison", "flex", "gettext", "pkgconf", "file",
                "texinfo", "libtool", "git", "curl", "openssl", "zlib", "jdk*-openjdk",
            ]
            .map(String::from)
            .to_vec(),
            host_repo: false,
            host_repo_name: String::new(),
            host_system: false,
            host_packages: "/etc/buildbot-host-packages".into(),
            host_tools_march: String::new(),
            always_stage: ["python", "perl", "ruby", "lua*", "ocaml", "ghc", "boost"]
                .map(String::from)
                .to_vec(),
            makeflags: String::new(),
            parallel_builds: 1,
            max_load: 0.0,
            build_priority: "idle".into(),
            build_hours: String::new(),
            on_battery: "build".into(),
            maintainer: String::new(),
            hub_updates: false,
            tree_upstream: String::new(),
            tree_key: PathBuf::new(),
            add_ask_over: 25,
            tmpfs_builds: String::new(),
            compiler_cache: false,
            compiler_cache_size: "50G".into(),
            mold: false,
            first_builds: true,
            distcc_hosts: vec![],
            keep_versions: 3,
            dropped_retention_days: 14,
            check_interval_secs: 3600,
            tree_history: true,
            autofix_rules: PathBuf::from("/etc/buildbot/autofix.toml"),
            silence_timeout_secs: 4 * 3600,
            build_timeout_secs: 0,
            opt_level: "-O3".into(),
            pgo: true,
            goamd64: "v3".into(),
            perf_cflags: "-fno-semantic-interposition".into(),
            frame_pointers: false,
            debug_packages: false,
            lto_off: vec!["llvm*".into(), "rust".into()],
            may_lose_setuid: vec![],
            skip_pgp_on_missing_key: true,
            service_dirs: vec!["/usr/lib/supervisor".into(), "/etc/supervisor".into(), "/etc/schedule-daemon".into()],
            strip_unserviced_units: true,
            extra_cflags: String::new(),
            base_flags: Default::default(),
            log_retention_days: 30,
            release_check_concurrency: 4,
            release_check_alert_days: 3,
            release_check_keyfile: None,
            keyservers: vec!["hkps://keyserver.ubuntu.com".into(), "hkps://keys.openpgp.org".into()],
            sign: true,
            chroot_repo_server: String::new(),
            chroot_with: vec![],
            chroot_base: "base-devel".into(),
            native: "native".into(),
            package_build: "/usr/bin/package-build".into(),
            service_inits: None,
            bus_names: None,
            target: vec![],
            package_ids_start: 3_000_000,
            chroot_native: toml::Table::new(),
            toolchain: ["linux-api-headers", "glibc", "binutils", "gcc"]
                .map(String::from)
                .to_vec(),
        }
    }
}

/// One machine of `distcc_hosts`.
#[derive(Debug, Clone, PartialEq)]
pub struct Helper {
    pub host: String,
    pub port: Option<u16>,
    /// How many compiles it is sent at once.
    pub slots: u32,
}

impl Helper {
    /// `host`, `host:port`, `host/N` or `host:port/N`.
    pub fn parse(entry: &str) -> Result<Helper> {
        let bad = |why: &str| anyhow::anyhow!("{entry:?} isn't a compile helper: {why} (host, host:port, host/8 or host:3632/8)");
        let (at, slots) = match entry.split_once('/') {
            Some((at, n)) => (at, n.parse::<u32>().ok().filter(|n| *n > 0).ok_or_else(|| bad("what follows the / must be a number above 0"))?),
            None => (entry, 4),
        };
        let (host, port) = match at.split_once(':') {
            Some((host, p)) => (host, Some(p.parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(|| bad("the port must be a number from 1 to 65535"))?)),
            None => (at, None),
        };
        if host.is_empty() || !host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_') {
            return Err(bad("the host must be a name or an IPv4 address"));
        }
        Ok(Helper { host: host.into(), port, slots })
    }

    /// As distcc names it in DISTCC_HOSTS.
    pub fn spec(&self) -> String {
        match self.port {
            Some(p) => format!("{}:{p}/{}", self.host, self.slots),
            None => format!("{}/{}", self.host, self.slots),
        }
    }
}

impl Config {
    /// Load the config file. A missing file means "all defaults".
    pub fn load(path: &Path) -> Result<Config> {
        if !path.exists() {
            return Ok(Config::default());
        }
        let text = std::fs::read_to_string(path)?;
        let cfg: Config = toml::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
        let mut seen = std::collections::BTreeSet::new();
        for t in &cfg.target {
            let plain = !t.name.is_empty() && t.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            let taken = [cfg.repo_name.clone(), cfg.host_repo_name(), cfg.staging_name(), cfg.first_name()].contains(&t.name);
            if !plain || t.march.is_empty() || taken || !seen.insert(&t.name) {
                anyhow::bail!("{}: a [[target]] needs a name of its own (letters, digits, - and _; no other repo's) and a march", path.display());
            }
        }
        for entry in &cfg.distcc_hosts {
            Helper::parse(entry).with_context(|| format!("{}: distcc_hosts", path.display()))?;
        }
        if !cfg.build_hours.is_empty() {
            crate::schedule::Hours::parse(&cfg.build_hours).with_context(|| format!("{}: build_hours", path.display()))?;
        }
        if !cfg.tree_upstream.is_empty() {
            crate::official::check_address(&cfg.tree_upstream).with_context(|| path.display().to_string())?;
        }
        if !["wait", "build"].contains(&cfg.on_battery.as_str()) {
            anyhow::bail!("{}: on_battery: {:?} isn't \"wait\" or \"build\"", path.display(), cfg.on_battery);
        }
        Ok(cfg)
    }

    /// The client settings from `[buildbot]` in native's config, over this
    /// file's: native talks to buildbot, so a client needs no buildbot.toml. A
    /// machine running buildbot itself has no `server` there.
    pub fn with_client(mut self, native: &Path) -> Result<Config> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Client {
            server: Option<String>,
            remote_command: Option<String>,
            track_installed: Option<bool>,
        }
        let Ok(text) = std::fs::read_to_string(native) else { return Ok(self) };
        let table: toml::Table = toml::from_str(&text).with_context(|| format!("reading {}", native.display()))?;
        // `[forge]`: the section's name in older files.
        let Some(section) = table.get("buildbot").or_else(|| table.get("forge")) else { return Ok(self) };
        let c: Client = section.clone().try_into().with_context(|| format!("[buildbot] in {}", native.display()))?;
        if let Some(v) = c.server {
            self.server = v;
        }
        if let Some(v) = c.remote_command {
            self.remote_command = v;
        }
        if let Some(v) = c.track_installed {
            self.track_installed = v;
        }
        Ok(self)
    }

    pub fn is_host_tool(&self, base: &str) -> bool {
        !self.host_can_run_target && self.host_tools.iter().any(|g| crate::util::glob_match(g, base))
    }

    /// Builds for the build host get a repo of their own.
    /// What the build chroot has besides `chroot_base`: `chroot_with`, and the
    /// tools `compiler_cache`, `mold` and `distcc_hosts` need.
    pub fn chroot_tools(&self) -> Vec<String> {
        let mut v = self.chroot_with.clone();
        if self.compiler_cache {
            v.extend(["ccache".to_string(), "sccache".to_string()]);
        }
        if self.mold {
            v.push("mold".into());
        }
        if !self.distcc_hosts.is_empty() {
            v.push("distcc".into());
        }
        v.dedup();
        v
    }

    /// The machines in `distcc_hosts`.
    pub fn helpers(&self) -> Vec<Helper> {
        self.distcc_hosts.iter().filter_map(|e| Helper::parse(e).ok()).collect()
    }

    /// The window of `build_hours`; None: builds start at any time.
    pub fn hours(&self) -> Option<crate::schedule::Hours> {
        crate::schedule::Hours::parse(&self.build_hours).ok()
    }

    pub fn uses_host_repo(&self) -> bool {
        self.host_repo && !self.host_can_run_target
    }

    /// The host repo is also the build host's own system (`host_system`).
    pub fn uses_host_system(&self) -> bool {
        self.uses_host_repo() && self.host_system
    }

    /// -march that runs on the build host and every client.
    pub fn shared_march(&self) -> &str {
        if self.host_tools_march.is_empty() { &self.host_march } else { &self.host_tools_march }
    }

    pub fn always_stages(&self, base: &str) -> bool {
        self.always_stage.iter().any(|g| crate::util::glob_match(g, base))
    }

    pub fn rust_cpu(&self) -> &str {
        if self.rust_target_cpu.is_empty() { &self.march } else { &self.rust_target_cpu }
    }

    // --- Paths under data_dir ---------------------------------------------
    pub fn tree(&self) -> PathBuf { self.data_dir.join("tree") }
    pub fn state_file(&self) -> PathBuf { self.data_dir.join("state/state.json") }
    pub fn logs(&self) -> PathBuf { self.data_dir.join("logs") }
    /// Every repo's directory is under this one, by the repo's name.
    pub fn repos(&self) -> PathBuf { self.data_dir.join("repo") }
    pub fn repo(&self) -> PathBuf { self.repos().join(&self.repo_name) }
    /// The `host_march` builds the build chroot installs (see `host_repo`).
    pub fn host_repo_dir(&self) -> PathBuf { self.repos().join(self.host_repo_name()) }
    pub fn staging(&self) -> PathBuf { self.data_dir.join("staging") }
    /// Holds `root/` (the master build chroot) and per-build copies.
    pub fn chroot(&self) -> PathBuf { self.data_dir.join("chroot") }
    /// Scratch space owned by the build user.
    pub fn work(&self) -> PathBuf { self.data_dir.join("work") }
    /// Downloaded sources, shared between builds.
    pub fn sources(&self) -> PathBuf { self.data_dir.join("sources") }
    /// Keyring for verifying upstream source signatures (build user's).
    pub fn build_gnupg(&self) -> PathBuf { self.data_dir.join("gnupg-build") }
    /// buildbot's own signing key.
    pub fn signing_gnupg(&self) -> PathBuf { self.data_dir.join("gnupg-signing") }
    pub fn lock_file(&self) -> PathBuf { self.data_dir.join("state/lock") }
    pub fn needed_cache(&self) -> PathBuf { self.data_dir.join("state/elf-needed.json") }
    pub fn sonames_cache(&self) -> PathBuf { self.data_dir.join("state/elf-sonames.json") }
    /// A further target's repo: its directory and the name clients know it by.
    pub fn target_repo(&self, t: &Target) -> (PathBuf, String) {
        (self.repos().join(&t.name), t.name.clone())
    }
    pub fn host_repo_name(&self) -> String {
        if !self.host_repo_name.is_empty() {
            return self.host_repo_name.clone();
        }
        format!("{}-host", self.repo_name)
    }
    pub fn staging_name(&self) -> String {
        format!("{}-staging", self.repo_name)
    }
    /// The repo of first builds, which only the builds of its run see.
    pub fn first_name(&self) -> String {
        format!("{}-first", self.repo_name)
    }
    /// The run that opens a loop of packages that need each other: its first
    /// builds, its full ones, and what they are (see `first.rs`).
    pub fn first_builds_dir(&self) -> PathBuf { self.data_dir.join("first-builds") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_settings_come_from_natives_buildbot_section() {
        let dir = std::env::temp_dir().join(format!("buildbot-client-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let native = dir.join("native.toml");
        std::fs::write(&native, "downloads = 4\n[buildbot]\nserver = \"me@box\"\nremote_command = \"sudo buildbot\"\n").unwrap();
        let c = Config::default().with_client(&native).unwrap();
        assert_eq!((c.server.as_str(), c.remote_command.as_str(), c.track_installed), ("me@box", "sudo buildbot", true));
        std::fs::write(&native, "downloads = 4\n").unwrap();
        assert!(Config::default().with_client(&native).unwrap().server.is_empty());
        std::fs::write(&native, "[buildbot]\nsevrer = \"x\"\n").unwrap();
        assert!(Config::default().with_client(&native).is_err());
        assert!(Config::default().with_client(&dir.join("missing.toml")).unwrap().server.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn distcc_hosts_are_checked_when_the_config_is_read() {
        let specs = |entries: &[&str]| entries.iter().map(|e| Helper::parse(e).map(|h| h.spec()).unwrap_or_else(|e| format!("{e:#}"))).collect::<Vec<_>>();
        assert_eq!(specs(&["xps", "xps:3633", "10.0.0.7/8", "big-box.lan:3632/12"]), ["xps/4", "xps:3633/4", "10.0.0.7/8", "big-box.lan:3632/12"]);
        for entry in ["", "/8", "xps/0", "xps/many", "xps:0", "xps:port/8", "xps:3632:1", "x ps", "xps;reboot", "[::1]:3632"] {
            let e = Helper::parse(entry).unwrap_err().to_string();
            assert!(e.starts_with(&format!("{entry:?} isn't a compile helper")), "{e}");
        }
        let dir = std::env::temp_dir().join(format!("buildbot-helpers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("buildbot.toml");
        std::fs::write(&file, "distcc_hosts = [\"xps/8\", \"mini:3633\"]\n").unwrap();
        let c = Config::load(&file).unwrap();
        assert_eq!(c.helpers().iter().map(|h| h.slots).sum::<u32>(), 12);
        assert!(c.chroot_tools().contains(&"distcc".to_string()));
        std::fs::write(&file, "distcc_hosts = [\"xps/8\", \"mini/lots\"]\n").unwrap();
        let e = format!("{:#}", Config::load(&file).unwrap_err());
        assert!(e.contains("distcc_hosts") && e.contains("\"mini/lots\" isn't a compile helper"), "{e}");
        assert!(Config::default().helpers().is_empty() && !Config::default().chroot_tools().contains(&"distcc".to_string()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn builds_start_any_time_unless_told_otherwise() {
        let d = Config::default();
        assert_eq!((d.build_hours.as_str(), d.on_battery.as_str(), d.hours()), ("", "build", None));
        let dir = std::env::temp_dir().join(format!("buildbot-schedule-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("buildbot.toml");
        std::fs::write(&file, "march = \"znver4\"\n").unwrap();
        let c = Config::load(&file).unwrap();
        assert_eq!((c.build_hours.as_str(), c.on_battery.as_str()), ("", "build"));
        std::fs::write(&file, "build_hours = \"22:00-07:00\"\non_battery = \"wait\"\n").unwrap();
        let c = Config::load(&file).unwrap();
        assert_eq!((c.hours().map(|h| (h.start, h.end)), c.on_battery.as_str()), (Some((1320, 420)), "wait"));
        std::fs::write(&file, "build_hours = \"22:00-25:00\"\n").unwrap();
        let e = format!("{:#}", Config::load(&file).unwrap_err());
        assert!(e.contains("build_hours") && e.contains("\"22:00-25:00\" isn't a time window"), "{e}");
        std::fs::write(&file, "on_battery = \"sleep\"\n").unwrap();
        let e = format!("{:#}", Config::load(&file).unwrap_err());
        assert!(e.contains("on_battery: \"sleep\" isn't \"wait\" or \"build\""), "{e}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn generic_unless_told_otherwise() {
        let d = Config::default();
        assert_eq!((d.march.as_str(), d.host_can_run_target), ("x86-64-v3", true));
    }
}
