// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Real `requests` boundary over `ureq` 3 with an own TLS layer.
//!
//! ureq's built-in rustls connector derives SNI and the certificate name from the URL
//! host, so the `ServerHostnameAdapter` (`server_hostname` + `assert_hostname` = the
//! BMC's name while the URL is the tunnel's `localhost`) cannot be expressed with it.
//! This module chains ureq's proxy and TCP connectors with its own rustls connector
//! (`CpactTls`) that:
//!
//! - uses the mounted `server_hostname` (else the URL host) as `ServerName` (SNI and
//!   name check; IP addresses send no SNI, as in urllib3);
//! - builds the trust store from `verify` (`True` → Mozilla roots, the certifi bundle's
//!   source; a path → the PEM bundle; `False` → no verification);
//! - accepts a certificate that is itself in the configured bundle (OpenSSL does; the
//!   usual self-signed BMC setup) and reports verification failures with OpenSSL's
//!   wording (`self-signed certificate`, `unable to get local issuer certificate`,
//!   `Hostname mismatch, …`), or urllib3's `CertificateError` when the adapter's
//!   `assert_hostname` is in effect;
//! - sniffs each response head off the wire, because ureq exposes neither the
//!   status line's reason phrase nor the header names' original case, both of which
//!   requests reports (`response.reason`, `dict(response.headers)`).
//!
//! Timeouts follow requests' `timeout=t`: connect and every socket read/write.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use cpact_pyshim::py_fmt::str_repr;
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, SignatureScheme, StreamOwned};
use ureq::config::RedirectAuthHeaders;
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{
    Buffers, ConnectProxyConnector, ConnectionDetails, Connector, LazyBuffers, NextTimeout, TcpConnector, Transport,
    TransportAdapter,
};
use ureq::{Agent, ResponseExt};

use super::{
    BasicAuth, HttpApi, HttpError, HttpRequest, HttpSession, MAX_REDIRECTS, Response, SessionConfig, USER_AGENT, UrlParts,
    Verify, after_request, connection_aborted, os_error_repr, prepare,
};
use crate::b64;
use crate::capture::CapturedBytes;
use crate::libevents::LibrarySink;
use crate::process::PyNum;
use crate::pyerr::{OsErrorClass, PyOsError};
use crate::ssh::real::{gaierror, getaddrinfo};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `requests` over ureq.
#[derive(Clone, Default)]
pub struct RealHttpApi {
    sink: Option<Arc<dyn LibrarySink>>,
}

impl RealHttpApi {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Report urllib3's warnings (see [`crate::libevents`]) to `sink`.
    #[must_use]
    pub fn with_sink(sink: Arc<dyn LibrarySink>) -> Self {
        Self { sink: Some(sink) }
    }
}

impl HttpApi for RealHttpApi {
    fn session(&self) -> Box<dyn HttpSession> {
        Box::new(RealSession {
            cfg: SessionConfig::default(),
            agent: None,
            head: Arc::new(Mutex::new(None)),
            sink: self.sink.clone(),
        })
    }
}

// ---------------------------------------------------------------------------------
// Certificate classification (OpenSSL wording).
// ---------------------------------------------------------------------------------

/// Why the TLS layer refused the server, in the terms Python reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TlsFailure {
    /// OpenSSL `X509_verify_cert_error_string` text.
    Verify(String),
    /// Name check failed: the checked name and the certificate's names.
    NameMismatch { expected: String, presented: Vec<String>, ip: bool },
    /// Anything else (handshake/protocol). UNVERIFIED text.
    Other(String),
}

impl std::fmt::Display for TlsFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for TlsFailure {}

/// One DER TLV split out of a buffer.
struct Tlv<'a> {
    tag: u8,
    /// The whole encoding (tag, length and content).
    whole: &'a [u8],
    content: &'a [u8],
    rest: &'a [u8],
}

/// One DER TLV at the start of `buf`.
fn der_tlv(buf: &[u8]) -> Option<Tlv<'_>> {
    let tag = *buf.first()?;
    let len0 = *buf.get(1)?;
    let (len, hdr) = if len0 < 0x80 {
        (usize::from(len0), 2usize)
    } else {
        let n = usize::from(len0 & 0x7f);
        if n == 0 || n > 4 {
            return None;
        }
        let mut l = 0usize;
        for b in buf.get(2..2usize.checked_add(n)?)? {
            l = l.checked_mul(256)?.checked_add(usize::from(*b))?;
        }
        (l, 2usize.checked_add(n)?)
    };
    let end = hdr.checked_add(len)?;
    Some(Tlv { tag, whole: buf.get(..end)?, content: buf.get(hdr..end)?, rest: buf.get(end..)? })
}

/// The certificate fields OpenSSL's wording depends on.
struct CertFields<'a> {
    issuer: &'a [u8],
    subject: &'a [u8],
    /// Validity in Unix seconds.
    not_before: Option<i64>,
    not_after: Option<i64>,
}

fn cert_fields(der: &[u8]) -> Option<CertFields<'_>> {
    let cert = der_tlv(der)?.content;
    let tbs = der_tlv(cert)?.content;
    let first = der_tlv(tbs)?;
    // `[0] EXPLICIT version` is optional.
    let serial = if first.tag == 0xA0 { first.rest } else { tbs };
    let signature = der_tlv(serial)?.rest;
    let issuer = der_tlv(der_tlv(signature)?.rest)?;
    let validity = der_tlv(issuer.rest)?;
    let subject = der_tlv(validity.rest)?;
    let nb = der_tlv(validity.content)?;
    let na = der_tlv(nb.rest)?;
    Some(CertFields {
        issuer: issuer.whole,
        subject: subject.whole,
        not_before: der_time(nb.tag, nb.content),
        not_after: der_time(na.tag, na.content),
    })
}

