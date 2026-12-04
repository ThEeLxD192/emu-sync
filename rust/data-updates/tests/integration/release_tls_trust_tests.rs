//! Certificate trust of the release client (`release_client` and `release_client_builder`):
//! it trusts the roots built into EmuSync and the certificate authorities the caller adds,
//! never one that the system store or the environment offers, and building it needs no
//! rustls crypto provider installed beforehand.
//!
//! Every server is a loopback TLS server with a certificate generated for the test. The
//! certificate variables and the crypto provider are process-wide state, so those checks
//! run in a copy of this test binary started with the environment they need.

use crate::common;

use base64::Engine;
use common::{TestServer, assert_directory_entries};
use emusync_data_updates::{
    ReleaseTransport, UpdateDownloader, UpdateError, release_client, release_client_builder,
};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose, date_time_ymd,
};
use rustls::AlertDescription;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::{
    io::{ErrorKind, Read, Write},
    net::TcpListener,
    path::Path,
    process::Command,
    sync::{Arc, Barrier},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tempfile::tempdir;

const RESPONSE_BODY: &[u8] = b"trusted release server";

/// The cause `reqwest` gives when a policy refuses a URL scheme.
const REFUSED_SCHEME_CAUSE: &str = "URL scheme is not allowed";

/// Tells the environment child which certificate variables the parent set.
const ENVIRONMENT_CHILD_VARIABLE: &str = "EMUSYNC_UPDATES_TLS_ENVIRONMENT_CHILD";

/// The directory where the parent left the authority and server certificate for the child.
const CHILD_CERTIFICATES_VARIABLE: &str = "EMUSYNC_UPDATES_TLS_CHILD_CERTIFICATES";

/// Tells the concurrency child that the parent started it.
const CONCURRENCY_CHILD_VARIABLE: &str = "EMUSYNC_UPDATES_TLS_CONCURRENCY_CHILD";

/// The certificate variables point at an empty file and a missing directory.
const EMPTY_STORE_SCENARIO: &str = "empty-store";

/// The certificate variables offer the test authority, which the release client may not
/// trust.
const TEST_CA_STORE_SCENARIO: &str = "test-ca-store";

/// Every variable reqwest reads a proxy from: the children use `release_client`, which does
/// not disable the proxy, and must reach the loopback servers directly.
const PROXY_VARIABLES: [&str; 6] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
];

const BOTH_TRANSPORTS: [ReleaseTransport; 2] = [
    ReleaseTransport::HttpsOnly,
    ReleaseTransport::AllowPlainHttp,
];

/// A synthetic certificate authority that no client trusts unless a test adds it.
struct TestAuthority {
    issuer: CertifiedIssuer<'static, KeyPair>,
}

/// A certificate for `127.0.0.1` and its private key.
struct ServerIdentity {
    certificate: CertificateDer<'static>,
    private_key: PrivatePkcs8KeyDer<'static>,
}

impl TestAuthority {
    fn generate() -> Self {
        Self::generate_named("EmuSync Synthetic Test CA")
    }

    fn generate_named(common_name: &str) -> Self {
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params
            .distinguished_name
            .push(DnType::CommonName, common_name);
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let key = KeyPair::generate().expect("generate the authority key");
        Self {
            issuer: CertifiedIssuer::self_signed(params, key).expect("sign the test authority"),
        }
    }

    fn der(&self) -> &CertificateDer<'static> {
        self.issuer.der()
    }

    fn reqwest_certificate(&self) -> reqwest::Certificate {
        reqwest::Certificate::from_der(self.der()).expect("load the test authority")
    }

    /// A server certificate for `127.0.0.1` valid from 2025 to 4000.
    fn issue_current(&self) -> ServerIdentity {
        self.issue(2025, 4000)
    }

    /// A server certificate for `127.0.0.1` that expired in 2021.
    fn issue_expired(&self) -> ServerIdentity {
        self.issue(2020, 2021)
    }

    /// A server certificate for `127.0.0.1` valid from January 1 of `first_year` to
    /// January 1 of `last_year`.
    fn issue(&self, first_year: i32, last_year: i32) -> ServerIdentity {
        let mut params = CertificateParams::new(vec!["127.0.0.1".to_owned()]).unwrap();
        params.not_before = date_time_ymd(first_year, 1, 1);
        params.not_after = date_time_ymd(last_year, 1, 1);
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let key = KeyPair::generate().expect("generate the server key");
        let certificate = params
            .signed_by(&key, &self.issuer)
            .expect("sign the server certificate");
        ServerIdentity {
            certificate: certificate.der().clone(),
            private_key: PrivatePkcs8KeyDer::from(key.serialize_der()),
        }
    }
}

