//! Who gets in. A client that looks for an endpoint the server does not offer
//! gives up by itself, so the refusals are provoked: the client is told what
//! to take.
#![forbid(unsafe_code)]

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use gw_opcua::{Error, Server, Settings};
use opcua::client::{Client, IdentityToken};
use opcua::crypto::{SecurityPolicy, X509Data};
use opcua::types::{
    EndpointDescription, MessageSecurityMode, StatusCode, UserTokenPolicy, UserTokenType,
};
use tokio::time::timeout;

use common::*;

const ENCRYPT: MessageSecurityMode = MessageSecurityMode::SignAndEncrypt;
const POLICIES: [SecurityPolicy; 2] = [
    SecurityPolicy::Basic256Sha256,
    SecurityPolicy::Aes256Sha256RsaPss,
];

async fn server(folder: &Path, users: &[&str]) -> Server {
    let settings = Settings {
        listen: "127.0.0.1:0".parse().unwrap(),
        host: "127.0.0.1".to_owned(),
        pki: folder.join("server"),
        users: users
            .iter()
            .map(|name| folder.join(format!("{name}.der")))
            .collect(),
    };
    Server::start(settings, &[]).await.unwrap()
}

fn url(server: &Server) -> String {
    format!("opc.tcp://{}/", server.address())
}

/// How the server ends a client that takes `endpoint`.
async fn ending(
    client: &mut Client,
    endpoint: EndpointDescription,
    user: IdentityToken,
) -> StatusCode {
    let (_session, events) = client.connect_to_endpoint_directly(endpoint, user).unwrap();
    let ended = timeout(Duration::from_secs(20), events.spawn()).await;
    ended.expect("the server refuses").unwrap()
}

/// Whether a client with this name and user gets a session.
async fn gets_in(folder: &Path, server: &Server, client: &str, user: IdentityToken) -> bool {
    let mut client = common::client(folder, client, 0);
    let url = url(server);
    connect(&mut client, &url, POLICIES[0], ENCRYPT, user)
        .await
        .is_some()
}

