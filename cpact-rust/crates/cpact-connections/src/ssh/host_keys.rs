// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! paramiko `HostKeys` (`hostkeys.py`) and the host-key check of `SSHClient.connect`.
//!
//! Library code, not CPACT logic: it runs inside `paramiko` in Python, so every SSH
//! impl (real, mock, replay) shares it and the offline tests exercise it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cpact_pyshim::{py_io, py_str};
use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;

use super::{MissingHostKeyPolicy, PKey, RejectPolicy, SshError};
use crate::b64;
use crate::pyerr::PyOsError;

/// Read SSH string `n` bytes at `pos` (u32 length prefix); returns (bytes, next pos).
#[must_use]
pub fn ssh_string(buf: &[u8], pos: usize) -> Option<(&[u8], usize)> {
    let len_bytes: [u8; 4] = buf.get(pos..pos.checked_add(4)?)?.try_into().ok()?;
    let len = usize::try_from(u32::from_be_bytes(len_bytes)).ok()?;
    let start = pos.checked_add(4)?;
    let end = start.checked_add(len)?;
    Some((buf.get(start..end)?, end))
}

/// Key types `PKey.from_type_string` accepts in paramiko 4.0 (DSS was removed),
/// with the blob type each class requires (`None` = any ECDSA curve).
fn blob_type_for(key_type: &str) -> Option<Option<&'static str>> {
    match key_type {
        "ssh-rsa" | "rsa-sha2-256" | "rsa-sha2-512" => Some(Some("ssh-rsa")),
        "ecdsa-sha2-nistp256" | "ecdsa-sha2-nistp384" | "ecdsa-sha2-nistp521" => Some(None),
        "ssh-ed25519" => Some(Some("ssh-ed25519")),
        // CATCH-ALL: UnknownKeyType → the line is skipped (logged at INFO by paramiko).
        _ => None,
    }
}

/// One `HostKeyEntry`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKeyEntry {
    pub hostnames: Vec<String>,
    pub key: PKey,
}

impl HostKeyEntry {
    /// `HostKeyEntry.from_line(line)`: `Ok(None)` for skipped lines.
    ///
    /// # Errors
    /// `InvalidHostKey` when the key field is not valid base64 (not an `SSHException`,
    /// so `HostKeys.load` lets it propagate).
    pub fn from_line(line: &str) -> Result<Option<Self>, SshError> {
        // re.split(" |\t", line): every single space or tab separates (empty fields kept).
        let fields: Vec<&str> = line.split([' ', '\t']).collect();
        let (Some(names), Some(key_type), Some(key)) = (fields.first(), fields.get(1), fields.get(2)) else {
            return Ok(None);
        };
        let blob = b64::decode_lenient(key.as_bytes())
            .map_err(|e| SshError::InvalidHostKey { line: line.to_owned(), error: e.0 })?;
        let Some(required) = blob_type_for(key_type) else { return Ok(None) };
        let Some((actual, _)) = ssh_string(&blob, 0) else { return Ok(None) };
        let actual = String::from_utf8_lossy(actual).into_owned();
        let ok = match required {
            Some(t) => actual == t,
            None => actual.starts_with("ecdsa-sha2-nistp"),
        };
        if !ok {
            // SSHException("Invalid key") → `except SSHException: continue` in load().
            return Ok(None);
        }
        // The key class constructor parses the rest of the blob; its non-SSHException
        // errors propagate out of `HostKeys.load` (oracle, paramiko 4.0).
        if let Some((_, pos)) = ssh_string(&blob, 0) {
            check_key_material(&actual, &blob, pos)?;
        }
        let hostnames = names.split(',').map(str::to_owned).collect();
        Ok(Some(Self { hostnames, key: PKey { name: actual, base64: b64::encode(&blob) } }))
    }
}

