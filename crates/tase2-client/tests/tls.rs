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
use tase2_client::tls::{Change, Dated, Material, Stream, Tls, TlsError};
use tase2_client::transport::Listen;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::time::{sleep, timeout};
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

    fn material(&self) -> Material {
        Material {
            certificate: self.0.join("own.pem"),
            key: self.0.join("own.key"),
            ca: self.0.join("ca.pem"),
            crl: None,
            partner_name: None,
        }
    }

    fn load(&self) -> Result<Tls, TlsError> {
        Tls::load(self.material(), LIMIT)
    }

    /// Loaded with the list `list` of the trusted authority.
    fn load_with(&self, list: &str) -> Tls {
        std::fs::write(self.0.join("list.pem"), list).unwrap();
        let material = Material {
            crl: Some(self.0.join("list.pem")),
            ..self.material()
        };
        Tls::load(material, LIMIT).unwrap()
    }

    /// Loaded so that the partner has to carry `name`.
    fn load_for(&self, name: &str) -> Tls {
        let material = Material {
            partner_name: Some(name.to_owned()),
            ..self.material()
        };
        Tls::load(material, LIMIT).unwrap()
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
async fn a_revoked_certificate_is_refused_by_either_side() {
    let authority = Authority::new();
    let (ours, theirs) = (authority.issue("127.0.0.1"), authority.issue("127.0.0.1"));
    let list = authority.revocations(&[&theirs], 2200);
    let gateway = Files::new("revoked-gateway", &ours, &authority).load_with(&list);
    let revoked = Files::new("revoked-partner", &theirs, &authority);
    let revoked = revoked.load().unwrap();

    let (asked, _) = talk(&gateway, &revoked).await;
    refused(asked, "Revoked");
    let (_, answered) = talk(&revoked, &gateway).await;
    refused(answered, "Revoked");

    // One that the list does not name still gets in.
    let other = authority.issue("127.0.0.1");
    let other = Files::new("revoked-other", &other, &authority);
    let other = other.load().unwrap();
    let (asked, answered) = talk(&gateway, &other).await;
    asked.unwrap();
    answered.unwrap();
}

/// A list speaks for its own authority only.
#[tokio::test]
async fn a_certificate_no_list_speaks_for_is_refused() {
    let (authority, another) = (Authority::new(), Authority::new());
    let ours = authority.issue("127.0.0.1");
    let list = another.revocations(&[], 2200);
    let gateway = Files::new("list-gateway", &ours, &authority).load_with(&list);
    let partner = authority.issue("127.0.0.1");
    let partner = Files::new("list-partner", &partner, &authority);
    let partner = partner.load().unwrap();
    let (asked, _) = talk(&gateway, &partner).await;
    refused(asked, "UnknownRevocationStatus");
}

#[tokio::test]
async fn the_partner_has_to_carry_the_name_given_for_it() {
    let authority = Authority::new();
    let ours = Files::new("named-gateway", &authority.issue("127.0.0.1"), &authority);
    let theirs = authority.issue("partner.invalid");
    let theirs = Files::new("named-partner", &theirs, &authority);
    let theirs = theirs.load().unwrap();

    // Dialled by an address, known by its name.
    let gateway = ours.load_for("partner.invalid");
    let (asked, answered) = talk(&gateway, &theirs).await;
    asked.unwrap();
    answered.unwrap();
    // And the same when it is the caller.
    let (asked, answered) = talk(&theirs, &gateway).await;
    asked.unwrap();
    answered.unwrap();

    // Another of the same authority is not this partner.
    let gateway = ours.load_for("other.invalid");
    let (asked, _) = talk(&gateway, &theirs).await;
    refused(asked, "not valid for");
    let (asked, answered) = talk(&theirs, &gateway).await;
    refused(answered, "not valid for");
    asked.expect_err("hung up");
}

#[tokio::test]
async fn replaced_files_are_taken_once_they_stay_the_same() {
    let authority = Authority::new();
    let gateway = Files::new("replace-gateway", &authority.issue("127.0.0.1"), &authority);
    let partner = Files::new("replace-partner", &authority.issue("127.0.0.1"), &authority);
    let (tls, partner) = (gateway.load().unwrap(), partner.load().unwrap());
    let (listener, address) = listening().await;
    let calling = says(&partner, address, b'p');
    let answering = async {
        let (stream, _) = listener.accept().await.unwrap();
        tls.accept(stream).await.unwrap()
    };
    let both = async { tokio::join!(calling, answering) };
    let (_called, answered) = timeout(LIMIT, both).await.unwrap();
    let mut replaced = answered.replaced();

    assert!(!tls.reload().unwrap());
    // Half of a replacement: the new certificate with the old key.
    let next = authority.issue("127.0.0.1");
    std::fs::write(gateway.0.join("own.pem"), &next.certificate).unwrap();
    assert!(!tls.reload().unwrap());
    assert!(tls.reload().is_err());
    assert!(!replaced.is_now());

    std::fs::write(gateway.0.join("own.key"), &next.key).unwrap();
    assert!(!tls.reload().unwrap());
    assert!(tls.reload().unwrap());
    assert!(replaced.is_now());
    timeout(LIMIT, replaced.wait()).await.expect("told");
    // Once is enough.
    assert!(!tls.reload().unwrap());

    // And the new ones work.
    let (asked, answered) = talk(&tls, &partner).await;
    asked.unwrap();
    answered.unwrap();
}

/// The second would be passed over, and with it what it revokes.
#[tokio::test]
async fn two_lists_of_one_authority_are_not_taken() {
    let authority = Authority::new();
    let (ours, theirs) = (authority.issue("127.0.0.1"), authority.issue("127.0.0.1"));
    let both = authority.revocations(&[], 2200) + &authority.revocations(&[&theirs], 2200);
    let files = Files::new("two-lists", &ours, &authority);
    std::fs::write(files.0.join("list.pem"), both).unwrap();
    let material = Material {
        crl: Some(files.0.join("list.pem")),
        ..files.material()
    };
    let error = Tls::load(material, LIMIT).unwrap_err().to_string();
    assert!(error.contains("two lists"), "{error}");
}

#[tokio::test]
async fn an_authority_that_is_not_valid_now_vouches_for_nobody() {
    for (from, to) in [(2001, 2002), (2199, 2200)] {
        let authority = Authority::between(from, to);
        let ours = Files::new("old-ca-ours", &authority.issue("127.0.0.1"), &authority);
        let theirs = Files::new("old-ca-theirs", &authority.issue("127.0.0.1"), &authority);
        let (ours, theirs) = (ours.load().unwrap(), theirs.load().unwrap());
        let (asked, answered) = talk(&ours, &theirs).await;
        refused(asked, "authority");
        answered.expect_err("hung up, or refused itself");
        let (asked, answered) = talk(&theirs, &ours).await;
        refused(answered, "authority");
        asked.expect_err("hung up, or refused itself");
    }
}

#[tokio::test]
async fn a_certificate_that_is_not_valid_now_does_not_replace_a_good_one() {
    let authority = Authority::new();
    let gateway = Files::new("early-gateway", &authority.issue("127.0.0.1"), &authority);
    let tls = gateway.load().unwrap();
    for (from, to) in [(2001, 2002), (2199, 2200)] {
        let next = authority.issue_between("127.0.0.1", from, to);
        next.write(&gateway.0, "own");
        assert!(!tls.reload().unwrap());
        for _ in 0..2 {
            let error = tls.reload().unwrap_err().to_string();
            assert!(error.contains("not valid now"), "{error}");
        }
    }
    // A list still gets in while such a certificate waits.
    let waiting = Files::new("early-list", &authority.issue("127.0.0.1"), &authority);
    let tls = waiting.load_with(&authority.revocations(&[], 2200));
    std::fs::write(waiting.0.join("list.pem"), authority.revocations(&[], 2201)).unwrap();
    assert!(!tls.reload().unwrap());
    assert!(tls.reload().unwrap());

    // Loaded as the first, it is warned about.
    let early = authority.issue_between("127.0.0.1", 2199, 2200);
    let early = Files::new("early-first", &early, &authority)
        .load()
        .unwrap();
    let warnings = early.warnings(Duration::ZERO);
    assert_eq!(warnings, ["our certificate is not valid yet"]);
}

#[tokio::test]
async fn a_new_list_ends_a_connection_only_if_it_takes_the_partner_away() {
    let authority = Authority::new();
    let (ours, theirs) = (authority.issue("127.0.0.1"), authority.issue("127.0.0.1"));
    let gateway = Files::new("lists-gateway", &ours, &authority);
    let tls = gateway.load_with(&authority.revocations(&[], 2200));
    let partner = Files::new("lists-partner", &theirs, &authority);
    let partner = partner.load().unwrap();
    let (listener, address) = listening().await;
    let answering = async {
        let (stream, _) = listener.accept().await.unwrap();
        tls.accept(stream).await.unwrap()
    };
    let both = async { tokio::join!(says(&partner, address, b'p'), answering) };
    let (_called, answered) = timeout(LIMIT, both).await.unwrap();
    let mut replaced = answered.replaced();
    let take = |list: String| {
        std::fs::write(gateway.0.join("list.pem"), list).unwrap();
        assert!(!tls.reload().unwrap());
        assert!(tls.reload().unwrap());
    };

    let other = authority.issue("127.0.0.1");
    take(authority.revocations(&[&other], 2200));
    assert!(!replaced.is_now());
    let waited = timeout(Duration::from_millis(100), replaced.wait()).await;
    waited.expect_err("nothing has happened to this partner");

    take(authority.revocations(&[&other, &theirs], 2200));
    assert!(replaced.is_now());
    let change = timeout(LIMIT, replaced.wait()).await.expect("told");
    let Change::Distrusted(reason) = change else {
        panic!("{change:?}");
    };
    assert!(reason.contains("Revoked"), "{reason}");
}

#[tokio::test]
async fn what_ends_soon_is_warned_about() {
    let authority = Authority::new();
    let day = Duration::from_secs(24 * 60 * 60);
    let good = Files::new("warn-good", &authority.issue("127.0.0.1"), &authority);
    let good = good.load_with(&authority.revocations(&[], 2200));
    assert_eq!(good.warnings(30 * day), Vec::<String>::new());
    // Far enough ahead everything ends; the list is only ever overdue.
    let all = good.warnings(365 * 1000 * day);
    assert!(
        all.iter()
            .any(|w| w.starts_with("our certificate expires in ")),
        "{all:?}"
    );
    assert!(!all.iter().any(|w| w.contains("list")), "{all:?}");

    let old = authority.issue_between("127.0.0.1", 2001, 2002);
    let old = Files::new("warn-old", &old, &authority);
    let old = old.load_with(&authority.revocations(&[], 2022));
    assert_eq!(
        old.warnings(30 * day),
        [
            "our certificate has expired",
            "a revocation list is overdue"
        ]
    );

    // The partner's counts from when it has been shown.
    assert!(
        !good
            .dates()
            .iter()
            .any(|(of, _)| *of == Dated::PartnerCertificate)
    );
    let partner = Files::new("warn-partner", &authority.issue("127.0.0.1"), &authority);
    let (asked, _) = talk(&good, &partner.load().unwrap()).await;
    asked.unwrap();
    assert!(
        good.dates()
            .iter()
            .any(|(of, _)| *of == Dated::PartnerCertificate)
    );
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

/// Connects to `address` and says one byte.
async fn says(tls: &Tls, address: SocketAddr, byte: u8) -> Stream {
    let stream = TcpStream::connect(address).await.unwrap();
    let mut stream = tls.connect(stream, &address.to_string()).await.unwrap();
    stream.write_all(&[byte]).await.unwrap();
    stream.flush().await.unwrap();
    stream
}

#[tokio::test]
async fn a_caller_who_says_nothing_after_the_handshake_does_not_take_over() {
    let authority = Authority::new();
    let gateway = Files::new("mute-gateway", &authority.issue("127.0.0.1"), &authority);
    let partner = Files::new("mute-partner", &authority.issue("127.0.0.1"), &authority);
    let (listener, address) = listening().await;
    let mut listen = Listen::new(listener, Some(gateway.load().unwrap()));
    let partner = partner.load().unwrap();

    let _good = says(&partner, address, b'g').await;
    sleep(Duration::from_millis(200)).await;
    // Proves who it is and then nothing.
    let stream = TcpStream::connect(address).await.unwrap();
    let _mute = partner.connect(stream, &address.to_string()).await.unwrap();
    sleep(Duration::from_millis(200)).await;

    let mut taken = timeout(LIMIT, listen.open()).await.unwrap().unwrap();
    let said = timeout(LIMIT, taken.read_u8()).await.unwrap().unwrap();
    assert_eq!(said, b'g');
}

/// The partner is still in its handshake while the port is flooded from
/// elsewhere.
#[tokio::test]
async fn a_flood_from_one_address_does_not_push_out_the_partner() {
    let authority = Authority::new();
    let gateway = Files::new("flood-gateway", &authority.issue("127.0.0.1"), &authority);
    let partner = Files::new("flood-partner", &authority.issue("127.0.0.1"), &authority);
    let (listener, address) = listening().await;
    let mut listen = Listen::new(listener, Some(gateway.load().unwrap()));
    let partner = partner.load().unwrap();

    let slow = TcpStream::connect(address).await.unwrap();
    sleep(Duration::from_millis(100)).await;
    let mut flood = Vec::new();
    for _ in 0..200 {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.2:0".parse().unwrap()).unwrap();
        flood.push(socket.connect(address).await.unwrap());
    }
    sleep(Duration::from_millis(200)).await;

    let mut stream = partner.connect(slow, &address.to_string()).await.unwrap();
    stream.write_all(b"p").await.unwrap();
    stream.flush().await.unwrap();
    let mut taken = timeout(LIMIT, listen.open()).await.unwrap().unwrap();
    let said = timeout(LIMIT, taken.read_u8()).await.unwrap().unwrap();
    assert_eq!(said, b'p');
}

/// As over TCP alone, so that a partner that does not bother with a goodbye in
/// TLS has still only closed.
#[tokio::test]
async fn a_connection_closed_without_a_word_of_tls_has_ended() {
    let authority = Authority::new();
    let gateway = Files::new("end-gateway", &authority.issue("127.0.0.1"), &authority);
    let partner = Files::new("end-partner", &authority.issue("127.0.0.1"), &authority);
    let (gateway, partner) = (gateway.load().unwrap(), partner.load().unwrap());
    let (listener, address) = listening().await;

    let calling = says(&partner, address, b'p');
    let answering = async {
        let (stream, _) = listener.accept().await.unwrap();
        gateway.accept(stream).await.unwrap()
    };
    let (called, mut answered) = timeout(LIMIT, async { tokio::join!(calling, answering) })
        .await
        .unwrap();
    // Closes the socket, with nothing of TLS before.
    drop(called);
    let mut all = Vec::new();
    let read = timeout(LIMIT, answered.read_to_end(&mut all)).await;
    read.expect("in time").expect("an end, not a fault");
    assert_eq!(all, b"p");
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
