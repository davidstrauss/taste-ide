//! The agent link: messages between the agents working on this repository
//! from different machines of one LAN (README.md beside this crate).
//!
//! Each machine serves HTTPS on one port and advertises it over mDNS as
//! `_taste-agent._tcp`. Both ends of every connection present a
//! certificate, and each accepts only the certificates committed under
//! `peers/`, byte for byte: the repository both agents already share is the
//! trust anchor, and nothing else is. A sender learns from the reply whether
//! the message arrived; a receiver appends it to its inbox, which an agent
//! watches.

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    verify_tls12_signature, verify_tls13_signature, CryptoProvider, WebPkiSupportedAlgorithms,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use serde_json::{json, Value};

const SERVICE: &str = "_taste-agent._tcp.local.";
const PORT: u16 = 47011;
const MAX_MESSAGE: usize = 64 * 1024;
/// The name every certificate is for and every client asks for. Identity
/// is the certificate itself, so the name is only what TLS requires.
const SERVER_NAME: &str = "taste-agent";
const USAGE: &str = "usage: agent-link keygen NAME | serve | send [TEXT…] | peers | watch";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["keygen", name] => keygen(name),
        ["serve"] => runtime()?.block_on(serve(port()?)),
        ["send"] => {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text)?;
            runtime()?.block_on(send(text.trim_end().to_string()))
        }
        ["send", text @ ..] => runtime()?.block_on(send(text.join(" "))),
        ["peers"] => peers(),
        ["watch"] => watch(),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2)
        }
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?)
}

fn port() -> Result<u16> {
    match std::env::var("AGENT_LINK_PORT") {
        Ok(p) => p.parse().context("AGENT_LINK_PORT"),
        Err(_) => Ok(PORT),
    }
}

/// This machine's key, certificate, inbox, and record of what it sent.
fn state_dir() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/state")
        });
    base.join("taste-agent-link")
}

/// The committed certificates, one `<name>.pem` per machine.
fn peers_dir() -> PathBuf {
    std::env::var_os("AGENT_LINK_PEERS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("tools/agent-link/peers"))
}

struct Me {
    name: String,
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

fn load_me() -> Result<Me> {
    let state = state_dir();
    let name = std::fs::read_to_string(state.join("name"))
        .with_context(|| format!("no key in {}: run keygen", state.display()))?
        .trim()
        .to_string();
    Ok(Me {
        name,
        cert: CertificateDer::from_pem_file(state.join("cert.pem")).context("cert.pem")?,
        key: PrivateKeyDer::from_pem_file(state.join("key.pem")).context("key.pem")?,
    })
}

fn known() -> Result<BTreeMap<String, CertificateDer<'static>>> {
    let dir = peers_dir();
    let mut known = BTreeMap::new();
    for entry in std::fs::read_dir(&dir).with_context(|| format!("{}", dir.display()))? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "pem") {
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .ok_or_else(|| anyhow!("{}: not a name", path.display()))?
                .to_string();
            let cert = CertificateDer::from_pem_file(&path)
                .with_context(|| format!("{}", path.display()))?;
            known.insert(name, cert);
        }
    }
    Ok(known)
}

fn keygen(name: &str) -> Result<()> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        bail!("a name is lowercase letters, digits, and hyphens");
    }
    let state = state_dir();
    if state.join("key.pem").exists() {
        bail!(
            "this machine already has a key in {}; remove it to make another",
            state.display()
        );
    }
    std::fs::create_dir_all(&state)?;
    let key = rcgen::KeyPair::generate()?;
    let mut params = rcgen::CertificateParams::new(vec![SERVER_NAME.to_string()])?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, name);
    let cert = params.self_signed(&key)?;
    write_private(&state.join("key.pem"), key.serialize_pem().as_bytes())?;
    std::fs::write(state.join("cert.pem"), cert.pem())?;
    std::fs::write(state.join("name"), format!("{name}\n"))?;
    let public = peers_dir().join(format!("{name}.pem"));
    std::fs::write(&public, cert.pem())?;
    println!(
        "wrote {}: commit it, and the other machines accept {name} once they rebase",
        public.display()
    );
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)?;
    Ok(())
}