/// paramiko `Message.get_bytes(n)`: what is left (at most `n` bytes), zero-padded to `n`
/// when `n < 2**20`.
fn msg_get_bytes(buf: &[u8], pos: usize, n: usize) -> (Vec<u8>, usize) {
    let start = pos.min(buf.len());
    let end = start.saturating_add(n).min(buf.len());
    let mut out = buf.get(start..end).map(<[u8]>::to_vec).unwrap_or_default();
    if out.len() < n && n < (1 << 20) {
        out.resize(n, 0);
    }
    (out, end)
}

/// paramiko `Message.get_binary()` (`get_bytes(get_int())`).
fn msg_get_binary(buf: &[u8], pos: usize) -> (Vec<u8>, usize) {
    let (len, pos) = msg_get_bytes(buf, pos, 4);
    let len: [u8; 4] = len.try_into().unwrap_or([0; 4]);
    msg_get_bytes(buf, pos, usize::try_from(u32::from_be_bytes(len)).unwrap_or(usize::MAX))
}

/// Compare two big-endian two's-complement integers (`util.inflate_long`).
fn mpint_cmp(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let neg = |x: &[u8]| x.first().is_some_and(|b| b & 0x80 != 0);
    match (neg(a), neg(b)) {
        (true, false) => return Ordering::Less,
        (false, true) => return Ordering::Greater,
        // CATCH-ALL: same sign: compare the sign-extended magnitudes.
        _ => {}
    }
    let fill = if neg(a) { 0xFF } else { 0x00 };
    let width = a.len().max(b.len());
    let ext = |x: &[u8]| {
        let mut v = vec![fill; width.saturating_sub(x.len())];
        v.extend_from_slice(x);
        v
    };
    ext(a).cmp(&ext(b))
}

/// The key material checks of the paramiko 4.0 key classes that raise something other
/// than `SSHException` (checked against the oracle): `Ed25519Key` (`nacl.signing.VerifyKey`
/// needs exactly 32 bytes) and `RSAKey` (`cryptography`'s `RSAPublicNumbers` checks
/// `n >= 3`, then `3 <= e < n`, then odd `e`). ECDSA point errors are `SSHException`s in
/// paramiko (the line is skipped); they are not validated here (UNVERIFIED: a malformed
/// ECDSA line is kept).
///
/// # Errors
/// `nacl.exceptions.ValueError` / `ValueError` with the library texts.
fn check_key_material(key_type: &str, blob: &[u8], pos: usize) -> Result<(), SshError> {
    let value_error = |class: &str, message: &str| SshError::Other { class: class.to_owned(), message: message.to_owned() };
    match key_type {
        "ssh-ed25519" => {
            let (key, _) = msg_get_binary(blob, pos);
            if key.len() != 32 {
                return Err(value_error("nacl.exceptions.ValueError", "The key must be exactly 32 bytes long"));
            }
        }
        "ssh-rsa" => {
            let (e, pos) = msg_get_binary(blob, pos);
            let (n, _) = msg_get_binary(blob, pos);
            let three = [3_u8];
            if mpint_cmp(&n, &three).is_lt() {
                return Err(value_error("ValueError", "n must be >= 3."));
            }
            if mpint_cmp(&e, &three).is_lt() || mpint_cmp(&e, &n).is_ge() {
                return Err(value_error("ValueError", "e must be >= 3 and < n."));
            }
            if e.last().is_none_or(|b| b & 1 == 0) {
                return Err(value_error("ValueError", "e must be odd."));
            }
        }
        // CATCH-ALL: ECDSA (see above).
        _ => {}
    }
    Ok(())
}

/// `paramiko.HostKeys`.
#[derive(Debug, Clone, Default)]
pub struct HostKeys {
    entries: Vec<HostKeyEntry>,
}

/// `HostKeys.hash_host(hostname, salt)` with `salt` = an existing `|1|salt|hash` entry.
fn hash_host(hostname: &str, salt_entry: &str) -> Option<String> {
    let salt_b64 = salt_entry.split('|').nth(2)?;
    let salt = b64::decode_lenient(salt_b64.as_bytes()).ok()?;
    let mut mac = <Hmac<Sha1> as KeyInit>::new_from_slice(&salt).ok()?;
    mac.update(hostname.as_bytes());
    let digest = mac.finalize().into_bytes();
    Some(format!("|1|{}|{}", b64::encode(&salt), b64::encode(&digest)))
}

