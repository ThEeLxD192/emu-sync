//! Certificate trust of the production Drive clients (`DriveHttpPolicy::build` and
//! `build_with`): they trust the roots built into EmuSync and the certificate authorities
//! the caller adds, never one that the system store or the environment offers, and building
//! them needs no rustls crypto provider installed beforehand.
//!
//! Every server is a loopback TLS server with a synthetic certificate. The certificate
//! variables and the crypto provider are process-wide state, so those checks run in a copy
//! of this test binary started with the environment they need.

use crate::common;

use emusync_data_drive::{DriveHttpClients, DriveHttpPolicy};
use reqwest::{Client, RequestBuilder};
use rustls::AlertDescription;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use std::{
    io::{ErrorKind, Read, Write},
    net::TcpListener,
    process::Command,
    sync::{Arc, Barrier},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Synthetic certificate authority made for these tests only (EC P-256, valid from
/// 2025-01-01 to 9999-12-31). No client trusts it unless a test adds it.
const TEST_CA_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBjjCCATSgAwIBAgIUCVi3nWoyXI/dIlH6PEBVgilnYqMwCgYIKoZIzj0EAwIw
JDEiMCAGA1UEAwwZRW11U3luYyBTeW50aGV0aWMgVGVzdCBDQTAgFw0yNTAxMDEw
MDAwMDBaGA85OTk5MTIzMTIzNTk1OVowJDEiMCAGA1UEAwwZRW11U3luYyBTeW50
aGV0aWMgVGVzdCBDQTBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABBxI74Z9t7bT
KUEFR+DZGmVP8I/adRwZQVAnFNYJYmFkCaTokvpdaR8YBs2zwjnNDLeH5GuQPp8O
Rse56H0bN3ajQjBAMB0GA1UdDgQWBBTu9gCkpwG+dhXqddOmH60dx2/SyjAPBgNV
HRMBAf8EBTADAQH/MA4GA1UdDwEB/wQEAwIBBjAKBggqhkjOPQQDAgNIADBFAiEA
xS7YBkzoZTz8/dlRQ7zpzQTW66f4tjRg1sluUV/Nv8gCIAWJnU7G/F/EYic5ujBc
t4TJriVrqNud6e7Lj82JDzW7
-----END CERTIFICATE-----
";

/// Server certificate for `127.0.0.1` signed by [`TEST_CA_PEM`], valid from 2025-01-01 to
/// 9999-12-31.
const LOOPBACK_CERTIFICATE_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBbzCCARWgAwIBAgIBAjAKBggqhkjOPQQDAjAkMSIwIAYDVQQDDBlFbXVTeW5j
IFN5bnRoZXRpYyBUZXN0IENBMCAXDTI1MDEwMTAwMDAwMFoYDzk5OTkxMjMxMjM1
OTU5WjAUMRIwEAYDVQQDDAkxMjcuMC4wLjEwWTATBgcqhkjOPQIBBggqhkjOPQMB
BwNCAATGCcF5krK6QosZlObCpAGF+xCqLctrKTPkMoFIUPXMOikxLP64mqSTlpou
H8YDHwQfd6fYXbLRE11nlbQWQrhbo0YwRDAMBgNVHRMBAf8EAjAAMA4GA1UdDwEB
/wQEAwIHgDATBgNVHSUEDDAKBggrBgEFBQcDATAPBgNVHREECDAGhwR/AAABMAoG
CCqGSM49BAMCA0gAMEUCIQCvcTHT5ECNVtTHrGts2DY7B+DWfyUhjBio+3/o9JK4
pwIgKSAeu6BcUzA7MMuM2BB6pfsIsRhoQYUXuULdD1gFBSc=
-----END CERTIFICATE-----
";

/// The same key and name as [`LOOPBACK_CERTIFICATE_PEM`], signed by [`TEST_CA_PEM`], but
/// valid only from 2020-01-01 to 2021-01-01.
const EXPIRED_LOOPBACK_CERTIFICATE_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBbTCCAROgAwIBAgIBAzAKBggqhkjOPQQDAjAkMSIwIAYDVQQDDBlFbXVTeW5j
IFN5bnRoZXRpYyBUZXN0IENBMB4XDTIwMDEwMTAwMDAwMFoXDTIxMDEwMTAwMDAw
MFowFDESMBAGA1UEAwwJMTI3LjAuMC4xMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcD
QgAExgnBeZKyukKLGZTmwqQBhfsQqi3Laykz5DKBSFD1zDopMSz+uJqkk5aaLh/G
Ax8EH3en2F2y0RNdZ5W0FkK4W6NGMEQwDAYDVR0TAQH/BAIwADAOBgNVHQ8BAf8E
BAMCB4AwEwYDVR0lBAwwCgYIKwYBBQUHAwEwDwYDVR0RBAgwBocEfwAAATAKBggq
hkjOPQQDAgNIADBFAiEAnyelXA/0G3OuBhLP2E0zsm6ncBhk+78aWZmBBeU8l8kC
IEHvETFUs8os9xsURPDnOCURrpr4ArCDEallR8IH8Osi
-----END CERTIFICATE-----
";

/// Synthetic private key of both loopback certificates, used by no real server.
const LOOPBACK_PRIVATE_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgOCwMlfu2E02IvwCG
7oD1nvCnF2JrBpskTk3C/Q+WvjihRANCAATGCcF5krK6QosZlObCpAGF+xCqLctr
KTPkMoFIUPXMOikxLP64mqSTlpouH8YDHwQfd6fYXbLRE11nlbQWQrhb
-----END PRIVATE KEY-----
";

/// Longest wait for a client to connect, or for the next byte of its request.
const HARNESS_WAIT_LIMIT: Duration = Duration::from_secs(10);

const RESPONSE_BODY: &[u8] = b"trusted";

/// Tells the environment child which certificate variables the parent set.
const ENVIRONMENT_CHILD_VARIABLE: &str = "EMUSYNC_DRIVE_TLS_ENVIRONMENT_CHILD";

/// Tells the concurrency child that the parent started it.
const CONCURRENCY_CHILD_VARIABLE: &str = "EMUSYNC_DRIVE_TLS_CONCURRENCY_CHILD";

/// The certificate variables point at an empty file and a missing directory.
const EMPTY_STORE_SCENARIO: &str = "empty-store";

/// The certificate variables offer the test authority, which no Drive client may trust.
const TEST_CA_STORE_SCENARIO: &str = "test-ca-store";

/// Every variable reqwest reads a proxy from: the children must reach the loopback servers
/// directly with the production clients, which do not disable the proxy.
const PROXY_VARIABLES: [&str; 6] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
];

/// What a loopback TLS server saw on one connection.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ConnectionOutcome {
    /// The handshake completed and the client asked for this request target.
    Request(String),
    /// The client aborted the handshake with this alert.
    ClientAlert(AlertDescription),
}

