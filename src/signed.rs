//! Who signed a commit: git's own ssh signatures (`gpg.format = ssh`), with
//! ed25519 keys, in software or on a security key. Read here from the commit
//! itself, so that neither a hub's word nor an ssh-keygen with its
//! allowed-signers file is needed.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256, Sha512};

#[derive(Debug, Clone, PartialEq)]
pub enum Signed {
    /// A good signature by the key with this fingerprint (as `ssh-keygen -l`
    /// writes it).
    By(String),
    No,
    /// By a kind of key that isn't read here (RSA, ECDSA, OpenPGP).
    Other,
    /// It doesn't fit the commit.
    Bad,
}

/// Reads ssh's strings: a length in four bytes, then that many.
struct Wire<'a>(&'a [u8]);

impl<'a> Wire<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n)?;
        self.0 = b;
        Some(a)
    }

    fn string(&mut self) -> Option<&'a [u8]> {
        let n = u32::from_be_bytes(self.take(4)?.try_into().ok()?);
        self.take(n as usize)
    }
}

/// A public key's parts: the key itself, and for one on a security key what
/// it's bound to.
fn public(blob: &[u8]) -> Option<(VerifyingKey, Option<&[u8]>)> {
    let mut w = Wire(blob);
    let kind = w.string()?;
    let key = VerifyingKey::from_bytes(w.string()?.try_into().ok()?).ok()?;
    let app = match kind {
        b"ssh-ed25519" => None,
        b"sk-ssh-ed25519@openssh.com" => Some(w.string()?),
        _ => return None,
    };
    w.0.is_empty().then_some((key, app))
}

/// The commit as it was signed, and the signature: git keeps it in a header.
fn split(commit: &[u8]) -> (Vec<u8>, Option<String>) {
    let end = commit.windows(2).position(|w| w == b"\n\n").map_or(commit.len(), |i| i + 1);
    let (mut plain, mut sig, mut inside) = (Vec::new(), None::<String>, false);
    for l in commit[..end].split_inclusive(|b| *b == b'\n') {
        if inside && l.starts_with(b" ") {
            if let Some(s) = &mut sig {
                s.push_str(&String::from_utf8_lossy(&l[1..]));
            }
            continue;
        }
        inside = l.starts_with(b"gpgsig ");
        match l.strip_prefix(b"gpgsig ") {
            Some(first) => sig.get_or_insert_default().push_str(&String::from_utf8_lossy(first)),
            None => plain.extend(l),
        }
    }
    plain.extend(&commit[end..]);
    (plain, sig)
}

/// The key a signature is by, if it's a good one for this text. The layout
/// is in openssh's PROTOCOL.sshsig.
fn signer(blob: &[u8], text: &[u8]) -> Option<Vec<u8>> {
    let mut w = Wire(blob);
    if w.take(6)? != b"SSHSIG" || w.take(4)? != 1u32.to_be_bytes() {
        return None;
    }
    let (key, space, reserved, hash, sig) = (w.string()?, w.string()?, w.string()?, w.string()?, w.string()?);
    if space != b"git" || !w.0.is_empty() {
        return None;
    }
    let digest = match hash {
        b"sha512" => Sha512::digest(text).to_vec(),
        b"sha256" => Sha256::digest(text).to_vec(),
        _ => return None,
    };
    let mut signed = b"SSHSIG".to_vec();
    for part in [space, reserved, hash, &digest] {
        signed.extend((part.len() as u32).to_be_bytes());
        signed.extend(part);
    }
    let (public, app) = public(key)?;
    let mut s = Wire(sig);
    if s.string()? != Wire(key).string()? {
        return None;
    }
    let raw = Signature::from_slice(s.string()?).ok()?;
    if let Some(app) = app {
        // A security key signs this, with its flags and how often it was used.
        let rest = s.take(5)?;
        signed = [&Sha256::digest(app)[..], rest, &Sha256::digest(&signed)].concat();
    }
    (s.0.is_empty() && public.verify_strict(&signed, &raw).is_ok()).then(|| key.to_vec())
}

/// Look at a commit's signature (`commit` as `git cat-file commit` has it).
pub fn check(commit: &[u8]) -> Signed {
    let (text, Some(sig)) = split(commit) else { return Signed::No };
    let Some(inner) = sig.trim().strip_prefix("-----BEGIN SSH SIGNATURE-----") else { return Signed::Other };
    let blob = inner.strip_suffix("-----END SSH SIGNATURE-----").and_then(|i| STANDARD.decode(i.split_whitespace().collect::<String>()).ok());
    let Some(blob) = blob else { return Signed::Bad };
    if blob.get(10..).and_then(|b| Wire(b).string()).is_some_and(|k| public(k).is_none()) {
        return Signed::Other;
    }
    match signer(&blob, &text) {
        Some(key) => Signed::By(format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(key)))),
        None => Signed::Bad,
    }
}