/// `der` as a PEM certificate, the format of `SSL_CERT_FILE`.
fn certificate_pem(der: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(der);
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for line in encoded.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(line).unwrap());
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    pem
}

/// What a loopback TLS server saw on one connection.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ConnectionOutcome {
    /// The handshake completed and the client asked for this request target.
    Request(String),
    /// The client aborted the handshake with this alert.
    ClientAlert(AlertDescription),
}

/// A loopback HTTPS server presenting one certificate.
struct TlsServer {
    listener: TcpListener,
    base_url: String,
    server_config: Arc<rustls::ServerConfig>,
}

impl TlsServer {
    fn bind(identity: &ServerIdentity) -> Self {
        let server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![identity.certificate.clone()],
                PrivateKeyDer::from(identity.private_key.clone_key()),
            )
            .expect("configure the TLS server");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the TLS listener");
        listener
            .set_nonblocking(true)
            .expect("make the TLS listener nonblocking");
        let base_url = format!("https://{}", listener.local_addr().unwrap());
        Self {
            listener,
            base_url,
            server_config: Arc::new(server_config),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    /// Answers one connection per response, one at a time and in order.
    fn serve(self, responses: Vec<Vec<u8>>) -> JoinHandle<Vec<ConnectionOutcome>> {
        thread::spawn(move || {
            responses
                .into_iter()
                .map(|response| {
                    serve_one_connection(&self.listener, &self.server_config, &response)
                })
                .collect()
        })
    }
}

fn ok_response() -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        RESPONSE_BODY.len()
    )
    .into_bytes();
    response.extend_from_slice(RESPONSE_BODY);
    response
}