fn test_authority() -> reqwest::Certificate {
    reqwest::Certificate::from_pem(TEST_CA_PEM.as_bytes()).expect("parse the test authority")
}

/// A loopback HTTPS server presenting `certificate_pem` that answers `connection_count`
/// connections, one at a time, with `200 OK` and [`RESPONSE_BODY`].
struct TlsServer {
    base_url: String,
    worker: JoinHandle<Vec<ConnectionOutcome>>,
}

impl TlsServer {
    fn start(certificate_pem: &str, connection_count: usize) -> Self {
        let certificate = CertificateDer::from_pem_slice(certificate_pem.as_bytes())
            .expect("parse the loopback certificate");
        let private_key = PrivateKeyDer::from_pem_slice(LOOPBACK_PRIVATE_KEY_PEM.as_bytes())
            .expect("parse the loopback private key");
        let server_config = Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(vec![certificate], private_key)
                .expect("configure the TLS server"),
        );
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the TLS listener");
        listener
            .set_nonblocking(true)
            .expect("make the TLS listener nonblocking");
        let base_url = format!("https://{}", listener.local_addr().unwrap());
        let worker = thread::spawn(move || {
            (0..connection_count)
                .map(|_| serve_one_connection(&listener, &server_config))
                .collect()
        });
        Self { base_url, worker }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    fn finish(self) -> Vec<ConnectionOutcome> {
        self.worker.join().expect("TLS server thread")
    }
}

