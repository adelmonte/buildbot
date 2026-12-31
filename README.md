# buildbot

**Your own build files, built for your CPU, updated the day upstream releases.**

buildbot turns a spare machine into a build server. You keep a folder of build files on it. buildbot builds them from source, tuned for your processor, checks upstream every hour for new releases, and serves the results as a signed repo for [native](https://github.com/nativelinux/native), which your computers install and update from.

Everything is built for your exact CPU, only the packages you choose, and new versions arrive without waiting for anyone to package them.

```console
$ buildbot status
:: buildbot                                          idle · next check in 34 min
   last full check 26m ago · 412 of 412 built

:: Needs you                                                          nothing

:: Handled by buildbot                                                        21
   blender  5.3.0 doesn't build yet · staying on 5.2.3-5
   python   3.15.2 breaks 36 of 53 packages that use it · staying on 3.14.10
   2 major releases wait for buildbot bump

:: Built today                                                             61
   firefox 161.0-1 · mesa 26.3.1-1 · linux 7.3.7-1 · +58
```

## From a GitHub link to an installed package

```console
$ sudo native install https://github.com/sharkdp/hexyl
```

That one line writes the build file, shows it to you, adds it to the tree, has it built, and installs it once it's published. The same in steps:

```console
$ buildbot new hexyl https://github.com/sharkdp/hexyl
downloading https://github.com/sharkdp/hexyl/archive/refs/tags/v0.17.0.tar.gz
hexyl: rust, 0.17.0 Apache-2.0
(the build file)
Add it to the tree? [y/N/e to edit] y

$ buildbot build hexyl
```

It takes the page you'd find a project on: **GitHub**, **GitLab** (gitlab.com, gitlab.freedesktop.org, gitlab.gnome.org, invent.kde.org…), **Codeberg** and other Gitea/Forgejo sites, **PyPI**, **crates.io** or **npm**, or any direct download link with `--pkgver`. It reads the newest release, its description and license, downloads it once to take the checksum and see what builds it (Cargo, meson, CMake, autotools, Python, Go or npm), and writes a clean build file in that build system's usual shape, plus the `release-check.toml` that watches the same site for new releases:

```bash
# Maintainer: you   (the `maintainer` setting; left out when unset)

pkgname=hexyl
pkgver=0.17.0
pkgrel=1
pkgdesc='A command-line hex viewer'
arch=('x86_64')
url='https://github.com/sharkdp/hexyl'
license=('Apache-2.0')
depends=('glibc' 'libgcc')
makedepends=('cargo')
source=("$pkgname-$pkgver.tar.gz::https://github.com/sharkdp/hexyl/archive/refs/tags/v$pkgver.tar.gz")
sha256sums=('72fa17397ad187eec6b295d02c7caabbb209a6e0d5706187b8a599bd5df8615e')

build() {
  cd "hexyl-$pkgver"
  cargo build --frozen --release
}
...
```

No CPU flags in it: buildbot adds those when it builds, so the same build file makes a Panther Lake build for you and a generic one for anyone else. From then on buildbot watches the project and builds each new release by itself.

`e` opens the build file in `$VISUAL` or `$EDITOR` before you answer, `y` puts it in the tree, and nothing is left in the current directory. `--yes` adds it without asking. `--draft` only writes `hexyl/` here, to change at your own pace; `buildbot add hexyl` adds it later.

Only a ready-made download? `buildbot new myapp-bin <github url> --type bin` repackages the release's Linux x86_64 tarball or AppImage without compiling.

No releases, or you want what's newer than the last one? `buildbot new foo-git <url> --git` packages the newest commit and follows the branch, and `--commit <id>` stays at one commit: see [Git packages](#git-packages).

## Contents

- [From a GitHub link to an installed package](#from-a-github-link-to-an-installed-package)
- [Why use it](#why-use-it)
- [How it works, in one minute](#how-it-works-in-one-minute)
- [Setting up the build server](#setting-up-the-build-server)
- [Setting up a client](#setting-up-a-client)
- [Day to day](#day-to-day)
- [The queue](#the-queue)
- [How updates are decided](#how-updates-are-decided)
- [Git packages](#git-packages)
- [Your own changes to a package](#your-own-changes-to-a-package)
- [Following the official tree](#following-the-official-tree)
- [Build files from a hub](#build-files-from-a-hub)
- [Configuration](#configuration)
- [Commands](#commands)
- [Updating buildbot](#updating-buildbot)
- [Troubleshooting](#troubleshooting)

## Why use it

- **Tuned for your CPU.** C, C++, Rust and Go are compiled for your exact processor, not generic x86-64.
- **Updates on the day.** New releases are built as soon as upstream tags them.
- **Never breaks your system.** A failed build is rolled back, and you keep what you have. Library updates are rebuilt together with everything that uses them, and ship all at once or not at all.
- **Your build files.** Every package is built from a build file you put in the tree, and `buildbot new` writes one from a GitHub link. buildbot only bumps versions and applies known fixes; your edits stay.
- **Hands-off.** Remove a package on every computer and buildbot drops it.

## How it works, in one minute

- **The tree** is a folder of build files on the build server (`/var/lib/buildbot/tree`), one per package. Each package directory holds its `package.build`, patches, a `SETTINGS` file and a `release-check.toml`. It's plain files under git, so every change has a history.
- **Upstream** is the project itself. buildbot asks it for new releases (each package's `release-check.toml` says where, with the keys nvchecker's config uses), and bumps the build file itself. A check can name a second place to ask when the first one fails: a `fallback` table inside it (see [how it works](docs/HOW-IT-WORKS.md)).
- **The daemon** runs a cycle every hour: check upstream, build what's new, publish only what built.
- **The build chroot** is a clean root set up by native. Each build runs in a fresh copy of it under bubblewrap, as an unprivileged build user.
- **Staging** is how risky updates ship: a new library version is rebuilt together with every package that uses it, and published all at once or not at all.
- **Clients** are the computers that install from buildbot. They install from the repo with native, and tell the server what they have installed, so it can drop what none of them use.

## Setting up the build server

You need a Linux machine that your computers can reach over SSH and HTTP. More cores and RAM help: big packages like Firefox want 32 GB, and the first full build of a desktop takes days.

The server needs `bwrap` (bubblewrap), `setpriv` and `runuser` (util-linux), `package-build` (it runs every build), `bsdtar`, `curl`, `git`, `gpg` and `jq`. It also needs [native](https://github.com/nativelinux/native) built for a CPU the server runs (`x86-64-v3` for most): buildbot uses it to set up and update the build chroot. `buildbot init` says what's missing.

**1. Install buildbot**

```bash
git clone <this repo> buildbot && cd buildbot
cargo build --release
sudo install -m755 target/release/buildbot /usr/local/bin/buildbot
sudo buildbot man /usr/local/share/man/man1                    # man pages: man buildbot, man buildbot-build...
buildbot completions | sudo install -Dm644 /dev/stdin /usr/local/share/fish/vendor_completions.d/buildbot.fish   # fish completions; optional
sudo cp contrib/buildbot.toml.example /etc/buildbot.toml
```

**2. Configure it.** Edit `/etc/buildbot.toml`. Every setting has a default; these are the ones to check:

```toml
march = "znver4"               # your CLIENT's CPU, as gcc names it (pantherlake, znver4, alderlake, ...)
host_can_run_target = false    # false if the server can't run code built for that CPU
host_march = "x86-64-v3"       # what the server can run (check: /lib/ld-linux-x86-64.so.2 --help)
```

Left alone, buildbot builds for `x86-64-v3`, which most x86 machines of the last ten years run, server included. If your clients have different CPUs, keep `march` at what all of them can run.

**3. Initialise.** This creates the build user, the signing key, an empty repo and the build chroot, and prints the signing key's fingerprint. Write that fingerprint down: clients check it.

The chroot is made by native, run on the server with `--root`. It gets `chroot_base` (base-devel by default) plus `chroot_with`, from buildbot's own repo: every package a build installs is one buildbot built. buildbot writes the chroot's `/etc/native.toml` itself before every use.

```bash
sudo buildbot init
```

**4. Add a GitHub token** (recommended). Many upstream version checks go through GitHub's API, which allows 60 requests an hour without a token and 5,000 with one.

1. Create a fine-grained token at <https://github.com/settings/personal-access-tokens/new>, with **Repository access: Public repositories** and no permissions.
2. Save it on the server, readable by root only:

   ```bash
   read -rsp 'token: ' t && printf '[keys]\ngithub = "%s"\n' "$t" | sudo install -m600 /dev/stdin /etc/buildbot-release-check-keys.toml
   ```

   The file is TOML: a `[keys]` section with `github = "<token>"`.

3. Add `release_check_keyfile = "/etc/buildbot-release-check-keys.toml"` to `/etc/buildbot.toml`.

**5. Serve the repo.** Any web server works. A config for nginx is included:

```bash
# install nginx with your package manager, then:
sudo cp contrib/nginx-buildbot.conf /etc/nginx/conf.d/buildbot.conf   # serves /var/lib/buildbot/repo on port 8081
sudo systemctl enable --now nginx
curl -s http://localhost:8081/buildbot/ | head                     # should list index.toml
```

**6. Start the daemon.** An init-sv service, a systemd unit and a dinit service are in `contrib/` (the package installs the init-sv one):

```bash
# init-sv
sudo cp contrib/buildbot.toml /etc/supervisor/buildbot.toml   # or the package's /usr/lib/supervisor/buildbot.toml
sudo svctrl enable buildbot

# systemd
sudo cp contrib/buildbot.service /etc/systemd/system/
sudo systemctl enable --now buildbot

# dinit
sudo cp contrib/buildbot.dinit /etc/dinit.d/buildbot
sudo dinitctl enable buildbot
```

**7. Add packages,** either here or later from a client. Each argument is a directory with a `package.build`:

```bash
sudo buildbot add ~/packages/firefox ~/packages/mpv
sudo buildbot build                  # builds everything not built yet
sudo buildbot status
```

The directory becomes `tree/<pkgbase>/`, replacing what was there. The package keeps its `SETTINGS` and `release-check.toml` unless the directory brings its own. If there is no `release-check.toml`, buildbot writes one from the build file's sources.

Put every library a package links in the tree too. Then a library update rebuilds what uses it, and nothing points at a version that's gone.

## Setting up a client

**1. Install buildbot** on the client the same way (`cargo build --release`, install the binary and the man pages). A client has no `/etc/buildbot.toml`: its settings go in `/etc/native.toml`, beside the repo.

**2. Point native at buildbot** in `/etc/native.toml`:

```toml
[buildbot]
server = "user@buildserver"     # SSH target of the build server (key login)
remote_command = "sudo buildbot"   # how to run buildbot there (just "buildbot" if you log in as root)

[[repos]]
name = "buildbot"
server = "http://buildserver:8081/buildbot"
```

On a machine that runs buildbot itself, leave out `[buildbot]` and point the repo at `file:///var/lib/buildbot/repo`.

**3. Trust the signing key** (the fingerprint printed by `buildbot init`). Both its folder and its file are named after the server's `repo_name`, here `buildbot`:

```bash
curl -O http://buildserver:8081/buildbot/buildbot.asc
gpg --show-keys buildbot.asc        # check the fingerprint
sudo install -d /etc/native/keys
gpg --dearmor < buildbot.asc | sudo tee /etc/native/keys/buildbot.gpg >/dev/null
```

**4. Update and report.** native swaps packages for buildbot's builds as it updates. Tell the server what this machine has installed:

```bash
sudo native update
buildbot track
```

**5. Install `contrib/buildbot-track.hook`** (instructions inside the file) so the server hears about every install and removal from then on.

On a client, every buildbot command except `new`, `add`, `track`, `man` and `completions` runs on the server over SSH, so a client works the same as being logged in there. `buildbot add <dir>` runs on the client: it packs the directory (without `src/`, `pkg/`, built packages and `.git`) and sends it to the server over SSH.

### What the server builds

buildbot builds what's in the tree. It never adds packages by itself: you add them with `buildbot add`. At the start of each cycle it drops packages no client has any more and nothing in the tree needs. So `native remove foo` on every computer gets `foo` dropped.

- Each client reports what's installed, what was installed explicitly, and what its sandboxed apps took from buildbot's repo.
- If the lists would drop more than 10% of the tree at once, nothing is dropped: that's more likely a broken list than a real removal.
- A client that's gone for good: delete its file in `state/clients/` on the server.
- `track_installed = false` in a client's config stops it from sending its list.

## Day to day

Mostly, nothing: the daemon checks, builds and publishes on its own, and your computers pick it up at their next update. `buildbot status` tells you whether anything needs you.

- **Needs you:** what buildbot gave up on, each with its cause: a package whose current version doesn't build, a rebuild that failed, or anything stuck for two weeks. A package no computer has installed also says what it's kept for.
- **Handled by buildbot:** nothing for you to do. A new release that didn't build or broke the packages using it (you keep the working version, and buildbot tries again at the next release or when you edit the build file), major releases waiting for `buildbot bump`, build files it fixed by itself.
- **Coming up:** builds waiting their turn.
- **Built today:** what was published today.

`buildbot status --all` shows the same sections with every package, the failing step's own error, and the log to read.

Common tasks:

| To | Run |
|---|---|
| Write a build file for a new program and add it | `buildbot new <name> <project url>` |
| Package a project's newest commit | `buildbot new <name>-git <url> --git` |
| Hold a git package at a commit, or let it go on | `buildbot pin <pkg> [commit]`, `buildbot unpin <pkg>` |
| Add or replace a package | `buildbot add <dir>` |
| Build something now instead of at the next cycle | `buildbot build <pkg>` |
| See why a package failed | `buildbot status --all`, or `buildbot show <pkg>` for its newest log |
| Build again after fixing the cause | `buildbot retry <pkg>` |
| Take an update buildbot reported but didn't build | `buildbot bump <pkg>` |
| Stop a package from updating by itself | `buildbot set <pkg> policy manual` |
| Take a set of packages that go together, such as a desktop environment | `buildbot add @xfce` (`buildbot add @` lists them) |
| Take a package from the official tree | `buildbot add <name>`, or the address of its page (with `tree_upstream`) |
| Compare your copy with the official one | `buildbot diff <pkg>` |
| Keep the official tree's changes out of a package | `buildbot set <pkg> follow off` |
| See a package's history | `git -C /var/lib/buildbot/tree log -p <pkg>` on the server |

## The queue

Only one buildbot works at a time. When you run `build`, `drop`, `retry`, `bump`, `stage`, `pin` or `verify <packages>` while it's busy (the daemon is building, say), the command isn't refused: it's queued, and runs as soon as buildbot is free. Queued commands run between builds, in order.

```console
$ buildbot queue
running  buildbot build firefox
      1  buildbot build terminal
      2  buildbot build native
      3  buildbot retry blender
```

- **`buildbot queue`** shows what's running and what's waiting, numbered.
- **`buildbot queue next 3`** moves number 3 (`retry blender`) to the top, so it runs right after `firefox`. `buildbot queue next blender` does the same by name.
- **`buildbot queue drop 2`** takes number 2 out. `buildbot queue drop 1 3` takes out several; names work here too.
- **`buildbot queue clear`** takes everything out.
- **`buildbot build vim --next`** queues a new build at the top instead of the bottom. If that build is already waiting, it moves to the top.

Things to know:

- The command that's running can't be moved or taken out, and nothing on this list interrupts it. **`buildbot stop`** does: it ends the build that's running (not marked failed; the package builds again with what's pending) and the rest of that run. Ctrl+C on a `buildbot build` doesn't: it only stops following (see below). With nothing building, `buildbot stop` cleans up after a buildbot that was killed mid-build.
- A command taken out is gone; nothing brings it back. Type it again to queue it again (with `--next` for a build you want at the top).
- Taking out a queued build doesn't mean the package won't be built. The daemon builds every package with an unpublished version at its next cycle anyway; the queued build only got it done sooner.
- The same command is only queued once. A queued build of a version buildbot publishes meanwhile is skipped.
- `--wait` on `build` and `verify` waits for buildbot to be free instead of queueing (while the daemon has work, that can be a long wait). `buildbot add` always waits.
- If buildbot isn't busy, none of this applies: the command just runs.
- **`buildbot progress <pkg>`** says where a package stands: building, queued (and where), cancelled, failed, published, or when the daemon builds it. `--json` is for programs: `native waiting` uses it.

### Cancelling a build

**`buildbot cancel <pkg>`** calls off one package's build, wherever it is:

- it's taken out of every queued `build` and `retry` (a command that builds others too keeps its place for them);
- a build of it that's running ends; the others go on, and it isn't marked failed;
- it stays unbuilt at its current version: a newer version builds as usual, and so do `buildbot build <pkg>` and `buildbot retry <pkg>`. `buildbot status` lists what's cancelled;
- a package that was only asked for (`keep on`, as `native install` sets, and no client has it) is let go: the next cycle drops it, with what only it needed.

`sudo native cancel <pkg>` on a client does the same and takes it off native's waiting list. Unlike `buildbot stop`, it ends one build and keeps it from coming back at the next cycle.
- The output of queued commands is in `logs/queue/` on the server.

## Long commands run by themselves

`build`, `retry`, `bump`, `stage`, `verify`, `cycle`, `host`, `target`, `toolchain` and `chroot` run on the build server as their own process. Your terminal only follows the output, so Ctrl+C, a closed terminal or a lost connection leaves the work running.

- **`buildbot log`** follows what's running, from any machine. With nothing running it shows how the last command ended.
- **`buildbot log firefox`** shows that package's newest build log, live while it builds. `--all` shows it from the start.
- **`buildbot stop`** ends it. An update stopped that way isn't marked failed: the next cycle tries it again.
- **`--detach`** starts the command and returns at once: `buildbot bump firefox --detach`.

A command that only waits for its turn (`build --wait`) ends with Ctrl+C.

## How updates are decided

| Release | What buildbot does |
|---|---|
| Patch or minor release | Builds it and publishes it right away. |
| A build that changes a library's version (soname) | Rebuilds it together with every package that links the old version, and publishes all or nothing. |
| Major release | Goes through staging (the same all-or-nothing rebuild). |
| Major release of a `hold-majors` package | Waits until you run `buildbot bump <pkg>`. |
| Anything for a `manual` package | Only updates when you run `buildbot bump <pkg>`. |
| A new commit on the branch a [git package](#git-packages) follows | Builds it and publishes it, unless the package is pinned. |

Set a package's policy with `buildbot set <pkg> policy <auto|hold-majors|manual>`. The default, `auto`, is safe for big ecosystems too (python, ruby, llvm): a major release rebuilds everything that uses it through staging, and if any of it fails nothing is published and buildbot stays on the old version. Use `hold-majors` where a major release needs more than rebuilding, like a PostgreSQL server whose data directory has to be migrated with `pg_upgrade`.

When an update fails, buildbot restores the build file exactly as it was and shows the failure in `buildbot status`. It tries again when upstream releases something newer, when you edit the build file, or after a while.

## Git packages

A package can be built from a git repository's commits instead of its releases:

```bash
buildbot new foo-git https://github.com/owner/foo --git              # the newest commit, always
buildbot new foo-git https://github.com/owner/foo --branch dev       # the newest commit of a branch
buildbot new foo-git https://github.com/owner/foo --commit 1a2b3c4   # this commit, and no other
buildbot add foo-git && buildbot build foo-git
```

Any git address works, not only GitHub's; `--commit` takes a full or shortened commit, or a tag. It writes the same kind of build file as for a release, with the commit in it:

```bash
pkgname=foo-git
pkgver=r75.1a2b3c4      # how many commits there are, and which one it is
_commit=1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d
source=("$pkgname::git+https://github.com/owner/foo.git#commit=$_commit")
```

- **Following a branch.** Every check asks for the branch's newest commit (`use_commit = true` in `release-check.toml`). When it moved, buildbot writes the new commit into the build file, builds and publishes it. One that doesn't build is rolled back and you keep the last good one. For a busy project, `buildbot set foo-git update-days 7` takes at most one a week.
- **Pinning.** `buildbot pin foo-git <commit>` moves the package to a commit and holds it there; without a commit it stays where it is. `buildbot unpin foo-git` lets it follow its branch again. `buildbot list` and `buildbot show` say which packages are pinned.
- **Going back.** A commit whose version sorts lower than the one before (an older one, or a branch whose history was rewritten) raises the package's `epoch`, so clients take it with their next `native update` like any other.
- **The same code every time.** The build file always names the commit, so a rebuild for another reason never brings in newer code.

An existing build file works the same way when it has a literal `_commit=<full commit>` line that its git source uses, and a `pkgver()` whose version carries the commit. Submodules aren't fetched: `buildbot new` warns when a project has them.

## Your own changes to a package

### Editing a build file

Edit your copy of the package directory and send it again with `buildbot add <dir>`. Or edit `tree/<pkgbase>/package.build` on the server by hand: buildbot commits the change to the tree's git history the next time it takes its lock. A changed version builds at the next cycle. If you edit without changing the version, `buildbot build <pkg> --force` rebuilds it.

### Renaming a package

To rename `foo` to `bar`:

1. In a copy of its directory, change `pkgname=foo` to `pkgname=bar` in the build file and add:

   ```bash
   provides=("foo=$pkgver")
   conflicts=('foo')
   replaces=('foo')
   ```

   Where the build file uses `$pkgname` for the source's name or directory, write the old name out.
2. In `release-check.toml`, change the `[foo]` heading to `[bar]`.
3. If `foo` has settings of its own, copy its `SETTINGS` file along: `bar` starts with the defaults otherwise.
4. `buildbot add bar`, then `buildbot build bar`.
5. `sudo native update` on each machine takes `foo` out and puts `bar` in, in one step.
6. `buildbot drop foo` takes the old one off the server.

- `replaces` is what makes machines switch; keep it, so one that hasn't updated for a while still does. A machine that holds `foo` keeps `foo`.
- `provides` keeps packages that depend on `foo` working until you change their build files.
- native doesn't move settings: if the program's own configuration directory has a new name too, that is yours to move.

### Per-package settings

Without editing the build file:

```bash
buildbot set <pkg> flags stock      # the base flags as is (some packages misbehave when tuned)
buildbot set <pkg> lto off          # no link-time optimisation
buildbot set <pkg> opt-level -O2    # its own optimisation level (-O1, -O2, -O3, -Os)
buildbot set <pkg> extra-flags "-fno-plt"  # added to its CFLAGS and CXXFLAGS
buildbot set <pkg> pgo off          # skip its build file's profile-guided build
buildbot set <pkg> jobs 4           # fewer parallel jobs (for builds that run out of memory)
buildbot set <pkg> march x86-64-v3  # a different CPU level for this one package
buildbot set <pkg> tests off        # don't run its test suite
buildbot set <pkg> prereleases on   # follow rc/beta releases too
buildbot set <pkg> distcc off  # compile only on the server (with distcc_hosts)
buildbot set <pkg> update-days 7    # at most one automatic update a week
```

They are stored in the package's `SETTINGS` file. `policy`, `prereleases`, `update-days`, `alone`, `tmpfs`, `cache`, `distcc`, `links-ok`, `cycle-ok` and `follow` rebuild nothing; any other key rebuilds the package at the next cycle. `buildbot show <pkg>` lists a package's settings; `buildbot set --help` lists every key.

## Following the official tree

A build file needs more than new versions: build fixes, new dependencies, security patches. With an official tree set, buildbot fetches it every cycle and brings its changes into the packages you took from it:

```toml
# /etc/buildbot.toml
tree_upstream = "https://git.example.org/native/tree"
tree_key = "/etc/buildbot-tree.asc"      # recommended: see "What you trust"
```

Without `tree_upstream` (the default) nothing is fetched and nothing changes.

`buildbot add <name>` (or `buildbot add` with the package's page in that tree) puts the official copy into your tree, with the packages it needs that you lack. `SETTINGS` records where it is from: `origin`, the tree, and `origin_commit`, the commit your copy has everything of. A directory added from a clone of the official tree is recognised and gets both too. **A package without them is never touched.** To have one follow anyway, `buildbot follow <pkg>` shows how yours differs, asks, and records them.

What happens to an official change:

| Your copy | The change |
|---|---|
| Not edited | Goes in as it is, committed to your tree's history with the official commit's message |
| Edited, other lines | Is merged with yours, file by file; the commit names the merged files |
| Edited, the same lines | Stays out. Your files stay exactly as they are, and `buildbot status` lists the package under "Needs you" |

To settle one that clashes, look at both with `buildbot diff <pkg>`, then either:

- work what you want of it into your copy, and `buildbot follow <pkg> --mine`: yours counts as up to date, and later changes are taken again;
- or `buildbot follow <pkg> --official`: the official copy replaces yours (a newer version you have stays).

**Versions.** A version buildbot bumped isn't an edit. `pkgver`, `pkgrel` and the checksums are left out of the merge and settled by rule. The higher version wins, with its own checksums. A source that is new to your version is downloaded and summed as in a bump; two different checksums for the same download are a clash. When something that matters to the package changed, `pkgrel` goes up so it is rebuilt; a comment, a release check or a license file rebuilds nothing. A rebuild (`pkgrel` alone) or an older version in the official tree isn't taken.

**The usual rules hold.** A `manual` package takes nothing by itself and a `hold-majors` one no major release (`buildbot follow <pkg> --take` takes what waits); a release goes through staging where a bump would. Everything is built with the rest of the queue, under the same limits, `build_hours` included. A change that doesn't build is taken out again: you're back on the build file that worked, `buildbot status` says which commit failed, and it's tried again when the official copy or yours changes, or with `buildbot retry <pkg>`.

**Security.** A change whose commit says `Security: yes` is marked `SECURITY` in the daemon's output and in `buildbot status`, and is listed under "Needs you" whenever it couldn't go in.

A package the official tree drops or renames stays in yours; the daemon says so once, and `buildbot status --all` keeps showing it. Packages from a hub follow their own submission, never the official tree.

### What you trust

Build files are programs. Whatever the official tree says is run on your server without anyone looking: in the build sandbox, and, for a package's install script, as root on every computer that installs it. So:

- **Without `tree_key`** you trust everyone who can push to that repository, whoever runs its server, and the certificate authorities your system trusts. Nothing else stands between them and your computers.
- **With `tree_key`**, a file with one public OpenPGP key, only commits up to the newest one with a good signature by exactly that key are taken. A signed commit vouches for everything before it. Commits after it wait, and `buildbot status` says so.

In both cases buildbot takes the tree only over https with the usual certificate checks, or from a local directory owned by the user buildbot runs as (root). It never goes backwards: when the last commit it saw isn't in the new history, it takes nothing more and says so under "Needs you" until you accept the new one with `buildbot follow --history <commit>`. Symlinks, submodules, paths out of the package's directory and oversized packages are refused. A change that moves sources to another host, changes `validpgpkeys` or adds or changes an install script goes in, but is pointed out ("look at this") in the commit, the daemon's output and `buildbot status`.

## Build files from a hub

`buildbot add https://<hub>/submissions/<name>` takes a build file someone shared. It shows the difference to your copy and asks; nothing is written before your yes. Below the difference stands what is known about it:

```
  status     community: nobody reviewed this revision; revision 3 was accepted
  system     touches it: a service (foo.toml)
  flags      a source without a checksum (foo.tar.gz)
  changed    since the revision before: sources from a new place (example.org)
  signature  signed by ann with SHA256:… (checked here; that the key is theirs is the hub's word)
```

- **status**, **system**, **flags** and **changed** are the hub's word: whether a reviewer accepted this very revision, and what a program noticed when reading the files. No flag is no proof of anything.
- **signature** is checked here, not taken from the hub: buildbot fetches the commit from the submission's git repository, makes sure it holds exactly the files it showed you, and checks its signature (ed25519 ssh keys). Whose key it is only the hub can say. An unsigned submission can be added like any other; it says so.

The key goes into the package's `SETTINGS` (`hub_key`, `hub_signer`) the first time. A later revision that isn't signed, is signed with another key or whose signature is wrong is pointed out and needs your yes, even when the files are the same. So does another maintainer. The first key is taken on trust: compare it with one you got from its owner if that matters to you.

## A package that differs by machine

Every build is told which repo it is for in `$BUILD_FOR` (`repo_name`, `host_repo_name`, or a `[[target]]`'s name), while the build file is read and in its functions. A build file may switch on it:

```bash
depends=(libglvnd)
_x11=false
if [[ $BUILD_FOR == buildbot-mediabox ]]; then
  depends+=(libx11)
  _x11=true
fi
```

A build file that names `BUILD_FOR` gets a second `.SRCINFO.host` for the host repo's side, and the host repo always gets a build of its own for it, never the clients' files. Version and release stay the same on every machine. Use it only where one machine needs what another must not have: each such package is two builds to keep working.

## Packages that need each other

freetype wants harfbuzz to be built, and harfbuzz needs freetype. As long as the repo has a build of one of them that can be installed, nothing is special: it is used, as for any other package. When neither is there (a new package from the official tree, a repo that starts from nothing), one of them has to be built without the other once, and its build file says it can be:

```bash
bootstrap_without=(harfbuzz)
```

(package-build's README has the rest, `$BOOTSTRAP` among it.) buildbot then takes the fewest such first builds that open the loop, builds the others with them, and the first-built ones again in full:

```
harfbuzz, freetype need each other to be built: first freetype without harfbuzz, then the other one, then it again in full
  building freetype 2.14.1-1 (first build)
  building harfbuzz 12.2.0-1 (with the first build of freetype)
  building freetype 2.14.1-1
  harfbuzz once more: freetype is different in full
  building harfbuzz 12.2.0-1
  ok: published 2 package(s) together
```

- **When only the tests close the loop** (`checkdepends`), no array is needed: a first build runs no tests.
- **A first build never gets out.** It is in no repo but the run's own, and publishing refuses any package that says it is one.
- **Once more** is built what had a first build installed that a build can tell from the full one: other files, headers or scripts, libraries that are called, link or export something else, other dependencies. If there's no such difference, as after a first build that only left out its tests, it stays as it is.
- **If one fails,** nothing it went into is published, nor what needs it to run. What only ran its tests with it is right without it, and is published. The failure is shown for that package, and the others wait for it: until its build file, or one of theirs, changes, or `buildbot retry`.
- **If the run is cut short,** the next one goes on with what was built, as long as the build files it was made from are the same.
- **If no build file offers what it takes,** `buildbot status` lists the loop under "Needs you", with what would open it (`bootstrap_without=(harfbuzz) in freetype's build file`). Whether that package builds without is for you to find out. Everything that doesn't need the loop is built.

`buildbot add <name>` says all this before it puts anything in the tree. `first_builds = false` turns it off: such packages then fail for what isn't there yet.

## Configuration

Everything lives in `/etc/buildbot.toml`; every setting has a default, and the daemon reads it again before each cycle. `contrib/buildbot.toml.example` lists them all with comments. The ones you're most likely to change:

| Setting | Default | What it does |
|---|---|---|
| `march` | `x86-64-v3` | The CPU your clients have, as gcc names it: set it to yours |
| `host_can_run_target` | `true` | Whether the server can run code built for `march`. If not, test suites are skipped and build tools are built for `host_march` |
| `host_march` | `x86-64-v3` | What the server itself can run |
| `opt_level` | `-O3` | Or `-O2` (a few packages miscompile with `-O3`) |
| `pgo` | `true` | Profile-guided builds where a build file has one (Firefox, Python, GCC...): the package is built twice, with a workload run in between, for a faster program and a longer build. Build files read it as `NATIVE_PGO` (`1` or `0`) |
| `check_interval_secs` | `3600` | How often the daemon runs a cycle |
| `build_hours` | any time | The daemon starts builds only inside this window of the day, in local time: `"22:00-07:00"` (past midnight) or `"09:00-17:00"`. A build that is running always finishes, the checks for new releases keep running, and commands you run by hand (`buildbot build`, `retry`, `bump`, `host`, `verify`, the queue) ignore it. Outside the window `buildbot status` says `waiting · builds start at 22:00` |
| `on_battery` | `build` | `"wait"`: the daemon starts no build while the machine runs on battery (`buildbot status`: `waiting · on battery`). Like `build_hours`: a running build finishes, checks keep running, commands run by hand ignore it |
| `hub_updates` | `false` | At each release check, also look for newer revisions of packages added from a hub (`buildbot add https://<hub>/submissions/<name>`) and list them under "Needs you". A newer revision is never taken by itself: `buildbot add` with the same page shows the difference and asks, and says so when the submission's maintainer or signing key has changed since you last added it. See [Build files from a hub](#build-files-from-a-hub) |
| `tree_upstream` | none | The official tree: a git repository of build files (`https://...`, or a local directory's whole path) whose changes come into the packages taken from it. See [Following the official tree](#following-the-official-tree) |
| `tree_key` | none | A file with the one public OpenPGP key that signs `tree_upstream`: only what it signed is taken |
| `add_ask_over` | `25` | `buildbot add` lists and asks before it takes more packages than this from the official tree at once (a package with what it needs that the tree lacks); `--yes` takes them without asking. `0`: never asks |
| `service_inits` | package-build's | The inits package-build makes a package's services for (`["dinit", "openrc"]`); `[]`: none |
| `bus_names` | package-build's | `false`: package-build makes no names for bus-daemon from a package's D-Bus files |
| `maintainer` | none | `buildbot new`: the name on the `# Maintainer:` line of the build files it writes. Unset: no such line |
| `keep_versions` | `3` | Versions of each package kept in the repo (the newest included), for rollback |
| `silence_timeout_secs` | `14400` | Kill a build that printed nothing for this long |
| `release_check_alert_days` | `3` | A package whose release check has failed for this many days is listed under "Needs you" in `buildbot status` (`0`: never) |
| `release_check_keyfile` | | A file with your GitHub token, for upstream checks (TOML: `[keys]`, then `github = "<token>"`) |
| `chroot_base` | `base-devel` | The tree package every build chroot starts from: the build tools |
| `chroot_with` | | Packages every build chroot gets besides `chroot_base` |
| `package_build` | `/usr/bin/package-build` | The package-build that runs every build, copied into each build's chroot; it also reads build files (.SRCINFO) and works out new checksums. The packages it makes are `.native.tar.zst` files (`package.toml`, `scripts/`, `files/`) |
| `[base_flags]` | the usual hardened `-O2` set | The flags every build starts from, before tuning: `cflags`, `cxxflags`, `fflags`, `ldflags`, `ltoflags`, `rustflags`, `debug_cflags`, `debug_rustflags`, `options`, `strip_binaries`, `strip_shared`, `strip_static`, `man_dirs`, `doc_dirs`, `purge_targets`. They stand whatever the build chroot's makepkg.conf says. Keep `-march=x86-64 -mtune=generic` and `-O2` in them: tuning swaps those words. |
| `may_lose_setuid` | none | Packages that may lose a setuid or setgid program from one build to the next. For any other package such a build isn't published. |
| `host_repo_name` | `<repo_name>-host` | The host repo's name. |
| `[[target]]` | none | A further CPU to build for: `name` (its repo's name, such as `buildbot-generic`) and `march`. Its repo, in `repo/<name>`, holds every package of the clients' repo: built again with that `-march`, or the clients' own files where those hold no machine code or already suit it. Tests are not run again. `buildbot target` fills them; the daemon does after the host repo. |
| `package_ids_start` | `3000000` | Where the range of 65536 user and group ids starts that a package's files may belong to while it's packed; nothing else on the server should use it |
| `native` | `native` | The native that sets up and updates the build chroot; it must run on the server's CPU |
| `[chroot_native]` | | More settings for the chroot's native.toml, e.g. `stand_in = { systemd = [] }` or `prefer = ["rust"]`. Where several packages provide what a build needs, these `prefer` choices come first, then whatever the clients have installed |
| `strip_unserviced_units` | `true` | A systemd unit whose program no init service runs is left out (recorded in the package's SETTINGS as `strip_units`) and the build runs again; `false` rejects the build instead |
| `host_repo` | `false` | With `host_can_run_target = false`: keep `buildbot-host`, `host_march` builds of everything the build chroot installs, so builds run on buildbot's own packages; clients never see it (see HOW-IT-WORKS) |
| `host_system` | `false` | With `host_repo`: the host repo is also the server's own system. What the server installs (its native database) and the names in `host_packages` join the host repo's set and count as a client for dropping, so the server runs buildbot's builds for its own CPU. Packages no client uses are built once, for the server only (see HOW-IT-WORKS) |
| `host_packages` | `/etc/buildbot-host-packages` | With `host_system`: names the server's system should have, one per line, kept and built before it installs them |
| `host_tools_march` | | The `-march` of `host_tools` in the clients' repo, and of builds that crash running their own programs: it must run on the server and every client. Empty: `host_march` |
| `first_builds` | `true` | Packages that need each other to be built: build as few of them as possible once without the others, then again in full. See [Packages that need each other](#packages-that-need-each-other) |
| `distcc_hosts` | none | Other machines that take C and C++ compiles off the server, through distcc: `["xps/8", "mini:3632"]`, `/N` being how many at once (4 without). Each needs the `distcc` package, the server's compiler version, and `distccd --daemon --allow <the server's address>` running. Only C and C++ compiling is shared: Rust, linking, link-time optimisation and tests still run on the server (see HOW-IT-WORKS) |
| `server` | | On a client: the build server's SSH target |

## Commands

| | |
|---|---|
| `buildbot status [--all]` | What's building, and whether anything needs you |
| `buildbot new <name> <url> [--type <t>] [--pkgver <v>]` | Write a build file and its `release-check.toml` from a project page (GitHub, GitLab, Codeberg/Gitea, PyPI, crates.io, npm) or a download, show it, and add it when you say yes. `--draft` only writes `<name>/` here; `--yes` adds without asking. `--type bin` repackages a ready-made Linux download |
| `buildbot new <name> <url> --git [--branch <b>] [--commit <c>]` | The same from a git repository's newest commit, a branch's, or one commit it stays at ([Git packages](#git-packages)) |
| `buildbot add <dirs>` | Put package directories into the tree (from a client too) |
| `buildbot add <name or page>` | Take a package, and what it needs, from the official tree (`tree_upstream`) |
| `buildbot follow <pkg> [--take\|--mine\|--official]` | How a package stands with the official tree, or start following it / take the change that waits / keep yours / take the official copy |
| `buildbot follow --history <commit>` | Go on with an official tree whose history was rewritten |
| `buildbot diff <pkg>` | Your copy against the official one |
| `buildbot drop <pkgs>` | Remove packages from the tree and the repo |
| `buildbot list` | What's in the tree |
| `buildbot show <pkg>` | A package's files, settings and newest build log |
| `buildbot build [pkgs] [--next]` / `buildbot retry <pkgs>` | Build now / clear a failure and build again |
| `buildbot stop` | Stop the build or command that's running, or clean up after one that was cut off |
| `buildbot queue` / `queue next <n>` / `queue drop <n>...` / `queue clear` | What waits while buildbot is busy / move one to the top / take some or all out (by number or package name) |
| `buildbot cancel <pkgs>` | Call off packages' builds, queued or running, until a newer version |
| `buildbot progress <pkgs>` | Where packages stand |
| `buildbot bump <pkg> [--to <version>]` | Update a package to a new upstream release |
| `buildbot pin <pkg> [commit]` / `buildbot unpin <pkg>` | Hold a git package at a commit / let it follow its branch again |
| `buildbot stage <pkg> [--dry-run]` | Rebuild a package with everything that depends on it, all or nothing |
| `buildbot check [pkgs] [--all]` | Report new upstream releases without building |
| `buildbot log [pkg] [--all]` | Follow what's running, or show the last command's output / a package's newest build log |
| `buildbot needs` | What needs you, one plain line each. `buildbot-notify` (run every 30 minutes for each user by schedule-daemon) turns new lines into desktop notifications |
| `buildbot set <pkg> <key> <value>` | Per-package settings (policy, flags, lto, jobs, march, tests, distcc, prereleases, follow) |
| `buildbot track` | (client) Tell the server what's installed here |
| `buildbot check-links [pkgs]` | Published packages that link a different library version than buildbot ships |
| `buildbot init` / `daemon` / `cycle` / `chroot` / `prune` / `toolchain` / `host` / `rust-fix` / `import-builds` | Running the server |

Every command has a man page (`man buildbot-queue`, `man buildbot-set`...) and `buildbot help <command>` shows the same text.

## Updating buildbot

```bash
git pull && cargo build --release
sudo install -m755 target/release/buildbot /usr/local/bin/buildbot
sudo buildbot man /usr/local/share/man/man1
buildbot completions | sudo install -Dm644 /dev/stdin /usr/local/share/fish/vendor_completions.d/buildbot.fish
```

On the server, the running daemon switches to the new binary at its next cycle; there's nothing to restart.

## Troubleshooting

**A package keeps failing.** `buildbot status --all` shows the failing step's own error and the log. Common fixes, each followed by `buildbot retry <pkg>`:

- Runs out of memory: `buildbot set <pkg> jobs 4`.
- Test suite fails in the chroot but the package is fine: `buildbot set <pkg> tests off`.
- Crashes at runtime after a tuned build: `buildbot set <pkg> flags stock` (or `lto off`).
- buildbot already retries LTO link failures without LTO, and fixes a set of known errors on its own (the rules are built in; a file at `/etc/buildbot/autofix.toml` replaces them, and `autofix_rules = ""` turns them off).

**"buildbot is busy".** Another buildbot holds the lock, usually the daemon. Commands that can wait are queued (see [The queue](#the-queue)); for the others, try again when `buildbot status` says idle.

**Rolling back a package.** `sudo native downgrade <pkg>` goes back to the previous version in the package cache. The repo also keeps the last `keep_versions` versions.

**Undoing a change to the tree.** The tree is a git repository: `git -C /var/lib/buildbot/tree log -p <pkg>` shows what changed, and `git revert` undoes it.

## More

- [docs/HOW-IT-WORKS.md](docs/HOW-IT-WORKS.md): how buildbot works inside, from the daemon cycle to the chroot, staging, flags and the old-server problem.
- `man buildbot`, and one page per command.
