//! The pod's HTTPS proxy (ADR 11, "the supervisor terminates the pod's TLS"): the agent's clients send `CONNECT` here,
//! and it completes their handshake with a certificate for the host from a CA only this pod trusts, then sends their
//! requests on to the host's port 443, where the pod's network sends them through the session's listener to be decided
//! on and encrypted again. Every `CONNECT` is treated the same: what the session may reach is decided by the network
//! and the authorizer, not here.
//!
//! It speaks TLS there, to a peer that proves in the handshake that it's the host, by the web PKI, or the session's
//! listener, by a certificate from the runtime's CA for any name and its key: the listener has one certificate, which
//! names only the hosts it knows. Nothing is sent in plain: after a rollback (ADR 38) the release before sends direct
//! hosts' 443 straight to their servers, which then have to prove they're the host.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{WebPkiServerVerifier, verify_server_cert_signed_by_trust_anchor};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, ServerConfig, SignatureScheme};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// Where the agent's `HTTPS_PROXY` points.
pub const LOCAL_CONNECT: &str = "127.0.0.1:7812";
const HEAD_LIMIT: u64 = 8 * 1024;
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const SYSTEM_BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";
/// How many connections the proxy serves at once; more wait to be accepted.
const CONNECTIONS: usize = 256;

/// What the agent's environment needs from the proxy started at startup.
#[derive(Clone, Default)]
pub struct Started {
    /// The pod CA's certificate, for the agent to trust.
    pub ca_pem: Option<String>,
    /// Whether the proxy is listening, so the agent may be pointed at it.
    pub proxied: bool,
    /// What the proxy trusts of the hosts it speaks TLS to.
    pub upstream: Upstream,
}

impl Started {
    /// Trusts the runtime's CA, which signs its listener's certificates, besides the system's roots.
    pub fn trust(&self, runtime_ca: Option<&str>) {
        self.upstream.trust(runtime_ca);
    }
}

/// Makes the pod's CA and serves the proxy on [`LOCAL_CONNECT`]. Neither is needed for the session to run, so a
/// failure is logged and the agent gets neither.
pub async fn start() -> Started {
    let ca = match Ca::new() {
        Ok(ca) => Arc::new(ca),
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "making the pod's CA; HTTPS won't be proxied");
            return Started::default();
        }
    };
    let ca_pem = Some(ca.cert_pem.clone());
    let upstream = Upstream::default();
    let listener = match TcpListener::bind(LOCAL_CONNECT).await {
        Ok(listener) => listener,
        Err(e) => {
            tracing::error!(error = %e, address = LOCAL_CONNECT, "binding the HTTPS proxy; HTTPS won't be proxied");
            return Started {
                ca_pem,
                proxied: false,
                upstream,
            };
        }
    };
    tokio::spawn(serve(
        listener,
        Proxy {
            ca,
            upstream_port: 443,
            upstream: upstream.clone(),
        },
    ));
    Started {
        ca_pem,
        proxied: true,
        upstream,
    }
}

/// The TLS client config for the proxy's side of the listener: the system's roots, and the runtime's CA for any name
/// ([`Verifier`]). `None` until it has roots to check against.
#[derive(Clone, Default)]
pub struct Upstream(Arc<RwLock<Option<Arc<ClientConfig>>>>);

impl Upstream {
    fn trust(&self, runtime_ca: Option<&str>) {
        let config = client_config(runtime_ca);
        if let Err(e) = &config {
            tracing::error!(error = %format!("{e:#}"), "the HTTPS proxy's roots; it will refuse every CONNECT");
        }
        *self.0.write().expect("the upstream config") = config.ok();
    }

    fn config(&self) -> Option<Arc<ClientConfig>> {
        self.0.read().expect("the upstream config").clone()
    }
}

fn roots(pem: &[u8]) -> RootCertStore {
    let mut roots = RootCertStore::empty();
    for der in CertificateDer::pem_slice_iter(pem).flatten() {
        let _ = roots.add(der);
    }
    roots
}