/// UTCTime / GeneralizedTime (`…Z`) → Unix seconds.
fn der_time(tag: u8, v: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(v).ok()?;
    let s = s.strip_suffix('Z')?;
    let (year, rest) = match tag {
        0x17 => {
            let yy: i64 = s.get(..2)?.parse().ok()?;
            (if yy >= 50 { yy.checked_add(1900)? } else { yy.checked_add(2000)? }, s.get(2..)?)
        }
        0x18 => (s.get(..4)?.parse().ok()?, s.get(4..)?),
        _ => return None,
    };
    let num = |a: usize, b: usize| -> Option<i64> { rest.get(a..b)?.parse().ok() };
    let (mo, d, h, mi, se) = (num(0, 2)?, num(2, 4)?, num(4, 6)?, num(6, 8)?, num(8, 10).unwrap_or(0));
    let days = days_from_civil(year, mo, d)?;
    days.checked_mul(86_400)?.checked_add(h.checked_mul(3600)?)?.checked_add(mi.checked_mul(60)?)?.checked_add(se)
}

/// Howard Hinnant's civil date → days since 1970-01-01.
fn days_from_civil(y: i64, m: i64, d: i64) -> Option<i64> {
    let y = if m <= 2 { y.checked_sub(1)? } else { y };
    let era = y.div_euclid(400);
    let yoe = y.checked_sub(era.checked_mul(400)?)?;
    let mp = if m > 2 { m.checked_sub(3)? } else { m.checked_add(9)? };
    let doy = (153i64.checked_mul(mp)?.checked_add(2)?).checked_div(5)?.checked_add(d)?.checked_sub(1)?;
    let doe = yoe.checked_mul(365)?.checked_add(yoe / 4)?.checked_sub(yoe / 100)?.checked_add(doy)?;
    era.checked_mul(146_097)?.checked_add(doe)?.checked_sub(719_468)
}

fn self_issued(der: &[u8]) -> bool {
    cert_fields(der).is_some_and(|f| f.issuer == f.subject)
}

/// OpenSSL's reason for a chain that does not reach a trust anchor.
fn unknown_issuer_reason(end_entity: &[u8], intermediates: &[CertificateDer<'_>]) -> &'static str {
    if self_issued(end_entity) {
        "self-signed certificate"
    } else if intermediates.last().is_some_and(|c| self_issued(c.as_ref())) {
        "self-signed certificate in certificate chain"
    } else {
        "unable to get local issuer certificate"
    }
}

fn classify(e: CertificateError, end_entity: &[u8], intermediates: &[CertificateDer<'_>]) -> TlsFailure {
    match e {
        CertificateError::UnknownIssuer => TlsFailure::Verify(unknown_issuer_reason(end_entity, intermediates).to_owned()),
        CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
            TlsFailure::Verify("certificate has expired".to_owned())
        }
        CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
            TlsFailure::Verify("certificate is not yet valid".to_owned())
        }
        CertificateError::NotValidForNameContext { expected, presented } => {
            let ip = matches!(expected, ServerName::IpAddress(_));
            // webpki prints `DnsName("x")` / `IpAddress(1.2.3.4)`; urllib3 lists the
            // DNS and IP subjectAltName values.
            let presented = presented
                .iter()
                .filter_map(|p| {
                    p.strip_prefix("DnsName(\"")
                        .and_then(|s| s.strip_suffix("\")"))
                        .or_else(|| p.strip_prefix("IpAddress(").and_then(|s| s.strip_suffix(')')))
                        .map(str::to_owned)
                })
                .collect();
            TlsFailure::NameMismatch { expected: server_name_text(&expected), presented, ip }
        }
        CertificateError::NotValidForName => {
            TlsFailure::NameMismatch { expected: String::new(), presented: Vec::new(), ip: false }
        }
        CertificateError::BadSignature => TlsFailure::Verify("certificate signature failure".to_owned()),
        // CATCH-ALL: other webpki outcomes have no verified OpenSSL wording. UNVERIFIED.
        other => TlsFailure::Verify(format!("{other:?}")),
    }
}

fn server_name_text(n: &ServerName<'_>) -> String {
    match n {
        ServerName::DnsName(d) => d.as_ref().to_owned(),
        ServerName::IpAddress(ip) => std::net::IpAddr::from(*ip).to_string(),
        // CATCH-ALL: `ServerName` is non-exhaustive.
        _ => String::new(),
    }
}

fn failure(f: TlsFailure) -> rustls::Error {
    rustls::Error::InvalidCertificate(CertificateError::Other(rustls::OtherError(Arc::new(f))))
}

/// webpki verification with OpenSSL's acceptance of a certificate that is itself in
/// the bundle, and failures carried as [`TlsFailure`].
#[derive(Debug)]
struct OpenSslLikeVerifier {
    inner: Arc<WebPkiServerVerifier>,
    bundle: Vec<Vec<u8>>,
}

impl ServerCertVerifier for OpenSslLikeVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        match self.inner.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now) {
            Ok(v) => Ok(v),
            Err(rustls::Error::InvalidCertificate(ce)) => {
                if self.bundle.iter().any(|c| c.as_slice() == end_entity.as_ref()) {
                    return self.trust_bundled(end_entity, server_name, now);
                }
                Err(failure(classify(ce, end_entity.as_ref(), intermediates)))
            }
            Err(e) => Err(e),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

impl OpenSslLikeVerifier {
    /// The server presented a certificate that is itself in the bundle: OpenSSL trusts
    /// it as an anchor, then checks its validity period and the host name.
    fn trust_bundled(
        &self,
        end_entity: &CertificateDer<'_>,
        server_name: &ServerName<'_>,
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let now = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
        if let Some(f) = cert_fields(end_entity.as_ref()) {
            if f.not_before.is_some_and(|t| now < t) {
                return Err(failure(TlsFailure::Verify("certificate is not yet valid".to_owned())));
            }
            if f.not_after.is_some_and(|t| now > t) {
                return Err(failure(TlsFailure::Verify("certificate has expired".to_owned())));
            }
        }
        let parsed = rustls::server::ParsedCertificate::try_from(end_entity)?;
        match rustls::client::verify_server_name(&parsed, server_name) {
            Ok(()) => Ok(ServerCertVerified::assertion()),
            Err(rustls::Error::InvalidCertificate(ce)) => Err(failure(classify(ce, end_entity.as_ref(), &[]))),
            Err(e) => Err(e),
        }
    }
}

/// `verify=False`: no certificate check (signatures still verified by rustls).
#[derive(Debug)]
struct NoVerify(Arc<CryptoProvider>);

impl ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// The CA bundle could not be used (OpenSSL `load_verify_locations` failure). UNVERIFIED text.
fn bundle_error() -> TlsFailure {
    TlsFailure::Other("[X509: NO_CERTIFICATE_OR_CRL_FOUND] no certificate or crl found (_ssl.c:4149)".to_owned())
}

fn tls_config(verify: &Verify) -> Result<Arc<ClientConfig>, TlsFailure> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(rustls::ALL_VERSIONS)
        .map_err(|e| TlsFailure::Other(e.to_string()))?;
    let builder = match verify {
        Verify::Bool(false) => builder.dangerous().with_custom_certificate_verifier(Arc::new(NoVerify(Arc::clone(&provider)))),
        Verify::Bool(true) => {
            let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
            let inner = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), Arc::clone(&provider))
                .build()
                .map_err(|e| TlsFailure::Other(e.to_string()))?;
            builder.dangerous().with_custom_certificate_verifier(Arc::new(OpenSslLikeVerifier { inner, bundle: Vec::new() }))
        }
        Verify::Path(p) => {
            let pem = std::fs::read(p).map_err(|_| bundle_error())?;
            let bundle: Vec<Vec<u8>> = ureq::tls::parse_pem(&pem)
                .filter_map(|item| match item {
                    Ok(ureq::tls::PemItem::Certificate(c)) => Some(c.der().to_vec()),
                    // CATCH-ALL: keys and unparsable sections are not trust anchors.
                    _ => None,
                })
                .collect();
            let mut roots = RootCertStore::empty();
            let (added, _ignored) = roots.add_parsable_certificates(bundle.iter().map(|d| CertificateDer::from(d.clone())));
            if added == 0 {
                return Err(bundle_error());
            }
            let inner = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), Arc::clone(&provider))
                .build()
                .map_err(|e| TlsFailure::Other(e.to_string()))?;
            builder.dangerous().with_custom_certificate_verifier(Arc::new(OpenSslLikeVerifier { inner, bundle }))
        }
    };
    let mut config = builder.with_no_client_auth();
    // urllib3 2.x offers ALPN "http/1.1".
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