fn serve_one_connection(
    listener: &TcpListener,
    server_config: &Arc<rustls::ServerConfig>,
) -> ConnectionOutcome {
    let deadline = Instant::now() + HARNESS_WAIT_LIMIT;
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
    stream.set_read_timeout(Some(HARNESS_WAIT_LIMIT)).unwrap();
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
    write!(
        tls,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        RESPONSE_BODY.len()
    )
    .unwrap();
    tls.write_all(RESPONSE_BODY).unwrap();
    tls.flush().unwrap();
    tls.conn.send_close_notify();
    let _ = tls.flush();
    ConnectionOutcome::Request(target)
}

/// The paths each production client asks the server for, in the order of
/// [`request_with_every_client`].
const CLIENT_PATHS: [&str; 4] = ["/metadata", "/transfer", "/upload", "/empty-upload"];

/// One request per production client, named for the assertion messages.
fn request_with_every_client(
    clients: &DriveHttpClients,
    server: &TlsServer,
) -> [(&'static str, RequestBuilder); 4] {
    [
        (
            "metadata",
            clients.metadata.get(server.url(CLIENT_PATHS[0])),
        ),
        (
            "transfer",
            clients.transfer.get(server.url(CLIENT_PATHS[1])),
        ),
        (
            "upload",
            clients
                .upload
                .put(server.url(CLIENT_PATHS[2]))
                .body(vec![1, 2, 3]),
        ),
        (
            "empty upload",
            clients.empty_upload.put(server.url(CLIENT_PATHS[3])),
        ),
    ]
}

/// Every client must fail to connect, and the server must see each one abort the handshake
/// with `alert`.
async fn assert_every_client_refuses(
    clients: &DriveHttpClients,
    certificate_pem: &str,
    alert: AlertDescription,
) {
    let server = TlsServer::start(certificate_pem, CLIENT_PATHS.len());
    for (client_name, request) in request_with_every_client(clients, &server) {
        match request.send().await {
            Ok(response) => panic!(
                "the {client_name} client trusted the server and got {}",
                response.status()
            ),
            Err(error) => assert!(
                error.is_connect(),
                "the {client_name} client must fail in the TLS handshake, got: {error:?}"
            ),
        }
    }
    let expected = vec![ConnectionOutcome::ClientAlert(alert); CLIENT_PATHS.len()];
    assert_eq!(server.finish(), expected);
}

/// Every client must complete the request, and the server must see each one.
async fn assert_every_client_accepts(clients: &DriveHttpClients) {
    let server = TlsServer::start(LOOPBACK_CERTIFICATE_PEM, CLIENT_PATHS.len());
    for (client_name, request) in request_with_every_client(clients, &server) {
        let response = request.send().await.unwrap_or_else(|error| {
            panic!("the {client_name} client refused the server: {error:?}")
        });
        assert_eq!(response.status(), reqwest::StatusCode::OK, "{client_name}");
        assert_eq!(
            response.bytes().await.unwrap().as_ref(),
            RESPONSE_BODY,
            "{client_name}"
        );
    }
    let expected: Vec<_> = CLIENT_PATHS
        .iter()
        .map(|path| ConnectionOutcome::Request((*path).to_owned()))
        .collect();
    assert_eq!(server.finish(), expected);
}

#[tokio::test]
async fn every_production_drive_client_refuses_a_server_whose_authority_was_not_added() {
    let clients = DriveHttpPolicy::default()
        .build_with(common::direct_client_builder)
        .unwrap();

    assert_every_client_refuses(
        &clients,
        LOOPBACK_CERTIFICATE_PEM,
        AlertDescription::UnknownCA,
    )
    .await;
}

#[tokio::test]
async fn every_production_drive_client_accepts_a_server_signed_by_an_added_authority() {
    let authority = test_authority();
    let clients = DriveHttpPolicy::default()
        .build_with(|| common::direct_client_builder().tls_certs_merge([authority.clone()]))
        .unwrap();

    assert_every_client_accepts(&clients).await;
}

#[tokio::test]
async fn every_production_drive_client_refuses_an_expired_certificate_from_an_added_authority() {
    let authority = test_authority();
    let clients = DriveHttpPolicy::default()
        .build_with(|| common::direct_client_builder().tls_certs_merge([authority.clone()]))
        .unwrap();

    assert_every_client_refuses(
        &clients,
        EXPIRED_LOOPBACK_CERTIFICATE_PEM,
        AlertDescription::CertificateExpired,
    )
    .await;
}

/// Runs `child_test` of this module in a copy of this test binary with `environment`, and
/// checks that it ran and passed.
fn run_child(child_test: &str, environment: &[(&str, &std::ffi::OsStr)]) {
    // The child runs by its full name in the test binary (`tls_trust::...`).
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

#[test]
fn production_drive_clients_ignore_certificate_variables_that_empty_the_system_store() {
    let dir = tempfile::tempdir().unwrap();
    let empty_file = dir.path().join("empty.pem");
    std::fs::write(&empty_file, b"").unwrap();
    let missing_directory = dir.path().join("missing");

    run_child(
        "hostile_certificate_environment_child",
        &[
            (ENVIRONMENT_CHILD_VARIABLE, EMPTY_STORE_SCENARIO.as_ref()),
            ("SSL_CERT_FILE", empty_file.as_os_str()),
            ("SSL_CERT_DIR", missing_directory.as_os_str()),
        ],
    );
}

#[test]
fn production_drive_clients_do_not_trust_an_authority_offered_by_certificate_variables() {
    let dir = tempfile::tempdir().unwrap();
    let authority_file = dir.path().join("authority.pem");
    std::fs::write(&authority_file, TEST_CA_PEM).unwrap();
    let authority_directory = dir.path().join("certificates");
    std::fs::create_dir(&authority_directory).unwrap();
    std::fs::write(authority_directory.join("authority.pem"), TEST_CA_PEM).unwrap();

    run_child(
        "hostile_certificate_environment_child",
        &[
            (ENVIRONMENT_CHILD_VARIABLE, TEST_CA_STORE_SCENARIO.as_ref()),
            ("SSL_CERT_FILE", authority_file.as_os_str()),
            ("SSL_CERT_DIR", authority_directory.as_os_str()),
        ],
    );
}

/// Builds the production clients in a process whose certificate variables the parent set:
/// they refuse the test server until the test authority is added, whatever the variables
/// offer.
#[tokio::test]
#[ignore = "re-executed as a child process with certificate variables in its environment"]
async fn hostile_certificate_environment_child() {
    let Some(scenario) = std::env::var_os(ENVIRONMENT_CHILD_VARIABLE) else {
        return;
    };

    let production_clients = DriveHttpPolicy::default()
        .build()
        .expect("build the production clients");
    assert_every_client_refuses(
        &production_clients,
        LOOPBACK_CERTIFICATE_PEM,
        AlertDescription::UnknownCA,
    )
    .await;

    let authority = test_authority();
    let clients_with_authority = DriveHttpPolicy::default()
        .build_with(|| Client::builder().tls_certs_merge([authority.clone()]))
        .expect("build the production clients with the test authority");
    assert_every_client_accepts(&clients_with_authority).await;

    // Only Linux reads the system store from these variables; Windows asks CryptoAPI.
    if cfg!(target_os = "linux") && scenario == TEST_CA_STORE_SCENARIO {
        // A client that reads the system store trusts the authority the variables offer,
        // so the refusal above comes from the production policy, not from the variables
        // being ignored.
        let server = TlsServer::start(LOOPBACK_CERTIFICATE_PEM, 1);
        let status = Client::builder()
            .build()
            .unwrap()
            .get(server.url("/system-store"))
            .send()
            .await
            .expect("a client that reads the system store trusts the offered authority")
            .status();
        assert_eq!(status, reqwest::StatusCode::OK);
        assert_eq!(
            server.finish(),
            [ConnectionOutcome::Request("/system-store".to_owned())]
        );
    }
}

#[test]
fn concurrent_first_builds_of_drive_clients_without_a_crypto_provider_do_not_panic() {
    run_child(
        "concurrent_first_builds_child",
        &[(CONCURRENCY_CHILD_VARIABLE, "1".as_ref())],
    );
}

/// Builds the production clients from several threads at once in a fresh process, where no
/// crypto provider is installed yet.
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
        .map(|_| {
            let start = start.clone();
            thread::spawn(move || {
                start.wait();
                DriveHttpPolicy::default()
                    .build()
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            })
        })
        .collect();
    for builder in builders {
        assert_eq!(
            builder.join().expect("building the Drive clients panicked"),
            Ok(())
        );
    }

    // reqwest brings its own aws-lc-rs provider: building leaves no process-wide state.
    assert!(
        rustls::crypto::CryptoProvider::get_default().is_none(),
        "building the production clients installed a process-wide crypto provider"
    );
}
