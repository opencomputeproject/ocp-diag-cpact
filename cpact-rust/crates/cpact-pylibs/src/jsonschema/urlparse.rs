// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! The parts of CPython 3.11.9 `Lib/urllib/parse.py` that `referencing` and
//! `jsonschema` use on `str` arguments: `urlsplit`, `urlparse`, `urlunsplit`,
//! `urlunparse`, `urljoin`, `urldefrag` (always `allow_fragments=True`), plus the
//! `Request` URL handling of `Lib/urllib/request.py` (`unwrap`, `_splittag`,
//! `_splittype`) that decides whether `urlopen` would read something without the network.
//!
//! Python reference: CPython v3.11.9 `Lib/urllib/parse.py:374-620`.

use super::JsonSchemaError as E;
use cpact_pyshim::py_fmt::str_repr;

type R<T> = Result<T, E>;

/// `uses_relative` (`parse.py:53`).
const USES_RELATIVE: [&str; 20] = [
    "", "ftp", "http", "gopher", "nntp", "imap", "wais", "file", "https", "shttp", "mms", "prospero", "rtsp", "rtsps",
    "rtspu", "sftp", "svn", "svn+ssh", "ws", "wss",
];

/// `uses_netloc` (`parse.py:58`).
const USES_NETLOC: [&str; 26] = [
    "", "ftp", "http", "gopher", "nntp", "telnet", "imap", "wais", "file", "mms", "https", "shttp", "snews", "prospero",
    "rtsp", "rtsps", "rtspu", "rsync", "svn", "svn+ssh", "sftp", "nfs", "git", "git+ssh", "ws", "wss",
];

/// `uses_params` (`parse.py:64`).
const USES_PARAMS: [&str; 16] =
    ["", "ftp", "hdl", "prospero", "http", "imap", "https", "shttp", "rtsp", "rtsps", "rtspu", "sip", "sips", "mms", "sftp", "tel"];

/// `scheme_chars` (`parse.py:82`).
fn is_scheme_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')
}

/// `SplitResult(scheme, netloc, path, query, fragment)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Split {
    pub scheme: String,
    pub netloc: String,
    pub path: String,
    pub query: String,
    pub fragment: String,
}

/// `ParseResult(scheme, netloc, path, params, query, fragment)`.
#[derive(Debug, Clone, Default)]
struct Parsed {
    scheme: String,
    netloc: String,
    path: String,
    params: String,
    query: String,
    fragment: String,
}

/// `str.find(sub, start)` in characters, as a byte offset (`None` for -1).
fn find_from(s: &str, c: char, start: usize) -> Option<usize> {
    s.get(start..).and_then(|t| t.find(c)).map(|i| i.saturating_add(start))
}

/// `_splitnetloc(url, 2)` for a `url` starting with `//`.
fn split_netloc(url: &str) -> (String, String) {
    let start = 2usize;
    let mut delim = url.len();
    for c in ['/', '?', '#'] {
        if let Some(w) = find_from(url, c, start) {
            delim = delim.min(w);
        }
    }
    (url.get(start..delim).unwrap_or("").to_owned(), url.get(delim..).unwrap_or("").to_owned())
}

/// Whether `ipaddress.ip_address(host)` accepts `host` (Python 3.11 rules: dotted-quad
/// IPv4 without leading zeros; IPv6 with an optional `%scope`), and whether it is IPv4.
fn ip_address(host: &str) -> Option<bool> {
    if host.parse::<std::net::Ipv4Addr>().is_ok() && host.is_ascii() {
        return Some(true);
    }
    let (addr, scope) = match host.split_once('%') {
        Some((a, s)) => (a, Some(s)),
        None => (host, None),
    };
    if scope.is_some_and(|s| s.is_empty() || s.contains('%')) {
        return None;
    }
    addr.parse::<std::net::Ipv6Addr>().ok().map(|_| false)
}

/// `_check_bracketed_host(hostname)` (`parse.py:441`).
fn check_bracketed_host(hostname: &str) -> R<()> {
    if let Some(rest) = hostname.strip_prefix('v') {
        // `re.match(r"\Av[a-fA-F0-9]+\..+\Z", hostname)`
        let hex_len = rest.chars().take_while(char::is_ascii_hexdigit).count();
        let after = rest.get(hex_len..).unwrap_or("");
        let ok = hex_len > 0 && after.strip_prefix('.').is_some_and(|tail| !tail.is_empty() && !tail.contains('\n'));
        if !ok {
            return Err(E::ValueError("IPvFuture address is invalid".to_owned()));
        }
        return Ok(());
    }
    match ip_address(hostname) {
        Some(true) => Err(E::ValueError("An IPv4 address cannot be in brackets".to_owned())),
        Some(false) => Ok(()),
        None => Err(E::ValueError(format!("{} does not appear to be an IPv4 or IPv6 address", str_repr(hostname)))),
    }
}