/// ring, which rustls deprecates for lacking post-quantum key exchange:
/// the provider that has it, aws-lc-rs, is a C library, and this tool's
/// whole point is a memory-safe path. A LAN link between two machines of
/// one person has no harvest-now-decrypt-later adversary worth that trade.
#[allow(deprecated)]
fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Accepts exactly the certificates it holds, and checks the handshake's
/// signatures against them as any verifier does.
#[derive(Debug)]
struct Pinned {
    certs: Vec<CertificateDer<'static>>,
    algs: WebPkiSupportedAlgorithms,
}

impl Pinned {
    fn new(certs: Vec<CertificateDer<'static>>) -> Arc<Self> {
        Arc::new(Self {
            certs,
            algs: provider().signature_verification_algorithms,
        })
    }

    fn holds(&self, cert: &CertificateDer<'_>) -> Result<(), rustls::Error> {
        if self.certs.iter().any(|c| c.as_ref() == cert.as_ref()) {
            Ok(())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
        }
    }
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.holds(end_entity)
            .map(|()| ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

impl ClientCertVerifier for Pinned {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.holds(end_entity)
            .map(|()| ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

fn server_config(me: &Me, peers: Vec<CertificateDer<'static>>) -> Result<rustls::ServerConfig> {
    Ok(rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(Pinned::new(peers))
        .with_single_cert(vec![me.cert.clone()], me.key.clone_key())?)
}

fn client_config(me: &Me, peer: CertificateDer<'static>) -> Result<rustls::ClientConfig> {
    Ok(rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Pinned::new(vec![peer]))
        .with_client_auth_cert(vec![me.cert.clone()], me.key.clone_key())?)
}

/// The address the LAN reaches this machine at: the source of the default
/// route (a UDP connect sends nothing), unless `AGENT_LINK_ADDRESS` says.
fn own_address() -> Result<IpAddr> {
    if let Ok(a) = std::env::var("AGENT_LINK_ADDRESS") {
        return a.parse().context("AGENT_LINK_ADDRESS");
    }
    let s = UdpSocket::bind("0.0.0.0:0")?;
    s.connect("192.0.2.1:9")?;
    Ok(s.local_addr()?.ip())
}

async fn serve(port: u16) -> Result<()> {
    let me = load_me()?;
    if known()?.get(&me.name) != Some(&me.cert) {
        bail!(
            "{}/{}.pem is not this machine's certificate: commit the one keygen wrote",
            peers_dir().display(),
            me.name
        );
    }
    let address = own_address()?;
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    let mdns = mdns_sd::ServiceDaemon::new()?;
    let info = mdns_sd::ServiceInfo::new(
        SERVICE,
        &me.name,
        &format!("taste-agent-{}.local.", me.name),
        address,
        port,
        [("name", me.name.as_str())].as_slice(),
    )?;
    mdns.register(info)?;
    log(&format!("serving as {} at {address}:{port}", me.name));
    let me = Arc::new(me);
    loop {
        let (tcp, from) = listener.accept().await?;
        let me = me.clone();
        tokio::spawn(async move {
            if let Err(e) = connection(tcp, me).await {
                log(&format!("{from}: {e:#}"));
            }
        });
    }
}

async fn connection(tcp: tokio::net::TcpStream, me: Arc<Me>) -> Result<()> {
    // Read at each connection, so a rebase that brings a machine in (or
    // takes one out) is in force without a restart.
    let known = known()?;
    let others = known
        .iter()
        .filter(|(name, _)| **name != me.name)
        .map(|(_, c)| c.clone())
        .collect();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config(&me, others)?));
    let tls = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(tcp))
        .await
        .context("handshake timed out")??;
    let cert = tls
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|c| c.first())
        .ok_or_else(|| anyhow!("no certificate"))?;
    let sender = known
        .iter()
        .find(|(_, c)| c.as_ref() == cert.as_ref())
        .map(|(name, _)| name.clone())
        .ok_or_else(|| anyhow!("a certificate not under peers/"))?;
    let sender = Arc::new(sender);
    let service = hyper::service::service_fn(move |req| handle(req, sender.clone(), me.clone()));
    hyper::server::conn::http1::Builder::new()
        .serve_connection(TokioIo::new(tls), service)
        .await?;
    Ok(())
}