fn hostname_matches(hostname: &str, entry: &HostKeyEntry) -> bool {
    entry.hostnames.iter().any(|h| {
        h == hostname
            || (h.starts_with("|1|") && !hostname.starts_with("|1|") && hash_host(hostname, h).as_deref() == Some(h))
    })
}

impl HostKeys {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// `host_keys.load(filename)`: text mode in the locale encoding.
    ///
    /// # Errors
    /// `OSError` opening/reading, `UnicodeDecodeError`, `InvalidHostKey`.
    pub fn load(&mut self, filename: &Path) -> Result<(), SshError> {
        let shown = filename.display().to_string();
        let bytes = std::fs::read(filename).map_err(|e| PyOsError::from_io_open(&e, &shown))?;
        let text = py_io::decode(&bytes, py_io::locale_encoding())?;
        let text = py_io::universal_newlines(&text);
        for raw in text.split_inclusive('\n') {
            let line = py_str::strip(raw);
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some(mut entry) = HostKeyEntry::from_line(line)? else { continue };
            let names = std::mem::take(&mut entry.hostnames);
            entry.hostnames = names.into_iter().filter(|h| !self.check(h, &entry.key)).collect();
            if !entry.hostnames.is_empty() {
                self.entries.push(entry);
            }
        }
        Ok(())
    }

    /// `host_keys.lookup(hostname)`: the matching entries' keys in file order
    /// (`None` when nothing matches). Index 0 is `keys()[0]`.
    #[must_use]
    pub fn lookup(&self, hostname: &str) -> Option<Vec<PKey>> {
        let keys: Vec<PKey> =
            self.entries.iter().filter(|e| hostname_matches(hostname, e)).map(|e| e.key.clone()).collect();
        if keys.is_empty() { None } else { Some(keys) }
    }

    /// `host_keys.lookup(hostname)` as the mapping paramiko returns (its `SubDict`,
    /// keyed by key type), for `ssh_client.load_known_host_key`
    /// (Python reference: cpact/system_connections/ssh_client.py:70-81).
    #[must_use]
    pub fn lookup_dict(&self, hostname: &str) -> Option<HostKeySubDict> {
        self.lookup(hostname).map(HostKeySubDict)
    }

    /// `host_keys.check(hostname, key)`.
    #[must_use]
    pub fn check(&self, hostname: &str, key: &PKey) -> bool {
        self.lookup(hostname)
            .and_then(|keys| keys.into_iter().find(|k| k.name == key.name))
            .is_some_and(|k| k.base64 == key.base64)
    }
}

/// paramiko's `HostKeys.lookup()` result (`SubDict`, a `MutableMapping` keyed by key
/// type over the matching entries, in file order). Never empty (`lookup` returns
/// `None` instead), so `bool(entry)` is always true.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKeySubDict(Vec<PKey>);

impl HostKeySubDict {
    /// `entry.keys()`: one key-type name per matching entry (duplicates kept).
    #[must_use]
    pub fn keys(&self) -> Vec<&str> {
        self.0.iter().map(|k| k.name.as_str()).collect()
    }

    /// `key_type in entry`.
    #[must_use]
    pub fn contains(&self, key_type: &str) -> bool {
        self.get(key_type).is_some()
    }

    /// `entry[key_type]` / `entry.get(key_type)`: the first entry of that type.
    #[must_use]
    pub fn get(&self, key_type: &str) -> Option<&PKey> {
        self.0.iter().find(|k| k.name == key_type)
    }

    /// `entry.values()`: `entry[name]` for each name of `keys()`.
    #[must_use]
    pub fn values(&self) -> Vec<&PKey> {
        self.0.iter().filter_map(|k| self.get(&k.name)).collect()
    }