fn client_config(runtime_ca: Option<&str>) -> anyhow::Result<Arc<ClientConfig>> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let runtime = roots(runtime_ca.unwrap_or_default().as_bytes());
    let mut all = roots(&std::fs::read(SYSTEM_BUNDLE).unwrap_or_default());
    all.roots.extend(runtime.roots.iter().cloned());
    let verifier = Verifier {
        inner: WebPkiServerVerifier::builder_with_provider(Arc::new(all), provider.clone())
            .build()?,
        runtime,
        algorithms: provider.signature_verification_algorithms,
    };
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// The web PKI's verifier, which also takes a certificate the runtime's CA signed for any name: the listener's. The
/// handshake's signature is still checked against the certificate's key, so a peer must hold it, not just show it.
#[derive(Debug)]
struct Verifier {
    inner: Arc<WebPkiServerVerifier>,
    runtime: RootCertStore,
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.inner
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
            .or_else(|e| {
                let listener = !self.runtime.is_empty()
                    && ParsedCertificate::try_from(end_entity)
                        .and_then(|cert| {
                            verify_server_cert_signed_by_trust_anchor(
                                &cert,
                                &self.runtime,
                                intermediates,
                                now,
                                self.algorithms.all,
                            )
                        })
                        .is_ok();
                if listener {
                    Ok(ServerCertVerified::assertion())
                } else {
                    Err(e)
                }
            })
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

/// The pod-local CA. Its key is never written anywhere.
pub struct Ca {
    pub cert_pem: String,
    key: KeyPair,
    leaves: Mutex<HashMap<String, Arc<ServerConfig>>>,
}

fn ca_params() -> CertificateParams {
    let mut params = CertificateParams::default();
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, "sloppod pod CA");
    name.push(DnType::OrganizationName, "sloppod");
    params.distinguished_name = name;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.not_before = rcgen::date_time_ymd(2026, 1, 1);
    params.not_after = rcgen::date_time_ymd(2036, 1, 1);
    params
}

impl Ca {
    pub fn new() -> anyhow::Result<Self> {
        let key = KeyPair::generate()?;
        let cert = ca_params().self_signed(&key)?;
        Ok(Self {
            cert_pem: cert.pem(),
            key,
            leaves: Mutex::default(),
        })
    }

    /// The TLS server config for `host`, with a certificate for it made on first use.
    fn server_config(&self, host: &str) -> anyhow::Result<Arc<ServerConfig>> {
        if let Some(config) = self.leaves.lock().unwrap().get(host) {
            return Ok(config.clone());
        }
        let issuer = Issuer::new(ca_params(), &self.key);
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new(vec![host.to_owned()])?;
        params.distinguished_name.push(DnType::CommonName, host);
        params.not_before = rcgen::date_time_ymd(2026, 1, 1);
        params.not_after = rcgen::date_time_ymd(2036, 1, 1);
        params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyEncipherment,
        ];
        params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let cert = params.signed_by(&key, &issuer)?;
        let mut config = ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert.der().to_vec())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let config = Arc::new(config);
        self.leaves
            .lock()
            .unwrap()
            .insert(host.to_owned(), config.clone());
        Ok(config)
    }
}

#[derive(Clone)]
pub struct Proxy {
    pub ca: Arc<Ca>,
    pub upstream_port: u16,
    pub upstream: Upstream,
}

pub async fn serve(listener: TcpListener, proxy: Proxy) {
    let room = Arc::new(tokio::sync::Semaphore::new(CONNECTIONS));
    loop {
        let Ok(permit) = room.clone().acquire_owned().await else {
            return;
        };
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                tracing::warn!(error = %e, "accepting a connection to the HTTPS proxy");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let proxy = proxy.clone();
        tokio::spawn(async move {
            if let Err(e) = proxy.handle(stream).await {
                tracing::debug!(error = %format!("{e:#}"), "proxying a CONNECT");
            }
            drop(permit);
        });
    }
}

/// A request this proxy doesn't serve, and the answer it gets.
#[derive(Debug, PartialEq)]
struct Refusal {
    status: &'static str,
    message: String,
}