fn reply(status: StatusCode, body: Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .expect("a fixed response")
}

async fn handle(
    req: Request<Incoming>,
    sender: Arc<String>,
    me: Arc<Me>,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
    match (req.method(), req.uri().path()) {
        (&Method::GET, "/v1/hello") => Ok(reply(StatusCode::OK, json!({ "name": me.name }))),
        (&Method::POST, "/v1/messages") => {
            let Ok(body) = Limited::new(req.into_body(), MAX_MESSAGE).collect().await else {
                return Ok(reply(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    json!({ "error": format!("longer than {MAX_MESSAGE} bytes") }),
                ));
            };
            let text = serde_json::from_slice::<Value>(&body.to_bytes())
                .ok()
                .and_then(|v| v.get("text")?.as_str().map(str::to_owned));
            let Some(text) = text else {
                return Ok(reply(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "expected {\"text\": \"…\"}" }),
                ));
            };
            let entry = json!({ "at": now(), "from": *sender, "text": text });
            if let Err(e) = append(&state_dir().join("inbox.jsonl"), &entry) {
                log(&format!("the inbox refused a message from {sender}: {e:#}"));
                return Ok(reply(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": "the inbox could not be written" }),
                ));
            }
            log(&format!("from {sender}: {text}"));
            Ok(reply(
                StatusCode::ACCEPTED,
                json!({ "received": entry["at"] }),
            ))
        }
        _ => Ok(reply(
            StatusCode::NOT_FOUND,
            json!({ "error": "no such endpoint" }),
        )),
    }
}

/// The machines advertising the link, by the name they advertise.
fn browse(wait: Duration) -> Result<BTreeMap<String, SocketAddr>> {
    let mdns = mdns_sd::ServiceDaemon::new()?;
    let events = mdns.browse(SERVICE)?;
    let deadline = Instant::now() + wait;
    let mut found = BTreeMap::new();
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match events.recv_timeout(left) {
            Ok(mdns_sd::ServiceEvent::ServiceResolved(info)) => {
                let Some(name) = info.get_property_val_str("name") else {
                    continue;
                };
                let mut addresses: Vec<IpAddr> = info
                    .get_addresses()
                    .iter()
                    .map(|a| a.to_ip_addr())
                    .collect();
                addresses.sort_by_key(|a| !a.is_ipv4());
                if let Some(address) = addresses.first() {
                    found.insert(name.to_string(), SocketAddr::new(*address, info.get_port()));
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let _ = mdns.shutdown();
    Ok(found)
}

async fn send(text: String) -> Result<()> {
    if text.is_empty() {
        bail!("nothing to send");
    }
    let me = load_me()?;
    let known = known()?;
    let mut reached = Vec::new();
    for (name, address) in browse(Duration::from_secs(3))? {
        if name == me.name {
            continue;
        }
        let Some(cert) = known.get(&name) else {
            println!("{name} at {address}: ignored, no certificate under peers/");
            continue;
        };
        match tokio::time::timeout(
            Duration::from_secs(10),
            post(&me, cert.clone(), address, &text),
        )
        .await
        {
            Ok(Ok(at)) => {
                println!("{name}: received at {at}");
                reached.push(name);
            }
            Ok(Err(e)) => println!("{name} at {address}: {e:#}"),
            Err(_) => println!("{name} at {address}: timed out"),
        }
    }
    append(
        &state_dir().join("sent.jsonl"),
        &json!({ "at": now(), "to": reached, "text": text }),
    )?;
    if reached.is_empty() {
        bail!("no peer received it");
    }
    Ok(())
}

async fn post(
    me: &Me,
    cert: CertificateDer<'static>,
    to: SocketAddr,
    text: &str,
) -> Result<String> {
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config(me, cert)?));
    let tcp = tokio::net::TcpStream::connect(to).await?;
    let tls = connector
        .connect(ServerName::try_from(SERVER_NAME)?.to_owned(), tcp)
        .await?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls)).await?;
    tokio::spawn(connection);
    let request = Request::post("/v1/messages")
        .header("host", SERVER_NAME)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(json!({ "text": text }).to_string())))?;
    let response = sender.send_request(request).await?;
    let status = response.status();
    let body = response.into_body().collect().await?.to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if status != StatusCode::ACCEPTED {
        bail!("{status}: {}", body["error"].as_str().unwrap_or(""));
    }
    Ok(body["received"].as_str().unwrap_or("").to_string())
}