    /// `len(entry)`.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Always false (see type docs); for clippy's `len_without_is_empty`.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Lookup name paramiko uses: `host`, or `[host]:port` for a non-22 port.
#[must_use]
pub fn host_key_name(hostname: &str, port: u16) -> String {
    if port == 22 { hostname.to_owned() } else { format!("[{hostname}]:{port}") }
}

/// `os.path.expanduser("~")`: `USERPROFILE` (then `HOMEDRIVE`+`HOMEPATH`) on Windows,
/// `HOME` elsewhere.
#[must_use]
pub fn expand_home() -> Option<PathBuf> {
    if cfg!(windows) {
        if let Some(p) = std::env::var_os("USERPROFILE") {
            return Some(PathBuf::from(p));
        }
        let drive = std::env::var_os("HOMEDRIVE").unwrap_or_default();
        let path = std::env::var_os("HOMEPATH")?;
        let mut s = drive;
        s.push(path);
        Some(PathBuf::from(s))
    } else {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

/// `os.path.expanduser(os.path.join("~", ".ssh", "known_hosts"))`
/// (Python reference: cpact/system_connections/ssh_client.py:66). Without a home
/// directory Python returns the path unexpanded (`~\.ssh\known_hosts`), which
/// `os.path.exists` then resolves relative to the working directory. POSIX Python
/// falls back to the `pwd` database when `HOME` is unset; that fallback is not
/// reproduced (UNVERIFIED corner).
#[must_use]
pub fn system_known_hosts_path() -> PathBuf {
    let base = expand_home().unwrap_or_else(|| PathBuf::from("~"));
    base.join(".ssh").join("known_hosts")
}

/// The host-key state of one `SSHClient` (`_system_host_keys`, `_host_keys`, `_policy`).
#[derive(Clone)]
pub struct HostKeyStore {
    pub system: HostKeys,
    pub host: HostKeys,
    policy: Arc<dyn MissingHostKeyPolicy>,
}

impl Default for HostKeyStore {
    fn default() -> Self {
        Self { system: HostKeys::new(), host: HostKeys::new(), policy: Arc::new(RejectPolicy) }
    }
}

impl std::fmt::Debug for HostKeyStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostKeyStore").field("system", &self.system).field("host", &self.host).finish_non_exhaustive()
    }
}

impl HostKeyStore {
    /// `load_system_host_keys()`: `~/.ssh/known_hosts`, `IOError` masked.
    ///
    /// # Errors
    /// Non-`OSError` failures (bad base64, undecodable text).
    pub fn load_system_host_keys(&mut self) -> Result<(), SshError> {
        let Some(home) = expand_home() else { return Ok(()) };
        match self.system.load(&home.join(".ssh").join("known_hosts")) {
            Err(SshError::Os(_)) => Ok(()),
            other => other,
        }
    }

    /// `load_host_keys(filename)`.
    ///
    /// # Errors
    /// Any load failure.
    pub fn load_host_keys(&mut self, filename: &Path) -> Result<(), SshError> {
        self.host.load(filename)
    }

    /// `set_missing_host_key_policy(policy)`.
    pub fn set_policy(&mut self, policy: Arc<dyn MissingHostKeyPolicy>) {
        self.policy = policy;
    }

    /// Known keys for the server: system file first, the explicit file only when the
    /// system file has no entry (`SSHClient.connect`).
    #[must_use]
    pub fn known_keys(&self, hostname: &str, port: u16) -> Option<Vec<PKey>> {
        let name = host_key_name(hostname, port);
        self.system.lookup(&name).or_else(|| self.host.lookup(&name))
    }

    /// Key type paramiko moves to the front of the negotiated host-key algorithms.
    #[must_use]
    pub fn preferred_key_type(&self, hostname: &str, port: u16) -> Option<String> {
        self.known_keys(hostname, port).and_then(|k| k.first().map(|k| k.name.clone()))
    }