impl Refusal {
    fn new(status: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    async fn send(&self, stream: &mut (impl AsyncWriteExt + Unpin)) -> std::io::Result<()> {
        let body = format!("{}\n", self.message);
        let response = format!(
            "HTTP/1.1 {}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.status,
            body.len()
        );
        stream.write_all(response.as_bytes()).await?;
        stream.shutdown().await
    }
}

const SERVES: &str =
    "sloppod: this proxy serves only CONNECT to port 443 (HTTPS); plain HTTP goes out directly.";

/// The host a request line asks to `CONNECT` to.
fn parse_request_line(line: &str) -> Result<String, Refusal> {
    let mut parts = line.split_ascii_whitespace();
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(Refusal::new("400 Bad Request", SERVES));
    };
    if !version.starts_with("HTTP/1.") {
        return Err(Refusal::new("400 Bad Request", SERVES));
    }
    if method != "CONNECT" {
        return Err(Refusal::new("405 Method Not Allowed", SERVES));
    }
    let (host, port) = match target.strip_prefix('[') {
        Some(rest) => rest
            .split_once("]:")
            .ok_or_else(|| Refusal::new("400 Bad Request", SERVES))?,
        None => target
            .rsplit_once(':')
            .ok_or_else(|| Refusal::new("400 Bad Request", SERVES))?,
    };
    if port != "443" {
        return Err(Refusal::new("403 Forbidden", SERVES));
    }
    let host = host.to_ascii_lowercase();
    let is_name = !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_');
    if !is_name && host.parse::<IpAddr>().is_err() {
        return Err(Refusal::new(
            "400 Bad Request",
            format!("sloppod: {host:?} isn't a host name or address."),
        ));
    }
    Ok(host)
}

impl Proxy {
    async fn handle(&self, stream: TcpStream) -> anyhow::Result<()> {
        // Buffered, so bytes the client sent after the head in the same packet reach the TLS handshake.
        let mut client = BufReader::new(stream);
        let Some(line) = tokio::time::timeout(HANDSHAKE_TIMEOUT, read_head(&mut client)).await??
        else {
            return Ok(());
        };
        let host = match parse_request_line(&line) {
            Ok(host) => host,
            Err(refusal) => return Ok(refusal.send(&mut client).await?),
        };
        let mut upstream = match self.upstream_for(&host).await {
            Ok(upstream) => upstream,
            Err(refusal) => return Ok(refusal.send(&mut client).await?),
        };
        let config = match self.ca.server_config(&host) {
            Ok(config) => config,
            Err(e) => {
                let refusal = Refusal::new(
                    "500 Internal Server Error",
                    format!("sloppod: no certificate for {host}: {e:#}"),
                );
                return Ok(refusal.send(&mut client).await?);
            }
        };
        client
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .await?;
        let mut tls = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            tokio_rustls::TlsAcceptor::from(config).accept(client),
        )
        .await??;
        tokio::io::copy_bidirectional(&mut tls, &mut upstream).await?;
        Ok(())
    }

    /// A TLS connection to `host`'s port 443, to a peer that proved it's the host or the listener ([`Verifier`]).
    async fn upstream_for(
        &self,
        host: &str,
    ) -> Result<tokio_rustls::client::TlsStream<TcpStream>, Refusal> {
        let refused = |why: String| Refusal::new("502 Bad Gateway", format!("sloppod: {why}"));
        let Some(config) = self.upstream.config() else {
            return Err(refused(
                "the HTTPS proxy has no roots to check hosts against yet.".into(),
            ));
        };
        let name = ServerName::try_from(host.to_owned())
            .map_err(|_| refused(format!("{host:?} isn't a TLS server name.")))?;
        let stream = self.connect(host).await?;
        let connector = tokio_rustls::TlsConnector::from(config);
        match tokio::time::timeout(UPSTREAM_TIMEOUT, connector.connect(name, stream)).await {
            Ok(Ok(tls)) => Ok(tls),
            Ok(Err(e)) => Err(refused(format!("no trusted TLS to {host}: {e}"))),
            Err(_) => Err(refused(format!("TLS to {host} timed out."))),
        }
    }

    async fn connect(&self, host: &str) -> Result<TcpStream, Refusal> {
        let addresses: Vec<_> = match tokio::net::lookup_host((host, self.upstream_port)).await {
            Ok(addresses) => addresses.collect(),
            Err(_) => Vec::new(),
        };
        if addresses.is_empty() {
            return Err(Refusal::new(
                "502 Bad Gateway",
                format!(
                    "sloppod: {host} doesn't resolve from this session; it may need a grant (list_grants, request_grant)."
                ),
            ));
        }
        let mut last = None;
        for address in addresses {
            match tokio::time::timeout(UPSTREAM_TIMEOUT, TcpStream::connect(address)).await {
                Ok(Ok(stream)) => return Ok(stream),
                Ok(Err(e)) => last = Some(e.to_string()),
                Err(_) => last = Some("timed out".into()),
            }
        }
        Err(Refusal::new(
            "502 Bad Gateway",
            format!(
                "sloppod: couldn't connect to {host}: {}",
                last.unwrap_or_default()
            ),
        ))
    }
}

