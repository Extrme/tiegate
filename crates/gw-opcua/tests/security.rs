//! Who gets in. A client that looks for an endpoint the server does not offer
//! gives up by itself, so the refusals are provoked: the client is told what
//! to take.
#![forbid(unsafe_code)]

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use gw_opcua::{Server, Settings};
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
    // A person can tell from its name whose it is.
    let name = kept.file_name().unwrap().to_string_lossy().into_owned();
    assert!(name.starts_with("CN_new ["), "{name}");

    // Still refused until somebody approves it, then let in without a restart.
    assert!(!gets_in(&folder, &server, "new", operator()).await);
    trust_rejected(&folder.join("server"));
    assert!(gets_in(&folder, &server, "new", operator()).await);
}

/// A certificate whose last day was yesterday, or nearly: it is made for no
/// days at all.
fn expired(folder: &Path, name: &str) {
    let data = X509Data {
        key_size: 2048,
        common_name: name.to_owned(),
        organization: "TieGate check".to_owned(),
        organizational_unit: String::new(),
        country: "DE".to_owned(),
        state: String::new(),
        alt_host_names: vec![format!("urn:tiegate:{name}")].into(),
        certificate_duration_days: 0,
    };
    opcua::crypto::CertificateStore::create_certificate_and_key(
        opcua::crypto::ApplicationCertificateKind::RSA,
        &data,
        true,
        &folder.join(format!("{name}.der")),
        &folder.join(format!("{name}.pem")),
    )
    .unwrap();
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