    /// The post-negotiation check of `SSHClient.connect`.
    ///
    /// # Errors
    /// The policy's exception for an unknown host, `BadHostKeyException` for a mismatch.
    pub fn verify(&self, hostname: &str, port: u16, server_key: &PKey) -> Result<(), SshError> {
        match self.known_keys(hostname, port) {
            None => self.policy.missing_host_key(&host_key_name(hostname, port), server_key),
            Some(keys) => {
                let ours = keys.iter().find(|k| k.name == server_key.name);
                if ours.is_some_and(|k| k.base64 == server_key.base64) {
                    return Ok(());
                }
                let expected = ours.or_else(|| keys.first()).cloned().unwrap_or_else(|| server_key.clone());
                Err(SshError::BadHostKey { hostname: hostname.to_owned(), got: server_key.clone(), expected })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob(name: &str) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&u32::try_from(name.len()).unwrap().to_be_bytes());
        b.extend_from_slice(name.as_bytes());
        let mut field = |bytes: &[u8]| {
            b.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_be_bytes());
            b.extend_from_slice(bytes);
        };
        if name == "ssh-rsa" {
            // e = 65537, n = an odd 64-bit number > e.
            field(&[0x01, 0x00, 0x01]);
            field(&[0x00, 0xC3, 0x5A, 0x11, 0x22, 0x33, 0x44, 0x55, 0x67]);
        } else {
            field(&[0x4B; 32]);
        }
        b
    }

    fn line(key_type: &str, blob: &[u8]) -> String {
        format!("h {key_type} {}", b64::encode(blob))
    }

    fn fields(name: &str, parts: &[&[u8]]) -> Vec<u8> {
        let mut b = Vec::new();
        for p in std::iter::once(name.as_bytes()).chain(parts.iter().copied()) {
            b.extend_from_slice(&u32::try_from(p.len()).unwrap().to_be_bytes());
            b.extend_from_slice(p);
        }
        b
    }

    /// Key-material errors as the oracle raises them from `HostKeyEntry.from_line`
    /// (paramiko 4.0: `nacl` for Ed25519, `cryptography` for RSA; `SSHException`s skip).
    #[test]
    fn key_material_matches_paramiko() {
        let err = |l: String| HostKeyEntry::from_line(&l).unwrap_err().traceback_last_line();
        let ed_short = fields("ssh-ed25519", &[b"abcd"]);
        assert_eq!(err(line("ssh-ed25519", &ed_short)), "nacl.exceptions.ValueError: The key must be exactly 32 bytes long");
        assert_eq!(err(line("ssh-ed25519", &fields("ssh-ed25519", &[]))), "nacl.exceptions.ValueError: The key must be exactly 32 bytes long");
        assert_eq!(err(line("ssh-ed25519", &fields("ssh-ed25519", &[&[7; 33]]))), "nacl.exceptions.ValueError: The key must be exactly 32 bytes long");
        let mut trailing = fields("ssh-ed25519", &[&[7; 32]]);
        trailing.extend_from_slice(b"zz");
        assert!(HostKeyEntry::from_line(&line("ssh-ed25519", &trailing)).unwrap().is_some());
        assert!(HostKeyEntry::from_line(&line("ssh-ed25519", &fields("ssh-rsa", &[&[7; 32]]))).unwrap().is_none());
        assert_eq!(err(line("ssh-rsa", &fields("ssh-rsa", &[&[1]]))), "ValueError: n must be >= 3.");
        assert_eq!(err(line("ssh-rsa", &fields("ssh-rsa", &[]))), "ValueError: n must be >= 3.");
        assert_eq!(err(line("ssh-rsa", &fields("ssh-rsa", &[&[1, 0, 1], &[5]]))), "ValueError: e must be >= 3 and < n.");
        assert_eq!(err(line("ssh-rsa", &fields("ssh-rsa", &[&[1], &[101]]))), "ValueError: e must be >= 3 and < n.");
        assert_eq!(err(line("ssh-rsa", &fields("ssh-rsa", &[&[4], &[101]]))), "ValueError: e must be odd.");
        assert!(HostKeyEntry::from_line(&line("ssh-rsa", &fields("ssh-rsa", &[&[3], &[100]]))).unwrap().is_some());
    }

    fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, text).unwrap();
        p
    }

    struct Reject;
    impl MissingHostKeyPolicy for Reject {
        fn missing_host_key(&self, hostname: &str, key: &PKey) -> Result<(), SshError> {
            Err(SshError::UnknownHostKey(format!("Host key for {hostname} ({} {}) is not in known_hosts.", key.name, key.fingerprint())))
        }
    }

    #[test]
    fn load_lookup_hashed_and_ports() {
        let dir = std::env::temp_dir().join(format!("cpact_kh_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ed = b64::encode(&blob("ssh-ed25519"));
        let rsa = b64::encode(&blob("ssh-rsa"));
        // Hashed entry for "hashed.example" with a fixed salt.
        let hashed = hash_host("hashed.example", &format!("|1|{}|x", b64::encode(b"saltsaltsaltsaltsalt"))).unwrap();
        let text = format!(
            "# comment\n\nhost-a,10.0.0.1 ssh-ed25519 {ed}\n[host-a]:2222 ssh-rsa {rsa}\nonlyhost ssh-rsa\nunknown ssh-dss {rsa}\nmismatch ssh-ed25519 {rsa}\n{hashed} ssh-rsa {rsa}\nhost-a ssh-ed25519 {ed}\n"
        );
        let p = write(&dir, "kh", &text);
        let mut hk = HostKeys::new();
        hk.load(&p).unwrap();
        assert_eq!(hk.entries.len(), 3, "duplicate host-a line must be dropped, bad lines skipped");
        assert_eq!(hk.lookup("10.0.0.1").unwrap()[0].name, "ssh-ed25519");
        assert_eq!(hk.lookup("[host-a]:2222").unwrap()[0].name, "ssh-rsa");
        assert!(hk.lookup("onlyhost").is_none());
        assert!(hk.lookup("mismatch").is_none());
        assert_eq!(hk.lookup("hashed.example").unwrap()[0].name, "ssh-rsa");
        // load_known_host_key's view (ssh_client.py:70-81): SubDict keyed by type.
        let d = hk.lookup_dict("[host-a]:2222").unwrap();
        assert_eq!(d.keys(), vec!["ssh-rsa"]);
        assert!(d.contains("ssh-rsa") && !d.contains("ssh-ed25519"));
        assert_eq!(d.get("ssh-rsa").map(|k| k.name.as_str()), Some("ssh-rsa"));
        assert_eq!(d.values().len(), 1);
        assert!(hk.lookup_dict("nohost").is_none());
        assert!(system_known_hosts_path().ends_with(Path::new(".ssh").join("known_hosts")));

        let mut store = HostKeyStore::default();
        store.load_host_keys(&p).unwrap();
        store.set_policy(Arc::new(Reject));
        let good = PKey::from_blob(&blob("ssh-ed25519")).unwrap();
        store.verify("host-a", 22, &good).unwrap();
        let mut other = blob("ssh-ed25519");
        other.push(0);
        let other = PKey::from_blob(&other).unwrap();
        let e = store.verify("host-a", 22, &other).unwrap_err();
        assert!(e.to_string().starts_with("Host key for server 'host-a' does not match: got '"));
        let e = store.verify("host-a", 2200, &good).unwrap_err();
        assert!(e.to_string().starts_with("Host key for [host-a]:2200 (ssh-ed25519 SHA256:"), "{e}");
        assert!(e.is_host_key_error());

        let p = write(&dir, "bad64", "h ssh-rsa Zm9vZ\n");
        let e = HostKeys::new().load(&p).unwrap_err();
        assert_eq!(
            e.to_string(),
            "('h ssh-rsa Zm9vZ', Error('Invalid base64-encoded string: number of data characters (5) cannot be 1 more than a multiple of 4'))"
        );
        let e = HostKeys::new().load(&dir.join("missing")).unwrap_err();
        assert!(e.to_string().starts_with("[Errno 2] No such file or directory: '"), "{e}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