/// Reads the request head up to its blank line and returns its request line; `None` if the client went away first.
async fn read_head(client: &mut BufReader<TcpStream>) -> std::io::Result<Option<String>> {
    let mut head = Vec::new();
    let mut request_line = None;
    loop {
        let start = head.len();
        let limit = HEAD_LIMIT.saturating_sub(start as u64);
        if limit == 0 {
            return Err(std::io::Error::other("CONNECT head too long"));
        }
        if (&mut *client)
            .take(limit)
            .read_until(b'\n', &mut head)
            .await?
            == 0
        {
            return Ok(None);
        }
        if !head.ends_with(b"\n") {
            continue;
        }
        let line = String::from_utf8_lossy(&head[start..])
            .trim_end()
            .to_owned();
        if request_line.is_none() {
            request_line = Some(line);
        } else if line.is_empty() {
            return Ok(request_line);
        }
    }
}

/// The cluster's domain, from the pod's `/etc/resolv.conf`: its search list holds `svc.<domain>`.
pub fn cluster_domain(resolv_conf: &str) -> String {
    resolv_conf
        .lines()
        .filter_map(|line| line.trim().strip_prefix("search"))
        .flat_map(str::split_whitespace)
        .find_map(|entry| entry.strip_prefix("svc."))
        .map(|domain| domain.trim_end_matches('.').to_owned())
        .filter(|domain| !domain.is_empty())
        .unwrap_or_else(|| "cluster.local".to_owned())
}

/// What `NO_PROXY` names: loopback, the cluster's names and the Kubernetes API's Service.
pub fn no_proxy(cluster_domain: &str, kubernetes_host: Option<&str>) -> String {
    let mut hosts = vec![
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
        "::1".to_owned(),
        format!(".{cluster_domain}"),
    ];
    hosts.extend(kubernetes_host.filter(|h| !h.is_empty()).map(str::to_owned));
    hosts.join(",")
}