fn redirect_to(location: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

fn serve_one_connection(
    listener: &TcpListener,
    server_config: &Arc<rustls::ServerConfig>,
    response: &[u8],
) -> ConnectionOutcome {
    let deadline = Instant::now() + common::HARNESS_WAIT_LIMIT;
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                assert!(
                    Instant::now() < deadline,
                    "the client never connected to the TLS server"
                );
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("accept a TLS connection: {error}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(common::HARNESS_WAIT_LIMIT))
        .unwrap();
    let connection = rustls::ServerConnection::new(server_config.clone()).unwrap();
    let mut tls = rustls::StreamOwned::new(connection, stream);
    let mut head = Vec::new();
    let mut byte = [0; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match tls.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            Ok(_) => panic!("the client closed before finishing its request"),
            Err(error) => {
                let tls_error = error
                    .get_ref()
                    .and_then(|inner| inner.downcast_ref::<rustls::Error>());
                match tls_error {
                    Some(rustls::Error::AlertReceived(alert)) => {
                        return ConnectionOutcome::ClientAlert(*alert);
                    }
                    _ => panic!("the TLS server failed to read the request: {error}"),
                }
            }
        }
    }
    let head = String::from_utf8(head).expect("the request head is UTF-8");
    let target = head
        .split_whitespace()
        .nth(1)
        .expect("the request line has a target")
        .to_owned();
    tls.write_all(response).unwrap();
    tls.flush().unwrap();
    tls.conn.send_close_notify();
    let _ = tls.flush();
    ConnectionOutcome::Request(target)
}

/// The production release policy for `transport`, trusting `authority` when given and
/// ignoring any proxy set in the environment.
fn release_client_without_proxy(
    transport: ReleaseTransport,
    authority: Option<&TestAuthority>,
) -> reqwest::Client {
    let builder = release_client_builder(transport).no_proxy();
    let builder = match authority {
        Some(authority) => builder.tls_certs_merge([authority.reqwest_certificate()]),
        None => builder,
    };
    builder.build().expect("build the release client")
}

/// `client` must fail to connect to a server presenting `identity`, and the server must see
/// it abort the handshake with `alert`.
async fn assert_refuses(
    client: &reqwest::Client,
    identity: &ServerIdentity,
    alert: AlertDescription,
    context: &str,
) {
    let server = TlsServer::bind(identity);
    let url = server.url("/release");
    let outcomes = server.serve(vec![ok_response()]);
    match client.get(url).send().await {
        Ok(response) => panic!(
            "{context}: the release client trusted the server and got {}",
            response.status()
        ),
        Err(error) => assert!(
            error.is_connect(),
            "{context}: the release client must fail in the TLS handshake, got: {error:?}"
        ),
    }
    assert_eq!(
        outcomes.join().expect("TLS server thread"),
        [ConnectionOutcome::ClientAlert(alert)],
        "{context}"
    );
}

/// `client` must complete a request to a server presenting `identity`.
async fn assert_accepts(client: &reqwest::Client, identity: &ServerIdentity, context: &str) {
    let server = TlsServer::bind(identity);
    let url = server.url("/release");
    let outcomes = server.serve(vec![ok_response()]);
    let response = client
        .get(url)
        .send()
        .await
        .unwrap_or_else(|error| panic!("{context}: the release client refused: {error:?}"));
    assert_eq!(response.status(), reqwest::StatusCode::OK, "{context}");
    assert_eq!(
        response.bytes().await.unwrap().as_ref(),
        RESPONSE_BODY,
        "{context}"
    );
    assert_eq!(
        outcomes.join().expect("TLS server thread"),
        [ConnectionOutcome::Request("/release".to_owned())],
        "{context}"
    );
}

#[tokio::test]
async fn release_client_refuses_a_server_whose_authority_was_not_added() {
    let authority = TestAuthority::generate();
    let identity = authority.issue_current();

    for transport in BOTH_TRANSPORTS {
        let client = release_client_without_proxy(transport, None);
        assert_refuses(
            &client,
            &identity,
            AlertDescription::UnknownCA,
            &format!("{transport:?}"),
        )
        .await;
    }
}

#[tokio::test]
async fn release_client_accepts_a_server_signed_by_an_added_authority() {
    let authority = TestAuthority::generate();
    let identity = authority.issue_current();

    for transport in BOTH_TRANSPORTS {
        let client = release_client_without_proxy(transport, Some(&authority));
        assert_accepts(&client, &identity, &format!("{transport:?}")).await;
    }
}

#[tokio::test]
async fn release_client_refuses_an_expired_certificate_from_an_added_authority() {
    let authority = TestAuthority::generate();
    let identity = authority.issue_expired();

    for transport in BOTH_TRANSPORTS {
        let client = release_client_without_proxy(transport, Some(&authority));
        assert_refuses(
            &client,
            &identity,
            AlertDescription::CertificateExpired,
            &format!("{transport:?}"),
        )
        .await;
    }
}

#[tokio::test]
async fn release_client_refuses_a_server_signed_by_an_authority_other_than_the_added_one() {
    let added_authority = TestAuthority::generate_named("EmuSync Added Test CA");
    // Another name: the client finds no trusted issuer (unknown_ca). The same name with
    // another key: it finds the added authority, whose key does not verify the signature
    // (decrypt_error, RFC 8446 section 6.2).
    let other_authorities = [
        (
            TestAuthority::generate_named("EmuSync Other Test CA"),
            AlertDescription::UnknownCA,
        ),
        (
            TestAuthority::generate_named("EmuSync Added Test CA"),
            AlertDescription::DecryptError,
        ),
    ];

    for (other_authority, alert) in &other_authorities {
        let identity = other_authority.issue_current();
        for transport in BOTH_TRANSPORTS {
            let client = release_client_without_proxy(transport, Some(&added_authority));
            assert_refuses(
                &client,
                &identity,
                *alert,
                &format!("{transport:?}, {alert:?}"),
            )
            .await;
        }
    }
}

#[tokio::test]
async fn https_only_download_refuses_plain_http_reached_after_an_https_redirect() {
    let authority = TestAuthority::generate();
    let plain_server = TestServer::bind();
    let plain_url = plain_server.url("/asset").replacen("http://", "HTTP://", 1);
    let tls_server = TlsServer::bind(&authority.issue_current());
    let first_url = tls_server.url("/download");
    // HTTPS to HTTPS is allowed; the second hop, to plain HTTP in capitals, is not.
    let outcomes = tls_server.serve(vec![redirect_to("/mirror"), redirect_to(&plain_url)]);
    let downloader = UpdateDownloader::new(release_client_without_proxy(
        ReleaseTransport::HttpsOnly,
        Some(&authority),
    ));
    let dir = tempdir().expect("create update tempdir");
    let destination = dir.path().join("update.AppImage");

    let result = tokio::time::timeout(
        common::HARNESS_WAIT_LIMIT,
        downloader.download(&first_url, &destination, |_| {}),
    )
    .await
    .expect("a refused redirect must not wait on the plain HTTP server");

    match result {
        Err(UpdateError::Network(message)) => assert!(
            message.contains(REFUSED_SCHEME_CAUSE),
            "the error must give the refused scheme as its cause, got: {message}"
        ),
        other => panic!("a redirect to plain HTTP must fail the download, got {other:?}"),
    }
    assert_eq!(
        outcomes.join().expect("TLS server thread"),
        [
            ConnectionOutcome::Request("/download".to_owned()),
            ConnectionOutcome::Request("/mirror".to_owned()),
        ]
    );
    plain_server.assert_no_connection();
    assert_directory_entries(dir.path(), &[]);
}

/// Runs `child_test` of this module in a copy of this test binary with `environment`, and
/// checks that it ran and passed.
fn run_child(child_test: &str, environment: &[(&str, &std::ffi::OsStr)]) {
    // The child runs by its full name in the test binary (`release_tls_trust_tests::...`).
    let module = module_path!().split_once("::").unwrap().1;
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args([
        "--exact",
        &format!("{module}::{child_test}"),
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ]);
    for name in PROXY_VARIABLES {
        command.env_remove(name);
    }
    for (name, value) in environment {
        command.env(name, value);
    }
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "the child {child_test} failed:\n{stdout}\n{stderr}"
    );
    assert!(
        stdout.contains("test result: ok. 1 passed;"),
        "the child did not run {child_test}:\n{stdout}"
    );
}

