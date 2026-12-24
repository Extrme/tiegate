//! Who gets a TLS connection and who does not.

#[path = "../../tase2-sim/tests/common/certificates.rs"]
mod certificates;

use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use certificates::{Authority, Issued};
use tase2_client::session::Transport;
use tase2_client::tls::{Tls, TlsError};
use tase2_client::transport::Listen;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

const LIMIT: Duration = Duration::from_secs(10);

/// The files of one side, gone with it.
struct Files(PathBuf);

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Files {
    /// `own` with its key, and the authority the other side's has to be of.
    fn new(test: &str, own: &Issued, trusted: &Authority) -> Self {
        let name = format!("tase2-tls-{}-{test}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&folder).unwrap();
        own.write(&folder, "own");
        trusted.write_ca(&folder, "ca.pem");
        Self(folder)
    }

    fn load(&self) -> Result<Tls, TlsError> {
        let file = |name: &str| self.0.join(name);
        Tls::load(&file("own.pem"), &file("own.key"), &file("ca.pem"), LIMIT)
    }
}

async fn listening() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    (listener, address)
}

/// A byte each way, over a connection the dialling side opens: what each side
/// makes of the other. With TLS 1.3 the dialling side learns only by reading
/// that it was refused.
async fn talk(dialling: &Tls, called: &Tls) -> (io::Result<()>, io::Result<()>) {
    let (listener, address) = listening().await;
    let answering = async {
        let (stream, _) = listener.accept().await?;
        let mut stream = called.accept(stream).await?;
        stream.write_all(b"s").await?;
        stream.flush().await?;
        stream.read_u8().await.map(drop)
    };
    let asking = async {
        let stream = TcpStream::connect(address).await?;
        let mut stream = dialling.connect(stream, &address.to_string()).await?;
        stream.read_u8().await?;
        stream.write_all(b"c").await?;
        stream.flush().await
    };
    let both = async { tokio::join!(asking, answering) };
    timeout(LIMIT, both).await.expect("in time")
}

fn refused(result: io::Result<()>, because: &str) {
    let reason = result.expect_err("refused").to_string();
    assert!(reason.contains(because), "{because}: {reason}");
}

#[tokio::test]
async fn both_sides_show_a_certificate_of_the_authority_the_other_trusts() {
    let (ours, theirs) = (Authority::new(), Authority::new());
    let gateway = Files::new("both-gateway", &ours.issue("127.0.0.1"), &theirs);
    let partner = Files::new("both-partner", &theirs.issue("127.0.0.1"), &ours);
    let (gateway, partner) = (gateway.load().unwrap(), partner.load().unwrap());
    let (asked, answered) = talk(&gateway, &partner).await;
    asked.unwrap();
    answered.unwrap();
    // And the other way round.
    let (asked, answered) = talk(&partner, &gateway).await;
    asked.unwrap();
    answered.unwrap();
}

#[tokio::test]
async fn a_certificate_of_an_unknown_authority_is_refused_by_either_side() {
    let (known, unknown) = (Authority::new(), Authority::new());
    let gateway = Files::new("unknown-gateway", &known.issue("127.0.0.1"), &known);
    let stranger = Files::new("unknown-stranger", &unknown.issue("127.0.0.1"), &known);
    let (gateway, stranger) = (gateway.load().unwrap(), stranger.load().unwrap());

    // The gateway dials a partner it does not know.
    let (asked, _) = talk(&gateway, &stranger).await;
    refused(asked, "UnknownIssuer");
    // A stranger calls the gateway.
    let (asked, answered) = talk(&stranger, &gateway).await;
    refused(answered, "UnknownIssuer");
    asked.expect_err("told so");
}

#[tokio::test]
async fn an_expired_certificate_is_refused_by_either_side() {
    let authority = Authority::new();
    let good = Files::new("expired-good", &authority.issue("127.0.0.1"), &authority);
    let old = authority.issue_between("127.0.0.1", 2001, 2002);
    let old = Files::new("expired-old", &old, &authority);
    let (good, old) = (good.load().unwrap(), old.load().unwrap());

    let (asked, _) = talk(&good, &old).await;
    refused(asked, "expired");
    let (_, answered) = talk(&old, &good).await;
    refused(answered, "expired");
}