/// Lets the client in as a person would.
async fn approve(folder: &Path, server: &Server, client: &str) {
    assert!(!gets_in(folder, server, client, user(folder, "operator")).await);
    assert_eq!(trust_rejected(&folder.join("server")), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_encryption_or_a_name_there_is_no_session() {
    let folder = folder("endpoints");
    certificate(&folder, "operator");
    let server = server(&folder, &["operator"]).await;
    approve(&folder, &server, "known").await;
    let mut client = common::client(&folder, "known", 0);
    let endpoints = client
        .get_server_endpoints_from_url(url(&server))
        .await
        .unwrap();

    // Nothing but the two encrypted ones, and logins by certificate only,
    // signed by the policy of the endpoint.
    assert_eq!(endpoints.len(), 2);
    for endpoint in &endpoints {
        assert_eq!(endpoint.security_mode, ENCRYPT);
        let policies = endpoint.user_identity_tokens.as_deref().unwrap();
        let [login] = policies else {
            panic!("{policies:?}")
        };
        assert_eq!(login.token_type, UserTokenType::Certificate);
        assert!(login.security_policy_uri.is_empty(), "{login:?}");
    }

    let mut sign_only = endpoints[0].clone();
    sign_only.security_mode = MessageSecurityMode::Sign;
    let mut unsecured = endpoints[0].clone();
    unsecured.security_mode = MessageSecurityMode::None;
    unsecured.security_policy_uri = SecurityPolicy::None.to_uri().into();
    let mut anonymous = endpoints[0].clone();
    anonymous.user_identity_tokens = Some(vec![UserTokenPolicy::anonymous()]);
    let operator = || user(&folder, "operator");
    let status = ending(&mut client, sign_only, operator()).await;
    assert_eq!(status, StatusCode::BadSecurityModeRejected);
    let status = ending(&mut client, unsecured, operator()).await;
    assert_eq!(status, StatusCode::BadTcpEndpointUrlInvalid);
    let status = ending(&mut client, anonymous, IdentityToken::Anonymous).await;
    assert_eq!(status, StatusCode::BadIdentityTokenRejected);

    // Both policies work.
    for policy in POLICIES {
        let url = url(&server);
        let session = connect(&mut client, &url, policy, ENCRYPT, operator()).await;
        assert!(session.is_some(), "{policy}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_client_is_kept_for_review_and_gets_in_once_approved() {
    let folder = folder("review");
    certificate(&folder, "operator");
    let server = server(&folder, &["operator"]).await;
    let operator = || user(&folder, "operator");

    assert!(!gets_in(&folder, &server, "new", operator()).await);
    let rejected = folder.join("server/rejected");
    let kept: Vec<PathBuf> = std::fs::read_dir(&rejected)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let [kept] = kept.as_slice() else {
        panic!("{kept:?}")
    };
    // Named after what the client calls itself; the thumbprint tells which it
    // is.
    let name = kept.file_name().unwrap().to_string_lossy().into_owned();
    assert!(name.starts_with("CN_new ["), "{name}");

    // Still refused until somebody approves it, then let in without a restart.
    assert!(!gets_in(&folder, &server, "new", operator()).await);
    trust_rejected(&folder.join("server"));
    assert!(gets_in(&folder, &server, "new", operator()).await);
}

/// A certificate for `name` and its key, written to the two paths.
fn make(name: &str, key_size: u32, days: u32, certificate: &Path, key: &Path) {
    let data = X509Data {
        key_size,
        common_name: name.to_owned(),
        organization: "TieGate check".to_owned(),
        organizational_unit: String::new(),
        country: "DE".to_owned(),
        state: String::new(),
        alt_host_names: vec![format!("urn:tiegate:{name}")].into(),
        certificate_duration_days: days,
    };
    opcua::crypto::CertificateStore::create_certificate_and_key(
        opcua::crypto::ApplicationCertificateKind::RSA,
        &data,
        true,
        certificate,
        key,
    )
    .unwrap();
}

/// A certificate that runs out as it is made: it is for no days at all.
fn expired(folder: &Path, name: &str) {
    let (certificate, key) = (format!("{name}.der"), format!("{name}.pem"));
    make(name, 2048, 0, &folder.join(certificate), &folder.join(key));
}

/// The certificate of one user with the key of another.
fn borrowed(folder: &Path, certificate: &str, key: &str) -> IdentityToken {
    let certificate = folder.join(format!("{certificate}.der"));
    IdentityToken::new_x509_path(certificate, folder.join(format!("{key}.pem"))).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_user_certificate_without_its_key_is_refused() {
    let folder = folder("borrowed");
    certificate(&folder, "operator");
    certificate(&folder, "stranger");
    let server = server(&folder, &["operator"]).await;
    approve(&folder, &server, "known").await;
    for policy in POLICIES {
        // A certificate is no secret: whoever shows it has to hold its key.
        for (key, expected) in [("operator", true), ("stranger", false)] {
            let mut client = common::client(&folder, "known", 0);
            let user = borrowed(&folder, "operator", key);
            let url = url(&server);
            let session = connect(&mut client, &url, policy, ENCRYPT, user).await;
            assert_eq!(session.is_some(), expected, "{policy} {key}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_with_an_expired_certificate_is_refused_even_if_trusted() {
    let folder = folder("outdated");
    certificate(&folder, "operator");
    // Where the client looks for its own.
    let own = folder.join("old");
    std::fs::create_dir_all(own.join("own")).unwrap();
    std::fs::create_dir_all(own.join("private")).unwrap();
    let (certificate, key) = (own.join("own/cert.der"), own.join("private/private.pem"));
    make("old", 2048, 0, &certificate, &key);
    let server = server(&folder, &["operator"]).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let operator = || user(&folder, "operator");
    // Refused as unknown first, and kept; then approved as any other.
    assert!(!gets_in(&folder, &server, "old", operator()).await);
    assert_eq!(trust_rejected(&folder.join("server")), 1);
    assert!(!gets_in(&folder, &server, "old", operator()).await);
    // Not as unknown: nothing new is waiting for approval.
    assert_eq!(trust_rejected(&folder.join("server")), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_user_with_a_short_key_keeps_the_server_from_starting() {
    let folder = folder("short");
    let (certificate, key) = (folder.join("weak.der"), folder.join("weak.pem"));
    make("weak", 1024, 1, &certificate, &key);
    let settings = Settings {
        listen: "127.0.0.1:0".parse().unwrap(),
        host: "127.0.0.1".to_owned(),
        pki: folder.join("server"),
        users: vec![certificate],
    };
    let refused = Server::start(settings, &[]).await;
    assert!(
        matches!(refused, Err(Error::UserKey(_))),
        "{:?}",
        refused.err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn only_configured_users_with_a_valid_certificate_log_in() {
    let folder = folder("users");
    certificate(&folder, "operator");
    certificate(&folder, "stranger");
    expired(&folder, "leaver");
    let server = server(&folder, &["operator", "leaver"]).await;
    approve(&folder, &server, "known").await;
    // Times in certificates count whole seconds.
    tokio::time::sleep(Duration::from_secs(2)).await;

    for (name, expected) in [("operator", true), ("stranger", false), ("leaver", false)] {
        let got = gets_in(&folder, &server, "known", user(&folder, name)).await;
        assert_eq!(got, expected, "{name}");
    }
}