/// `_checknetloc(netloc)` (`parse.py:421`).
fn check_netloc(netloc: &str) -> R<()> {
    if netloc.is_empty() || netloc.is_ascii() {
        return Ok(());
    }
    let n: String = netloc.chars().filter(|c| !matches!(c, '@' | ':' | '#' | '?')).collect();
    let netloc2 = cpact_pyshim::py_unicodedata::normalize_nfkc(&n);
    if n == netloc2 {
        return Ok(());
    }
    if netloc2.chars().any(|c| matches!(c, '/' | '?' | '#' | '@' | ':')) {
        return Err(E::ValueError(format!(
            "netloc '{netloc}' contains invalid characters under NFKC normalization"
        )));
    }
    Ok(())
}

/// `_WHATWG_C0_CONTROL_OR_SPACE`.
fn is_c0_or_space(c: char) -> bool {
    c <= ' '
}

/// `urlsplit(url, scheme)` (`parse.py:453`).
pub(super) fn urlsplit(url: &str, scheme: &str) -> R<Split> {
    let url: String = url.trim_start_matches(is_c0_or_space).chars().filter(|c| !matches!(c, '\t' | '\r' | '\n')).collect();
    let mut scheme: String = scheme.trim_matches(is_c0_or_space).chars().filter(|c| !matches!(c, '\t' | '\r' | '\n')).collect();
    let mut url = url.as_str();
    let mut netloc = String::new();
    if let Some(i) = url.find(':')
        && i > 0
        && url.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && url.get(..i).is_some_and(|s| s.chars().all(is_scheme_char))
    {
        scheme = url.get(..i).unwrap_or("").to_ascii_lowercase();
        url = url.get(i.saturating_add(1)..).unwrap_or("");
    }
    let owned;
    if url.starts_with("//") {
        let (n, rest) = split_netloc(url);
        if (n.contains('[') && !n.contains(']')) || (n.contains(']') && !n.contains('[')) {
            return Err(E::ValueError("Invalid IPv6 URL".to_owned()));
        }
        if n.contains('[') && n.contains(']') {
            let after = n.split_once('[').map_or("", |(_, a)| a);
            let bracketed = after.split_once(']').map_or(after, |(b, _)| b);
            check_bracketed_host(bracketed)?;
        }
        netloc = n;
        owned = rest;
        url = owned.as_str();
    }
    let (rest, fragment) = url.split_once('#').unwrap_or((url, ""));
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    check_netloc(&netloc)?;
    Ok(Split { scheme, netloc, path: path.to_owned(), query: query.to_owned(), fragment: fragment.to_owned() })
}

/// `_splitparams(url)` (`parse.py:404`).
fn split_params(url: &str) -> (String, String) {
    let i = if let Some(slash) = url.rfind('/') {
        match find_from(url, ';', slash) {
            Some(i) => i,
            None => return (url.to_owned(), String::new()),
        }
    } else {
        match url.find(';') {
            Some(i) => i,
            None => return (url.to_owned(), String::new()),
        }
    };
    (url.get(..i).unwrap_or("").to_owned(), url.get(i.saturating_add(1)..).unwrap_or("").to_owned())
}

/// `urlparse(url, scheme)` (`parse.py:374`).
fn urlparse(url: &str, scheme: &str) -> R<Parsed> {
    let s = urlsplit(url, scheme)?;
    let (path, params) =
        if USES_PARAMS.contains(&s.scheme.as_str()) && s.path.contains(';') { split_params(&s.path) } else { (s.path, String::new()) };
    Ok(Parsed { scheme: s.scheme, netloc: s.netloc, path, params, query: s.query, fragment: s.fragment })
}

/// `urlunsplit(components)` (`parse.py:520`).
pub(super) fn urlunsplit(s: &Split) -> String {
    let mut url = s.path.clone();
    if !s.netloc.is_empty() || (!s.scheme.is_empty() && USES_NETLOC.contains(&s.scheme.as_str()) && !url.starts_with("//")) {
        if !url.is_empty() && !url.starts_with('/') {
            url.insert(0, '/');
        }
        url = format!("//{}{url}", s.netloc);
    }
    if !s.scheme.is_empty() {
        url = format!("{}:{url}", s.scheme);
    }
    if !s.query.is_empty() {
        url.push('?');
        url.push_str(&s.query);
    }
    if !s.fragment.is_empty() {
        url.push('#');
        url.push_str(&s.fragment);
    }
    url
}

/// `urlunparse(components)` (`parse.py:509`).
fn urlunparse(p: Parsed) -> String {
    let path = if p.params.is_empty() { p.path } else { format!("{};{}", p.path, p.params) };
    urlunsplit(&Split { scheme: p.scheme, netloc: p.netloc, path, query: p.query, fragment: p.fragment })
}

/// `urlsplit(url).geturl()`.
pub(super) fn geturl(url: &str) -> R<String> {
    Ok(urlunsplit(&urlsplit(url, "")?))
}