#[tokio::test]
async fn the_partner_dialled_has_to_carry_the_name_dialled() {
    let authority = Authority::new();
    let gateway = Files::new("name-gateway", &authority.issue("127.0.0.1"), &authority);
    let other = authority.issue("other.invalid");
    let other = Files::new("name-other", &other, &authority);
    let (gateway, other) = (gateway.load().unwrap(), other.load().unwrap());
    let (asked, _) = talk(&gateway, &other).await;
    refused(asked, "not valid for");
}

#[tokio::test]
async fn a_caller_without_a_certificate_is_refused() {
    let authority = Authority::new();
    let gateway = Files::new("none-gateway", &authority.issue("127.0.0.1"), &authority);
    let called = gateway.load().unwrap();

    let mut roots = RootCertStore::empty();
    for found in CertificateDer::pem_file_iter(gateway.0.join("ca.pem")).unwrap() {
        roots.add(found.unwrap()).unwrap();
    }
    let provider = Arc::new(aws_lc_rs::default_provider());
    let anonymous = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();

    let (listener, address) = listening().await;
    let answering = async {
        let (stream, _) = listener.accept().await?;
        called.accept(stream).await.map(drop)
    };
    let asking = async {
        let stream = TcpStream::connect(address).await?;
        let name = ServerName::try_from("127.0.0.1").unwrap();
        let connector = TlsConnector::from(Arc::new(anonymous));
        let mut stream = connector.connect(name, stream).await?;
        stream.read_u8().await.map(drop)
    };
    let both = async { tokio::join!(asking, answering) };
    let (asked, answered) = timeout(LIMIT, both).await.expect("in time");
    refused(answered, "certificate");
    asked.expect_err("told so");
}

#[tokio::test]
async fn callers_who_prove_nothing_are_not_in_the_way() {
    let authority = Authority::new();
    let gateway = Files::new("way-gateway", &authority.issue("127.0.0.1"), &authority);
    let partner = Files::new("way-partner", &authority.issue("127.0.0.1"), &authority);
    let (listener, address) = listening().await;
    let mut listen = Listen::new(listener, Some(gateway.load().unwrap()));

    // One says nothing, one does not speak TLS.
    let _silent = TcpStream::connect(address).await.unwrap();
    let mut plain = TcpStream::connect(address).await.unwrap();
    plain.write_all(b"\x03\x00\x00\x16hello").await.unwrap();

    let partner = partner.load().unwrap();
    let calling = async {
        let stream = TcpStream::connect(address).await.unwrap();
        let mut stream = partner.connect(stream, &address.to_string()).await.unwrap();
        stream.write_all(b"p").await.unwrap();
        stream.flush().await.unwrap();
        stream
    };
    let taking = async {
        let mut stream = listen.open().await.unwrap();
        stream.read_u8().await.unwrap()
    };
    let both = async { tokio::join!(calling, taking) };
    let (_stream, said) = timeout(LIMIT, both).await.expect("in time");
    assert_eq!(said, b'p');
}

#[test]
fn files_that_cannot_be_used_are_named() {
    let authority = Authority::new();
    let files = Files::new("files", &authority.issue("127.0.0.1"), &authority);
    let reason = |files: &Files| files.load().expect_err("unusable").to_string();

    // The key of another certificate.
    let other = authority.issue("127.0.0.1");
    std::fs::write(files.0.join("own.key"), &other.key).unwrap();
    assert!(
        reason(&files).contains("certificate and key"),
        "{}",
        reason(&files)
    );

    std::fs::write(files.0.join("own.key"), "not a key").unwrap();
    assert!(reason(&files).contains("own.key"), "{}", reason(&files));

    std::fs::remove_file(files.0.join("own.pem")).unwrap();
    assert!(reason(&files).contains("own.pem"), "{}", reason(&files));
}