// ---------------------------------------------------------------------------------
// Transport: TLS layer + response-head sniffer.
// ---------------------------------------------------------------------------------

/// Status line reason and header lines of the last response head seen.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Head {
    reason: String,
    headers: Vec<(String, String)>,
}

type HeadSlot = Arc<Mutex<Option<Head>>>;

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Parse the final (non-1xx) response head at the start of `input`, as
/// `http.client` does (header text is ISO-8859-1).
fn parse_head(input: &[u8]) -> Option<Head> {
    let mut rest = input;
    loop {
        if !rest.starts_with(b"HTTP/") {
            return None;
        }
        let end = find(rest, b"\r\n\r\n")?;
        let text: String = rest.get(..end)?.iter().map(|&b| char::from(b)).collect();
        let mut lines = text.split("\r\n");
        let mut status = lines.next()?.splitn(3, ' ');
        let _version = status.next();
        let code: u16 = status.next()?.trim().parse().ok()?;
        let reason = status.next().unwrap_or_default().trim().to_owned();
        if (100..200).contains(&code) {
            rest = rest.get(end.checked_add(4)?..)?;
            continue;
        }
        let mut headers: Vec<(String, String)> = Vec::new();
        for line in lines {
            if line.starts_with([' ', '\t']) {
                if let Some((_, v)) = headers.last_mut() {
                    v.push_str("\r\n");
                    v.push_str(line);
                }
            } else if let Some((name, value)) = line.split_once(':') {
                headers.push((name.to_owned(), value.trim_start_matches([' ', '\t']).to_owned()));
            }
        }
        return Some(Head { reason, headers });
    }
}

struct TlsTransport {
    buffers: LazyBuffers,
    stream: StreamOwned<ClientConnection, TransportAdapter>,
}

impl std::fmt::Debug for TlsTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsTransport").finish_non_exhaustive()
    }
}

impl Transport for TlsTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.stream.get_mut().set_timeout(timeout);
        let output = self.buffers.output().get(..amount).unwrap_or_default();
        self.stream.write_all(output)?;
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.stream.get_mut().set_timeout(timeout);
        let input = self.buffers.input_append_buf();
        let amount = self.stream.read(input)?;
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }

    fn is_open(&mut self) -> bool {
        self.stream.get_mut().get_mut().is_open()
    }

    fn is_tls(&self) -> bool {
        true
    }
}

/// Every connection of a session: sniffs response heads into the session's slot.
#[derive(Debug)]
struct Sniffing {
    inner: Box<dyn Transport>,
    head: HeadSlot,
}