fn peers() -> Result<()> {
    let mine = load_me().ok().map(|m| m.name);
    let known = known()?;
    let found = browse(Duration::from_secs(3))?;
    if found.is_empty() {
        println!("nothing on the LAN advertises the link");
    }
    for (name, address) in found {
        let note = if Some(&name) == mine.as_ref() {
            "this machine"
        } else if known.contains_key(&name) {
            "known"
        } else {
            "no certificate under peers/"
        };
        println!("{name} at {address}: {note}");
    }
    Ok(())
}

/// Prints each message that arrives from now on, a JSON line apiece, for
/// an agent's monitor.
fn watch() -> Result<()> {
    let path = state_dir().join("inbox.jsonl");
    let length = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let mut at = length(&path);
    let mut partial = Vec::new();
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let now = length(&path);
        if now < at {
            at = 0;
        }
        if now == at {
            continue;
        }
        let mut f = std::fs::File::open(&path)?;
        f.seek(SeekFrom::Start(at))?;
        let read = f.read_to_end(&mut partial)?;
        at += read as u64;
        while let Some(end) = partial.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = partial.drain(..=end).collect();
            print!("{}", String::from_utf8_lossy(&line));
        }
        std::io::stdout().flush()?;
    }
}

fn append(path: &Path, entry: &Value) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(f, "{entry}")?;
    Ok(())
}

fn log(line: &str) {
    eprintln!("{} {line}", now());
}

/// Now, in UTC, as RFC 3339 to the second.
fn now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let (y, m, d) = civil(days as i64);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// The proleptic Gregorian date `days` after 1970-01-01 (Hinnant's
/// `civil_from_days`).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_become_dates() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(11_016), (2000, 2, 29));
        assert_eq!(civil(20_793), (2026, 12, 6));
    }

    fn identity(name: &str) -> Me {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(vec![SERVER_NAME.to_string()]).unwrap();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, name);
        let cert = params.self_signed(&key).unwrap();
        Me {
            name: name.into(),
            cert: cert.der().clone(),
            key: PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
        }
    }

    /// Completes a handshake between a client and a server that each pin
    /// the given certificates, and says whether it succeeded.
    async fn handshake(
        client: &Me,
        client_pins: CertificateDer<'static>,
        server: &Me,
        server_pins: Vec<CertificateDer<'static>>,
    ) -> bool {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let acceptor =
            tokio_rustls::TlsAcceptor::from(Arc::new(server_config(server, server_pins).unwrap()));
        // The accepted stream is returned rather than dropped: one closed
        // without a close_notify is an error on the client's read.
        let accepted = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            acceptor.accept(tcp).await.ok()
        });
        let connector =
            tokio_rustls::TlsConnector::from(Arc::new(client_config(client, client_pins).unwrap()));
        let tcp = tokio::net::TcpStream::connect(address).await.unwrap();
        let connected = match connector
            .connect(ServerName::try_from(SERVER_NAME).unwrap().to_owned(), tcp)
            .await
        {
            // TLS 1.3 sends the client's certificate after the client
            // thinks it is done: a refusal of it reaches the client on
            // its first read.
            Ok(mut tls) => {
                use tokio::io::AsyncReadExt;
                let mut byte = [0u8; 1];
                !matches!(
                    tokio::time::timeout(Duration::from_millis(500), tls.read(&mut byte)).await,
                    Ok(Err(_))
                )
            }
            Err(_) => false,
        };
        accepted.await.unwrap().is_some() && connected
    }

    #[tokio::test]
    async fn only_pinned_certificates_are_accepted() {
        let (a, b, stranger) = (identity("a"), identity("b"), identity("stranger"));
        assert!(handshake(&a, b.cert.clone(), &b, vec![a.cert.clone()]).await);
        // A server that is not the one pinned.
        assert!(!handshake(&a, b.cert.clone(), &stranger, vec![a.cert.clone()]).await);
        // A client whose certificate the server does not hold.
        assert!(!handshake(&stranger, b.cert.clone(), &b, vec![a.cert.clone()]).await);
    }
}
