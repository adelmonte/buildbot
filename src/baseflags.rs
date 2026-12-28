//! `[base_flags]`: the flags every build starts from, before tuning.

use serde::{Deserialize, Serialize};

/// Tuning (`march`, `opt_level`, `frame_pointers`...) rewrites these, so
/// `cflags` keeps `-march=x86-64 -mtune=generic` and `-O2` as the words it swaps.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BaseFlags {
    pub cflags: String,
    pub cxxflags: String,
    pub fflags: String,
    pub ldflags: String,
    pub ltoflags: String,
    pub rustflags: String,
    pub debug_cflags: String,
    pub debug_rustflags: String,
    /// What packaging does: strip, docs, !libtool, !staticlibs, emptydirs, zipman, purge, !debug, lto.
    pub options: Vec<String>,
    pub strip_binaries: String,
    pub strip_shared: String,
    pub strip_static: String,
    pub man_dirs: Vec<String>,
    pub doc_dirs: Vec<String>,
    pub purge_targets: Vec<String>,
}

impl Default for BaseFlags {
    fn default() -> Self {
        let list = |s: &str| s.split_whitespace().map(String::from).collect();
        let c = "-march=x86-64 -mtune=generic -O2 -pipe -fno-plt -fexceptions -Wp,-D_FORTIFY_SOURCE=3 -Wformat -Werror=format-security -fstack-clash-protection -fcf-protection -fno-omit-frame-pointer -mno-omit-leaf-frame-pointer";
        BaseFlags {
            cflags: c.into(),
            cxxflags: format!("{c} -Wp,-D_GLIBCXX_ASSERTIONS"),
            fflags: "-march=x86-64 -mtune=generic -O2 -pipe -fno-plt -Wp,-D_FORTIFY_SOURCE=3 -fstack-clash-protection -fcf-protection -fno-omit-frame-pointer -mno-omit-leaf-frame-pointer".into(),
            ldflags: "-Wl,-O1 -Wl,--sort-common -Wl,--as-needed -Wl,-z,relro -Wl,-z,now -Wl,-z,pack-relative-relocs".into(),
            ltoflags: "-flto=auto".into(),
            rustflags: "-C force-frame-pointers=yes".into(),
            debug_cflags: "-g".into(),
            debug_rustflags: "-C debuginfo=2".into(),
            options: list("strip docs !libtool !staticlibs emptydirs zipman purge !debug lto"),
            strip_binaries: "--strip-all".into(),
            strip_shared: "--strip-unneeded".into(),
            strip_static: "--strip-debug".into(),
            man_dirs: list("usr/man usr/info usr/share/man usr/share/info usr/local/man usr/local/info usr/local/share/man usr/local/share/info"),
            doc_dirs: list("usr/doc usr/gtk-doc usr/share/doc usr/share/gtk-doc usr/local/doc usr/local/gtk-doc usr/local/share/doc usr/local/share/gtk-doc"),
            purge_targets: list("usr/info/dir usr/share/info/dir .packlist *.pod"),
        }
    }
}

impl BaseFlags {
    /// As shell assignments, read before buildbot's tuning lines.
    pub fn script(&self) -> String {
        let q = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
        let arr = |v: &[String]| v.iter().map(|w| q(w)).collect::<Vec<_>>().join(" ");
        let mut s = String::new();
        for (k, v) in [
            ("CFLAGS", &self.cflags),
            ("CXXFLAGS", &self.cxxflags),
            ("FFLAGS", &self.fflags),
            ("FCFLAGS", &self.fflags),
            ("LDFLAGS", &self.ldflags),
            ("LTOFLAGS", &self.ltoflags),
            ("RUSTFLAGS", &self.rustflags),
            ("DEBUG_CFLAGS", &self.debug_cflags),
            ("DEBUG_CXXFLAGS", &self.debug_cflags),
            ("DEBUG_FFLAGS", &self.debug_cflags),
            ("DEBUG_RUSTFLAGS", &self.debug_rustflags),
            ("STRIP_BINARIES", &self.strip_binaries),
            ("STRIP_SHARED", &self.strip_shared),
            ("STRIP_STATIC", &self.strip_static),
        ] {
            s += &format!("{k}={}\n", q(v));
        }
        s += &format!("OPTIONS=({})\nBUILDENV=('!distcc' color '!ccache' check '!sign')\n", arr(&self.options));
        s += &format!("MAN_DIRS=({})\nDOC_DIRS=({})\nPURGE_TARGETS=({})\n", arr(&self.man_dirs), arr(&self.doc_dirs), arr(&self.purge_targets));
        s
    }
}