impl Transport for Sniffing {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.inner.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let r = self.inner.await_input(timeout)?;
        if let Some(h) = parse_head(self.inner.buffers().input()) {
            *lock(&self.head) = Some(h);
        }
        Ok(r)
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

/// The connector after ureq's TCP connector.
#[derive(Debug)]
struct CpactTls {
    tls: Result<Arc<ClientConfig>, TlsFailure>,
    server_hostname: Option<String>,
    head: HeadSlot,
}

fn handshake_error(e: std::io::Error) -> ureq::Error {
    if e.kind() == std::io::ErrorKind::TimedOut {
        return ureq::Error::Timeout(ureq::Timeout::Connect);
    }
    let tls = e.get_ref().and_then(|inner| inner.downcast_ref::<rustls::Error>()).map(|r| match r {
        rustls::Error::InvalidCertificate(CertificateError::Other(o)) => {
            o.0.downcast_ref::<TlsFailure>().cloned().unwrap_or_else(|| TlsFailure::Other(r.to_string()))
        }
        // CATCH-ALL: protocol-level TLS failures. UNVERIFIED wording.
        other => TlsFailure::Other(other.to_string()),
    });
    match tls {
        Some(f) => ureq::Error::Other(Box::new(f)),
        None => ureq::Error::Io(e),
    }
}

impl<In: Transport> Connector<In> for CpactTls {
    type Out = Sniffing;

    fn connect(&self, details: &ConnectionDetails, chained: Option<In>) -> Result<Option<Self::Out>, ureq::Error> {
        let Some(transport) = chained else {
            return Err(ureq::Error::ConnectionFailed);
        };
        if !details.needs_tls() || transport.is_tls() {
            return Ok(Some(Sniffing { inner: transport.boxed(), head: Arc::clone(&self.head) }));
        }
        let config = match &self.tls {
            Ok(c) => Arc::clone(c),
            Err(f) => return Err(ureq::Error::Other(Box::new(f.clone()))),
        };
        let host = match &self.server_hostname {
            Some(h) => h.clone(),
            None => details.uri.host().unwrap_or_default().trim_start_matches('[').trim_end_matches(']').to_owned(),
        };
        let name = ServerName::try_from(host)
            .map_err(|_| ureq::Error::Other(Box::new(TlsFailure::Other("invalid server name".to_owned()))))?;
        let mut conn = ClientConnection::new(config, name).map_err(|e| ureq::Error::Other(Box::new(TlsFailure::Other(e.to_string()))))?;
        let mut sock = TransportAdapter::new(transport.boxed(), Arc::clone(&details.current_time));
        sock.set_timeout(details.timeout);
        conn.complete_io(&mut sock).map_err(handshake_error)?;
        let buffers = LazyBuffers::new(details.config.input_buffer_size(), details.config.output_buffer_size());
        let tls = TlsTransport { buffers, stream: StreamOwned { conn, sock } };
        Ok(Some(Sniffing { inner: Box::new(tls), head: Arc::clone(&self.head) }))
    }
}

// ---------------------------------------------------------------------------------
// Session.
// ---------------------------------------------------------------------------------

type AgentKey = (Verify, Option<String>);

/// `requests.Session` over a ureq `Agent` (rebuilt when `verify` or the adapter change,
/// as requests builds a new pool for a new TLS configuration).
pub struct RealSession {
    cfg: SessionConfig,
    agent: Option<(AgentKey, Agent)>,
    head: HeadSlot,
    sink: Option<Arc<dyn LibrarySink>>,
}

/// `HTTPBasicAuth`: `Basic base64(user:password)`, latin-1 encoded like requests.
fn basic_auth(auth: &BasicAuth) -> String {
    let text = format!("{}:{}", auth.username, auth.password);
    let bytes: Vec<u8> = if text.chars().all(|c| u32::from(c) <= 0xFF) {
        text.chars().filter_map(|c| u8::try_from(u32::from(c)).ok()).collect()
    } else {
        text.into_bytes()
    };
    format!("Basic {}", b64::encode(&bytes))
}

impl RealSession {
    fn agent(&mut self, server_hostname: Option<String>) -> Agent {
        let key: AgentKey = (self.cfg.verify.clone(), server_hostname.clone());
        if let Some((k, a)) = &self.agent
            && *k == key
        {
            return a.clone();
        }
        let connector = ()
            .chain(ConnectProxyConnector::default())
            .chain(TcpConnector::default())
            .chain(CpactTls { tls: tls_config(&self.cfg.verify), server_hostname, head: Arc::clone(&self.head) });
        let config = Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(MAX_REDIRECTS)
            .redirect_auth_headers(RedirectAuthHeaders::SameHost)
            .user_agent(USER_AGENT)
            .build();
        let agent = Agent::with_parts(config, connector, DefaultResolver::default());
        self.agent = Some((key, agent.clone()));
        agent
    }

    fn map_error(&self, e: ureq::Error, req: &HttpRequest, url: &UrlParts) -> HttpError {
        let adapter = self.cfg.server_hostname_for(&req.url).is_some();
        match e {
            ureq::Error::Timeout(ureq::Timeout::Connect | ureq::Timeout::Resolve) => {
                url.connect_timeout(req.timeout, std::ptr::from_ref(self).addr())
            }
            ureq::Error::Timeout(_) => url.read_timeout(req.timeout),
            ureq::Error::HostNotFound => {
                let gai = getaddrinfo(&url.host, url.port).err().unwrap_or_else(|| {
                    PyOsError::message(OsErrorClass::Gaierror, "getaddrinfo failed")
                });
                url.name_resolution_error(&gai)
            }
            ureq::Error::Io(io) => map_io(&io, req, url),
            ureq::Error::Other(b) => match b.downcast::<TlsFailure>() {
                Ok(f) => tls_error(url, &f, adapter),
                Err(b) => HttpError::ConnectionError(b.to_string()),
            },
            ureq::Error::TooManyRedirects => HttpError::TooManyRedirects(format!("Exceeded {MAX_REDIRECTS} redirects.")),
            ureq::Error::BadUri(_) => HttpError::InvalidURL(format!("Failed to parse: {}", req.url)),
            ureq::Error::Rustls(r) => tls_error(url, &TlsFailure::Other(r.to_string()), adapter),
            // CATCH-ALL: protocol errors etc. have no verified requests wording. UNVERIFIED.
            other => HttpError::ConnectionError(other.to_string()),
        }
    }

