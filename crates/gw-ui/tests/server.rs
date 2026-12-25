//! Who may do what, asked over HTTPS as a browser asks, and as one does that
//! does not keep to the page. All names are invented.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gw_core::exchange::{Exchange, Outcome, Reply};
use gw_ui::server::{self, App};
use gw_ui::settings::Settings;
use gw_ui::users::{Role, Users};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

const PASSWORD: &str = "a long enough password";
const LIMIT: Duration = Duration::from_secs(20);

struct Ui {
    address: SocketAddr,
    folder: PathBuf,
    certificate: CertificateDer<'static>,
}

struct Answer {
    status: u16,
    head: String,
    body: String,
}

impl Answer {
    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|line| {
            let (of, value) = line.split_once(':')?;
            of.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }
}

/// The UI with a viewer `vera` and an editor `emil`.
async fn ui(test: &str) -> Ui {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(folder.join("exchange")).unwrap();
    let made = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
    std::fs::write(folder.join("ui.pem"), made.cert.pem()).unwrap();
    std::fs::write(folder.join("ui.key"), made.signing_key.serialize_pem()).unwrap();
    std::fs::write(
        folder.join("gateway.toml"),
        "points = \"points.csv\"\n# <not a tag>\n",
    )
    .unwrap();
    std::fs::write(folder.join("points.csv"), "partner,domain,name,type\n").unwrap();
    std::fs::write(
        folder.join("ui.toml"),
        "config = \"gateway.toml\"\nexchange = \"exchange\"\n",
    )
    .unwrap();
    let settings = Settings::load(&folder.join("ui.toml")).unwrap();
    let mut users = Users::default();
    users.add("vera", PASSWORD, Role::Viewer).unwrap();
    users.add("emil", PASSWORD, Role::Editor).unwrap();
    users.save(&settings.users).unwrap();
    let acceptor = server::tls(&settings).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = App::new(settings).unwrap();
    tokio::spawn(server::serve(listener, acceptor, app));
    Ui {
        address,
        folder,
        certificate: made.cert.der().clone(),
    }
}

impl Ui {
    async fn send(&self, method: &str, path: &str, headers: &[String], body: &str) -> Answer {
        let mut roots = RootCertStore::empty();
        roots.add(self.certificate.clone()).unwrap();
        let tls = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let stream = TcpStream::connect(self.address).await.unwrap();
        let name = ServerName::try_from("localhost").unwrap();
        let connector = TlsConnector::from(Arc::new(tls));
        let mut stream = connector.connect(name, stream).await.unwrap();
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Content-Length: {}\r\n",
            body.len()
        );
        for header in headers {
            request.push_str(header);
            request.push_str("\r\n");
        }
        request.push_str("\r\n");
        request.push_str(body);
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        let reading = stream.read_to_end(&mut answer);
        // A connection closed without TLS saying so still gave its answer.
        let _ = timeout(LIMIT, reading).await.expect("an answer");
        let answer = String::from_utf8(answer).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").expect(&answer);
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        Answer {
            status,
            head: head.to_owned(),
            body: body.to_owned(),
        }
    }

    async fn get(&self, path: &str, cookie: Option<&str>) -> Answer {
        let headers: Vec<_> = cookie.map(|c| format!("Cookie: {c}")).into_iter().collect();
        self.send("GET", path, &headers, "").await
    }

    /// As a form of one of the pages posts.
    async fn post(&self, path: &str, cookie: Option<&str>, body: &str) -> Answer {
        let mut headers = vec!["Origin: https://localhost".to_owned()];
        headers.extend(cookie.map(|c| format!("Cookie: {c}")));
        self.send("POST", path, &headers, body).await
    }

    /// The cookie of a new session of `name`, and the token of its pages.
    async fn sign_in(&self, name: &str) -> (String, String) {
        let body = format!("name={name}&password={}", PASSWORD.replace(' ', "+"));
        let answer = self.post("/login", None, &body).await;
        assert_eq!(answer.status, 303, "{}", answer.body);
        let cookie = answer.header("set-cookie").unwrap();
        for flag in ["Secure", "HttpOnly", "SameSite=Strict", "Path=/"] {
            assert!(cookie.contains(flag), "{cookie}");
        }
        let cookie = cookie.split(';').next().unwrap().to_owned();
        let page = self.get("/", Some(&cookie)).await;
        assert_eq!(page.status, 200);
        let token = page.body.split("name=\"csrf\" value=\"").nth(1).unwrap();
        (cookie, token.split('"').next().unwrap().to_owned())
    }

    fn requests(&self) -> usize {
        let folder = std::fs::read_dir(self.folder.join("exchange")).unwrap();
        folder
            .filter(|entry| {
                let name = entry.as_ref().unwrap().file_name();
                name.to_str().unwrap().starts_with("request-")
            })
            .count()
    }
}

