//! Submissions against a stand-in hub on 127.0.0.1: its API and git's own
//! http-backend for the submission's repository. Keys and signatures are
//! made by ssh-keygen and git.

use crate::config::Config;
use crate::settings::Settings;
use crate::{hub, treegit, util};
use serde_json::json;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Desk {
    /// Fields that replace the API's own.
    says: BTreeMap<String, serde_json::Value>,
    revision: u64,
}

struct Hub {
    dir: PathBuf,
    cfg: Config,
    url: String,
    desk: Arc<Mutex<Desk>>,
    _turn: std::sync::MutexGuard<'static, ()>,
}

impl Drop for Hub {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const FOO: &str = "pkgname=foo\npkgver=1.0\npkgrel=1\narch=('x86_64')\nsource=(https://example.org/foo-$pkgver.tar.gz)\nsha256sums=('x')\nbuild() { make; }\n";

fn answer(mut s: TcpStream, repo: &Path, desk: &Mutex<Desk>) {
    let mut head = Vec::new();
    let mut b = [0];
    while !head.ends_with(b"\r\n\r\n") {
        if s.read(&mut b).unwrap_or(0) == 0 {
            return;
        }
        head.push(b[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let of = |name: &str| head.lines().find_map(|l| l.split_once(": ").filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.to_string())).unwrap_or_default();
    if of("Expect") == "100-continue" {
        let _ = s.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
    }
    let mut body = vec![0; of("Content-Length").parse().unwrap_or(0)];
    s.read_exact(&mut body).unwrap();
    let mut words = head.split(' ');
    let (method, path) = (words.next().unwrap().to_string(), words.next().unwrap().to_string());
    let (path, query) = path.split_once('?').unwrap_or((&path, ""));
    let mut reply = |status: u16, kind: &str, body: &[u8]| {
        let _ = s.write_all(format!("HTTP/1.1 {status} x\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
        let _ = s.write_all(body);
    };
    // The hub's other site leads to this one, repositories left out.
    if of("Host").starts_with("localhost") && path.starts_with("/submissions/") {
        let to = format!("http://{}{path}", of("Host").replace("localhost", "127.0.0.1"));
        let _ = s.write_all(format!("HTTP/1.1 303 x\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes());
        return;
    }
    let file = |p: &str| util::output(treegit::git(repo).args(["show", &format!("HEAD:{p}")])).ok();
    if let Some(rest) = path.strip_prefix("/submissions/foo/") {
        let mut c = Command::new("git");
        c.arg("http-backend").env("GIT_PROJECT_ROOT", repo.parent().unwrap()).env("GIT_HTTP_EXPORT_ALL", "1").env("PATH_INFO", format!("/foo/.git/{rest}"));
        c.env("REQUEST_METHOD", &method).env("QUERY_STRING", query).env("CONTENT_TYPE", of("Content-Type")).env("CONTENT_LENGTH", body.len().to_string()).env("HTTP_GIT_PROTOCOL", of("Git-Protocol"));
        c.env("HTTP_CONTENT_ENCODING", of("Content-Encoding"));
        let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(&body).unwrap();
        let out = child.wait_with_output().unwrap().stdout;
        let at = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let kind = String::from_utf8_lossy(&out[..at]).lines().find_map(|l| l.strip_prefix("Content-Type: ").map(String::from)).unwrap_or_default();
        return reply(200, &kind, &out[at + 4..]);
    }
    if path == "/submissions/foo" {
        return reply(200, "text/html", b"<h1>foo</h1>");
    }
    let d = desk.lock().unwrap();
    if path == "/api/submissions/foo" {
        let names = util::output(treegit::git(repo).args(["ls-tree", "-r", "--name-only", "HEAD"])).unwrap();
        let files: Vec<_> = names.lines().map(|n| { let t = file(n).unwrap(); json!({ "path": n, "size": t.len(), "sha256": sum(&t) }) }).collect();
        let mut a = json!({ "name": "foo", "version": "1.0-1", "revision": d.revision, "description": "", "submitter": "ann", "updated": 1797665073, "files": files,
            "status": "community", "accepted_revision": null, "system": false, "signed": "unsigned", "flags": [] });
        d.says.iter().for_each(|(k, v)| a[k] = v.clone());
        return reply(200, "application/json", a.to_string().as_bytes());
    }
    if let Some(p) = path.strip_prefix(&format!("/api/submissions/foo/{}/", d.revision)) {
        return match file(p) {
            Some(t) => reply(200, "text/plain", t.as_bytes()),
            None => reply(404, "text/plain", b""),
        };
    }
    reply(404, "text/plain", b"");
}

fn sum(text: &str) -> String {
    util::output_with_stdin(&mut Command::new("sha256sum"), text).unwrap().split(' ').next().unwrap().to_string()
}

impl Hub {
    fn new(name: &str) -> Hub {
        let _turn = treegit::tests::TURN.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("buildbot-hub-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (data, repo) = (dir.join("data"), dir.join("repos/foo"));
        for d in [data.join("tree"), data.join("work"), data.join("state"), repo.clone()] {
            std::fs::create_dir_all(d).unwrap();
        }
        util::output(treegit::git(&repo).args(["init", "-q", "-b", "main"])).unwrap();
        let on = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", on.local_addr().unwrap());
        let desk = Arc::new(Mutex::new(Desk::default()));
        let theirs = desk.clone();
        std::thread::spawn(move || {
            for s in on.incoming() {
                let (repo, desk) = (repo.clone(), theirs.clone());
                std::thread::spawn(move || answer(s.unwrap(), &repo, &desk));
            }
        });
        let pb = dir.join("package-build");
        std::fs::write(&pb, crate::follow_tests::PACKAGE_BUILD).unwrap();
        std::fs::set_permissions(&pb, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let me = util::output(Command::new("id").arg("-un")).unwrap().trim().to_string();
        let cfg = Config { data_dir: data, build_user: me, package_build: pb, march: "znver4".into(), ..Config::default() };
        let h = Hub { dir, cfg, url, desk, _turn };
        h.push(FOO, None);
        h
    }

    fn repo(&self) -> PathBuf {
        self.dir.join("repos/foo")
    }

    /// A key made by ssh-keygen: its file and its fingerprint.
    fn key(&self, name: &str) -> (PathBuf, String) {
        let f = self.dir.join(name);
        util::output(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", "x", "-f"]).arg(&f)).unwrap();
        let l = util::output(Command::new("ssh-keygen").arg("-lf").arg(&f)).unwrap();
        (f, l.split(' ').nth(1).unwrap().to_string())
    }

    /// The next revision, signed with `key`.
    fn push(&self, text: &str, key: Option<&Path>) {
        std::fs::write(self.repo().join("package.build"), text).unwrap();
        std::fs::write(self.repo().join("release-check.toml"), "[foo]\nsource = \"manual\"\n").unwrap();
        util::output(treegit::git(&self.repo()).args(["add", "-A"])).unwrap();
        let mut c = treegit::git(&self.repo());
        c.args(["-c", "gpg.format=ssh", "commit", "-q", "--allow-empty", "-m", "A version"]);
        if let Some(k) = key {
            c.arg(format!("-S{}", k.display()));
        }
        util::output(&mut c).unwrap();
        self.desk.lock().unwrap().revision += 1;
    }

    fn says(&self, key: &str, v: serde_json::Value) {
        self.desk.lock().unwrap().says.insert(key.into(), v);
    }

    fn page(&self) -> String {
        format!("{}/submissions/foo", self.url)
    }

    /// `buildbot add <page>` answered with `yes`: whether there was a
    /// question, and the package's settings when it went in.
    fn add(&self, yes: bool) -> (bool, Option<Settings>) {
        let asked = std::cell::Cell::new(false);
        let r = hub::review_with(&self.cfg, &self.page(), &|_| {
            asked.set(true);
            Ok(yes)
        });
        let Some(new) = r.unwrap() else { return (asked.get(), None) };
        crate::ops::put(&self.cfg, &new, Some("foo")).unwrap();
        hub::done(&new).unwrap();
        (asked.get(), Some(Settings::read(&self.cfg.tree().join("foo")).unwrap()))
    }

    fn head(&self) -> String {
        util::output(treegit::git(&self.repo()).args(["rev-parse", "HEAD"])).unwrap().trim().into()
    }
}

#[test]
fn a_signature_is_checked_here_and_its_key_remembered() {
    let h = Hub::new("signed");
    let (ann, print) = h.key("ann");
    let (eve, other) = h.key("eve");
    h.push(&FOO.replace("make;", "make all;"), Some(&ann));
    h.says("signed", json!("signed"));
    h.says("signer", json!("ann"));
    assert!(matches!(h.add(false), (true, None)));
    assert!(!h.cfg.tree().join("foo").exists(), "nothing is written before a yes");
    let s = h.add(true).1.unwrap();
    assert_eq!((s.hub_key.as_str(), s.hub_signer.as_str(), s.hub_commit), (print.as_str(), "ann", h.head()));
    // The same again: nothing to ask.
    assert!(!h.add(false).0);
    // The same files under another key: asked, though nothing else differs.
    h.push(&FOO.replace("make;", "make all;"), Some(&eve));
    assert!(matches!(h.add(false), (true, None)));
    // Unsigned: asked as well, and the key isn't forgotten over it.
    h.push(&FOO.replace("make;", "make all;"), None);
    h.says("signed", json!("unsigned"));
    let (asked, s) = h.add(true);
    assert!(asked);
    assert_eq!(s.unwrap().hub_key, print);
    assert!(h.add(false).0, "still not signed");
    // By the known key again: quiet. A new key taken with a yes: the known one.
    h.push(&FOO.replace("make;", "make all;"), Some(&ann));
    assert!(!h.add(false).0);
    h.push(&FOO.replace("make;", "make all;"), Some(&eve));
    assert_eq!(h.add(true).1.unwrap().hub_key, other);
}

#[test]
fn a_repository_with_other_files_vouches_for_nothing() {
    let h = Hub::new("other");
    let (ann, _) = h.key("ann");
    h.push(FOO, Some(&ann));
    // The API leaves out a file the signed commit has.
    let files = json!([{ "path": "package.build", "size": FOO.len(), "sha256": sum(FOO) }]);
    h.says("files", files);
    h.says("signed", json!("signed"));
    let s = h.add(true).1.unwrap();
    assert_eq!((s.hub_key.as_str(), s.hub_commit.as_str()), ("", ""));
}

#[test]
fn the_hubs_other_site_leads_to_its_repositories() {
    let h = Hub::new("site");
    let page = h.page().replace("127.0.0.1", "localhost");
    let dir = hub::review_with(&h.cfg, &page, &|_| Ok(true)).unwrap().unwrap();
    let s = Settings::read(&dir).unwrap();
    assert_eq!((s.hub, s.hub_commit), (Some(h.page()), h.head()));
}

#[test]
fn unsigned_is_allowed() {
    let h = Hub::new("unsigned");
    let s = h.add(true).1.unwrap();
    assert_eq!((s.hub_key.as_str(), s.hub_commit), ("", h.head()));
    h.push(&FOO.replace("make;", "make all;"), None);
    assert!(h.add(true).1.is_some());
}