/// The variables that point the agent's clients at the proxy.
pub fn proxy_env() -> Vec<(String, String)> {
    let proxy = format!("http://{LOCAL_CONNECT}");
    let resolv_conf = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    let kubernetes_host = std::env::var("KUBERNETES_SERVICE_HOST").ok();
    let no_proxy = no_proxy(&cluster_domain(&resolv_conf), kubernetes_host.as_deref());
    let mut env: Vec<(String, String)> = [
        "HTTPS_PROXY",
        "https_proxy",
        "npm_config_https_proxy",
        "YARN_HTTPS_PROXY",
    ]
    .into_iter()
    .map(|var| (var.to_owned(), proxy.clone()))
    .collect();
    env.push(("NODE_USE_ENV_PROXY".into(), "1".into()));
    env.push(("NO_PROXY".into(), no_proxy.clone()));
    env.push(("no_proxy".into(), no_proxy));
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_domain_from_the_search_list() {
        let conf = "search sloppod.svc.cluster.example svc.cluster.example cluster.example\nnameserver 10.96.0.10\noptions ndots:5\n";
        assert_eq!(cluster_domain(conf), "cluster.example");
        assert_eq!(cluster_domain("search svc.k8s.local.\n"), "k8s.local");
        assert_eq!(cluster_domain("nameserver 1.1.1.1\n"), "cluster.local");
        assert_eq!(cluster_domain(""), "cluster.local");
    }

    #[test]
    fn no_proxy_names_loopback_the_cluster_and_its_api() {
        assert_eq!(
            no_proxy("cluster.local", Some("10.96.0.1")),
            "localhost,127.0.0.1,::1,.cluster.local,10.96.0.1"
        );
        assert_eq!(
            no_proxy("cluster.local", None),
            "localhost,127.0.0.1,::1,.cluster.local"
        );
    }

    #[test]
    fn request_lines() {
        assert_eq!(
            parse_request_line("CONNECT Example.com:443 HTTP/1.1"),
            Ok("example.com".to_owned())
        );
        assert_eq!(
            parse_request_line("CONNECT [::1]:443 HTTP/1.1"),
            Ok("::1".to_owned())
        );
        assert_eq!(
            parse_request_line("CONNECT 1.2.3.4:443 HTTP/1.0"),
            Ok("1.2.3.4".to_owned())
        );
        let refused = |line| parse_request_line(line).unwrap_err().status;
        assert_eq!(
            refused("GET http://example.com/ HTTP/1.1"),
            "405 Method Not Allowed"
        );
        assert_eq!(refused("CONNECT example.com:22 HTTP/1.1"), "403 Forbidden");
        assert_eq!(refused("CONNECT example.com HTTP/1.1"), "400 Bad Request");
        assert_eq!(refused("CONNECT :443 HTTP/1.1"), "400 Bad Request");
        assert_eq!(refused("CONNECT a/b:443 HTTP/1.1"), "400 Bad Request");
        assert_eq!(refused("CONNECT example.com:443"), "400 Bad Request");
        assert!(
            parse_request_line("PUT x:443 HTTP/1.1")
                .unwrap_err()
                .message
                .contains("only CONNECT to port 443")
        );
    }

    #[tokio::test]
    async fn bytes_after_the_head_are_kept() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        client
            .write_all(b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\nhello")
            .await
            .unwrap();
        client.shutdown().await.unwrap();
        let mut server = BufReader::new(listener.accept().await.unwrap().0);
        assert_eq!(
            read_head(&mut server).await.unwrap().as_deref(),
            Some("CONNECT example.com:443 HTTP/1.1")
        );
        let mut rest = String::new();
        server.read_to_string(&mut rest).await.unwrap();
        assert_eq!(rest, "hello");
    }

    /// The proxy, sending on to `upstream_port`, trusting `listener_ca` as the runtime's CA.
    async fn proxy_to(upstream_port: u16, listener_ca: Option<&Ca>) -> (String, Arc<Ca>) {
        let ca = Arc::new(Ca::new().unwrap());
        let upstream = Upstream::default();
        upstream.trust(listener_ca.map(|ca| ca.cert_pem.as_str()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        tokio::spawn(serve(
            listener,
            Proxy {
                ca: ca.clone(),
                upstream_port,
                upstream,
            },
        ));
        (address, ca)
    }

    /// Sends a request head and reads the answer to the end.
    async fn ask(proxy: &str, head: &str) -> String {
        let mut stream = TcpStream::connect(proxy).await.unwrap();
        stream.write_all(head.as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        answer
    }

    #[tokio::test]
    async fn refuses_what_it_does_not_serve() {
        let (proxy, _) = proxy_to(1, None).await;
        let answer = ask(
            &proxy,
            "GET http://example.com/ HTTP/1.1\r\nHost: x\r\n\r\n",
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 405 "), "{answer}");
        assert!(answer.contains("only CONNECT to port 443"), "{answer}");
        let answer = ask(&proxy, "CONNECT example.com:8443 HTTP/1.1\r\n\r\n").await;
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
    }

    #[tokio::test]
    async fn a_name_that_does_not_resolve_is_named() {
        let (proxy, _) = proxy_to(1, None).await;
        let answer = ask(
            &proxy,
            "CONNECT nowhere.invalid:443 HTTP/1.1\r\nHost: nowhere.invalid:443\r\n\r\n",
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 502 "), "{answer}");
        assert!(
            answer.contains("nowhere.invalid doesn't resolve from this session"),
            "{answer}"
        );
    }

    /// CONNECTs to `localhost` through the proxy and completes the handshake, trusting the pod's CA.
    async fn through(proxy: &str, ca: &Ca) -> tokio_rustls::client::TlsStream<TcpStream> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_slice(ca.cert_pem.as_bytes()).unwrap())
            .unwrap();
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

        let mut stream = TcpStream::connect(proxy).await.unwrap();
        stream
            .write_all(b"CONNECT localhost:443 HTTP/1.1\r\nHost: localhost:443\r\n\r\n")
            .await
            .unwrap();
        let expected = b"HTTP/1.1 200 Connection established\r\n\r\n";
        let mut established = vec![0; expected.len()];
        stream.read_exact(&mut established).await.unwrap();
        assert_eq!(established, expected);

        let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect(ServerName::try_from("localhost").unwrap(), stream)
            .await
            .unwrap();
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"http/1.1"[..]));
        tls
    }

    const REQUEST: &str = "GET / HTTP/1.1\r\nHost: x\r\n\r\n";
    const REPLY: &str = "HTTP/1.1 204 No Content\r\n\r\n";

    /// Reads [`REQUEST`] from `stream` and answers [`REPLY`].
    async fn answer(mut stream: impl AsyncReadExt + AsyncWriteExt + Unpin) -> String {
        let mut got = vec![0; REQUEST.len()];
        stream.read_exact(&mut got).await.unwrap();
        stream.write_all(REPLY.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        String::from_utf8(got).unwrap()
    }

    async fn ask_through(proxy: &str, ca: &Ca) -> String {
        let mut tls = through(proxy, ca).await;
        tls.write_all(REQUEST.as_bytes()).await.unwrap();
        let mut reply = vec![0; REPLY.len()];
        tls.read_exact(&mut reply).await.unwrap();
        String::from_utf8(reply).unwrap()
    }

    #[tokio::test]
    async fn speaks_tls_to_a_listener_whose_certificate_covers_the_host() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = upstream.local_addr().unwrap().port();
        let listener_ca = Ca::new().unwrap();
        let config = listener_ca.server_config("localhost").unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = upstream.accept().await.unwrap();
            let tls = tokio_rustls::TlsAcceptor::from(config)
                .accept(stream)
                .await
                .unwrap();
            answer(tls).await
        });
        let (proxy, ca) = proxy_to(port, Some(&listener_ca)).await;

        assert_eq!(ask_through(&proxy, &ca).await, REPLY);
        assert_eq!(server.await.unwrap(), REQUEST);
    }

    #[tokio::test]
    async fn speaks_tls_to_the_listener_with_its_certificate_for_another_host() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = upstream.local_addr().unwrap().port();
        let listener_ca = Ca::new().unwrap();
        let config = listener_ca.server_config("elsewhere.example").unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = upstream.accept().await.unwrap();
            let tls = tokio_rustls::TlsAcceptor::from(config)
                .accept(stream)
                .await
                .unwrap();
            answer(tls).await
        });
        let (proxy, ca) = proxy_to(port, Some(&listener_ca)).await;

        assert_eq!(ask_through(&proxy, &ca).await, REPLY);
        assert_eq!(server.await.unwrap(), REQUEST);
    }

    /// Shows a certificate the runtime's CA signed, but signs the handshake with another key.
    #[derive(Debug)]
    struct Forged(Arc<rustls::sign::CertifiedKey>);

    impl rustls::server::ResolvesServerCert for Forged {
        fn resolve(
            &self,
            _: rustls::server::ClientHello<'_>,
        ) -> Option<Arc<rustls::sign::CertifiedKey>> {
            Some(self.0.clone())
        }
    }

    #[tokio::test]
    async fn sends_nothing_to_a_peer_that_shows_the_listeners_certificate_without_its_key() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = upstream.local_addr().unwrap().port();
        let listener_ca = Ca::new().unwrap();
        let issuer = Issuer::new(ca_params(), &listener_ca.key);
        let mut params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let leaf = params
            .signed_by(&KeyPair::generate().unwrap(), &issuer)
            .unwrap();
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let other = KeyPair::generate().unwrap();
        let key = provider
            .key_provider
            .load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                other.serialize_der(),
            )))
            .unwrap();
        let forged =
            rustls::sign::CertifiedKey::new(vec![CertificateDer::from(leaf.der().to_vec())], key);
        let config = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(Forged(Arc::new(forged))));
        let server = tokio::spawn(async move {
            let (stream, _) = upstream.accept().await.unwrap();
            let tls = tokio_rustls::TlsAcceptor::from(Arc::new(config))
                .accept(stream)
                .await;
            assert!(tls.is_err());
            tokio::time::timeout(Duration::from_secs(1), upstream.accept())
                .await
                .is_err()
        });
        let (proxy, _) = proxy_to(port, Some(&listener_ca)).await;

        let answer = ask(
            &proxy,
            "CONNECT localhost:443 HTTP/1.1\r\nHost: localhost:443\r\n\r\n",
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 502 "), "{answer}");
        assert!(server.await.unwrap(), "a second connection was made");
    }

    #[tokio::test]
    async fn sends_nothing_plain_to_a_host_it_cannot_trust() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = upstream.local_addr().unwrap().port();
        // Not the runtime's CA: a host's own server with a certificate no root vouches for.
        let config = Ca::new().unwrap().server_config("localhost").unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = upstream.accept().await.unwrap();
            let tls = tokio_rustls::TlsAcceptor::from(config).accept(stream).await;
            assert!(tls.is_err());
            tokio::time::timeout(Duration::from_secs(1), upstream.accept())
                .await
                .is_err()
        });
        let (proxy, _) = proxy_to(port, Some(&Ca::new().unwrap())).await;

        let answer = ask(
            &proxy,
            "CONNECT localhost:443 HTTP/1.1\r\nHost: localhost:443\r\n\r\n",
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 502 "), "{answer}");
        assert!(answer.contains("no trusted TLS to localhost"), "{answer}");
        assert!(server.await.unwrap(), "a second connection was made");
    }
}