/// Answers what is asked through the exchange folder, as the gateway would.
fn gateway(folder: &Path) -> tokio::task::JoinHandle<usize> {
    let exchange = Exchange::new(folder.join("exchange"));
    exchange.beat().unwrap();
    tokio::spawn(async move {
        loop {
            let requests = exchange.take_requests().unwrap();
            if !requests.is_empty() {
                for (id, _) in &requests {
                    let reply = Reply {
                        outcome: Outcome::Applied,
                        problems: Vec::new(),
                        messages: vec!["partner <north> reconnects".to_owned()],
                    };
                    exchange.reply(id, &reply).unwrap();
                }
                return requests.len();
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
}

#[tokio::test]
async fn nobody_gets_in_without_signing_in() {
    let ui = ui("no-login").await;
    for path in ["/", "/anything", "/reload"] {
        let answer = ui.get(path, None).await;
        assert_eq!(answer.status, 303, "{path}");
        assert_eq!(answer.header("location"), Some("/login"), "{path}");
        assert!(!answer.body.contains("points.csv"), "{path}");
    }
    let forged = "__Host-tiegate=0000";
    assert_eq!(ui.get("/", Some(forged)).await.status, 303);
    for path in ["/reload", "/logout", "/anything"] {
        assert_eq!(ui.post(path, None, "").await.status, 401, "{path}");
    }
    let page = ui.get("/login", None).await;
    assert_eq!(page.status, 200);
    let policy = page.header("content-security-policy").unwrap();
    assert!(policy.starts_with("default-src 'self'"), "{policy}");
    assert_eq!(page.header("x-frame-options"), Some("DENY"));
    assert_eq!(ui.get("/style.css", None).await.status, 200);
}

#[tokio::test]
async fn one_address_cannot_take_all_connections() {
    let ui = ui("held").await;
    let mut held = Vec::new();
    for _ in 0..16 {
        held.push(TcpStream::connect(ui.address).await.unwrap());
    }
    // One too many is closed without a word.
    let mut more = TcpStream::connect(ui.address).await.unwrap();
    let mut answer = Vec::new();
    let _ = timeout(Duration::from_secs(5), more.read_to_end(&mut answer))
        .await
        .expect("the connection ends");
    assert!(answer.is_empty());
    drop(held);
    sleep(Duration::from_millis(200)).await;
    assert_eq!(ui.get("/login", None).await.status, 200);
}

#[tokio::test]
async fn nothing_is_said_without_tls() {
    let ui = ui("plain").await;
    let mut stream = TcpStream::connect(ui.address).await.unwrap();
    stream
        .write_all(b"GET /login HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut answer = Vec::new();
    let _ = timeout(LIMIT, stream.read_to_end(&mut answer))
        .await
        .expect("the connection ends");
    assert!(!answer.starts_with(b"HTTP"), "{answer:?}");
}

#[tokio::test]
async fn a_viewer_sees_and_is_refused_every_change() {
    let ui = ui("viewer").await;
    let gateway = gateway(&ui.folder);
    let (cookie, token) = ui.sign_in("vera").await;
    let page = ui.get("/", Some(&cookie)).await;
    assert!(page.body.contains("points.csv"));
    assert!(page.body.contains("# &lt;not a tag&gt;"), "{}", page.body);
    assert!(!page.body.contains("/reload"), "{}", page.body);
    // Sent without the page, with all that a page would send.
    for path in ["/reload", "/apply", "/anything"] {
        let answer = ui.post(path, Some(&cookie), &format!("csrf={token}")).await;
        assert_eq!(answer.status, 403, "{path}");
    }
    assert_eq!(ui.requests(), 0);
    assert!(!gateway.is_finished());
    gateway.abort();

    // A key written into the configuration by mistake is not shown.
    let mistake = "key = \"\"\"\n-----BEGIN PRIVATE KEY-----\nbm90IGEga2V5\n\"\"\"\n";
    std::fs::write(ui.folder.join("gateway.toml"), mistake).unwrap();
    let page = ui.get("/", Some(&cookie)).await;
    assert!(page.body.contains("Not shown"), "{}", page.body);
    assert!(!page.body.contains("bm90IGEga2V5"), "{}", page.body);
}

#[tokio::test]
async fn an_editor_changes_only_from_our_own_pages() {
    let ui = ui("editor").await;
    let (cookie, token) = ui.sign_in("emil").await;
    let body = format!("csrf={token}");
    // The gateway does not run.
    let answer = ui.post("/reload", Some(&cookie), &body).await;
    assert_eq!(answer.status, 503, "{}", answer.body);
    let gateway = gateway(&ui.folder);
    // Without the token, or with a wrong one.
    for wrong in ["", "csrf=0000"] {
        let answer = ui.post("/reload", Some(&cookie), wrong).await;
        assert_eq!(answer.status, 403);
    }
    // From a foreign website, and from nowhere.
    for origin in [Some("Origin: https://example.com"), None] {
        let mut headers = vec![format!("Cookie: {cookie}")];
        headers.extend(origin.map(str::to_owned));
        let answer = ui.send("POST", "/reload", &headers, &body).await;
        assert_eq!(answer.status, 403, "{origin:?}");
    }
    assert_eq!(ui.requests(), 0);
    let answer = ui.post("/reload", Some(&cookie), &body).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert!(answer.body.contains("Taken over"), "{}", answer.body);
    assert!(answer.body.contains("partner &lt;north&gt; reconnects"));
    assert_eq!(gateway.await.unwrap(), 1);

    let answer = ui.post("/logout", Some(&cookie), &body).await;
    assert_eq!(answer.status, 303);
    assert_eq!(ui.get("/", Some(&cookie)).await.status, 303);
}

#[tokio::test]
async fn a_new_password_or_role_counts_at_once() {
    let ui = ui("changed").await;
    let users = ui.folder.join("users.toml");
    let (cookie, token) = ui.sign_in("emil").await;
    let mut changed = Users::load(&users).unwrap();
    changed
        .users
        .iter_mut()
        .for_each(|user| user.role = Role::Viewer);
    changed.save(&users).unwrap();
    let answer = ui
        .post("/reload", Some(&cookie), &format!("csrf={token}"))
        .await;
    assert_eq!(answer.status, 403);
    changed
        .set_password("emil", "another long password")
        .unwrap();
    changed.save(&users).unwrap();
    assert_eq!(ui.get("/", Some(&cookie)).await.status, 303);
}

#[tokio::test]
async fn wrong_passwords_slow_down_further_attempts() {
    let ui = ui("throttle").await;
    for _ in 0..3 {
        let answer = ui.post("/login", None, "name=emil&password=wrong").await;
        assert_eq!(answer.status, 401);
    }
    let right = format!("name=emil&password={}", PASSWORD.replace(' ', "+"));
    let answer = ui.post("/login", None, &right).await;
    assert_eq!(answer.status, 429, "{}", answer.body);
    assert!(answer.header("set-cookie").is_none());
    sleep(Duration::from_millis(1500)).await;
    assert_eq!(ui.post("/login", None, &right).await.status, 303);
}