/// Leaves a fresh authority and a server certificate it signed in `dir`, for the child.
fn write_child_certificates(dir: &Path) -> TestAuthority {
    let authority = TestAuthority::generate();
    let identity = authority.issue_current();
    std::fs::write(dir.join("authority.der"), authority.der()).unwrap();
    std::fs::write(dir.join("server.der"), &identity.certificate).unwrap();
    std::fs::write(
        dir.join("server.key.der"),
        identity.private_key.secret_pkcs8_der(),
    )
    .unwrap();
    authority
}

#[test]
fn release_client_ignores_certificate_variables_that_empty_the_system_store() {
    let dir = tempdir().unwrap();
    write_child_certificates(dir.path());
    let empty_file = dir.path().join("empty.pem");
    std::fs::write(&empty_file, b"").unwrap();
    let missing_directory = dir.path().join("missing");

    run_child(
        "hostile_certificate_environment_child",
        &[
            (ENVIRONMENT_CHILD_VARIABLE, EMPTY_STORE_SCENARIO.as_ref()),
            (CHILD_CERTIFICATES_VARIABLE, dir.path().as_os_str()),
            ("SSL_CERT_FILE", empty_file.as_os_str()),
            ("SSL_CERT_DIR", missing_directory.as_os_str()),
        ],
    );
}

#[test]
fn release_client_does_not_trust_an_authority_offered_by_certificate_variables() {
    let dir = tempdir().unwrap();
    let authority = write_child_certificates(dir.path());
    let authority_pem = certificate_pem(authority.der());
    let authority_file = dir.path().join("authority.pem");
    std::fs::write(&authority_file, &authority_pem).unwrap();
    let authority_directory = dir.path().join("system-certificates");
    std::fs::create_dir(&authority_directory).unwrap();
    std::fs::write(authority_directory.join("authority.pem"), &authority_pem).unwrap();

    run_child(
        "hostile_certificate_environment_child",
        &[
            (ENVIRONMENT_CHILD_VARIABLE, TEST_CA_STORE_SCENARIO.as_ref()),
            (CHILD_CERTIFICATES_VARIABLE, dir.path().as_os_str()),
            ("SSL_CERT_FILE", authority_file.as_os_str()),
            ("SSL_CERT_DIR", authority_directory.as_os_str()),
        ],
    );
}

