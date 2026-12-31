# How buildbot works

**At a glance:** buildbot keeps your own folder of build files (the *tree*), checks upstream projects for new releases, builds packages in a clean chroot with your CPU flags, and publishes them to one signed repo for native. Anything that fails is rolled back, so the repo only ever gets packages that built.

## The pieces

| File | What it does |
|---|---|
| `src/main.rs` | The command line: every `buildbot <command>`, plus `list` and `check` output |
| `src/status.rs` | `buildbot status` |
| `src/config.rs` | `/etc/buildbot.toml`, with defaults for everything |
| `src/tree.rs` | Loads the tree; works out build order and "who depends on this" |
| `src/loops.rs` | Packages that need each other to be built: finds them, and the fewest first builds that open the loop |
| `src/first.rs` | Runs those first builds, the rest and the full builds, and publishes what's right |
| `src/settings.rs` | A package's `SETTINGS` file |
| `src/srcinfo.rs` | Reads package metadata (runs `package-build info` as the build user) |
| `src/releases.rs` | Checks every package's upstream; decides patch, minor, major or noise |
| `src/build.rs` | The chroot (set up by native, builds under bubblewrap), the compiler flags, PGP keys, one build |
| `src/pin.rs` | Git packages: finding a commit in a repository, `buildbot pin` and `unpin` |
| `src/official.rs` | The official tree (`tree_upstream`): fetching it, which commit can be trusted, reading packages from it |
| `src/merge.rs` | An official change beside this server's own: the merge, versions and checksums |
| `src/follow.rs` | What happens to an official change: taken, waiting, rolled back; `buildbot follow` and `diff` |
| `src/hub.rs` | `buildbot add <submission page>`: what a hub says about it, the difference, the question |
| `src/signed.rs` | Whose key a commit is signed with (git's ssh signatures) |
| `src/autofix.rs` | Fixing failed builds from the rules in `autofix.toml` |
| `src/files.rs` | The repo's file list: which package has a file |
| `src/repo.rs` | Signing key, publishing, keeping old versions |
| `src/ops.rs` | The actions: add, drop, build, bump, stage, toolchain, rust-fix |
| `src/queue.rs` | Commands that wait while buildbot is busy |
| `src/jobs.rs` | Long commands as their own process, and `buildbot log` |
| `src/daemon.rs` | The loop the server runs |
| `src/track.rs` | Dropping what no client has any more |
| `src/client.rs` | Client side: run commands on the server over SSH, send `add` directories and `track` lists |
| `src/treegit.rs` | The tree's git history |
| `src/state.rs` | `state/state.json`: what's built, what failed, what's held. Also the lock |
| `src/util.rs` | Running commands, comparing versions, time formatting |

## On disk (`/var/lib/buildbot`)

```
tree/<pkgbase>/      package.build, SETTINGS, release-check.toml, .SRCINFO, patches...
first-builds/        the run that opens a loop of packages that need each other
repo/                index.toml + packages + .sig files (served over Tailscale), and
                     flags.toml: what each package was built with, for clients
repo/buildbot-host/  its own index.toml: host_march builds for the build chroot (host_repo)
chroot/root/         the master build chroot (native's)
chroot/buildbot-build/  throwaway copy for each build
pkgcache/            the chroots' package cache
staging/             only exists during a staging run
logs/<pkgbase>/      one log per build
work/                scratch space owned by the build user
sources/             downloaded source tarballs, shared between builds
gnupg-build/         keys for verifying upstream source signatures
gnupg-signing/       buildbot's own signing key (no passphrase)
state/state.json     what buildbot remembers
official/            buildbot's copy of the official tree (a bare git repository)
followed/<pkgbase>/  the package as it was before an official change that hasn't built yet
```

The tree is plain files. You can edit a build file by hand, and buildbot rebuilds it on the next cycle because the version (or the `.SRCINFO` timestamp) changed. If you edit without changing the version, run `buildbot build <pkg> --force`.

The tree is also a git repository, so every change has a history. When buildbot releases its lock (after a command or a daemon cycle) it commits what changed, as `buildbot <buildbot@localhost>`: the command, one line per package (added, dropped, `old -> new` version, which files) and notes such as why autofix changed a build file. Hand edits are committed on their own, as "Changes made outside buildbot", the next time buildbot takes the lock. `git -C tree log -p <pkg>` shows a package's story and `git -C tree revert` undoes a change. `tree_history = false` turns this off.

## Adding a package

`buildbot add <dir>...` puts package directories into the tree. Each one becomes `tree/<pkgbase>/`, replacing what was there. The package keeps its `SETTINGS` and `release-check.toml` unless the directory brings its own. A missing `release-check.toml` is written from the build file's sources (and `release_check_generated = true` is set). The tree's git history notes "added" or "replaced".

On a client, `buildbot add` packs each directory with bsdtar (leaving out `src/`, `pkg/`, built packages and `.git`) and sends it over SSH to the server's hidden `buildbot receive`. It waits for buildbot's lock; it isn't queued.

buildbot never adds packages by itself. Put every library a package links into the tree, so a library update goes through staging with its users.

## SETTINGS

Each tree package can have one. A missing file means the defaults:

```toml
policy = "auto"                # auto | hold-majors | manual
release_check_generated = false  # true = buildbot wrote release-check.toml; review it
local_changes = []             # e.g. ["rust-target"]
# march = "x86-64-v3"          # per-package override
# lto = false                  # set automatically after an LTO link failure
# rust_cpu = false             # set automatically when a build script crashed with target-cpu
# stock_flags = true           # build with the base flags as is
# tests = false                # never run check()
# jobs = 4                     # fewer parallel jobs (out-of-memory builds)
# hub = "https://..."           # the submission it was added from, with hub_revision and hub_maintainer
# hub_key = "SHA256:..."        # what that revision was signed with, and hub_signer: by whom
# hub_commit = "<commit>"       # its commit, and hub_files: a checksum of its files as they were taken
# origin = "https://..."        # the official tree it was taken from; without it, nothing is followed
# origin_commit = "<commit>"    # the commit of it this copy has everything of
# follow = false               # keep the official tree's changes out
# pinned = true                # stays at the commit in its build file (buildbot pin, unpin)
# rebuild_with = ["some-keyring"]  # rebuilt (pkgrel+1) whenever one of these tree packages publishes a new version
```

Change these with `buildbot set <pkg> <key> <value>`, or edit the file and `buildbot add` the directory again:

| Key | Values | When to use |
|---|---|---|
| `policy` | `auto`, `hold-majors`, `manual` | How much the daemon may do on its own |
| `march` | `x86-64-v3`, `generic`, `default`… | A package gets executed during other builds and crashes the server. Set automatically (to `host_march`) when a build crashed running its own programs |
| `lto` | `on`, `off`, `default` | Builds fine but misbehaves with LTO |
| `rust-cpu` | `off`, `default` | A Rust program run during the build crashes with target-cpu |
| `flags` | `stock`, `tuned` | Builds fine but crashes at runtime when tuned. Fastest fix: the base flags as is |
| `tests` | `off`, `default` | The test suite fails in the build chroot (no network, no terminal) though the package is fine |
| `jobs` | a number, `default` | The build runs out of memory |
| `alone` | `on`, `off` | With `parallel_builds`: a build that takes every core and most of the memory (a browser, a compiler) |
| `tmpfs` | `off`, `default` | With `tmpfs_builds`: a build too big for RAM. Set automatically when one fills it |
| `cache` | `off`, `default` | With `compiler_cache`: a build that fails under ccache/sccache. Set automatically when the cache errors |
| `mold` | `off`, `default` | With `mold`: a package that must be linked by ld. Set automatically when mold fails to link it |
| `distcc` | `off`, `on` | With `distcc_hosts`: a package whose compiles must all run on the server (`distcc = false` in the file) |
| `prereleases` | `on`, `off` | Follow upstream rc/beta releases even from a final one (a kernel that rides every -rc) |
| `update-days` | a number, `default` | At most one automatic update in that many days: for what releases daily and builds for hours (a browser's betas). `buildbot bump` still takes a release now |
| `follow` | `off`, `on` | With `tree_upstream`: keep the official tree's changes out of this package |

Changing anything but `policy`, `prereleases`, `update-days`, `alone`, `tmpfs`, `cache`, `distcc`, `links-ok`, `cycle-ok` or `follow` rebuilds the package on the next cycle.

## A daemon cycle

Every `check_interval_secs` (1 hour); when a build you started is still running then, the cycle starts as soon as that finishes:

0. **Tracking**: drop packages no client has any more (see "Clients"). Then prune old files.
   **The official tree** (`tree_upstream`): fetch it, check it, and put its changes into the packages that follow it (see below). They only edit the tree: step 2 builds them.
1. **Check upstream** first, so new releases show in `buildbot status` even while a long backlog builds. Each result is one of:
   - **current:** same as ours
   - **newer:** patch, minor or MAJOR
   - **noise:** older than ours, a VCS snapshot (`16.2.1+r23+g…`), or not a valid pkgver (`2.03.33-6.el9_9.1`). Ignored.
   - **untracked:** no `release-check.toml` (a `-git` package's names its branch), or a `release-check.toml` with a `cmd` source (it would run a shell command as root)
   - **error:** the check failed (often ftp.gnu.org throttling; it retries next hour). buildbot remembers since when a package's check has failed and how many times in a row, and forgets it at the first answer. `buildbot status --all` lists every check that is failing now; after `release_check_alert_days` (3) of nothing but failures the package is listed under "Needs you" (`0`: never). A package with no `release-check.toml`, or with `source = "manual"`, isn't a failure.
2. **Build what's pending.** Any tree package whose version isn't published yet: new adds, hand edits. Builds happen in dependency order. With `parallel_builds` above 1, that many build at once, each in its own copy of the chroot: a package starts once nothing it needs is still waiting or building, one with `alone = true` builds with nothing beside it, and each build is published as it finishes. `max_load` adds make's `-l` so the builds together don't overload the machine, and `build_priority = "idle"` (the default) runs buildbot and its builds on the CPU time and disk nothing else wants (`"normal"` turns that off). Three more settings make each build faster: `tmpfs_builds` works in RAM, `compiler_cache` keeps ccache and sccache caches so a rebuild (a pkgrel bump, an autofix retry) skips most compiling, and `mold` links with mold. `distcc_hosts` sends C and C++ compiles to other machines (see [Compile helpers](#distcc-distcc_hosts)). A build that fails because of one of them builds again without it and gets it turned off in its SETTINGS. A package whose build has no machine code (scripts, data, fonts) is built once: the host repo takes the clients' files. A package that already failed at this exact version is skipped until something changes, or until you run `buildbot retry`. If that took longer than `check_interval_secs`, upstream is checked again before step 3.

   **When builds start.** Two settings keep the daemon from starting builds at a bad time. `build_hours = "22:00-07:00"` starts them only inside that window of the day, in local time (it may run past midnight, or not: `"09:00-17:00"`); unset, they start at any time. `on_battery = "wait"` starts none while the machine runs on battery, which is when it has a battery and a charger and no charger is online; a machine without those (a desktop, a server) never does. The default, `"build"`, builds anyway. Both hold only the start of a build:
   - A build that is running always finishes, and so does a set staged together. With a list to build, the daemon asks before each package, so a window that closes stops it after the one that is building.
   - The cycle goes on without the builds: upstream is still checked every `check_interval_secs`, so `buildbot status` stays current. What is held besides the pending builds: the builds of new releases (step 3), of the host repo and of the further targets (steps 4 and 5).
   - Commands you run by hand ignore both: `buildbot build`, `retry`, `bump`, `host`, `verify`, `cycle` and the queue (`buildbot queue`) build at once.
   - While something waits, `buildbot status` says why (`waiting · on battery`, `waiting · builds start at 22:00`), and the daemon looks twice a minute whether builds may start: when they may, it starts a cycle then, without waiting for the next check.
3. **Act on newer versions**, patches first:
   - **Everything goes now; the big ones wait.** Libraries are bumped as soon as upstream releases, like apps. What makes that safe: a major release goes through staging with everything that uses it; a plain bump whose build no longer ships a soname the published one did (libjxl 0.12 -> 0.13, libassuan 2 -> 3) is restaged with the packages that link the old one; and a build made against a newer library than buildbot publishes is restaged against buildbot's (mpv against ffmpeg 9.1 while the repo had 9.0). That holds for big ecosystems too: a python or llvm major rebuilds every package that uses it, all or nothing. `hold-majors` makes a package's major releases wait for `buildbot bump`, for majors that need more than a rebuild (a PostgreSQL server's data directory).
   - **patch/minor →** bump. Set `pkgver`, set `pkgrel=1`, put new checksums in (`package-build sums`), build. If anything fails, the tree copy is restored exactly and the failure is recorded. It is retried when upstream releases something else, when the build file is edited (buildbot keeps a fingerprint of it with the failure), or when the retry timer runs out.
   - **The ABI check.** After a bump builds, buildbot reads the SONAMEs of its shared libraries straight from the ELF files (`libfoo.so.3`) and compares them with the published build's. Package metadata isn't used: it only lists sonames when the build file declares them. If a soname went away (`libfoo.so.3` → `libfoo.so.4`) and other tree packages link it, the bump goes through staging instead. A library that only adds a soname publishes normally.
   - **MAJOR, or anything in `always_stage` (python, perl…) →** staging.
   - Policy `hold-majors` holds a major release until `buildbot bump`; `buildbot status` counts them under "Handled by buildbot". Policy `manual` skips everything, and so does `pinned`.
   - **Git packages.** A check with `use_commit = true` gives a commit, which has no order: a package is at it when its `pkgver` carries the first seven characters. A bump writes the commit into the build file's `_commit=` line, runs `pkgver()` on the fetched sources (`package-build pkgver`) and takes what it prints; when that sorts below the version before, `epoch` goes up by one, or no client would take it.
   - **`buildbot pin <pkg> <commit>`** (`src/pin.rs`) finds the full commit in a clone without file contents, takes it as a bump would, and writes `pinned = true` to `SETTINGS`. A pin that doesn't build leaves everything as it was. While `pinned` is set the daemon takes no commit, `bump` and `stage --to` refuse, and changes of the official tree wait for `buildbot follow <pkg> --take`. `buildbot unpin` takes the key out again.

## Following the official tree (`tree_upstream`)

What it does and whom it trusts is in the README. How:

1. **Fetch.** `official/` is a bare repository; git runs without any configuration of the user's or the system's, without hooks or prompts, and speaks https or reads a local directory. The remote's default branch is followed. Objects are checked as they arrive (`fsckObjects`), so a path with `..` never gets in.
2. **Check.** The commit seen last must be in the new history. With `tree_key`, the newest commit on the first-parent line with a good signature by that key is the one that counts. The key is read into a keyring of its own each time.
3. **Compare** each following package's directory at that commit with the one at its `origin_commit`. The same, or older than it: nothing to do.
4. **Merge** each file with `git merge-file`: the copy at `origin_commit` is the base, the official one and the tree's are the two sides. `SETTINGS`, `.SRCINFO` and a `release-check.toml` buildbot wrote aren't compared; keys are only added. In the build file `pkgver`, `pkgrel`, `_commit` and the checksum arrays are taken out first and settled afterwards: each source's checksum comes from the side that has it for that very address, local files are summed again, and only a download neither side knows is fetched.
5. **Take it.** The directory from before is kept in `followed/`, the new one is swapped in whole, and the tree's history gets the official commit's message, with the merged files, what to look at and the commit's address below it.
6. **Settle** after each build. Built: the kept copy goes. Failed for good (not a download or the network, which are tried again): the kept copy comes back, along with what `state.json` knew then, unless someone edited the package in between; an edit is never undone. Several changes taken before a build go back together, to the last version that built.

Packages the official tree brings to the same new version that depend on each other (a Qt release) are staged as one group.

A crash at any point leaves a whole package: `work/backup-<pkgbase>` is put back when buildbot next takes its lock, and `followed/` is settled at the next cycle.

## Submissions

**A signature** is only as good as what it covers, so `buildbot add <submission page>` fetches the newest commit of the submission's repository and refuses to say anything about its signature unless that commit holds the very files the hub's API gave. The key's fingerprint is remembered in `SETTINGS`; an unsigned revision you accept doesn't make buildbot forget it. When the repository can't be reached the signature counts as not checked.

## When builds fail

What a tree built with tuned flags runs into:

- **LTO link failure** (`lto-wrapper: fatal error`, `collect2 ... -flto`, Rust's "`-C lto` are incompatible"): buildbot retries once without LTO right away. If that works, it sets `lto = false` in SETTINGS so later builds skip the failing attempt. This is ALHP's most common rescue.
- **Illegal instruction during a Rust build** (a build script or proc macro got `target-cpu` after all): retried once without Rust `target-cpu`, then `rust_cpu = false` is set in SETTINGS.
- **Failures with a known fix** (autofix): after any other failed attempt, buildbot reads the end of that attempt's log (the last 400 lines, where the failure is) against its built-in rules (`autofix.toml` in the source; a file at the `autofix_rules` path, `/etc/buildbot/autofix.toml`, replaces them). A rule pairs a log pattern with one build file edit: extra compiler flags (a newer compiler's warning made fatal by `-Werror`), an exported variable (CMake 4 refusing projects older than CMake 3.5), or a missing makedepend, found in the repo's file lists (`files.d/`, one file of paths for each package) as the package with the missing `.pc` file, CMake config, header or program (never the package itself, or one the chroot already has: adding those can't help). The first rule that matches and changes something is applied and the build runs again, up to six fixes per build. If a makedepend it added turns out to be linked by the result, it becomes a dependency too (one more rebuild). A build that then succeeds keeps the edits in the tree build file, and the reason for each fix goes into the tree's git history; `buildbot status` lists the package as auto-fixed for two weeks. buildbot itself knows no packages: what counts as fixable is all in the rules file, and an empty or missing file turns this off.
- **Network trouble** (mirror 5xx/429, timeouts, DNS, connection resets): not recorded as a failure. It is retried quietly on the next cycles, and only counts as a failure after 5 in a row. Even then it retries every 6 hours.
- **A bump whose new source can't be downloaded** is usually a release tag published before its tarball. buildbot rolls back and tries again in 6 hours, instead of waiting for the next release.
- **Hung builds** (deadlocked tests, stuck downloads) are killed after `silence_timeout_secs` (4h) with no new log output. There's no total time limit by default: chromium or LLVM can take longer than that on an older server and still be fine. A large LTO link can sit silent for about an hour, which is why the window is generous.
- **Missing PGP keys:** the package's `keys/pgp/` first, then each keyserver in `keyservers`.
- **Truncated builds:** a package containing an empty executable or shared library (the mark of an interrupted strip or link) is rejected, not published.
- **systemd-only daemons:** a package whose systemd unit runs a program that none of its own service files or jobs runs is rejected, not published: patch the build file to ship a service, or leave the unit out. Where those go is `service_dirs` (default `/usr/lib/supervisor`, `/etc/supervisor`, `/etc/schedule-daemon`); an empty list turns the check off. native refuses to install such a package from any repo as well, with its own `services` setting.
- **Crashes and kills:** if buildbot dies mid-bump or mid-staging, the next buildbot command restores the tree from its backups and deletes the unfinished staging run before doing anything else. Nothing from the interrupted run was published. It also clears what the kill left in the way: scratch directories in `work/`, build processes still running in the chroot dirs (bubblewrap process groups), and the lock files of native (in the chroot) and git.
- **Trouble around a build** (the repo can't be written, the chroot can't be read): that package is tried again in 6 hours and the rest of the cycle goes on.
- **Old C code** that newer GCC rejects: `extra_cflags` can turn those errors back into warnings (a line for it is in the example config). It's off by default, because those warnings are often real bugs.
- **Runtime crashes after a tuned build** (emacs, PHP, the JDK's ZGC, a few `-O3` miscompiles): `buildbot set <pkg> flags stock`, or `lto off`.

## The build chroot

The chroot is native's. buildbot runs native on the host against it: `native --root data_dir/chroot/root --config /etc/native.toml`. The `native` setting names the binary; it must run on the host's CPU.

Before every use, buildbot writes the chroot's `/etc/native.toml` and copies in what native needs:

- **Repos:** staging repos first (during a staging run), then the host repo (`host_repo`), then buildbot's repo (`chroot_repo_server`, or the repo directory as `file://`). Nothing else: every package a build installs is one buildbot built.
- **Keys:** `keyring = /etc/native/keys/buildbot.gpg`, exported from buildbot's signing key. `verify` follows `sign`.
- **Other settings:** `services = []`, `protect = []`, `downloads = 5`, `auto_clean = false`. Then the `[chroot_native]` table is merged over all of it (for example `stand_in = { systemd = [] }`, or `prefer = ["rust"]` to pick which package provides a dependency); after its `prefer` choices come the packages the clients have installed.

**Creating it** (`buildbot init`, `buildbot chroot --recreate`): native installs `chroot_base` (base-devel by default) plus `chroot_with`. buildbot adds the build user to its passwd and group files, creates `/build`, `/pkgdest`, `/srcdest` and `/gnupg`, points `var/cache/native/pkg` at `data_dir/pkgcache`, and writes the marker `.buildbot-chroot`. `buildbot chroot` without `--recreate` updates it.

**Each build:**

1. `cp -a --reflink=auto` the master chroot into `chroot/buildbot-build`, with the host's `resolv.conf`.
2. Write the flags into `etc/buildbot-flags` in the copy.
3. `native install -y --asdeps --needed <deps>` into the copy.
4. Run `package-build build` in the copy under `bwrap`: fetching and checking the sources and everything up to `check()` as the build user (`setpriv --reuid/--regid --clear-groups`), then the package functions and the packing as root over a private range of user ids (`package_ids_start`). bwrap unshares user, ipc, pid and uts, uses the copy as `/`, mounts `/dev`, `/proc` and tmpfs `/tmp` and `/run`, and shares the network.

The host needs `bwrap`, `setpriv`, `bsdtar`, `curl`, `git`, `gpg`, `package-build` and a native that runs there. `buildbot init` checks.

## Housekeeping

- The chroot has its own package cache (`data_dir/pkgcache`), shared by every build copy and pruned by buildbot.
- Build logs older than `log_retention_days` (30) are deleted each cycle.

## Flags (for speed)

On top of `-march=<march>`, every tuned build gets:
- `-O3` (Rust `opt-level=3`). `opt_level = "-O2"` keeps the base flags'.
- `-fno-semantic-interposition` (`perf_cflags`).
- **No frame pointers.** They are for profiling and cost ~1–2%. `frame_pointers = true` keeps them.
- **No -debug packages** (`debug_packages = false`).
- **LTO off from the start** for `llvm*` and `rust` (`lto_off`), so a known LTO failure doesn't cost hours first.
- `skip_pgp_on_missing_key = true`: meant to build without the signature check when a source's signing key can't be fetched from any keyserver. It has no effect yet: package-build has no option to leave the check out, so such a build fails at it and the log says so.

**On an old server, builds run the host repo's packages.** On a server that can't run the client's CPU code, buildbot's tuned builds must not be installed into the chroot: glib2's tools, qt's `moc`, `wayland-scanner` and many others are executed during other builds and would crash. `host_repo = true` gives the chroot builds the server can run (see [The host repo](#the-host-repo-host_repo--true)). Staged packages are the exception: a staging run installs the new versions on purpose.

## Taking over another builder's packages

`buildbot import-builds <repo directory>` publishes the package files found there for every tree package built at exactly the tree's version (a dotted pkgrel like `-3.1` counts as `-3`), re-signed with buildbot's key. Nothing gets rebuilt that doesn't need to be. A package is imported even when some of its split siblings are missing there (`python` without `python-tests`); those come with its next build. Imported packages are replaced naturally at their next update.

## Compile helpers (`distcc_hosts`)

Other machines can take C and C++ compiles off the server, through distcc:

```toml
distcc_hosts = ["xps/8", "mini:3632", "10.0.0.7:3632/12"]
```

Each entry is a host name or IPv4 address, `:port` when it isn't distcc's 3632, and `/N` for how many compiles it is sent at once (4 without). An entry that isn't one of those is an error when the config is read. With the list set, `distcc` joins the build chroot's packages.

**On each helper:** install the `distcc` package, keep its compiler at the server's version, and run `distccd` allowing the server's address:

```bash
distccd --daemon --allow 10.0.0.2
```

**Only C and C++ compiling is shared.** Rust, linking, link-time optimisation and tests still run on the server, so a build that is mostly those gains little.

**Before each build** the server asks every helper, from inside the build's chroot, to compile an empty file (10 seconds each), and compares the compiler the object names (`readelf -p .comment`) with its own. A helper that doesn't answer, or runs another compiler version, is left out of that build, and the build log says so:

```
compile helper xps: left out, its compiler is "GCC: (GNU) 16.1.0", ours is "GCC: (GNU) 16.2.0"
```

With no helper left the build runs as if the setting were empty. A helper that dies during a build fails nothing: distcc compiles on the server instead.

**What the build gets:** `DISTCC_HOSTS` (the server with its usual job count, then the helpers), `DISTCC_DIR=/build/.distcc`, and make's `-j` raised by the helpers' numbers, unless the package sets `jobs`. With `compiler_cache`, ccache looks first and hands distcc what it doesn't have (`CCACHE_PREFIX=distcc`); without, distcc's compiler links (`/usr/lib/distcc/bin`) come first in `PATH`. distcc compiles on the server whatever names the server's own CPU (`-march=native`). `buildbot set <pkg> distcc off` keeps one package's compiles on the server.

## Things that ignore CFLAGS

Each needs its own flag, set automatically when the package isn't `generic`/`stock`:

- **Go**: `GOAMD64=v3` (Panther Lake has no AVX-512, so v3 is the top level). It has to be `export`ed: the build doesn't get it otherwise. ALHP shipped un-tuned Go for a while because of that.
- **Kernels**: `KCFLAGS`/`KCPPFLAGS`. ALHP shipped broken kernels until they switched to these.
- **Fortran**: `FFLAGS`/`FCFLAGS`.
- **Rust**: `target-cpu` in `RUSTFLAGS` (see the old-server section).

`opt_level = "-O3"` in the config gives `-O3` and Rust `opt-level=3`; `-O2` is there because `-O3` breaks a handful of packages at runtime.

## Releases that must land together

- **Related bumps:** when packages that depend on each other get new versions in the same cycle (a qt6 release: base plus modules), they go through staging as one set. ALHP's worst complaint was users upgrading mid-rebuild and getting half of qt6, with apps crashing. Packages of such a set that go to the same new version were released together and stay together: if one fails, none is published. One that merely depends on another (grpc and openssl, updated the same day) and fails stays behind alone: it is rolled back and shown as a failed update, and the rest is published, unless one of those drops a library version that something outside the published set links.
- **Kernels** (anything providing `WIREGUARD-MODULE`/`KSMBD-MODULE`, or `linux*` with a `-headers` package) always go through staging, so prebuilt modules such as `nvidia-open` are rebuilt with every kernel. DKMS modules are compiled on the client and aren't affected.
- **`always_stage`** (python, perl, ruby, lua, ocaml, ghc, boost): even minor releases move module paths or ABI. ALHP had "packages still linking python 3.x" after every Python release.

## Staging (all or nothing)

`buildbot stage <pkg> [--to <version>]`, or the daemon on a major release. `buildbot stage <pkg> --dry-run` lists what would be rebuilt, without building or taking the lock.

1. Back up the package and the tree packages that have to be rebuilt with it: those that need it at runtime directly, plus any whose published binaries link one of its libraries (read from the ELF `NEEDED` entries, so undeclared linking counts too). A release of a new series (python 3.14 to 3.15) also takes every tree package with files in the old series' directories (`usr/lib/python3.14/`), whether or not it says it needs the language. Their own dependents aren't included: rebuilding a package doesn't change what it offers them. Reading `NEEDED` means extracting every published package, so the results are cached per file in `state/needed.json`; the first run takes a while.
2. Bump the package. Give every dependent `pkgrel+1` so clients take the rebuild.
3. Copy the master chroot into `staging/chroot`, with a `buildbot-staging` repo above `buildbot`. The staging repo is signed with buildbot's key.
4. Check first that every package of the run can install what it needs to build, in the staging chroot (native's dry run; what the run itself provides doesn't count). One that can't would fail hours in: the run doesn't start, and says which and why. Then build everything in order. Each result goes into the staging repo so the next build links against it. The run stops at the first failure, since nothing of it can be published any more (related bumps go on while the rest can still be published; there a package whose dependency failed is skipped).
5. **All built:** publish everything to the real repo with one write of its `index.toml`, so clients get the whole set in one `native update`. **Anything failed:** restore every backup, publish nothing, and record the package as *held*, with what failed. It is tried again when upstream moves on, or when its build file or that of a package that failed changes. If it was a dependent whose build failed, that one is built once more without the new version: when it fails there too, `buildbot status` says the release waits for it instead of blaming the release. A rebuild that fails this way (no new release: a package rebuilt against buildbot's copy of a library) is tried again when its build file changes and once a week, not every cycle. An error that stops the run itself (the staging chroot can't take the new package, for example) is handled the same way.
6. Delete `staging/`. After a failure the packages that built are kept in `staging-kept/` for a week: the next attempt at the same releases takes a kept one when its build file is unchanged and everything of the run it builds on was kept too, and builds only the rest.

## Loops (`first_builds`)

Packages that need each other to be built, with none of them there. `loops.rs` finds them before anything is built, `first.rs` builds them.

1. **Find them.** What a build needs is what native would install for it: its build dependencies, and what those need to run, split package by split package. What the repos list (and can be installed), what the chroot holds, what buildbot has built and `stand_in` names count as there. The pending packages are gone through in their order; what's left over and needs itself, directly or through others, is a loop. If nothing is left over, the order stays exactly as it was.
2. **Choose the first builds.** Only packages with `bootstrap_without`, or with tests that need something. The smallest set that lets every package of the loop be built; of two as small, the one that only leaves out tests, then the one that leaves out nothing a package needs to run. After 3000 combinations it settles for a set that none can be left out of.
3. **Build,** when it's the loop's turn: after what it needs, with no other build beside it, in a copy of the chroot in `staging/` with two repos of its own above buildbot's: `first-builds/first` and `first-builds/full`. A first build is `package-build build --bootstrap`; automatic build fixes that add dependencies are off for it, and no build report comes of it or of a build that had one installed. A first build leaves its repo's list once the full one is there.
4. **Compare.** Of each build, a fingerprint of what another build can tell of it: `depends` and `provides`, the files, the contents of those that aren't documentation or programs, and for programs and libraries the soname, the libraries they link and the symbols they export. What was built with a package whose fingerprint is another now is built again, once.
5. **Publish** the full builds together, with one write of the repo's `index.toml`. Left out: what failed, what a failed package went into (or something that one went into), what needs one to run, and what links a library only a first build had. Version and release are those of the tree: `built` is recorded only now, so nothing counts as built before.
6. `first-builds/run.json` has every finished build: the version and files (`SETTINGS` aside) of all the packages that went into it, the checksums of what came out, and which builds it had installed. A run that was cut short, or failed, leaves it; the next one uses, for a week, what still matches, and removes the rest.

`state.json` keeps under `loops` what was said of a loop nothing opens, and which build files its last run failed with, so neither comes up again until one of them changes.

## Stale links

A build can link another version of a library than the one buildbot publishes. Before publishing, buildbot compares what the new build links against the sonames buildbot's own copies of its dependencies ship. A mismatch rebuilds it in staging against buildbot's published copy of that dependency (put in the staging repo as it is, not rebuilt), instead of publishing a package clients can't run. Symbol versions count too, and a version a library drops makes a bump go through staging like a removed soname. `buildbot check-links [pkg...]` runs the same check over what's published.

## The old-server problem (and `host_tools`)

When the build server's CPU is older than the client's (`march = "pantherlake"` built on a server that can't run it, `host_can_run_target = false`), three things follow, and buildbot handles each:

1. **Test suites can't run** (they execute the target code), so `check()` is turned off and the package counts as built without tests (`buildbot status --all` says how many, `buildbot list --untested` which).
2. **Anything the build server has to execute** can't be Panther Lake code: gcc, python, make, cmake, bash and other build tools. Those are listed in `host_tools` and built with `host_march` (`x86-64-v3`, which both machines run). Their tests do run. You lose nothing measurable: compilers and interpreters gain very little from `-march`. If some other package breaks a build because it gets executed during it, run `buildbot set <pkg> march x86-64-v3`. A package that runs its *own* freshly built programs during its build (Qt's code generators, Chromium's snapshot generator) crashes there too: buildbot sees the illegal instruction, builds it again with `host_march`, and sets `march` in its SETTINGS so later builds start there. `buildbot list` shows it as `march=x86-64-v3`.
3. **Rust:** cargo applies `target-cpu` to build scripts and proc macros too, and those run on the server. `buildbot rust-fix <pkg>` (or `--all`) rewrites the build file's `target/release` paths to `target/${CARGO_BUILD_TARGET:-.}/release`, and buildbot then builds it with an explicit `CARGO_BUILD_TARGET`. With an explicit target, cargo only applies `RUSTFLAGS` (and `target-cpu`) to the final binaries. The rewritten path is `target/./release` when no target is set, so the build file still works anywhere. Packages without the fix get `target-cpu` anyway, through cargo's `target-applies-to-host = false`: it keeps `RUSTFLAGS` away from build scripts and proc macros (dependencies they share with the binary are built twice). It's an unstable cargo setting, unlocked for cargo only (`__CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS=nightly`; rustc doesn't see a nightly channel, so crates can't switch on nightly code). If a future cargo stops honouring it, build scripts crash with an illegal instruction: buildbot then retries without `target-cpu` and sets `rust_cpu = false` in SETTINGS. Kernels get `KRUSTFLAGS` the same way as `KCFLAGS`; nothing built with them runs on the server.

If you ever build on a machine that can run Panther Lake code, set `host_can_run_target = true` and all three go away.

## The host repo (`host_repo = true`)

When the server can't run `march`'s code, the clients' builds can't run in the build chroot either. With `host_repo`, buildbot keeps a second repo, `repo/buildbot-host/` (`<repo_name>-host`), of `host_march` builds of everything the chroot installs: what the chroot holds, every build, check and runtime dependency of a tree package, and what those need to run (`Tree::host_set`). Clients never see it: their native lists only `buildbot`.

- After a package is published, buildbot puts the same version in the host repo. A package whose clients' build already runs on the server (a `host_tools` match, stock flags, glibc, or a `march` the server runs) goes in as those very files; anything else is built a second time with `host_march`, with its tests on. A failed host build is recorded (`host_failed`) and never touches the clients' repo.
- Each daemon cycle ends by catching the host repo up (`buildbot host` does it by hand), until the next release check is due; the rest continues next cycle. Packages that left the set leave the host repo.
- The chroot's native.toml lists `buildbot-host` before `buildbot`, so a build installs the host build of whatever the host repo has.
- A same-version package doesn't replace an installed one, so `buildbot chroot --recreate` once the host repo is filled.

## The server's own system (`host_system = true`)

With `host_repo`, the host repo can also be what the build server itself runs: `host_system = true`.

- The set grows by the server's system: what its native has installed (`/var/lib/native/native.db`), plus the names in `host_packages` (one per line, `#` comments). The file is for what the server should have before it has it, such as a kernel added for it. Their runtime dependencies come along.
- Those names count as one more client for dropping (`state/clients` plus this in-memory report), so nothing the server runs or is about to run is dropped. They don't count for the clients' repo.
- The clients' repo is for what the clients use: the names they report (installed, or taken by their apps) and the runtime dependencies of those, split package by split package (`depends` and `provides` of each one). A package with no name in that set is the server's alone: build tools, what only the server runs. Every build of it is a host build (`host_march`, tests on), published straight into the host repo; it isn't built twice. Until a client has reported, every package is the clients'.
- Split packages no client uses are built with the rest but left out of the clients' `index.toml`; their files stay, and the cycle lists one once a client takes it up. A package a client takes up that only the server had is built again for the clients.
- `host_only = true` in a package's SETTINGS (`buildbot set <pkg> host-only on`) makes it the server's alone even when a client has it.
- `host_tools_march` keeps the clients' copy of `host_tools`, and the fallback for builds that crash running their own programs, on a level every machine runs (say `x86-64-v3`) while `host_march` is the server's own CPU (`skylake`). Then host tools get their own host build too, instead of going in as the clients' files.
- `buildbot host --missing` lists names the server's system has or should have that no tree package provides: what to write build files for (or remove from the server) before it can run on buildbot alone.
- The server's `/etc/native.toml` lists the host repo (`file:///var/lib/buildbot/repo/buildbot-host`) as its repo.

## Flags

Before each build, buildbot writes `/etc/buildbot-flags` into the build copy:

- `-march=<march> -mtune=<march>` replaces the stock `-march=x86-64 -mtune=generic`. The per-package `march` override or `host_march` wins.
- `MAKEFLAGS=-j<cpus>`, `PACKAGER=buildbot <buildbot@localhost>`
- Host can't run target: `!check`, plus Rust `target-cpu` for the final code only (explicit cargo target for `rust-target` packages, `target-applies-to-host = false` for the rest, unless `rust_cpu = false`)
- Host can run target: Rust `target-cpu` for everything

After each build buildbot sources the build copy's `/etc/buildbot-flags` and records the result (CFLAGS, CXXFLAGS, LDFLAGS, LTOFLAGS, RUSTFLAGS, GOAMD64, and whether LTO, with the build file's own `options`, and tests were on). It's kept in the state with the published version and published as `flags.toml` beside the repo, signed like `index.toml`: native's TUI shows it in a package's details. Builds from before buildbot recorded flags show none until they're rebuilt.

## Toolchain

- `buildbot toolchain` rebuilds `linux-api-headers, glibc, binutils, gcc` (all `pkgrel+1`) through staging. Then, in the staging chroot, it compiles and runs C, C++, an autotools project and Rust (if installed) before publishing anything.
- Builds install only buildbot's own packages: a build dependency the tree lacks fails the build, so compilers and build tools belong in the tree like everything else.

## Clients

Install the same `buildbot` binary on each client. Its settings go in `/etc/native.toml`:

```toml
[buildbot]
server = "user@buildserver"     # SSH; key auth
remote_command = "sudo buildbot"
```

Then on the client:

- `buildbot add <dirs>` sends package directories to the server (see "Adding a package").
- `buildbot track` sends the server this machine's package lists, read from native: what's installed, what was installed explicitly, and what its sandboxed apps took from buildbot's repo (turn that off with `track_installed = false`). It refuses to send an empty list. The server never adds packages from these lists. At the start of each cycle it drops packages that no client has and that nothing kept in the tree needs to build or run. If the lists would drop more than 10% of the tree, nothing is dropped (a sign of a broken list). A client that's gone for good: delete its file in `state/clients/` on the server.
- `contrib/buildbot-track.hook` (instructions inside) runs `buildbot track` in the background after each native transaction.
- native takes buildbot's rebuild of a version you already have, so there's nothing to swap by hand.
- Every other command (`status`, `list`, `check`, `set`…) runs on the server over SSH, so a client works the same as being logged in there. `add`, `track`, `man` and `completions` run locally.

native setup:

```toml
# /etc/native.toml
[[repos]]
name = "buildbot"
server = "http://<server-tailscale-name>:8081/buildbot"
```

Then trust the key once (the fingerprint is printed by `buildbot init`). native checks the repo with `buildbot.asc`, exported into its keyring:

```
curl -O http://<server>:8081/buildbot/buildbot.asc
gpg --dearmor < buildbot.asc | sudo tee /etc/native/keys/buildbot.gpg >/dev/null
```

Rollback: `sudo native downgrade <pkg>` goes back to the previous version in the package cache. The repo also keeps the last 3 versions of every package.

## Setting up the server

The full walkthrough is in the README. In short:

```
cargo build --release && sudo install -m755 target/release/buildbot /usr/local/bin/
sudo buildbot man /usr/local/share/man/man1
# needs bubblewrap, util-linux, package-build, curl, jq, git, gnupg, and native
sudo cp contrib/buildbot.toml.example /etc/buildbot.toml   # edit
sudo buildbot init
sudo buildbot add <package dirs...>                     # or from a client
sudo buildbot build
# then the daemon: contrib/buildbot.service (systemd) or contrib/buildbot.dinit
# and serve /var/lib/buildbot/repo: contrib/nginx-buildbot.conf
```

The build host needs native built for its own CPU.

## Things to know

- A package should not rely on a library from outside the tree: nothing would rebuild it when that library's version changed. With the library in the tree, a version change goes through staging and its users get rebuilt.
- A broken build file in the tree is skipped with a warning (and shown as BROKEN in `buildbot status`). It never stops the rest.
- Only one buildbot process works at a time (`state/lock`). `build`, `drop`, `retry`, `bump` and `stage` given while buildbot is busy are queued and run between its builds, in order; other commands say "busy". The same command is queued once. `buildbot queue` lists what waits, numbered; `buildbot queue next <n>` runs one first, `buildbot queue drop <n>...` and `buildbot queue clear` take commands out, and `buildbot build <pkg> --next` queues a build ahead of everything waiting. The command running now is out of reach of those edits. A command taken out is gone for good, but that doesn't stop a package from being built: the next cycle still builds every package whose version isn't published yet.
- Commands that build run in a session of their own (`src/jobs.rs`), with their output in `logs/jobs/`; the terminal that asked follows that file and passes on the exit status. Ctrl+C ends the following, or the command itself when it doesn't hold the lock yet. `buildbot log` finds the running one through the lock's pid. `buildbot stop` ends the build and the rest of the run or cycle; a bump or staging run stopped that way is rolled back and not recorded as failed or held.
- A build stops when its package is dropped meanwhile, by a queued `buildbot drop` or because the last client that had it removed it.
- `release-check.toml` says where a package's releases are announced: one section per check, with `source = "git"`, `"github"`, `"gitlab"`, `"gitea"`, `"pypi"`, `"cratesio"`, `"npm"`, `"cpan"`, `"regex"`, `"httpheader"`, `"jq"`, `"debianpkg"`, `"combiner"` or `"manual"` and that source's keys. buildbot asks with git, curl and jq, `release_check_concurrency` checks at a time.
- `gitea = "owner/repo"` asks a Gitea or Forgejo site (`host`, `gitea.com` unless set; Codeberg is `codeberg.org`) for its tags with `use_max_tag = true`, or its newest commit with `use_commit = true`. `cratesio = "<crate>"` takes the newest version of a crate that wasn't yanked, and `npm = "<package>"` what npm calls the package's latest. `prefix`, `include_regex`, `exclude_regex`, `ignored`, `from_pattern` and `to_pattern` work with them as with every source.
- A check may have a fallback: a table named `fallback` inside its section, with the keys a section has (a fallback may have its own). It is asked only when the section's own source fails, never because that one answered with an older version, and its answer is then the package's. The failure is still remembered, so a source that is gone for good is reported: `release check failing for 4 days (the fallback answers): …`. `buildbot check <pkg>` says when a fallback answered. A fallback of a section a combiner reads from isn't asked.

  ```toml
  [foo]
  source = "gitea"
  host = "codeberg.org"
  gitea = "someone/foo"
  use_max_tag = true
  prefix = "v"

  [foo.fallback]
  source = "cratesio"
  cratesio = "foo"
  ```