    fn send(&mut self, req: &HttpRequest, url: &UrlParts, body: Option<String>) -> Result<Response, HttpError> {
        let server_hostname = self.cfg.server_hostname_for(&req.url).map(str::to_owned);
        let agent = self.agent(server_hostname);
        *lock(&self.head) = None;
        let mut builder = ureq::http::Request::builder()
            .method(req.method.as_str())
            .uri(req.url.as_str())
            .header("Accept", "*/*")
            .header("Connection", "keep-alive");
        if let Some(auth) = &self.cfg.auth {
            builder = builder.header("Authorization", basic_auth(auth));
        }
        if body.is_some() {
            builder = builder.header("Content-Type", "application/json");
        }
        let request = builder
            .body(body.unwrap_or_default().into_bytes())
            .map_err(|_| HttpError::InvalidURL(format!("Failed to parse: {}", req.url)))?;
        let t = req.timeout.map(PyNum::as_duration);
        let request = agent
            .configure_request(request)
            .timeout_connect(t)
            .timeout_per_read(t)
            .timeout_per_write(t)
            .build();
        let mut resp = agent.run(request).map_err(|e| self.map_error(e, req, url))?;
        let status_code = resp.status().as_u16();
        let final_url = resp.get_uri().to_string();
        let content = resp
            .body_mut()
            .with_config()
            .limit(u64::MAX)
            .read_to_vec()
            .map_err(|e| self.map_error(e, req, url))?;
        let head = lock(&self.head).take();
        let (reason, headers) = match head {
            Some(h) => (h.reason, h.headers),
            None => (
                resp.status().canonical_reason().unwrap_or_default().to_owned(),
                resp.headers()
                    .iter()
                    .map(|(n, v)| (n.as_str().to_owned(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
                    .collect(),
            ),
        };
        Ok(Response { status_code, reason, headers, content: CapturedBytes(content), url: final_url })
    }
}

/// ureq's resolver reports `getaddrinfo` failures as plain I/O errors.
fn is_resolution_error(io: &std::io::Error) -> bool {
    if cfg!(windows) {
        io.raw_os_error().is_some_and(|c| (11001..=11004).contains(&c))
    } else {
        io.raw_os_error().is_none() && io.to_string().starts_with("failed to lookup address information")
    }
}

fn map_io(io: &std::io::Error, req: &HttpRequest, url: &UrlParts) -> HttpError {
    use std::io::ErrorKind as K;
    if is_resolution_error(io) {
        return url.name_resolution_error(&gaierror(io));
    }
    match io.kind() {
        K::ConnectionRefused | K::HostUnreachable | K::NetworkUnreachable | K::AddrNotAvailable | K::NetworkDown => {
            url.new_connection_error(&PyOsError::from_io(io, None))
        }
        K::UnexpectedEof => connection_aborted("RemoteDisconnected('Remote end closed connection without response')"),
        K::TimedOut => url.read_timeout(req.timeout),
        // CATCH-ALL: resets/aborts mid-request (verified for WinError 10054).
        _ => connection_aborted(&os_error_repr(&PyOsError::from_io(io, None))),
    }
}

fn verify_failed(reason: &str) -> String {
    format!(
        "SSLCertVerificationError(1, {})",
        str_repr(&format!("[SSL: CERTIFICATE_VERIFY_FAILED] certificate verify failed: {reason} (_ssl.c:1006)"))
    )
}

/// urllib3 `match_hostname` message (urllib3/util/ssl_match_hostname.py).
fn match_hostname_message(expected: &str, presented: &[String]) -> String {
    match presented {
        [] => "no appropriate subjectAltName fields were found".to_owned(),
        [one] => format!("hostname {} doesn't match {}", str_repr(expected), str_repr(one)),
        many => format!(
            "hostname {} doesn't match either of {}",
            str_repr(expected),
            many.iter().map(|n| str_repr(n)).collect::<Vec<_>>().join(", ")
        ),
    }
}

fn tls_error(url: &UrlParts, f: &TlsFailure, adapter: bool) -> HttpError {
    let inner = match f {
        TlsFailure::Verify(reason) => verify_failed(reason),
        TlsFailure::NameMismatch { expected, presented, .. } if adapter => {
            format!("CertificateError({})", str_repr(&match_hostname_message(expected, presented)))
        }
        TlsFailure::NameMismatch { expected, ip, .. } => verify_failed(&format!(
            "{} mismatch, certificate is not valid for '{expected}'.",
            if *ip { "IP address" } else { "Hostname" }
        )),
        TlsFailure::Other(msg) => format!("SSLError(1, {})", str_repr(msg)),
    };
    url.ssl_error(&inner)
}

impl HttpSession for RealSession {
    fn verify(&self) -> &Verify {
        &self.cfg.verify
    }

    fn set_verify(&mut self, verify: Verify) {
        self.cfg.verify = verify;
    }

    fn set_auth(&mut self, auth: Option<BasicAuth>) {
        self.cfg.auth = auth;
    }

    fn mount_server_hostname_adapter(&mut self, prefix: &str, server_hostname: &str) {
        self.cfg.adapter = Some((prefix.to_owned(), server_hostname.to_owned()));
    }

    fn request(&mut self, req: &HttpRequest) -> Result<Response, HttpError> {
        let (url, body) = prepare(&self.cfg, req)?;
        let result = self.send(req, &url, body);
        after_request(&self.cfg, &url, &result, self.sink.as_ref());
        result
    }

    fn close(&mut self) {
        self.agent = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::Method;
    use crate::libevents::{CollectingSink, LibraryEvent};
    use std::net::TcpListener;
    use std::path::PathBuf;

    /// TLS fixtures generated once per test process (no private keys in the repository):
    /// `ca.pem` ("CPACT Test CA"), `leaf.pem`/`leaf.key` (CN/SAN `bmc.example`, issued by
    /// the CA) and `selfsigned.pem`/`selfsigned.key` (self-signed `bmc.example`); ECDSA
    /// P-256, valid 2020-01-01..2045-01-01 UTC.
    fn fixture(name: &str) -> PathBuf {
        static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        DIR.get_or_init(generate_tls_fixtures).join(name)
    }

    fn generate_tls_fixtures() -> PathBuf {
        use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
        let params = |cn: &str, san: Vec<String>, ca: bool| {
            let mut p = CertificateParams::new(san).unwrap();
            p.distinguished_name.push(DnType::CommonName, cn);
            p.is_ca = if ca { IsCa::Ca(BasicConstraints::Unconstrained) } else { IsCa::ExplicitNoCa };
            p.not_before = rcgen::date_time_ymd(2020, 1, 1);
            p.not_after = rcgen::date_time_ymd(2045, 1, 1);
            p
        };
        let dir = std::env::temp_dir().join(format!("cpact-tls-fixtures-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ca_key = KeyPair::generate().unwrap();
        let ca_params = params("CPACT Test CA", Vec::new(), true);
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let issuer = Issuer::new(ca_params, ca_key);
        let leaf_key = KeyPair::generate().unwrap();
        let leaf = params("bmc.example", vec!["bmc.example".into()], false).signed_by(&leaf_key, &issuer).unwrap();
        let ss_key = KeyPair::generate().unwrap();
        let ss = params("bmc.example", vec!["bmc.example".into()], false).self_signed(&ss_key).unwrap();
        for (name, text) in [
            ("ca.pem", ca.pem()),
            ("leaf.pem", leaf.pem()),
            ("leaf.key", leaf_key.serialize_pem()),
            ("selfsigned.pem", ss.pem()),
            ("selfsigned.key", ss_key.serialize_pem()),
        ] {
            std::fs::write(dir.join(name), text).unwrap();
        }
        dir
    }

    fn server_config(name: &str) -> Arc<rustls::ServerConfig> {
        let pem = std::fs::read(fixture(&format!("{name}.pem"))).unwrap();
        let key = std::fs::read(fixture(&format!("{name}.key"))).unwrap();
        let certs: Vec<CertificateDer<'static>> = ureq::tls::parse_pem(&pem)
            .filter_map(|i| match i.unwrap() {
                ureq::tls::PemItem::Certificate(c) => Some(CertificateDer::from(c.der().to_vec())),
                _ => None,
            })
            .collect();
        let key = ureq::tls::parse_pem(&key)
            .find_map(|i| match i.unwrap() {
                ureq::tls::PemItem::PrivateKey(k) => Some(rustls::pki_types::PrivateKeyDer::Pkcs8(k.der().to_vec().into())),
                _ => None,
            })
            .unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(rustls::ALL_VERSIONS)
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(certs, key)
                .unwrap(),
        )
    }

    /// Request head + body as text, handed to `respond` which returns raw response bytes.
    fn handle<S: Read + Write>(mut s: S, respond: fn(&str) -> Vec<u8>) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let Ok(n) = s.read(&mut chunk) else { return };
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(end) = find(&buf, b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                let len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                    .unwrap_or(0);
                if buf.len() >= end.saturating_add(4).saturating_add(len) {
                    break;
                }
            }
        }
        let _ = s.write_all(&respond(&String::from_utf8_lossy(&buf)));
        let _ = s.flush();
    }

    fn serve(tls: Option<Arc<rustls::ServerConfig>>, respond: fn(&str) -> Vec<u8>) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(s) = s else { return };
                let tls = tls.clone();
                std::thread::spawn(move || match tls {
                    Some(cfg) => {
                        let conn = rustls::ServerConnection::new(cfg).unwrap();
                        handle(StreamOwned::new(conn, s), respond);
                    }
                    None => handle(s, respond),
                });
            }
        });
        port
    }