/// Builds the release client in a process whose certificate variables the parent set: it
/// refuses the test server until the test authority is added, whatever the variables offer.
#[tokio::test]
#[ignore = "re-executed as a child process with certificate variables in its environment"]
async fn hostile_certificate_environment_child() {
    let Some(scenario) = std::env::var_os(ENVIRONMENT_CHILD_VARIABLE) else {
        return;
    };
    let certificates = std::path::PathBuf::from(
        std::env::var_os(CHILD_CERTIFICATES_VARIABLE).expect("the parent names the certificates"),
    );
    let authority =
        reqwest::Certificate::from_der(&std::fs::read(certificates.join("authority.der")).unwrap())
            .unwrap();
    let identity = ServerIdentity {
        certificate: CertificateDer::from(std::fs::read(certificates.join("server.der")).unwrap()),
        private_key: PrivatePkcs8KeyDer::from(
            std::fs::read(certificates.join("server.key.der")).unwrap(),
        ),
    };

    for transport in BOTH_TRANSPORTS {
        let context = format!("{transport:?}");
        let production_client = release_client(transport).expect("build the release client");
        assert_refuses(
            &production_client,
            &identity,
            AlertDescription::UnknownCA,
            &context,
        )
        .await;

        let client_with_authority = release_client_builder(transport)
            .tls_certs_merge([authority.clone()])
            .build()
            .expect("build the release client with the test authority");
        assert_accepts(&client_with_authority, &identity, &context).await;
    }

    // Only Linux reads the system store from these variables; Windows asks CryptoAPI.
    if cfg!(target_os = "linux") && scenario == TEST_CA_STORE_SCENARIO {
        // A client that reads the system store trusts the authority the variables offer,
        // so the refusal above comes from the release policy, not from the variables
        // being ignored.
        let system_store_client = reqwest::Client::builder().build().unwrap();
        assert_accepts(&system_store_client, &identity, "system store client").await;
    }
}

#[test]
fn concurrent_first_builds_of_release_clients_without_a_crypto_provider_do_not_panic() {
    run_child(
        "concurrent_first_builds_child",
        &[(CONCURRENCY_CHILD_VARIABLE, "1".as_ref())],
    );
}

/// Builds release clients from several threads at once in a fresh process, where no crypto
/// provider is installed yet.
#[test]
#[ignore = "re-executed as a child process with no crypto provider installed"]
fn concurrent_first_builds_child() {
    const BUILDER_COUNT: usize = 8;
    if std::env::var_os(CONCURRENCY_CHILD_VARIABLE).is_none() {
        return;
    }
    assert!(
        rustls::crypto::CryptoProvider::get_default().is_none(),
        "a crypto provider was installed before the builds, so this child proves nothing"
    );

    let start = Arc::new(Barrier::new(BUILDER_COUNT));
    let builders: Vec<_> = (0..BUILDER_COUNT)
        .map(|index| {
            let start = start.clone();
            thread::spawn(move || {
                start.wait();
                // Half of the threads use each entry point.
                let built = if index % 2 == 0 {
                    release_client(ReleaseTransport::HttpsOnly)
                } else {
                    release_client_builder(ReleaseTransport::AllowPlainHttp).build()
                };
                built.map(|_| ()).map_err(|error| error.to_string())
            })
        })
        .collect();
    for builder in builders {
        assert_eq!(
            builder.join().expect("building a release client panicked"),
            Ok(())
        );
    }

    // reqwest brings its own aws-lc-rs provider: building leaves no process-wide state.
    assert!(
        rustls::crypto::CryptoProvider::get_default().is_none(),
        "building the release client installed a process-wide crypto provider"
    );
}