/// `urljoin(base, url)` (`parse.py:539`).
pub(super) fn urljoin(base: &str, url: &str) -> R<String> {
    if base.is_empty() {
        return Ok(url.to_owned());
    }
    if url.is_empty() {
        return Ok(base.to_owned());
    }
    let b = urlparse(base, "")?;
    let mut u = urlparse(url, &b.scheme)?;
    if u.scheme != b.scheme || !USES_RELATIVE.contains(&u.scheme.as_str()) {
        return Ok(url.to_owned());
    }
    if USES_NETLOC.contains(&u.scheme.as_str()) {
        if !u.netloc.is_empty() {
            return Ok(urlunparse(u));
        }
        u.netloc = b.netloc;
    }
    if u.path.is_empty() && u.params.is_empty() {
        u.path = b.path;
        u.params = b.params;
        if u.query.is_empty() {
            u.query = b.query;
        }
        return Ok(urlunparse(u));
    }
    let mut base_parts: Vec<&str> = b.path.split('/').collect();
    if base_parts.last().is_some_and(|l| !l.is_empty()) {
        base_parts.pop();
    }
    let segments: Vec<&str> = if u.path.starts_with('/') {
        u.path.split('/').collect()
    } else {
        let mut all: Vec<&str> = base_parts;
        all.extend(u.path.split('/'));
        // `segments[1:-1] = filter(None, segments[1:-1])`
        if all.len() > 2 {
            let last = all.len().saturating_sub(1);
            let mut kept: Vec<&str> = Vec::with_capacity(all.len());
            for (i, s) in all.iter().enumerate() {
                if i == 0 || i == last || !s.is_empty() {
                    kept.push(s);
                }
            }
            all = kept;
        }
        all
    };
    let mut resolved: Vec<&str> = Vec::new();
    for seg in &segments {
        match *seg {
            ".." => {
                resolved.pop();
            }
            "." => {}
            other => resolved.push(other),
        }
    }
    if segments.last().is_some_and(|l| *l == "." || *l == "..") {
        resolved.push("");
    }
    let joined = resolved.join("/");
    u.path = if joined.is_empty() { "/".to_owned() } else { joined };
    Ok(urlunparse(u))
}

/// `urldefrag(url)` (`parse.py:608`): `(url without fragment, fragment)`.
pub(super) fn urldefrag(url: &str) -> R<(String, String)> {
    if !url.contains('#') {
        return Ok((url.to_owned(), String::new()));
    }
    let mut p = urlparse(url, "")?;
    let fragment = std::mem::take(&mut p.fragment);
    Ok((urlunparse(p), fragment))
}

/// The URL type `urllib.request.Request(uri)` would open (`unwrap`, `_splittag`,
/// `_splittype`; `request.py` / `parse.py:1046-1073`), lower-cased; `None` when
/// `Request` raises `ValueError("unknown url type")`.
pub(super) fn request_type(uri: &str) -> Option<String> {
    // unwrap(url)
    let mut url = cpact_pyshim::py_str::strip(uri);
    if url.starts_with('<') && url.ends_with('>') && url.len() >= 2 {
        url = cpact_pyshim::py_str::strip(url.get(1..url.len().saturating_sub(1)).unwrap_or(""));
    }
    if let Some(rest) = url.strip_prefix("URL:") {
        url = cpact_pyshim::py_str::strip(rest);
    }
    // _splittag
    let url = url.rsplit_once('#').map_or(url, |(path, _)| path);
    // _splittype: re.compile('([^/:]+):(.*)', re.DOTALL).match(url)
    let (scheme, _) = url.split_once(':')?;
    if scheme.is_empty() || scheme.contains('/') {
        return None;
    }
    Some(cpact_pyshim::py_str::lower(scheme))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn join_and_defrag_like_cpython() {
        // Expected values from CPython 3.11.9.
        assert_eq!(urljoin("", "http://x/a#").unwrap(), "http://x/a#");
        assert_eq!(urljoin("http://a/b/c", "http://x/sub#").unwrap(), "http://x/sub");
        assert_eq!(urljoin("http://a/b/c", "d/../e").unwrap(), "http://a/b/e");
        assert_eq!(urljoin("http://a/b/c", "..").unwrap(), "http://a/");
        assert_eq!(urljoin("sub.json", "other.json").unwrap(), "other.json");
        assert_eq!(urljoin("http://a/b", "#x").unwrap(), "http://a/b#x");
        assert_eq!(urljoin("urn:x", "y").unwrap(), "y");
        assert_eq!(urldefrag("HTTP://json-schema.org/draft-07/schema#").unwrap().0, "http://json-schema.org/draft-07/schema");
        assert_eq!(urldefrag("a#/b").unwrap(), ("a".to_owned(), "/b".to_owned()));
        assert_eq!(geturl("http://json-schema.org/draft-07/schema#").unwrap(), "http://json-schema.org/draft-07/schema");
        assert_eq!(request_type("<URL:file:///x>"), Some("file".to_owned()));
        assert_eq!(request_type("other.json"), None);
    }
}