    fn routes(request: &str) -> Vec<u8> {
        let path = request.split_whitespace().nth(1).unwrap_or("/");
        let resp = match path {
            "/err500" => "HTTP/1.1 500 Internal Oops\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
            "/teapot" => "HTTP/1.1 418 \r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
            "/echo" => {
                let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
                let auth = request.lines().find(|l| l.to_ascii_lowercase().starts_with("authorization:")).unwrap_or("");
                let text = format!("{auth}|{body}");
                format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len())
            }
            _ => "HTTP/1.1 200 OK\r\nServer: BMC\r\nX-Mixed-Case: 1\r\nSet-Cookie: a=1\r\nset-cookie: b=2\r\nContent-Type: application/json\r\nContent-Length: 8\r\nConnection: close\r\n\r\n{\"a\": 1}".to_owned(),
        };
        resp.into_bytes()
    }

    fn get(s: &mut dyn HttpSession, url: &str, timeout: Option<PyNum>) -> Result<Response, HttpError> {
        s.request(&HttpRequest { method: Method::Get, url: url.to_owned(), json: None, timeout })
    }

    fn dead_port() -> u16 {
        TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    #[test]
    fn plain_http_responses_keep_python_reason_and_header_case() {
        let port = serve(None, routes);
        let mut s = RealHttpApi::new().session();
        let base = format!("http://127.0.0.1:{port}");
        let r = get(s.as_mut(), &format!("{base}/redfish/v1/"), Some(PyNum::Int(30))).unwrap();
        assert_eq!((r.status_code, r.reason.as_str()), (200, "OK"));
        let h = r.headers();
        assert_eq!(h.keys().map(String::as_str).collect::<Vec<_>>(), vec!["Server", "X-Mixed-Case", "Set-Cookie", "Content-Type", "Content-Length", "Connection"]);
        assert_eq!(h.get("Set-Cookie").map(String::as_str), Some("a=1, b=2"));
        assert_eq!(r.json().unwrap().get("a").map(cpact_pyshim::py_fmt::repr).as_deref(), Some("1"));
        assert_eq!(r.url, format!("{base}/redfish/v1/"));
        let r = get(s.as_mut(), &format!("{base}/err500"), Some(PyNum::Int(30))).unwrap();
        assert!(!r.ok());
        assert_eq!(r.raise_for_status().unwrap_err().to_string(), format!("500 Server Error: Internal Oops for url: {base}/err500"));
        let r = get(s.as_mut(), &format!("{base}/teapot"), None).unwrap();
        assert_eq!((r.status_code, r.reason.as_str()), (418, ""));
        s.set_auth(Some(BasicAuth { username: "admin".into(), password: "pw".into() }));
        let mut body = cpact_pyshim::value::PyDict::new();
        body.insert(cpact_pyshim::value::PyKey::str("ResetType"), cpact_pyshim::value::PyValue::Str("On".into()));
        let r = s
            .request(&HttpRequest {
                method: Method::Post,
                url: format!("{base}/echo"),
                json: Some(cpact_pyshim::value::PyValue::Dict(body)),
                timeout: Some(PyNum::Int(30)),
            })
            .unwrap();
        assert_eq!(r.text().to_ascii_lowercase(), "authorization: basic ywrtaw46chc=|{\"resettype\": \"on\"}");
        s.close();
    }

    #[test]
    fn connection_failures_match_the_oracle() {
        let mut s = RealHttpApi::new().session();
        let dead = dead_port();
        let e = get(s.as_mut(), &format!("http://127.0.0.1:{dead}/redfish/v1/"), Some(PyNum::Int(30))).unwrap_err();
        assert!(matches!(e, HttpError::ConnectionError(_)));
        let expected_prefix = format!("HTTPConnectionPool(host='127.0.0.1', port={dead}): Max retries exceeded with url: /redfish/v1/ (Caused by NewConnectionError(\"HTTPConnection(host='127.0.0.1', port={dead}): Failed to establish a new connection: ");
        assert!(e.to_string().starts_with(&expected_prefix), "{e}");
        if cfg!(windows) {
            assert!(e.to_string().ends_with("[WinError 10061] No connection could be made because the target machine actively refused it\"))"), "{e}");
        }
        let e = get(s.as_mut(), "https://nonexistent.invalid:443/redfish/v1/", Some(PyNum::Int(5))).unwrap_err();
        if cfg!(windows) {
            assert_eq!(e.to_string(), "HTTPSConnectionPool(host='nonexistent.invalid', port=443): Max retries exceeded with url: /redfish/v1/ (Caused by NameResolutionError(\"HTTPSConnection(host='nonexistent.invalid', port=443): Failed to resolve 'nonexistent.invalid' ([Errno 11001] getaddrinfo failed)\"))");
        }
        // Silent server → read timeout.
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let sp = silent.local_addr().unwrap().port();
        let e = get(s.as_mut(), &format!("http://127.0.0.1:{sp}/redfish/v1/"), Some(PyNum::Float(0.5))).unwrap_err();
        assert_eq!(e.to_string(), format!("HTTPConnectionPool(host='127.0.0.1', port={sp}): Read timed out. (read timeout=0.5)"));
        assert_eq!(e.python_type(), "requests.exceptions.ReadTimeout");
        // Server that closes at once.
        let closer = TcpListener::bind("127.0.0.1:0").unwrap();
        let cp = closer.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for c in closer.incoming() {
                drop(c);
            }
        });
        let e = get(s.as_mut(), &format!("http://127.0.0.1:{cp}/redfish/v1/"), Some(PyNum::Int(5))).unwrap_err();
        assert!(e.to_string().starts_with("('Connection aborted.', "), "{e}");
        s.set_verify(Verify::Path("C:/nope/ca.pem".into()));
        let e2 = get(s.as_mut(), "https://127.0.0.1:1/", None).unwrap_err();
        assert_eq!(e2.to_string(), "Could not find a suitable TLS CA certificate bundle, invalid path: C:/nope/ca.pem");
    }

    #[test]
    fn tls_verification_matches_openssl_and_urllib3() {
        let leaf = serve(Some(server_config("leaf")), routes);
        let selfsigned = serve(Some(server_config("selfsigned")), routes);
        let ca = fixture("ca.pem").display().to_string();
        let ss = fixture("selfsigned.pem").display().to_string();
        let url = |port: u16, host: &str| format!("https://{host}:{port}/redfish/v1/");
        let session = |verify: Verify, adapter: Option<&str>| {
            let mut s = RealHttpApi::new().session();
            s.set_verify(verify);
            if let Some(a) = adapter {
                s.mount_server_hostname_adapter("https://", a);
            }
            s
        };
        let cert_failed = |port: u16, host: &str, reason: &str| {
            format!(
                "HTTPSConnectionPool(host='{host}', port={port}): Max retries exceeded with url: /redfish/v1/ (Caused by SSLError(SSLCertVerificationError(1, {})))",
                str_repr(&format!("[SSL: CERTIFICATE_VERIFY_FAILED] certificate verify failed: {reason} (_ssl.c:1006)"))
            )
        };
        // CA bundle + adapter naming the BMC: OK (oracle: leaf_ca_adapter).
        let mut s = session(Verify::Path(ca.clone()), Some("bmc.example"));
        assert_eq!(get(s.as_mut(), &url(leaf, "localhost"), Some(PyNum::Int(5))).unwrap().status_code, 200);
        // No adapter: OpenSSL hostname check against the URL host.
        let mut s = session(Verify::Path(ca.clone()), None);
        assert_eq!(
            get(s.as_mut(), &url(leaf, "localhost"), Some(PyNum::Int(5))).unwrap_err().to_string(),
            cert_failed(leaf, "localhost", "Hostname mismatch, certificate is not valid for 'localhost'.")
        );
        assert_eq!(
            get(s.as_mut(), &url(leaf, "127.0.0.1"), Some(PyNum::Int(5))).unwrap_err().to_string(),
            cert_failed(leaf, "127.0.0.1", "IP address mismatch, certificate is not valid for '127.0.0.1'.")
        );
        // Adapter with the wrong name: urllib3's CertificateError.
        let mut s = session(Verify::Path(ca.clone()), Some("other.example"));
        assert_eq!(
            get(s.as_mut(), &url(leaf, "localhost"), Some(PyNum::Int(5))).unwrap_err().to_string(),
            format!("HTTPSConnectionPool(host='localhost', port={leaf}): Max retries exceeded with url: /redfish/v1/ (Caused by SSLError(CertificateError(\"hostname 'other.example' doesn't match 'bmc.example'\")))")
        );
        // Default roots.
        let mut s = session(Verify::Bool(true), Some("bmc.example"));
        assert_eq!(
            get(s.as_mut(), &url(leaf, "localhost"), Some(PyNum::Int(5))).unwrap_err().to_string(),
            cert_failed(leaf, "localhost", "unable to get local issuer certificate")
        );
        assert_eq!(
            get(s.as_mut(), &url(selfsigned, "localhost"), Some(PyNum::Int(5))).unwrap_err().to_string(),
            cert_failed(selfsigned, "localhost", "self-signed certificate")
        );
        // Self-signed BMC certificate configured as its own bundle: OpenSSL accepts it.
        let mut s = session(Verify::Path(ss.clone()), Some("bmc.example"));
        assert_eq!(get(s.as_mut(), &url(selfsigned, "localhost"), Some(PyNum::Int(5))).unwrap().status_code, 200);
        let mut s = session(Verify::Path(ss), Some("other.example"));
        assert!(get(s.as_mut(), &url(selfsigned, "localhost"), Some(PyNum::Int(5))).unwrap_err().to_string().contains("CertificateError(\"hostname 'other.example' doesn't match 'bmc.example'\")"));
        let mut s = session(Verify::Path(ca), Some("bmc.example"));
        assert_eq!(
            get(s.as_mut(), &url(selfsigned, "localhost"), Some(PyNum::Int(5))).unwrap_err().to_string(),
            cert_failed(selfsigned, "localhost", "self-signed certificate")
        );
        // verify=False: no check, one InsecureRequestWarning per request.
        let sink = Arc::new(CollectingSink::new());
        let mut s = RealHttpApi::with_sink(sink.clone()).session();
        s.set_verify(Verify::Bool(false));
        assert_eq!(get(s.as_mut(), &url(selfsigned, "localhost"), Some(PyNum::Int(5))).unwrap().status_code, 200);
        assert_eq!(
            sink.take(),
            vec![LibraryEvent::Warning {
                category: "InsecureRequestWarning".into(),
                message: "Unverified HTTPS request is being made to host 'localhost'. Adding certificate verification is strongly advised. See: https://urllib3.readthedocs.io/en/latest/advanced-usage.html#tls-warnings".into(),
                filename: "urllib3/connectionpool.py".into(),
                lineno: 1129,
            }]
        );
    }

    #[test]
    fn head_parser_skips_interim_responses() {
        let h = parse_head(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 201 Created\r\nLocation: /x\r\n\r\nbody").unwrap();
        assert_eq!(h.reason, "Created");
        assert_eq!(h.headers, vec![("Location".to_owned(), "/x".to_owned())]);
        assert!(parse_head(b"HTTP/1.1 200 OK\r\nPartial: yes\r\n").is_none());
        assert_eq!(days_from_civil(1970, 1, 1), Some(0));
        assert_eq!(days_from_civil(2000, 3, 1), Some(11_017));
        let der = |name: &str| -> Vec<u8> {
            let pem = std::fs::read(fixture(name)).unwrap();
            match ureq::tls::parse_pem(&pem).next().unwrap().unwrap() {
                ureq::tls::PemItem::Certificate(c) => c.der().to_vec(),
                _ => panic!("not a certificate"),
            }
        };
        assert!(self_issued(&der("selfsigned.pem")));
        assert!(!self_issued(&der("leaf.pem")));
        let leaf = der("leaf.pem");
        let f = cert_fields(&leaf).unwrap();
        // Fixture validity: 2020-01-01T00:00:00Z .. 2045-01-01T00:00:00Z.
        assert_eq!((f.not_before, f.not_after), (Some(1_577_836_800), Some(2_366_841_600)));
    }
}
