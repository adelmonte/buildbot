//! buildbot — a personal source-based package builder.
//! See README.md for the why and docs/HOW-IT-WORKS.md for the how.

mod autofix;
mod build;
mod cancel;
mod client;
mod config;
mod daemon;
mod files;
mod first;
#[cfg(test)]
mod first_tests;
mod follow;
#[cfg(test)]
mod follow_tests;
mod hub;
#[cfg(test)]
mod hub_tests;
mod baseflags;
mod index;
mod jobs;
mod loops;
mod merge;
mod new;
mod official;
mod pin;
mod releases;
mod upstream;
mod ops;
mod settings;
mod queue;
mod schedule;
mod repo;
mod signed;
mod srcinfo;
mod state;
mod status;
mod track;
mod tree;
mod ui;
mod treegit;
mod util;

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use config::Config;
use releases::Status;
use state::{Lock, State};
use std::path::PathBuf;
use std::process::Command;
use tree::Tree;

#[derive(Parser)]
#[command(name = "buildbot", version, propagate_version = true, about = "Your own tree of build files, built native, served as one repo", styles = help_styles())]
struct Cli {
    /// Config file
    #[arg(long, global = true, env = "BUILDBOT_CONFIG", default_value = "/etc/buildbot.toml")]
    config: PathBuf,
    /// native's config: its [buildbot] section holds a client's settings
    #[arg(long, global = true, env = "NATIVE_CONFIG", default_value = "/etc/native.toml")]
    native_config: PathBuf,
    /// Colors: auto (on a terminal), always or never
    #[arg(long, global = true, hide = true, default_value = "auto")]
    #[allow(dead_code)]
    color: String,
    /// Start a command that builds and return at once (`buildbot log` follows it)
    #[arg(long, global = true)]
    detach: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum QueueCmd {
    /// Run this waiting command first (its number in `buildbot queue`, or a package it builds)
    ///
    /// Moves a command that is already waiting to the front of the queue. It
    /// runs as soon as buildbot is free; whatever is running now isn't stopped.
    /// To put a new build at the front, use `buildbot build <pkg> --next`.
    Next {
        /// Its number, or a package its command builds
        #[arg(value_name = "N|PKG")]
        which: String,
    },
    /// Take waiting commands out (their numbers in `buildbot queue`, or packages they build)
    ///
    /// The commands are deleted and never come back by themselves; type one
    /// again to queue it again. Dropping a queued build doesn't stop a package
    /// from being built: the daemon's next cycle still builds any package
    /// whose version isn't published yet. The queued build only got it done
    /// sooner.
    Drop {
        #[arg(required = true, value_name = "N|PKG")]
        which: Vec<String>,
    },
    /// Take every waiting command out
    ///
    /// Like `buildbot queue drop` with every number. The command running now
    /// isn't touched.
    Clear,
}

#[derive(Subcommand)]
enum Cmd {
    /// One-time setup: build user, directories, signing key, empty repo, chroot
    ///
    /// Prints the signing key's fingerprint: clients check it before they
    /// trust the repo. Running it again only creates what's missing.
    Init,
    /// Put package directories into the tree
    ///
    /// Each directory holds a package.build and whatever it uses (patches, an
    /// release-check.toml, a SETTINGS file) and becomes tree/<pkgbase>/,
    /// replacing what was there; the package keeps its SETTINGS unless the
    /// directory brings one. On a client the directories are sent to the
    /// server. The next cycle (or `buildbot build`) builds what changed.
    ///
    /// A submission's page on a hub (https://<hub>/submissions/<name>) works
    /// too: buildbot downloads it, shows how it differs from the tree's copy
    /// and asks before it goes in. Run it again for a newer revision
    /// (hub_updates in /etc/buildbot.toml has the daemon look for those).
    ///
    /// With an official tree (tree_upstream in /etc/buildbot.toml) a name that
    /// is no directory here, or a package's page in that tree, puts its copy
    /// into the tree, with what it needs that the tree lacks. It follows the
    /// official tree from then on, and so does a directory that is its copy
    /// (see `buildbot follow`). @NAME adds one of that tree's bundles, such as
    /// a desktop environment's packages; a bare @ lists them.
    ///
    /// When that would put more than add_ask_over packages in at once, it
    /// lists them and asks first.
    Add {
        #[arg(required = true, value_name = "DIR|NAME|@BUNDLE|URL")]
        dirs: Vec<PathBuf>,
        /// Take them however many come with it, without asking
        #[arg(long, short)]
        yes: bool,
    },
    /// Write a new build file from a project's newest release
    ///
    /// Give it the project's page: GitHub, GitLab (gitlab.com and sites like
    /// gitlab.freedesktop.org, gitlab.gnome.org, invent.kde.org), Codeberg or
    /// another Gitea/Forgejo site, PyPI, crates.io or npm; or a direct
    /// download with --pkgver. It finds the newest release, downloads it once
    /// for its checksum and to see what builds it (Cargo, meson, CMake,
    /// autotools, Python, Go, npm), and writes package.build and the
    /// release-check.toml that follows the same site, so buildbot keeps it
    /// updated. --type bin repackages a GitHub project's ready-made Linux
    /// download instead (name it <name>-bin). It shows the build file and asks
    /// before adding it to the tree: y adds it, e opens it in your editor
    /// first. --draft only writes <name>/ here, to read and change; then
    /// `buildbot add <name>`.
    New {
        name: String,
        url: String,
        /// rust, meson, cmake, autotools, python, go, or bin (default: worked out from the source)
        #[arg(long = "type")]
        kind: Option<String>,
        /// This version, not the newest
        #[arg(long, value_name = "VERSION")]
        pkgver: Option<String>,
        /// Only write <name>/, to read and change, and add it yourself later
        #[arg(long)]
        draft: bool,
        /// Add it without showing it or asking
        #[arg(short, long, conflicts_with = "draft")]
        yes: bool,
        /// Where --draft writes the <name>/ directory (default: here)
        #[arg(long, value_name = "DIR")]
        into: Option<PathBuf>,
        /// Package the newest commit of the git repository, not a release, and follow it
        #[arg(long, conflicts_with = "pkgver")]
        git: bool,
        /// Follow this branch, not the default one (implies --git)
        #[arg(long, conflicts_with = "pkgver")]
        branch: Option<String>,
        /// Stay at this commit or tag (implies --git; see `buildbot unpin`)
        #[arg(long, conflicts_with = "pkgver")]
        commit: Option<String>,
        /// What `buildbot new` does now anyway
        #[arg(long, hide = true)]
        add: bool,
    },
    /// Take the official tree's changes to a package, and settle the ones that wait
    ///
    /// Each cycle the daemon fetches the official tree (tree_upstream in
    /// /etc/buildbot.toml) and takes its changes to every package that follows
    /// it: as they are into an unedited one, merged into an edited one. Version
    /// bumps buildbot made itself aren't edits. A change that clashes with
    /// yours is left out and listed under "Needs you" in `buildbot status`;
    /// one that doesn't build is rolled back.
    ///
    /// Without an option: how a package stands with the official tree. One
    /// that doesn't say where it is from isn't touched: this shows how it
    /// differs from the official copy and asks whether to follow it.
    ///
    /// `buildbot set <pkg> follow off` keeps the changes out, `buildbot diff`
    /// shows yours against the official copy.
    Follow {
        pkgs: Vec<String>,
        /// Take the change that waits now, whatever the package's policy
        #[arg(long, group = "what")]
        take: bool,
        /// Yours stays as it is and counts as up to date with the official copy
        #[arg(long, group = "what")]
        mine: bool,
        /// Put the official copy in place of yours (a newer version stays)
        #[arg(long, group = "what")]
        official: bool,
        /// Follow it without asking
        #[arg(long, group = "what")]
        yes: bool,
        /// Go on with an official tree whose history was rewritten: its new head
        #[arg(long, value_name = "COMMIT", group = "what", conflicts_with = "pkgs")]
        history: Option<String>,
    },
    /// Your copy of a package against the official tree's
    ///
    /// Lines with - are the official copy's, lines with + yours. SETTINGS and
    /// keys/ are the server's own and left out.
    Diff { pkg: String },
    /// What `add` sends the server: one package directory, as a tar on stdin
    #[command(hide = true)]
    Receive,
    /// Remove packages from the tree and the repo
    ///
    /// A build of the package that is running stops. Its files are deleted
    /// after dropped_retention_days. While buildbot is busy the command is
    /// queued (see `buildbot queue`).
    Drop { pkgs: Vec<String> },
    /// List the tree
    List {
        /// Only the names of packages built without running their tests
        #[arg(long)]
        untested: bool,
    },
    /// What's running now, followed live, or the last command's output; with a package, its newest build log
    ///
    /// Commands that build (`build`, `retry`, `bump`, `stage`, `verify`,
    /// `cycle`, `host`, `target`, `toolchain`, `chroot`) run on the build
    /// server by themselves; the terminal that started one only follows it.
    /// Ctrl+C there, or a lost connection, leaves it running. This follows it
    /// again, from any machine. `buildbot stop` ends it.
    ///
    /// While the daemon builds, this follows the package it builds. With
    /// nothing running it shows how the last command run by hand ended.
    Log {
        pkg: Option<String>,
        /// From the start, not only the last 100 lines
        #[arg(long)]
        all: bool,
    },
    /// Check upstream for new versions (report only)
    ///
    /// Asks every package's upstream, which takes a minute or so for a big
    /// tree. Name packages to check only those. The daemon does this by itself every cycle:
    /// `buildbot status` shows what it found.
    Check {
        pkgs: Vec<String>,
        /// Also list what isn't followed and the versions ignored as noise
        #[arg(long)]
        all: bool,
    },
    /// Build and publish packages (default: everything not built yet)
    ///
    /// Packages named build with their dependencies in the tree that wait
    /// to be built, nothing else.
    ///
    /// Only what built is published; a failed build changes nothing in the
    /// repo. A package that failed at this exact version is skipped unless
    /// --force is given (or use `buildbot retry`).
    ///
    /// While buildbot is busy the build is queued and runs as soon as buildbot is
    /// free (see `buildbot queue`). With --next it goes ahead of everything
    /// waiting; if the same build is waiting already, it moves to the front
    /// instead of being queued twice. A queued build of a version buildbot
    /// publishes meanwhile is skipped.
    Build {
        pkgs: Vec<String>,
        /// Rebuild even if the same version failed before
        #[arg(long)]
        force: bool,
        /// If buildbot is busy, wait for it (instead of queueing)
        #[arg(long)]
        wait: bool,
        /// Skip packages already published at their current version (what a
        /// queued build asks for when none of its packages were yet)
        #[arg(long, hide = true)]
        unless_built: bool,
        /// If buildbot is busy, queue this ahead of everything waiting
        #[arg(long)]
        next: bool,
    },
    /// Stop the build that's running, and clean up after cut-off builds
    ///
    /// The build ends with everything it started. Its package isn't marked
    /// failed: it builds again the next time buildbot builds what's pending
    /// (`buildbot drop` it to keep it from building), and the rest of that
    /// build run stops too, or the rest of the cycle. Queued commands still
    /// run. Ctrl+C on a `buildbot build` doesn't stop it, only the following
    /// (see `buildbot log`).
    ///
    /// With a command run by hand that isn't building at the moment (a cycle
    /// checking for releases, say), it ends that command.
    ///
    /// With nothing building, it clears what a killed buildbot left behind:
    /// build processes still running, the "building" line in `buildbot
    /// status`, stale locks.
    Stop,
    /// Call off a package's build: queued, running or still to come
    ///
    /// Its queued builds are taken out, and a build of it that is running
    /// ends (the others go on). It isn't marked failed, and it doesn't build
    /// again at the version it has now: a newer version, `buildbot build
    /// <pkg>` or `buildbot retry <pkg>` builds it. `buildbot status` lists
    /// what is cancelled.
    ///
    /// A package that was only asked for (keep on, and no client has it, as
    /// when `native install` asked for it) is let go as well: the next cycle
    /// drops it from the tree, with what only it needed.
    Cancel {
        #[arg(required = true)]
        pkgs: Vec<String>,
    },
    /// Where packages stand: building, queued, cancelled, failed, published, or
    /// waiting for the next cycle
    Progress {
        #[arg(required = true)]
        pkgs: Vec<String>,
        /// One JSON array, for programs (native)
        #[arg(long)]
        json: bool,
    },
    /// The commands waiting for buildbot to be free, in the order they'll run
    ///
    /// Only one buildbot works at a time. `build`, `drop`, `retry`, `bump`,
    /// `stage` and `pin` given while it's busy are queued instead of refused, and run in order between its builds. The same command is queued only
    /// once. Their output goes to logs/queue/ in the data directory.
    ///
    /// Without a subcommand: the command running now, then the waiting ones,
    /// numbered. `next` and `drop` take those numbers, or the name of a
    /// package a waiting command builds. The running
    /// command can't be moved or taken out.
    Queue {
        #[command(subcommand)]
        cmd: Option<QueueCmd>,
    },
    /// Clear a package's failures and build it again
    ///
    /// For a package buildbot gave up on (under "Needs you" in `buildbot status`)
    /// after you fixed the cause. While buildbot is busy the command is queued.
    Retry { pkgs: Vec<String> },
    /// Bump a package to a new upstream version, build, publish (or roll back)
    ///
    /// Sets pkgver, resets pkgrel and updates the checksums. A failed build
    /// restores the tree copy exactly. A major release, or one that drops a
    /// library version other packages link, goes through staging instead
    /// (see `buildbot stage`). While buildbot is busy the command is queued.
    Bump {
        pkg: String,
        /// Version to bump to (default: what the release check finds)
        #[arg(long)]
        to: Option<String>,
    },
    /// Hold a git package at a commit
    ///
    /// Moves the package to the commit (a full or shortened id, or a tag),
    /// builds and publishes it, and takes no newer one until `buildbot
    /// unpin`. Without a commit it stays at the one it has. An older commit
    /// raises the package's epoch, so clients take it as an update. When it
    /// doesn't build, nothing changes.
    ///
    /// The build file needs the commit in a `_commit=` line, as `buildbot
    /// new --git` writes it. While buildbot is busy the command is queued.
    Pin { pkg: String, commit: Option<String> },
    /// Let a pinned git package follow its branch again
    Unpin { pkg: String },
    /// Rebuild a package and everything depending on it together; publish all or nothing
    ///
    /// Rebuilds the package with every tree package that needs it at runtime
    /// or links one of its libraries, in a separate chroot. When all of them
    /// build, they're published at once; when any fails, nothing is and the
    /// tree is restored. The daemon does this by itself for major releases.
    Stage {
        pkg: String,
        /// Also bump the package to this version
        #[arg(long)]
        to: Option<String>,
        /// Only list what would be rebuilt with it
        #[arg(long)]
        dry_run: bool,
    },
    /// Published packages linking an older or newer library than buildbot ships, a library without its package, or depending on themselves
    CheckLinks { pkgs: Vec<String> },
    /// A tree package's files, settings and newest build log
    Show {
        pkg: String,
        /// One JSON object, for programs (native's browser)
        #[arg(long)]
        json: bool,
    },
    /// Per-package settings: policy, march, lto, rust-cpu, flags, tests, jobs, alone, tmpfs, cache, mold, distcc, prereleases
    ///
    /// Keys:
    ///   policy  auto | hold-majors | manual
    ///           auto: every release is built as soon as upstream tags it;
    ///                 majors rebuild what uses them, all or nothing
    ///           hold-majors: major releases wait for `buildbot bump`
    ///           manual: only `buildbot bump` updates it
    ///   march   e.g. x86-64-v3, generic, default
    ///   lto     on | off | default
    ///   rust-cpu  off (no Rust target-cpu) | default
    ///   flags   stock (the base flags as is) | tuned
    ///   opt-level  -O1 | -O2 | -O3 | -Os | default (the config's opt_level)
    ///   extra-flags  "-fno-foo -fbar" (added to CFLAGS and CXXFLAGS) | none
    ///   pgo     on | off | default (the config's pgo: a build file's profile-guided build)
    ///   tests   off (never run check()) | default
    ///   jobs    a number, or default (for builds that run out of memory)
    ///   alone   on | off (with parallel_builds: nothing else builds beside it)
    ///   tmpfs   off (build on disk, not in RAM) | default
    ///   cache   off (no ccache/sccache) | default
    ///   mold    off (link with the default linker) | default
    ///   distcc  off (compile only on the build server) | on
    ///   prereleases  on | off (follow upstream rc/beta releases, e.g. a kernel)
    ///   host-only    on | off (with host_system: only for the build host's own
    ///                system, built with host_march into the host repo)
    ///   keep         on | off (stays in the tree and the clients' repo though no
    ///                client has it yet: for a sandboxed app's root)
    ///   links-ok     libfoo.so.1,libbar.so.2 | none (libraries it may link without
    ///                depending on their package: optional plugins)
    ///   cycle-ok     on | off (it depends on itself through other packages, as meant)
    ///   update-days  N (at most one automatic update every N days, for what
    ///                releases daily and builds for hours) | default
    ///   follow       on | off (take the official tree's changes: see `buildbot follow`)
    ///
    /// Changing policy, prereleases, update-days, alone, tmpfs, cache, distcc, links-ok,
    /// cycle-ok or follow rebuilds nothing; any other key rebuilds the package at the next cycle.
    #[command(verbatim_doc_comment)]
    Set {
        pkg: String,
        key: String,
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
    /// (client) Tell the server what's installed here (native's hook runs this after each change)
    Track,
    /// What `track` sends the server: a client's package list, as JSON on stdin
    #[command(hide = true)]
    Report { client: String },
    /// Run the requests that arrived while buildbot was busy
    #[command(hide = true)]
    QueueRun,
    /// Delete files of dropped packages, unused sources and old cached packages (the daemon does this every cycle)
    Prune,
    /// Rebuild the toolchain through staging with a smoke test
    Toolchain,
    /// Build packages without publishing them, to see that they still build
    ///
    /// Each package builds as it stands in the tree, with what the repo has
    /// now. Nothing is published and nothing is recorded; the logs are kept.
    /// Without names, the whole tree in build order.
    Verify {
        pkgs: Vec<String>,
        /// If buildbot is busy, wait for it
        #[arg(long)]
        wait: bool,
    },
    /// Bring the host repo (host_repo) up to date: builds of what the build chroot installs, for the build host
    Host {
        /// Only these packages, built again even if the host repo has them
        pkgs: Vec<String>,
        /// Retry host builds that failed at this version
        #[arg(long)]
        force: bool,
        /// Only list what the build host's system has or should have
        /// (host_system) that no tree package provides
        #[arg(long)]
        missing: bool,
    },
    /// Bring the repos of the further targets ([[target]]) up to date: every package of the clients' repo, for each target's CPU
    Target {
        /// Only this target (default: each)
        #[arg(long, value_name = "NAME")]
        only: Option<String>,
        /// Only these packages, built again even if the target's repo has them
        pkgs: Vec<String>,
        /// Retry builds that failed at this version
        #[arg(long)]
        force: bool,
    },
    /// Make Rust build files work with an explicit cargo target (see docs)
    RustFix {
        pkgs: Vec<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Take over packages another builder's repo already has (same version) instead of rebuilding
    ImportBuilds {
        dir: PathBuf,
    },
    /// Recreate or update the build chroot
    Chroot {
        #[arg(long)]
        recreate: bool,
    },
    /// Is buildbot working, and does anything need you; --all for every detail
    ///
    /// Needs you: what buildbot gave up on, each with its cause. Handled by
    /// buildbot: problems it works around by itself (you keep the working
    /// version). Coming up: builds waiting their turn.
    Status {
        /// Every package in each section, the failing step's own error and
        /// the log to read
        #[arg(long)]
        all: bool,
    },
    /// What needs you, one plain line each (nothing: all is well)
    Needs,
    /// Run one daemon cycle now: check for new releases, build and publish
    ///
    /// The daemon does this by itself every check_interval_secs. It runs on
    /// the build server by itself: Ctrl+C only stops following it.
    Cycle,
    /// Run forever: cycle every check_interval_secs
    ///
    /// Each cycle checks upstream for new releases, builds what's pending and acts on new versions.
    /// After buildbot itself is updated, the daemon switches to the new binary
    /// at its next cycle.
    Daemon,
    /// Write buildbot's man pages into a directory (e.g. /usr/local/share/man/man1)
    #[command(hide = true)]
    Man { dir: PathBuf },
    /// Print the fish completions (buildbot.fish)
    #[command(hide = true)]
    Completions,
}

fn need_root() -> Result<()> {
    let uid = util::output(Command::new("id").arg("-u"))?;
    if uid.trim() != "0" {
        bail!("this command needs root (it manages the build user, chroot and repo)");
    }
    Ok(())
}

unsafe extern "C" {
    fn signal(sig: i32, handler: usize) -> usize;
}

/// `--help` groups the commands under these headings; any not named here
/// are listed under Other.
const HELP_SECTIONS: &[(&str, &[&str])] = &[
    ("What buildbot is doing", &["status", "log", "needs", "list", "show"]),
    ("Building", &["build", "stop", "retry", "stage", "check-links"]),
    ("The tree", &["new", "add", "follow", "diff", "drop", "set"]),
    ("Upstream", &["check", "bump", "pin", "unpin"]),
    ("On a client", &["track"]),
    ("Running the server", &["init", "daemon", "cycle", "chroot", "prune", "toolchain", "host", "target", "rust-fix", "import-builds"]),
];

fn help_template(cmd: &clap::Command) -> String {
    let w = cmd.get_subcommands().filter(|s| !s.is_hide_set()).map(|s| s.get_name().len()).max().unwrap_or(0);
    let line = |s: &clap::Command| format!("  {}  {}\n", ui::pad(&ui::cb(ui::FROST, s.get_name()), w), s.get_about().map(|a| a.to_string()).unwrap_or_default());
    let mut text = String::new();
    for (title, names) in HELP_SECTIONS {
        let found: Vec<&clap::Command> = names.iter().filter_map(|n| cmd.find_subcommand(n)).filter(|s| !s.is_hide_set()).collect();
        if found.is_empty() {
            continue;
        }
        text += &format!("{}\n", ui::b(format!("{title}:")));
        for s in found {
            text += &line(s);
        }
        text += "\n";
    }
    let rest: Vec<&clap::Command> = cmd
        .get_subcommands()
        .filter(|s| !s.is_hide_set() && s.get_name() != "help" && !HELP_SECTIONS.iter().any(|(_, n)| n.contains(&s.get_name())))
        .collect();
    if !rest.is_empty() {
        text += &format!("{}\n", ui::b("Other:"));
        for s in rest {
            text += &line(s);
        }
        text += "\n";
    }
    format!("{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{text}{}\n{{options}}{{after-help}}", ui::b("Options:"))
}

/// `--help` in the colors the rest of buildbot uses.
fn help_styles() -> clap::builder::Styles {
    use clap::builder::styling::{Color, RgbColor, Style};
    let fg = |(r, g, b): ui::Rgb| Style::new().fg_color(Some(Color::Rgb(RgbColor(r, g, b))));
    clap::builder::Styles::styled()
        .header(Style::new().bold())
        .usage(Style::new().bold())
        .literal(fg(ui::FROST).bold())
        .placeholder(fg(ui::DIM))
        .valid(fg(ui::GREEN))
        .invalid(fg(ui::YELLOW))
        .error(fg(ui::RED).bold())
}

/// `buildbot:` in red on a terminal, for errors.
fn error_mark() -> String {
    use std::io::IsTerminal;
    let color = if jobs::is_job() { ui::on() } else { std::env::var_os("NO_COLOR").is_none() && std::io::stderr().is_terminal() };
    if color {
        format!("\x1b[1;38;2;{};{};{}mbuildbot:\x1b[0m", ui::RED.0, ui::RED.1, ui::RED.2)
    } else {
        "buildbot:".to_string()
    }
}

fn main() {
    if let Err(e) = real_main() {
        eprintln!("{} {e:#}", error_mark());
        std::process::exit(1);
    }
}

fn real_main() -> Result<()> {
    // `buildbot status | head` should just stop, not panic on the closed pipe:
    // restore the default SIGPIPE action (13, SIG_DFL) that Rust ignores.
    unsafe {
        signal(13, 0);
    }
    // A stalled git server would otherwise hang the daemon forever: give up
    // on a fetch that moves under 1 KB/s for 2 minutes. Set before any
    // thread starts; every git buildbot runs inherits it.
    unsafe {
        std::env::set_var("GIT_HTTP_LOW_SPEED_LIMIT", "1000");
        std::env::set_var("GIT_HTTP_LOW_SPEED_TIME", "120");
    }
    // Before --help is put together, which already uses the colors.
    let raw: Vec<String> = std::env::args().collect();
    let color = raw.iter().position(|a| a == "--color").and_then(|i| raw.get(i + 1).cloned()).or_else(|| raw.iter().find_map(|a| a.strip_prefix("--color=").map(String::from)));
    match color.as_deref() {
        Some("always") => ui::force(true),
        Some("never") => ui::force(false),
        _ => {}
    }
    let mut cmd = Cli::command();
    let template = help_template(&cmd);
    cmd = cmd.help_template(template);
    let cli = Cli::from_arg_matches(&cmd.get_matches()).unwrap_or_else(|e| e.exit());
    // Local on a client too: the pages are for this machine.
    if let Cmd::Man { dir } = &cli.cmd {
        return write_man(dir);
    }
    if let Cmd::Completions = &cli.cmd {
        return write_completions();
    }
    if let Cmd::New { name, url, kind, pkgver, draft, yes, into, git, branch, commit, .. } = &cli.cmd {
        let draft = *draft || into.is_some();
        if !draft && !*yes && !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            bail!("there is no terminal to ask on before adding it: --yes adds it without asking, --draft only writes it");
        }
        let scratch = std::env::temp_dir().join(format!("buildbot-new-{}", std::process::id()));
        let into = if draft { into.clone().unwrap_or_else(new::default_into) } else { scratch.clone() };
        let opts = new::Opts { name: name.clone(), url: url.clone(), kind: kind.clone(), version: pkgver.clone(), git: *git || branch.is_some() || commit.is_some(), branch: branch.clone(), commit: commit.clone(), into, maintainer: Config::load(&cli.config).map(|c| c.maintainer).unwrap_or_default() };
        let dir = new::run(&opts)?;
        if draft {
            println!("written: {}\nread it, then: buildbot add {}", util::build_file(&dir).display(), dir.display());
            return Ok(());
        }
        let added = new::review_and_add(&dir, &cli.config, &cli.native_config, *yes);
        match &added {
            Ok(_) => util::remove_dir(&scratch)?,
            Err(_) => eprintln!("buildbot: the build file is kept in {}", dir.display()),
        }
        return added.map(|_| ());
    }
    let cfg = Config::load(&cli.config)?.with_client(&cli.native_config)?;
    queue::set_config(cli.config.clone());
    if cfg.server.is_empty() && cfg.build_priority == "idle" {
        // Whatever this run builds inherits it.
        let pid = std::process::id().to_string();
        let quiet = |c: &mut std::process::Command| {
            let _ = c.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
        };
        quiet(std::process::Command::new("chrt").args(["--idle", "--pid", "0", &pid]));
        quiet(std::process::Command::new("ionice").args(["-c", "3", "-p", &pid]));
    }
    // On a client: tree commands run on the build server.
    if !cfg.server.is_empty() {
        match &cli.cmd {
            Cmd::Track => return client::track(&cfg),
            Cmd::Add { dirs, .. } if dirs.iter().any(|d| hub::is_url(d)) => {
                // The server has the tree to compare with.
                let mut args = vec!["add".to_string()];
                for d in dirs {
                    if !hub::is_url(d) {
                        bail!("add directories and submission pages in separate commands");
                    }
                    args.push(d.to_string_lossy().into_owned());
                }
                return client::remote(&cfg, &args);
            }
            // Names, not directories: packages of the official tree.
            Cmd::Add { dirs, yes } if dirs.iter().all(|d| official_name(d).is_some()) => {
                let args: Vec<String> = std::iter::once("add".to_string()).chain(yes.then(|| "--yes".to_string())).chain(dirs.iter().filter_map(|d| official_name(d))).collect();
                return client::remote(&cfg, &args);
            }
            Cmd::Add { dirs, .. } => return client::add(&cfg, dirs),
            _ => {
                let mut args: Vec<String> = vec![];
                let mut raw = std::env::args().skip(1);
                while let Some(a) = raw.next() {
                    if a == "--config" || a == "--native-config" || a == "--color" {
                        raw.next();
                    } else if !["--config=", "--native-config=", "--color="].iter().any(|p| a.starts_with(p)) {
                        args.push(a);
                    }
                }
                // The server's output reaches here through ssh's terminal:
                // it colors what this terminal would.
                args.insert(0, format!("--color={}", if ui::on() { "always" } else { "never" }));
                let status = match &cli.cmd {
                    Cmd::Status { all } => Some(*all),
                    _ => None,
                };
                // The client's own part is detail: --all only.
                client::remote(&cfg, &args)?;
                if status == Some(true) {
                    client::here()?;
                }
                return Ok(());
            }
        }
    }
    // What can take long runs by itself; this only follows it.
    let long = matches!(
        cli.cmd,
        Cmd::Build { .. } | Cmd::Retry { .. } | Cmd::Bump { .. } | Cmd::Pin { .. } | Cmd::Stage { dry_run: false, .. } | Cmd::Verify { .. } | Cmd::Host { missing: false, .. } | Cmd::Target { .. } | Cmd::Toolchain | Cmd::Cycle | Cmd::Chroot { .. }
    );
    if !jobs::inside() {
        if long {
            need_root()?;
            let code = jobs::start(&cfg, &jobs::without_own_flags(std::env::args().skip(1)), cli.detach)?;
            std::process::exit(code);
        }
        if cli.detach {
            bail!("--detach is for commands that build; this one doesn't run in the background");
        }
        if !matches!(cli.cmd, Cmd::Daemon) {
            jobs::quit_on_ctrl_c();
        }
    }
    // Asked for while buildbot is busy: queued, not refused.
    let queueable = matches!(cli.cmd, Cmd::Drop { .. } | Cmd::Retry { .. } | Cmd::Bump { .. } | Cmd::Pin { .. } | Cmd::Stage { dry_run: false, .. } | Cmd::Build { wait: false, .. })
        // A verification of named packages too; of the whole tree it takes its turns itself.
        || matches!(&cli.cmd, Cmd::Verify { pkgs, wait: false } if !pkgs.is_empty());
    let queueable = queueable && std::env::var_os("BUILDBOT_IN_QUEUE").is_none();
    // --color only says how this run looks, not what the queued one does.
    let mut args = jobs::without_own_flags(std::env::args().skip(1));
    let cfg2 = cfg.clone();
    let build_pkgs = match &cli.cmd {
        Cmd::Build { pkgs, force: false, unless_built: false, .. } if !pkgs.is_empty() => Some(pkgs.clone()),
        _ => None,
    };
    let first = matches!(cli.cmd, Cmd::Build { next: true, .. });
    // Where it goes in line isn't part of the command.
    args.retain(|a| a != "--next");
    match run(cfg, cli.cmd) {
        Err(e) if queueable && e.to_string().starts_with("buildbot is busy") => {
            println!("{e:#}");
            let shown = args.join(" ");
            // A build of versions not published yet is done once buildbot has
            // published them, which it may well do itself before the queue runs.
            if let Some(pkgs) = build_pkgs
                && let (Ok(tree), Ok(state)) = (Tree::load(&cfg2), State::load(&cfg2))
                && pkgs.iter().all(|n| tree.get(n).is_some_and(|p| !published(&cfg2, &state, p)))
            {
                args.push("--unless-built".into());
            }
            match (queue::save(&cfg2, &args, first)?, first) {
                (queue::Saved::Queued, false) => println!("queued: `buildbot {shown}` runs as soon as it's free (buildbot queue shows the line; logs in {})", cfg2.logs().join("queue").display()),
                (queue::Saved::Queued, true) => println!("queued first: `buildbot {shown}` runs as soon as it's free (logs in {})", cfg2.logs().join("queue").display()),
                (queue::Saved::Already, false) => println!("`buildbot {shown}` is already queued"),
                (queue::Saved::Already, true) => println!("`buildbot {shown}` was queued already; it runs first now"),
            }
            Ok(())
        }
        r => r,
    }
}

/// An argument of `add` that is a package's name: no directory here has it.
fn official_name(d: &std::path::Path) -> Option<String> {
    d.to_str().filter(|n| (*n == "@" || hub::name_ok(n)) && !d.exists()).map(String::from)
}

/// The tree's version of the package is the one in the repo.
/// Built at the tree's version, with its files in the repo it belongs to
/// (one built for the host repo only, then kept for clients, has none there).
/// Named in `build` or `retry`: what `buildbot cancel` called off builds again.
fn uncancel(cfg: &Config, names: &[String]) -> Result<()> {
    if names.is_empty() || cancel::list(cfg).is_empty() {
        return Ok(());
    }
    let tree = Tree::load(cfg)?;
    let bases: Vec<String> = names.iter().map(|n| tree.get(n).map(|p| p.base.clone()).unwrap_or_else(|| n.clone())).collect();
    cancel::clear(cfg, &bases)
}

fn published(cfg: &Config, state: &State, p: &tree::Pkg) -> bool {
    state.pkgs.get(&p.base).and_then(|s| s.built.as_deref()) == Some(p.info.full_version().as_str()) && !ops::published_files(cfg, state, p).is_empty()
}

fn run(cfg: Config, cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::QueueRun => {
            need_root()?;
            queue::run(&cfg)
        }
        Cmd::Stop => {
            need_root()?;
            ops::stop(&cfg)
        }
        Cmd::Cancel { pkgs } => {
            need_root()?;
            ops::cancel(&cfg, &pkgs)
        }
        Cmd::Progress { pkgs, json } => ops::progress(&cfg, &pkgs, json),
        Cmd::Queue { cmd: None } => {
            if let Some(r) = queue::running(&cfg) {
                println!("running  buildbot {r}");
            }
            let waiting = queue::list(&cfg);
            if waiting.is_empty() {
                println!("nothing waiting");
            }
            for (i, c) in waiting.iter().enumerate() {
                println!("{:>7}  buildbot {c}", i + 1);
            }
            Ok(())
        }
        Cmd::Queue { cmd: Some(QueueCmd::Next { which }) } => {
            need_root()?;
            let n = queue::find(&cfg, &which)?;
            println!("first now: buildbot {}", queue::next(&cfg, n)?);
            Ok(())
        }
        Cmd::Queue { cmd: Some(QueueCmd::Drop { which }) } => {
            need_root()?;
            let ns = which.iter().map(|w| queue::find(&cfg, w)).collect::<Result<Vec<usize>>>()?;
            for c in queue::remove(&cfg, &ns)? {
                println!("taken out: buildbot {c}");
            }
            Ok(())
        }
        Cmd::Queue { cmd: Some(QueueCmd::Clear) } => {
            need_root()?;
            let n = queue::clear(&cfg)?;
            println!("taken out: {n} waiting command{}", if n == 1 { "" } else { "s" });
            Ok(())
        }
        Cmd::Track => {
            bail!("`track` runs on a client: set server = \"root@<build server>\" under [buildbot] in its /etc/native.toml")
        }
        Cmd::Init => init(&cfg),
        Cmd::Add { dirs, yes } => {
            need_root()?;
            // Reading a submission takes a while: buildbot goes on meanwhile.
            let mut ready = vec![];
            let mut official = vec![];
            for d in dirs {
                // A page of the package list is the tree's package where it has one, else what a user submitted.
                let submitted = d.to_str().and_then(|u| official::submission_page(&cfg, u)).filter(|page| {
                    let name = page.rsplit('/').next().unwrap_or_default();
                    !State::load(&cfg).is_ok_and(|s| official::has(&cfg, &s, name)) && hub::exists(page)
                });
                if let Some(page) = submitted {
                    match hub::review(&cfg, &page)? {
                        Some(dir) => ready.push((dir, true)),
                        None => println!("not added"),
                    }
                } else if let Some(n) = d.to_str().and_then(|u| official::package_in(&cfg, u)).or_else(|| official_name(&d)) {
                    official.push(n);
                } else if hub::is_url(&d) {
                    match hub::review(&cfg, d.to_str().unwrap())? {
                        Some(dir) => ready.push((dir, true)),
                        None => println!("not added"),
                    }
                } else {
                    ready.push((d, false));
                }
            }
            if ready.is_empty() && official.is_empty() {
                return Ok(());
            }
            let _l = Lock::acquire_wait(&cfg)?;
            if !official.is_empty() {
                follow::add(&cfg, &mut State::load(&cfg)?, &official, yes)?;
            }
            let mut put_in = std::collections::BTreeSet::new();
            for (d, from_hub) in ready {
                let name = d.file_name().and_then(|n| n.to_str()).filter(|_| from_hub);
                let put = ops::put(&cfg, &d, name);
                if from_hub {
                    hub::done(&d)?;
                }
                let base = put?;
                if from_hub {
                    let mut state = State::load(&cfg)?;
                    state.pkg(&base).hub_newer = None;
                    state.save(&cfg)?;
                }
                println!("{base}: in the tree");
                put_in.insert(base.clone());
                if let Some(line) = ops::calls_pacman(&util::build_file(&cfg.tree().join(&base))) {
                    println!("  warning: the build file runs pacman, which builds don't have (ask native): {line}");
                }
            }
            loops::said_of(&cfg, &put_in)
        }
        Cmd::Follow { history: Some(head), .. } => {
            need_root()?;
            let _l = Lock::acquire_wait(&cfg)?;
            let mut state = State::load(&cfg)?;
            official::accept_history(&cfg, &mut state, &head)?;
            official::sync(&cfg, &mut state)?;
            println!("the official tree is followed from {}", official::short(&official::current(&cfg, &state)?));
            Ok(())
        }
        Cmd::Follow { pkgs, take, mine, official, yes, .. } => {
            need_root()?;
            if pkgs.is_empty() {
                bail!("name packages");
            }
            let what = match (take, mine, official) {
                (true, ..) => follow::Do::Take,
                (_, true, _) => follow::Do::Mine,
                (_, _, true) => follow::Do::Official,
                _ => follow::Do::Look { yes },
            };
            pkgs.iter().try_for_each(|p| follow::follow(&cfg, p, what))
        }
        Cmd::Diff { pkg } => {
            need_root()?;
            follow::diff(&cfg, &pkg)
        }
        Cmd::Receive => {
            need_root()?;
            let _l = Lock::acquire_wait(&cfg)?;
            let base = ops::receive(&cfg, std::io::stdin())?;
            println!("{base}: in the tree");
            Ok(())
        }
        Cmd::Report { client } => {
            need_root()?;
            let mut text = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
            track::save(&cfg, &client, serde_json::from_str(&text)?)?;
            // The client formats this.
            let plan = track::plan(&cfg, &Tree::load(&cfg)?, &State::load(&cfg)?);
            println!("{}", serde_json::json!({ "drop": plan.drop, "too_many_drops": plan.too_many_drops }));
            Ok(())
        }
        Cmd::Drop { pkgs } => {
            need_root()?;
            let _l = Lock::acquire(&cfg)?;
            let mut state = State::load(&cfg)?;
            for p in pkgs {
                ops::drop(&cfg, &mut state, &p)?;
            }
            state.save(&cfg)
        }
        Cmd::List { untested } => list(&cfg, untested),
        Cmd::Log { pkg: None, all } => jobs::log(&cfg, all),
        Cmd::Log { pkg: Some(p), all } => jobs::log_of(&cfg, &jobs::base_of(&cfg, &p)?, all),
        Cmd::Check { pkgs, all } => check(&cfg, &pkgs, all),
        Cmd::Build { pkgs, force, wait, unless_built, next: _ } => {
            need_root()?;
            let _l = if wait { Lock::acquire_wait(&cfg)? } else { Lock::acquire(&cfg)? };
            let mut state = State::load(&cfg)?;
            uncancel(&cfg, &pkgs)?;
            let pkgs = if unless_built && !pkgs.is_empty() {
                let tree = Tree::load(&cfg)?;
                let (done, left): (Vec<String>, Vec<String>) = pkgs.into_iter().partition(|n| tree.get(n).is_some_and(|p| published(&cfg, &state, p)));
                for n in &done {
                    let p = tree.get(n).unwrap();
                    println!("{} {} is already published", p.base, p.info.full_version());
                }
                if left.is_empty() {
                    return Ok(());
                }
                left
            } else {
                pkgs
            };
            let (ok, bad) = ops::build_many(&cfg, &mut state, &pkgs, force, false)?;
            state.save(&cfg)?;
            println!("{} built, {} failed", ui::cb(ui::GREEN, ok), if bad > 0 { ui::cb(ui::RED, bad) } else { ui::d(bad) });
            Ok(())
        }
        Cmd::Verify { pkgs, wait } => {
            need_root()?;
            let names: Vec<String> = if pkgs.is_empty() { Tree::load(&cfg)?.pkgs.keys().cloned().collect() } else { pkgs };
            let (mut ok, mut bad) = (0, 0);
            // A few at a time: a verification of the whole tree takes a day,
            // and queued builds get their turn in between.
            for (i, some) in names.chunks(cfg.parallel_builds.max(1) * 2).enumerate() {
                let _l = if wait || i > 0 { Lock::acquire_wait(&cfg)? } else { Lock::acquire(&cfg)? };
                // What was asked for meanwhile runs first.
                queue::drain(&cfg, &mut State::load(&cfg)?)?;
                let (o, b) = ops::verify(&cfg, some)?;
                ok += o;
                bad += b;
            }
            println!("{} build, {} failed", ui::cb(ui::GREEN, ok), if bad > 0 { ui::cb(ui::RED, bad) } else { ui::d(bad) });
            Ok(())
        }
        Cmd::Retry { pkgs } => {
            need_root()?;
            let _l = Lock::acquire(&cfg)?;
            let mut state = State::load(&cfg)?;
            uncancel(&cfg, &pkgs)?;
            for p in &pkgs {
                let st = state.pkg(p);
                st.build_failed = None;
                st.host_failed = None;
                st.bump_failed = None;
                st.held_major = None;
            }
            follow::again(&cfg, &mut state, &pkgs)?;
            let (ok, bad) = ops::build_many(&cfg, &mut state, &pkgs, true, false)?;
            state.save(&cfg)?;
            println!("{} built, {} failed", ui::cb(ui::GREEN, ok), if bad > 0 { ui::cb(ui::RED, bad) } else { ui::d(bad) });
            Ok(())
        }
        Cmd::Bump { pkg, to } => {
            need_root()?;
            let _l = Lock::acquire(&cfg)?;
            let mut state = State::load(&cfg)?;
            let tree = Tree::load(&cfg)?;
            let p = tree.get(&pkg).with_context(|| format!("'{pkg}' is not in the tree"))?;
            pin::refuse(p)?;
            let (version, kind) = match to {
                Some(v) => match releases::classify(&p.info.pkgver, &v, p.settings.prereleases) {
                    Status::Newer { kind, .. } => (v, kind),
                    _ => (v, releases::Kind::Patch),
                },
                None => match releases::check(&cfg, &tree, std::slice::from_ref(&p.base))?.pop().map(|c| c.status) {
                    Some(Status::Newer { version, kind }) => (version, kind),
                    other => bail!("no newer upstream version ({other:?})"),
                },
            };
            let r = ops::bump(&cfg, &mut state, &p.base, &version, kind);
            state.save(&cfg)?;
            match r? {
                ops::BumpOutcome::Published => {}
                ops::BumpOutcome::Failed(why) => bail!("bump failed: {why}"),
                ops::BumpOutcome::Staged(ok) => {
                    if !ok {
                        bail!("staging failed; see `buildbot status`")
                    }
                }
            }
            Ok(())
        }
        Cmd::Pin { pkg, commit } => {
            need_root()?;
            let _l = Lock::acquire(&cfg)?;
            let mut state = State::load(&cfg)?;
            let r = pin::pin(&cfg, &mut state, &pkg, commit.as_deref());
            state.save(&cfg)?;
            r
        }
        Cmd::Unpin { pkg } => {
            need_root()?;
            let _l = Lock::acquire_wait(&cfg)?;
            pin::unpin(&cfg, &pkg)
        }
        Cmd::CheckLinks { pkgs } => {
            let bad = ops::check_links(&cfg, &State::load(&cfg)?, &pkgs)?;
            for (b, linked, dep, ships) in &bad {
                println!("{b}: links {linked}, but buildbot's {dep} ships {ships}");
            }
            if bad.is_empty() {
                println!("no stale links");
            }
            let deps = ops::check_deps(&cfg, &State::load(&cfg)?, &pkgs)?;
            for (b, what) in &deps {
                println!("{b}: {what}");
            }
            if deps.is_empty() {
                println!("no library without its package, no dependency cycle");
            }
            Ok(())
        }
        Cmd::Stage { pkg, dry_run: true, .. } => {
            let set = ops::stage_preview(&cfg, &State::load(&cfg)?, &pkg)?;
            println!("{} package(s) would be rebuilt with {pkg}, in this order:", set.len());
            let mut all = set;
            all.insert(pkg.clone());
            let (order, cycles) = tree::Tree::load(&cfg)?.build_order(&all);
            println!("  {}", order.join(" "));
            if !cycles.is_empty() {
                println!("dependency cycles are broken at: {}", cycles.join(" "));
            }
            Ok(())
        }
        Cmd::Stage { pkg, to, .. } => {
            need_root()?;
            let _l = Lock::acquire(&cfg)?;
            if to.is_some()
                && let Some(p) = Tree::load(&cfg)?.get(&pkg)
            {
                pin::refuse(p)?;
            }
            let mut state = State::load(&cfg)?;
            let r = ops::stage(&cfg, &mut state, &pkg, to.as_deref());
            state.save(&cfg)?;
            r.map(|_| ())
        }
        Cmd::Show { pkg, json } => show(&cfg, &pkg, json),
        Cmd::Set { pkg, key, value } => {
            let v = value.as_str();
            edit_settings(&cfg, &pkg, |o| {
                match (key.as_str(), v) {
                    ("policy", "auto" | "hold-majors" | "manual") => o.policy = value.clone(),
                    ("march", "default") => o.march = None,
                    ("march", m) => o.march = Some(m.into()),
                    ("lto", "on") => o.lto = Some(true),
                    ("lto", "off") => o.lto = Some(false),
                    ("lto", "default") => o.lto = None,
                    ("rust-cpu", "off") => o.rust_cpu = Some(false),
                    ("rust-cpu", "on" | "default") => o.rust_cpu = None,
                    ("flags", "stock") => o.stock_flags = true,
                    ("flags", "tuned") => o.stock_flags = false,
                    ("opt-level", "default") => o.opt_level = None,
                    ("opt-level", l @ ("-O1" | "-O2" | "-O3" | "-Os")) => o.opt_level = Some(l.into()),
                    ("extra-flags", "none") => o.extra_flags.clear(),
                    ("extra-flags", f) => o.extra_flags = f.trim().into(),
                    ("pgo", "on") => o.pgo = Some(true),
                    ("pgo", "off") => o.pgo = Some(false),
                    ("pgo", "default") => o.pgo = None,
                    ("tests", "off") => o.tests = Some(false),
                    ("tests", "on" | "default") => o.tests = None,
                    ("jobs", "default") => o.jobs = None,
                    ("jobs", n) if n.parse::<u32>().is_ok() => o.jobs = n.parse().ok(),
                    ("prereleases", "on") => o.prereleases = true,
                    ("prereleases", "off") => o.prereleases = false,
                    ("tmpfs", "off") => o.tmpfs = Some(false),
                    ("tmpfs", "on" | "default") => o.tmpfs = None,
                    ("cache", "off") => o.cache = Some(false),
                    ("cache", "on" | "default") => o.cache = None,
                    ("mold", "off") => o.mold = Some(false),
                    ("mold", "on" | "default") => o.mold = None,
                    ("distcc", "off") => o.distcc = Some(false),
                    ("distcc", "on" | "default") => o.distcc = None,
                    ("alone", "on") => o.alone = true,
                    ("alone", "off") => o.alone = false,
                    ("host-only", "on") => o.host_only = true,
                    ("host-only", "off") => o.host_only = false,
                    ("keep", "on") => o.keep = true,
                    ("keep", "off") => o.keep = false,
                    ("links-ok", "none") => o.links_ok.clear(),
                    ("links-ok", libs) => o.links_ok = libs.split(',').map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect(),
                    ("cycle-ok", "on") => o.cycle_ok = true,
                    ("cycle-ok", "off") => o.cycle_ok = false,
                    ("follow", "off") => o.follow = Some(false),
                    ("follow", "on") if o.origin.is_none() => bail!("{pkg} doesn't say where it is from; to follow the official tree: buildbot follow {pkg}"),
                    ("follow", "on") => o.follow = None,
                    ("update-days", "default") => o.update_days = None,
                    ("update-days", n) if n.parse::<u32>().is_ok_and(|n| n > 0) => o.update_days = n.parse().ok(),
                    _ => bail!("unknown setting {key}={value} (see `buildbot set --help`)"),
                }
                Ok(())
            })?;
            // Settings change the build: rebuild with them next cycle.
            let mut state = State::load(&cfg)?;
            if !["policy", "prereleases", "update-days", "alone", "tmpfs", "cache", "distcc", "links-ok", "cycle-ok", "follow"].contains(&key.as_str())
                && let Some(p) = Tree::load(&cfg)?.get(&pkg) {
                    state.pkg(&p.base).built = None;
                    state.pkg(&p.base).build_failed = None;
                }
            state.save(&cfg)
        }
        Cmd::Prune => {
            need_root()?;
            let _l = Lock::acquire(&cfg)?;
            ops::prune_unused(&cfg)
        }
        Cmd::Toolchain => {
            need_root()?;
            let _l = Lock::acquire(&cfg)?;
            let mut state = State::load(&cfg)?;
            let r = ops::toolchain(&cfg, &mut state);
            state.save(&cfg)?;
            r.map(|_| ())
        }
        Cmd::Host { missing: true, .. } => {
            if !cfg.uses_host_system() {
                bail!("no host system: set host_repo = true and host_system = true");
            }
            let missing = ops::host_missing(&cfg)?;
            if missing.is_empty() {
                println!("the tree has everything the build host's system needs");
            } else {
                println!("{} name(s) the build host's system has or should have that the tree lacks:", missing.len());
                for n in &missing {
                    println!("  {n}");
                }
            }
            Ok(())
        }
        Cmd::Host { force, pkgs, .. } => {
            need_root()?;
            if !cfg.uses_host_repo() {
                bail!("no host repo: set host_repo = true (it is for a build host that can't run march's code)");
            }
            let _l = Lock::acquire(&cfg)?;
            let mut state = State::load(&cfg)?;
            let r = ops::host_catch_up(&cfg, &mut state, force, None, &pkgs, false);
            state.save(&cfg)?;
            let (ok, bad) = r?;
            if ok + bad == 0 {
                println!("the host repo is up to date");
            } else {
                println!("host repo: {ok} ok, {bad} failed");
            }
            Ok(())
        }
        Cmd::Target { only, pkgs, force } => {
            need_root()?;
            let targets: Vec<&config::Target> = cfg.target.iter().filter(|t| only.as_ref().is_none_or(|o| *o == t.name)).collect();
            if targets.is_empty() {
                bail!("no such target: buildbot.toml has {}", if cfg.target.is_empty() { "no [[target]]".to_string() } else { cfg.target.iter().map(|t| t.name.clone()).collect::<Vec<_>>().join(", ") });
            }
            let _l = Lock::acquire(&cfg)?;
            let mut state = State::load(&cfg)?;
            for t in targets {
                let r = ops::target_catch_up(&cfg, &mut state, t, force, None, &pkgs, false);
                state.save(&cfg)?;
                let (ok, bad) = r?;
                let name = cfg.target_repo(t).1;
                if ok + bad == 0 {
                    println!("{name} is up to date");
                } else {
                    println!("{name}: {ok} ok, {bad} failed");
                }
            }
            Ok(())
        }
        Cmd::RustFix { pkgs, all, dry_run } => {
            if pkgs.is_empty() && !all {
                bail!("name packages or pass --all");
            }
            if !dry_run {
                need_root()?;
            }
            let _l = Lock::acquire(&cfg)?;
            let changed = ops::rust_fix(&cfg, &pkgs, dry_run)?;
            if !dry_run {
                println!("{} package(s) marked rust-target; they rebuild with target-cpu next build", changed.len());
                let mut state = State::load(&cfg)?;
                for b in &changed {
                    state.pkg(b).built = None; // force a rebuild with the new flags
                }
                state.save(&cfg)?;
            }
            Ok(())
        }
        Cmd::Chroot { recreate } => {
            need_root()?;
            let _l = Lock::acquire(&cfg)?;
            if recreate {
                util::remove_dir(&cfg.chroot())?;
            }
            ops::main_chroot(&cfg)?;
            println!("chroot ready: {}", cfg.chroot().join("root").display());
            Ok(())
        }
        Cmd::ImportBuilds { dir } => {
            need_root()?;
            let _l = Lock::acquire(&cfg)?;
            let mut state = State::load(&cfg)?;
            let r = ops::import_builds(&cfg, &mut state, &dir);
            state.save(&cfg)?;
            r
        }
        Cmd::Status { all } => status::status(&cfg, all),
        Cmd::Needs => status::needs(&cfg),
        Cmd::Cycle => {
            need_root()?;
            daemon::cycle(&cfg, false)
        }
        Cmd::Daemon => {
            need_root()?;
            daemon::run(&cfg)
        }
        Cmd::Man { dir } => write_man(&dir),
        Cmd::New { .. } => unreachable!("handled before the config is read"),
        Cmd::Completions => Ok(()),
    }
}

/// Opens buildbot(1).
const MAN_ABOUT: &str = "\
buildbot keeps a tree of build files on a build server, checks upstream for new releases, builds packages in a clean chroot tuned for the client's CPU, and publishes only what built to one signed repo. The daemon (buildbot daemon) does this every hour by itself; the commands below inspect it and steer it.

Only one buildbot works at a time. build, drop, retry, bump, pin and stage given while it's busy are queued: see buildbot-queue(1). Commands that build go on when their terminal is gone: see buildbot-log(1).";

/// Closes buildbot(1): what the subcommand list can't say.
const MAN_EXTRA: &str = "\
Each command has its own page: buildbot-build(1), buildbot-queue(1), buildbot-set(1) and so on. `buildbot help <command>` shows the same text.

On a build server buildbot runs as root. On a client (server = \"user@host\" under [buildbot] in /etc/native.toml) every command except add, track, man and completions runs on the server over SSH (add sends its directories there).

FILES: /etc/buildbot.toml (the build server's config; every setting has a default), /etc/native.toml ([buildbot]: a client's server, remote_command, track_installed), /var/lib/buildbot (data_dir: tree/, repo/, logs/, state/).

The full guide is the README in buildbot's source; how buildbot works inside is docs/HOW-IT-WORKS.md there.";

/// `buildbot completions`: fish completions, without the hidden commands.
fn write_completions() -> Result<()> {
    let mut cmd = Cli::command();
    let hidden: Vec<String> = cmd.get_subcommands().filter(|s| s.is_hide_set()).map(|s| s.get_name().to_string()).collect();
    let mut out = Vec::new();
    clap_complete::generate(clap_complete::Shell::Fish, &mut cmd, "buildbot", &mut out);
    let text = String::from_utf8(out)?;
    let mut keep = String::new();
    for line in text.lines() {
        let names_hidden = hidden.iter().any(|h| {
            line.contains(&format!("-a \"{h}\""))
                || line.contains(&format!("__fish_buildbot_using_subcommand {h}\""))
                || line.contains(&format!("__fish_buildbot_using_subcommand {h};"))
        });
        if !names_hidden {
            keep.push_str(line);
            keep.push('\n');
        }
    }
    print!("{keep}");
    Ok(())
}

/// `buildbot man <dir>`: buildbot.1, plus one page per command (buildbot-queue-next.1).
fn write_man(dir: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let cmd = Cli::command().long_about(MAN_ABOUT).after_long_help(MAN_EXTRA);
    clap_mangen::generate_to(cmd, dir).with_context(|| format!("writing man pages into {}", dir.display()))?;
    // `code` in the help text: bold on the page.
    let code = regex::Regex::new(r"`([^`\n]+)`").unwrap();
    for e in std::fs::read_dir(dir)?.filter_map(|e| e.ok()) {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if name == "buildbot.1" || (name.starts_with("buildbot-") && name.ends_with(".1")) {
            let text = std::fs::read_to_string(&p)?;
            std::fs::write(&p, code.replace_all(&text, r"\fB$1\fR").as_ref())?;
        }
    }
    println!("man pages written to {}", dir.display());
    Ok(())
}

/// `buildbot show`: everything in a package's tree directory, how buildbot
/// builds it, and the end of its newest build log.
fn show(cfg: &Config, pkg: &str, json: bool) -> Result<()> {
    let tree = Tree::load(cfg)?;
    let p = tree.get(pkg).with_context(|| format!("'{pkg}' is not in the tree"))?;
    let state = State::load(cfg)?;
    let mut files = vec![];
    let mut walk = vec![p.dir.clone()];
    while let Some(d) = walk.pop() {
        for e in std::fs::read_dir(&d)?.flatten() {
            let path = e.path();
            if path.is_dir() {
                walk.push(path);
                continue;
            }
            let name = path.strip_prefix(&p.dir).unwrap_or(&path).to_string_lossy().into_owned();
            let bytes = std::fs::read(&path).unwrap_or_default();
            let size = bytes.len();
            let text = match String::from_utf8(bytes) {
                Ok(t) if size <= 512 * 1024 => Some(t),
                _ => None,
            };
            files.push(serde_json::json!({ "name": name, "size": size, "text": text }));
        }
    }
    files.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let log = std::fs::read_dir(cfg.logs().join(&p.base))
        .ok()
        .and_then(|rd| rd.flatten().map(|e| e.path()).filter(|f| f.extension().is_some_and(|x| x == "log")).max())
        .map(|f| {
            let text = String::from_utf8_lossy(&std::fs::read(&f).unwrap_or_default()).into_owned();
            let lines: Vec<&str> = text.lines().collect();
            let tail = lines[lines.len().saturating_sub(400)..].join("\n");
            serde_json::json!({ "name": f.file_name().map(|n| n.to_string_lossy().into_owned()), "lines": lines.len(), "tail": tail })
        });
    if json {
        println!(
            "{}",
            serde_json::json!({
                "base": p.base,
                "version": p.info.full_version(),
                "pkgnames": p.info.pkgnames,
                "settings": p.settings,
                "state": state.pkgs.get(&p.base),
                "files": files,
                "log": log,
            })
        );
        return Ok(());
    }
    println!("{} {} {}", ui::cb(ui::FROST, &p.base), ui::b(p.info.full_version()), ui::d(format!("(policy {}{})", p.settings.policy, if p.settings.pinned { ", pinned to its commit" } else { "" })));
    println!("{}", ui::d(p.dir.display()));
    if let Some(o) = &p.settings.origin {
        println!("{}", ui::d(format!("from {o} at {}{}", official::short(&p.settings.origin_commit), if p.settings.follow == Some(false) { " (follow off)" } else { "" })));
    }
    if let Some(page) = &p.settings.hub {
        let key = if p.settings.hub_commit.is_empty() { "signature not checked".to_string() } else if p.settings.hub_key.is_empty() { "not signed".to_string() } else { format!("signed with {} {}", p.settings.hub_key, p.settings.hub_signer) };
        println!("{}", ui::d(format!("from {page}, revision {}, {}", p.settings.hub_revision, key.trim_end())));
    }
    for f in &files {
        println!("  {:<40} {}", f["name"].as_str().unwrap_or_default(), ui::d(format!("{} B", f["size"].as_u64().unwrap_or(0))));
    }
    if let Some(l) = &log {
        println!("{} {}", ui::d("newest log:"), cfg.logs().join(&p.base).join(l["name"].as_str().unwrap_or_default()).display());
    }
    Ok(())
}

fn edit_settings(cfg: &Config, pkg: &str, f: impl Fn(&mut settings::Settings) -> Result<()>) -> Result<()> {
    need_root()?;
    let tree = Tree::load(cfg)?;
    let p = tree.get(pkg).with_context(|| format!("'{pkg}' is not in the tree"))?;
    let mut o = p.settings.clone();
    f(&mut o)?;
    o.write(&p.dir)?;
    println!(
        "{}: policy={} march={} lto={} rust-cpu={} flags={} opt-level={} pgo={} tests={} jobs={} prereleases={}",
        p.base,
        o.policy,
        o.march.as_deref().unwrap_or("default"),
        o.lto.map(|l| if l { "on" } else { "off" }).unwrap_or("default"),
        if o.rust_cpu == Some(false) { "off" } else { "default" },
        if o.stock_flags { "stock" } else { "tuned" },
        o.opt_level.as_deref().unwrap_or("default"),
        o.pgo.map(|p| if p { "on" } else { "off" }).unwrap_or("default"),
        if o.tests == Some(false) { "off" } else { "default" },
        o.jobs.map(|j| j.to_string()).unwrap_or("default".into()),
        if o.prereleases { "on" } else { "off" }
    );
    if o.origin.is_some() {
        println!("  follow={}", if o.follow == Some(false) { "off" } else { "on" });
    }
    Ok(())
}

fn init(cfg: &Config) -> Result<()> {
    need_root()?;
    repo::check_tools(cfg)?;
    let user = &cfg.build_user;
    if Command::new("id").arg(user).output().map(|o| !o.status.success()).unwrap_or(true) {
        util::run(Command::new("useradd").args(["--system", "--user-group", "--no-create-home", "--shell", "/usr/bin/nologin", user]))?;
        println!("created build user '{user}'");
    }
    for d in [cfg.tree(), cfg.logs(), cfg.repo(), cfg.state_file().parent().unwrap().to_path_buf()] {
        std::fs::create_dir_all(&d)?;
    }
    for d in [cfg.work(), cfg.sources(), cfg.build_gnupg()] {
        std::fs::create_dir_all(&d)?;
        util::chown(user, &d)?;
    }
    // The build user must be able to reach the tree and work dirs.
    util::run(Command::new("chmod").arg("755").arg(&cfg.data_dir))?;
    if cfg.sign {
        let fpr = repo::init_signing(cfg)?;
        println!("signing key: {fpr}");
        println!("  clients: native checks it with {}/{}.asc, exported into its keyring (keyring in native.toml)", cfg.repo().display(), cfg.repo_name);
    }
    ops::main_chroot(cfg)?;
    println!("ready. Put package directories into the tree with `buildbot add <dir>`.");
    Ok(())
}

fn list(cfg: &Config, untested: bool) -> Result<()> {
    let tree = Tree::load(cfg)?;
    let state = State::load(cfg)?;
    if untested {
        for b in tree.pkgs.keys().filter(|b| state.pkgs.get(*b).is_some_and(|s| s.untested)) {
            println!("{b}");
        }
        return Ok(());
    }
    for p in tree.pkgs.values() {
        let built = state.pkgs.get(&p.base).and_then(|s| s.built.clone()).unwrap_or_else(|| "-".into());
        let mut notes = vec![];
        if p.settings.policy != "auto" {
            notes.push(p.settings.policy.clone());
        }
        if let Some(m) = &p.settings.march {
            notes.push(format!("march={m}"));
        }
        if p.settings.lto == Some(false) {
            notes.push("no-lto".into());
        }
        if let Some(l) = &p.settings.opt_level {
            notes.push(l.clone());
        }
        if !p.settings.extra_flags.is_empty() {
            notes.push(format!("flags+={}", p.settings.extra_flags));
        }
        if let Some(pgo) = p.settings.pgo {
            notes.push(if pgo { "pgo".into() } else { "no-pgo".into() });
        }
        if p.settings.rust_cpu == Some(false) {
            notes.push("no-rust-cpu".into());
        }
        if p.settings.stock_flags {
            notes.push("stock-flags".into());
        }
        if p.settings.tests == Some(false) {
            notes.push("no-tests".into());
        }
        if let Some(j) = p.settings.jobs {
            notes.push(format!("jobs={j}"));
        }
        if p.settings.prereleases {
            notes.push("prereleases".into());
        }
        if p.settings.pinned {
            notes.push("pinned".into());
        }
        if let Some(d) = p.settings.update_days {
            notes.push(format!("update-days={d}"));
        }
        notes.extend(p.settings.local_changes.iter().cloned());
        let version = p.info.full_version();
        // Built at another version than the tree has: not caught up yet.
        let built_color = if built == "-" { ui::RED } else if built == version { ui::GREEN } else { ui::YELLOW };
        println!(
            "{} {} {} {} {}",
            ui::b(format!("{:<32}", p.base)),
            ui::d(format!("{version:<22}")),
            ui::d("built"),
            ui::c(built_color, format!("{built:<22}")),
            ui::d(notes.join(" "))
        );
    }
    println!("{}", ui::d(format!("{} package(s)", tree.pkgs.len())));
    Ok(())
}

fn check(cfg: &Config, only: &[String], all: bool) -> Result<()> {
    let tree = Tree::load(cfg)?;
    let results = releases::check(cfg, &tree, only)?;
    let (mut newer, mut cur, mut noise, mut untracked, mut err, mut fallback) = (vec![], 0, vec![], vec![], vec![], vec![]);
    for c in &results {
        if let Some(e) = &c.fallback_for {
            fallback.push(format!("  {:<30} {e}", c.base));
        }
        match &c.status {
            Status::Current => cur += 1,
            Status::Newer { version, kind } => newer.push(format!("  {:<30} {:<16} -> {:<16} {}", c.base, c.current, version, kind.as_str())),
            Status::Noise { version, why } => noise.push(format!("  {:<30} {:<16} got {:<16} ({why})", c.base, c.current, version)),
            Status::Untracked(why) => untracked.push(format!("  {:<30} {why}", c.base)),
            Status::Error(e) => err.push(format!("  {:<30} {e}", c.base)),
        }
    }
    println!("{} checked: {} current, {} newer, {} noise, {} untracked, {} errors", results.len(), cur, newer.len(), noise.len(), untracked.len(), err.len());
    // Asked about by name, it's all of interest.
    let all = all || !only.is_empty();
    let hidden = noise.len() + untracked.len();
    if !all {
        noise.clear();
        untracked.clear();
    }
    for (title, list) in [("ignored (noise)", noise), ("untracked", untracked), ("answered by the fallback (its own source failed)", fallback), ("errors", err), ("newer", newer)] {
        if !list.is_empty() {
            println!("\n{title}:");
            for l in list {
                println!("{l}");
            }
        }
    }
    if !all && hidden > 0 {
        println!("\n{}", ui::d(format!("{hidden} untracked or ignored: buildbot check --all")));
    }
    Ok(())
}

