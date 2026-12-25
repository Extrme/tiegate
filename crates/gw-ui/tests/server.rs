//! Who may do what, asked over HTTPS as a browser asks, and as one does that
//! does not keep to the page. All names are invented.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gw_core::exchange::{Exchange, Files, Outcome, Reply, Request};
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
        "config = \"gateway.toml\"\nexchange = \"exchange\"\nstate = \"state\"\n",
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

/// A gateway as far as the exchange folder shows one. It is there until it is
/// dropped.
struct Gateway {
    exchange: Exchange,
    asked: Arc<Mutex<Vec<Request>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Gateway {
    /// What it has been asked to take over.
    fn reloads(&self) -> Vec<Option<Files>> {
        let asked = self.asked.lock().unwrap();
        let reload = |request: &Request| match request {
            Request::Reload { expected } => Some(expected.clone()),
            _ => None,
        };
        asked.iter().filter_map(reload).collect()
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.task.abort();
        self.exchange.leave();
    }
}

/// Finds nothing wrong in a check and answers all else with `outcome`.
fn gateway(folder: &Path, outcome: Outcome) -> Gateway {
    gateway_doing(folder, outcome, |_, _| {})
}

/// Like [`gateway`], and does `meanwhile` before it answers.
fn gateway_doing(
    folder: &Path,
    outcome: Outcome,
    meanwhile: impl Fn(&Request, &Exchange) + Send + 'static,
) -> Gateway {
    let exchange = Exchange::new(folder.join("exchange"));
    exchange.beat().unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let (of, noted) = (exchange.clone(), Arc::clone(&asked));
    let task = tokio::spawn(async move {
        loop {
            of.beat().unwrap();
            for (id, request) in of.take_requests().unwrap() {
                let request = request.unwrap();
                let outcome = match request {
                    Request::Check { .. } => Outcome::Passed,
                    _ => outcome,
                };
                meanwhile(&request, &of);
                noted.lock().unwrap().push(request);
                let reply = Reply {
                    outcome,
                    problems: Vec::new(),
                    messages: vec!["partner <north> reconnects".to_owned()],
                };
                of.reply(&id, &reply).unwrap();
            }
            sleep(Duration::from_millis(50)).await;
        }
    });
    Gateway {
        exchange,
        asked,
        task,
    }
}

#[tokio::test]
async fn nobody_gets_in_without_signing_in() {
    let ui = ui("no-login").await;
    for path in ["/", "/anything", "/apply", "/versions"] {
        let answer = ui.get(path, None).await;
        assert_eq!(answer.status, 303, "{path}");
        assert_eq!(answer.header("location"), Some("/login"), "{path}");
        assert!(!answer.body.contains("points.csv"), "{path}");
    }
    let forged = "__Host-tiegate=0000";
    assert_eq!(ui.get("/", Some(forged)).await.status, 303);
    for path in ["/apply", "/logout", "/anything"] {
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
    let gateway = gateway(&ui.folder, Outcome::Applied);
    let (cookie, token) = ui.sign_in("vera").await;
    let page = ui.get("/", Some(&cookie)).await;
    assert!(page.body.contains("points.csv"));
    assert!(page.body.contains("# &lt;not a tag&gt;"), "{}", page.body);
    assert!(!page.body.contains("/apply"), "{}", page.body);
    assert_eq!(ui.get("/apply", Some(&cookie)).await.status, 404);
    // Sent without the page, with all that a page would send.
    for path in [
        "/apply",
        "/versions/1/restore",
        "/draft/discard",
        "/partners",
        "/partners/0",
        "/partners/0/remove",
        "/outputs/mqtt",
        "/points/bulk",
        "/points/add",
        "/points/0/remove",
        "/points/import/apply",
        "/points/names",
        "/clients/approve",
        "/anything",
    ] {
        let answer = ui.post(path, Some(&cookie), &format!("csrf={token}")).await;
        assert_eq!(answer.status, 403, "{path}");
    }
    assert_eq!(ui.requests(), 0);
    assert!(gateway.asked.lock().unwrap().is_empty());
    drop(gateway);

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
    let body = format!("csrf={token}&name=north");
    // Without the token, or with a wrong one.
    for wrong in ["name=north", "csrf=0000&name=north"] {
        let answer = ui.post("/partners", Some(&cookie), wrong).await;
        assert_eq!(answer.status, 403);
    }
    // From a foreign website, and from nowhere.
    for origin in [Some("Origin: https://example.com"), None] {
        let mut headers = vec![format!("Cookie: {cookie}")];
        headers.extend(origin.map(str::to_owned));
        let answer = ui.send("POST", "/partners", &headers, &body).await;
        assert_eq!(answer.status, 403, "{origin:?}");
    }
    let page = ui.get("/", Some(&cookie)).await;
    assert!(!page.body.contains("not applied"), "{}", page.body);
    let answer = ui.post("/partners", Some(&cookie), &body).await;
    assert_eq!(answer.status, 303, "{}", answer.body);

    let body = format!("csrf={token}");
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
        .post("/apply", Some(&cookie), &format!("csrf={token}"))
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

/// What the form that saves to `action` on `page` would send if nothing were
/// touched.
fn form_of(page: &str, action: &str) -> Vec<(String, String)> {
    let plain = |text: &str| {
        text.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&amp;", "&")
    };
    let start = page.split(&format!("action=\"{action}\"")).nth(1);
    let form = start.expect(action).split("</form>").next().unwrap();
    let attribute = |tag: &str, name: &str| {
        let after = tag.split(&format!("{name}=\"")).nth(1)?;
        Some(plain(after.split('"').next()?))
    };
    let mut fields = Vec::new();
    for tag in form.split("<input ").skip(1) {
        let tag = tag.split('>').next().unwrap();
        fields.extend(attribute(tag, "name").zip(attribute(tag, "value")));
    }
    for select in form.split("<select ").skip(1) {
        let select = select.split("</select>").next().unwrap();
        let chosen = select.split("<option ").find(|o| o.contains(" selected>"));
        let chosen = chosen.or_else(|| select.split("<option ").nth(1)).unwrap();
        fields.extend(attribute(select, "name").zip(attribute(chosen, "value")));
    }
    for area in form.split("<textarea ").skip(1) {
        let (tag, rest) = area.split_once(">\n").unwrap();
        let value = plain(rest.split("</textarea>").next().unwrap());
        // As a browser sends the ends of lines.
        let value = value.replace('\n', "\r\n");
        fields.extend(attribute(tag, "name").map(|name| (name, value)));
    }
    fields
}

fn encoded(fields: &[(String, String)]) -> String {
    let encode =
        |text: &str| -> String { text.bytes().map(|byte| format!("%{byte:02x}")).collect() };
    let pairs = fields
        .iter()
        .map(|(name, value)| format!("{}={}", encode(name), encode(value)));
    pairs.collect::<Vec<_>>().join("&")
}

impl Ui {
    /// Opens the page at `page`, fills in the form that saves to `action` and
    /// sends it.
    async fn save(&self, cookie: &str, page: &str, action: &str, typed: &[(&str, &str)]) -> Answer {
        let shown = self.get(page, Some(cookie)).await;
        assert_eq!(shown.status, 200, "{page}: {}", shown.body);
        let mut fields = form_of(&shown.body, action);
        for (name, value) in typed {
            let field = fields.iter_mut().find(|(field, _)| field == name);
            field.expect(name).1 = (*value).to_owned();
        }
        self.post(action, Some(cookie), &encoded(&fields)).await
    }

    /// Presses the button of the page that checks and applies.
    async fn apply(&self, cookie: &str) -> Answer {
        self.save(cookie, "/apply", "/apply", &[]).await
    }

    fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.folder.join(name)).unwrap()
    }
}

/// The files a partner and the outputs name.
fn certificates(folder: &Path) {
    let made = rcgen::generate_simple_self_signed(["partner.example".to_owned()]).unwrap();
    std::fs::write(folder.join("cert.pem"), made.cert.pem()).unwrap();
    std::fs::write(folder.join("cert.der"), made.cert.der()).unwrap();
    std::fs::write(folder.join("key.pem"), made.signing_key.serialize_pem()).unwrap();
}

#[tokio::test]
async fn a_partner_and_both_outputs_are_set_up_from_nothing() {
    let ui = ui("set-up").await;
    certificates(&ui.folder);
    std::fs::remove_file(ui.folder.join("gateway.toml")).unwrap();
    std::fs::write(
        ui.folder.join("points.csv"),
        "partner,domain,name,type\nnorth,NORTH,voltage,real\n",
    )
    .unwrap();
    let (cookie, token) = ui.sign_in("emil").await;
    assert!(
        ui.get("/", Some(&cookie))
            .await
            .body
            .contains("no configuration yet")
    );

    let body = format!("csrf={token}&name=north");
    let added = ui.post("/partners", Some(&cookie), &body).await;
    assert_eq!(added.status, 303, "{}", added.body);
    assert_eq!(added.header("location"), Some("/partners/0"));
    let page = ui.get("/partners/0", Some(&cookie)).await;
    assert!(
        page.body.contains("class=\"warning\">Without TLS"),
        "{}",
        page.body
    );
    let typed = [
        ("f.tase2_version", "2000-08"),
        ("f.bilateral_table_id", "TABLE_1"),
        ("f.domain", "NORTH"),
        ("f.connect", "192.0.2.10:3782"),
        ("f.tls.certificate", "cert.pem"),
        ("f.tls.key", "key.pem"),
        ("f.tls.ca", "cert.pem"),
    ];
    let saved = ui.save(&cookie, "/partners/0", "/partners/0", &typed).await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    let page = ui.get("/partners/0", Some(&cookie)).await;
    assert!(
        !page.body.contains("class=\"warning\">Without TLS"),
        "{}",
        page.body
    );

    let typed = [
        ("opcua.present", "yes"),
        ("opcua.f.host", "gateway.example"),
        ("opcua.f.users", "cert.der"),
    ];
    let saved = ui.save(&cookie, "/outputs", "/outputs/opcua", &typed).await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    let typed = [
        ("mqtt.present", "yes"),
        ("mqtt.f.host", "broker.example"),
        ("mqtt.f.ca", "cert.pem"),
        ("mqtt.f.certificate", "cert.pem"),
        ("mqtt.f.key", "key.pem"),
    ];
    let saved = ui.save(&cookie, "/outputs", "/outputs/mqtt", &typed).await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    // Nothing is written until it is asked for.
    assert!(!ui.folder.join("gateway.toml").exists());
    // The gateway does not run: the files are written, and that is said.
    let saved = ui.apply(&cookie).await;
    assert_eq!(saved.status, 200, "{}", saved.body);
    assert!(saved.body.contains("Saved, not applied"), "{}", saved.body);

    let config = gw_core::config::load(&ui.folder.join("gateway.toml")).unwrap();
    assert_eq!(config.partners.len(), 1);
    // The list that was there before there was a configuration stays.
    assert_eq!(config.points.len(), 1);
    assert!(config.opcua.is_some() && config.mqtt.is_some());
    // What has a default stayed out.
    let file = ui.file("gateway.toml");
    for key in ["port", "limits", "reports", "selector", "buffer", "pki"] {
        assert!(!file.contains(key), "{key}: {file}");
    }
}

#[tokio::test]
async fn saving_without_a_change_changes_nothing() {
    let ui = ui("unchanged").await;
    let example = include_str!("../../../config/gateway.example.toml");
    let outputs = "\n[opcua]   # ours\nhost = 'gateway.example'\nusers = [\n  \"a.der\", # anna\n  \
                   \"b.der\",\n]\n\n[mqtt]\nhost=\"broker.example\"\nport = 8883\n";
    let file = format!("{example}{outputs}");
    std::fs::write(ui.folder.join("gateway.toml"), &file).unwrap();
    let (cookie, _) = ui.sign_in("emil").await;
    for (page, action) in [
        ("/partners/0", "/partners/0"),
        ("/outputs", "/outputs/opcua"),
        ("/outputs", "/outputs/mqtt"),
    ] {
        let saved = ui.save(&cookie, page, action, &[]).await;
        assert_eq!(saved.status, 303, "{action}: {}", saved.body);
    }
    let page = ui.get("/", Some(&cookie)).await;
    assert!(!page.body.contains("not applied"), "{}", page.body);
    let _gateway = gateway(&ui.folder, Outcome::Applied);
    let page = ui.get("/apply", Some(&cookie)).await;
    assert!(page.body.contains("Nothing differs"), "{}", page.body);
    assert!(!page.body.contains("action=\"/apply\""), "{}", page.body);
    assert_eq!(ui.file("gateway.toml"), file);

    // A change, and it alone.
    let typed = [("f.domain", "OTHER")];
    let saved = ui.save(&cookie, "/partners/0", "/partners/0", &typed).await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    let applied = ui.apply(&cookie).await;
    assert_eq!(applied.status, 200, "{}", applied.body);
    let changed = file.replace("domain = \"PARTNER_1\"", "domain = \"OTHER\"");
    assert_eq!(ui.file("gateway.toml"), changed);
}

#[tokio::test]
async fn a_form_of_an_older_text_is_not_saved() {
    let ui = ui("outdated").await;
    let file = "points = \"points.csv\"\n[[partner]]\nname = \"north\"\n";
    std::fs::write(ui.folder.join("gateway.toml"), file).unwrap();
    let (cookie, _) = ui.sign_in("emil").await;
    let page = ui.get("/partners/0", Some(&cookie)).await;
    let fields = encoded(&form_of(&page.body, "/partners/0"));
    std::fs::write(ui.folder.join("gateway.toml"), format!("# new\n{file}")).unwrap();
    let saved = ui.post("/partners/0", Some(&cookie), &fields).await;
    assert_eq!(saved.status, 409, "{}", saved.body);
}

#[tokio::test]
async fn a_refused_client_is_trusted_through_the_gateway() {
    let ui = ui("clients").await;
    let exchange = Exchange::new(ui.folder.join("exchange"));
    let gateway = gateway(&ui.folder, Outcome::Applied);
    exchange
        .set_rejected(&gw_core::exchange::RejectedList {
            full: true,
            certificates: vec![gw_core::exchange::Rejected {
                file: "scada [00ff].der".to_owned(),
                subject: "CN=<scada>".to_owned(),
                thumbprint: "00ff".to_owned(),
            }],
        })
        .unwrap();
    let (cookie, _) = ui.sign_in("emil").await;
    let page = ui.get("/clients", Some(&cookie)).await;
    assert!(page.body.contains("CN=&lt;scada&gt;"), "{}", page.body);
    assert!(page.body.contains("keeps no more"), "{}", page.body);
    let trusted = ui.save(&cookie, "/clients", "/clients/approve", &[]).await;
    assert_eq!(trusted.status, 303, "{}", trusted.body);
    let asked = gateway.asked.lock().unwrap();
    assert!(matches!(&asked[..], [Request::Approve { thumbprint, .. }] if thumbprint == "00ff"));
}

/// A configuration with the partner `north` and the list `points`.
fn with_points(ui: &Ui, points: &str) {
    let config = "points = \"points.csv\"\n\
                  [[partner]]\nname = \"north\"\ntase2_version = \"2000-08\"\n\
                  bilateral_table_id = \"TABLE_1\"\ndomain = \"D\"\n\
                  connect = \"192.0.2.10:102\"\ninsecure_without_tls = true\n";
    std::fs::write(ui.folder.join("gateway.toml"), config).unwrap();
    std::fs::write(ui.folder.join("points.csv"), points).unwrap();
}

/// The hidden fields of the form that saves to `action`, and the token.
fn hidden_of(page: &str, action: &str, names: &[&str]) -> Vec<(String, String)> {
    let mut fields = form_of(page, action);
    fields.retain(|(name, _)| names.contains(&name.as_str()));
    fields
}

#[tokio::test]
async fn five_thousand_points_are_searched_and_changed_at_once() {
    let ui = ui("many").await;
    let mut points = "partner,domain,name,type\n".to_owned();
    for number in 0..5000 {
        points.push_str(&format!("north,D,point_{number:04},real\n"));
    }
    with_points(&ui, &points);
    let (cookie, _) = ui.sign_in("emil").await;
    let within_a_second = |began: std::time::Instant, what: &str| {
        let taken = began.elapsed();
        assert!(taken < Duration::from_secs(1), "{what}: {taken:?}");
    };

    let began = std::time::Instant::now();
    let found = ui.get("/points?search=point_12", Some(&cookie)).await;
    within_a_second(began, "search");
    assert!(found.body.contains("100 of 5000 points"), "search");
    let page = ui.get("/points", Some(&cookie)).await;
    assert!(page.body.contains("point_0999") && !page.body.contains("point_1000"));

    // The first 1,000 ticked, as with the box above them.
    let mut fields = hidden_of(&page.body, "/points/bulk", &["csrf", "version"]);
    fields.push(("action".into(), "mqtt-off".into()));
    fields.push(("apply".into(), "selected".into()));
    fields.extend((0..1000).map(|row| (format!("p.{row}"), "on".into())));
    let began = std::time::Instant::now();
    let asked = ui
        .post("/points/bulk", Some(&cookie), &encoded(&fields))
        .await;
    within_a_second(began, "the question");
    assert_eq!(asked.status, 200);
    assert!(
        asked
            .body
            .contains("1000 topic(s) will stop, or carry another point")
    );
    assert!(
        !ui.get("/", Some(&cookie))
            .await
            .body
            .contains("not applied")
    );

    let confirmed = form_of(&asked.body, "/points/bulk");
    let began = std::time::Instant::now();
    let done = ui
        .post("/points/bulk", Some(&cookie), &encoded(&confirmed))
        .await;
    within_a_second(began, "the change");
    assert_eq!(done.status, 303, "{}", done.body);
    let saved = ui.apply(&cookie).await;
    assert_eq!(saved.status, 200, "{}", saved.body);
    let config = gw_core::config::load(&ui.folder.join("gateway.toml")).unwrap();
    assert_eq!(config.points.len(), 5000);
    let off = config.points.iter().filter(|point| !point.mapping.mqtt);
    assert_eq!(off.count(), 1000);
}

#[tokio::test]
async fn points_are_added_from_a_file_and_from_names() {
    let ui = ui("add-points").await;
    with_points(&ui, "partner,domain,name,type\nnorth,D,voltage,real\n");
    let exchange = Exchange::new(ui.folder.join("exchange"));
    let name = |name: &str| ("D".to_owned(), name.to_owned());
    exchange
        .set_names(&[gw_core::exchange::PartnerNames {
            partner: "north".to_owned(),
            offered: vec![name("current"), name("power"), name("voltage_new")],
            missing: vec![name("voltage")],
        }])
        .unwrap();
    let (cookie, _) = ui.sign_in("emil").await;
    let page = ui.get("/points", Some(&cookie)).await;
    assert!(
        page.body.contains("the partner does not have it"),
        "{}",
        page.body
    );

    // From the names: what is ticked, and only what the partner lists.
    let page = ui.get("/points/names?partner=north", Some(&cookie)).await;
    assert!(page.body.contains("3 name(s)"), "{}", page.body);
    // The form that saves comes after the one that chooses the partner.
    let saving = page
        .body
        .split("method=\"post\" action=\"/points/names\"")
        .nth(1);
    let saving = format!("action=\"saving\"{}", saving.unwrap());
    let mut fields = hidden_of(&saving, "saving", &["csrf", "version", "partner"]);
    for (key, value) in [
        ("kind", "state"),
        ("apply", "ticked"),
        ("add.0", "D current"),
        ("add.9", "D made_up"),
    ] {
        fields.push((key.into(), value.into()));
    }
    let added = ui
        .post("/points/names", Some(&cookie), &encoded(&fields))
        .await;
    assert_eq!(added.status, 303, "{}", added.body);

    // From a file: one that is there and differs, and one that is new.
    let page = ui.get("/points/import", Some(&cookie)).await;
    let csv = "partner,domain,name,type\r\nnorth,D,voltage,discrete\r\nnorth,D,energy,real\r\n";
    let mut fields = hidden_of(&page.body, "/points/import", &["csrf", "version"]);
    fields.push(("csv".into(), csv.into()));
    let shown = ui
        .post("/points/import", Some(&cookie), &encoded(&fields))
        .await;
    assert_eq!(shown.status, 200, "{}", shown.body);
    assert!(
        shown
            .body
            .contains("1 point(s) are new, 0 are there as they are, 1 differ")
    );
    assert!(shown.body.contains("type: discrete"), "{}", shown.body);
    // Nothing ticked: what differs is left as it is.
    let fields = form_of(&shown.body, "/points/import/apply");
    let done = ui
        .post("/points/import/apply", Some(&cookie), &encoded(&fields))
        .await;
    assert_eq!(done.status, 303, "{}", done.body);

    let saved = ui.apply(&cookie).await;
    assert_eq!(saved.status, 200, "{}", saved.body);
    assert_eq!(
        ui.file("points.csv"),
        "partner,domain,name,type\nnorth,D,voltage,real\nnorth,D,current,state\n\
         north,D,energy,real\n"
    );
}

#[tokio::test]
async fn a_changed_topic_is_asked_about() {
    let ui = ui("topic").await;
    with_points(&ui, "partner,domain,name,type\nnorth,D,voltage,real\n");
    let (cookie, _) = ui.sign_in("emil").await;
    let typed = [("mqtt_topic", "site/voltage")];
    let asked = ui.save(&cookie, "/points/0", "/points/0", &typed).await;
    assert_eq!(asked.status, 200, "{}", asked.body);
    assert!(
        asked.body.contains("tase2/v1/north/D/voltage"),
        "{}",
        asked.body
    );
    let fields = form_of(&asked.body, "/points/0");
    let done = ui.post("/points/0", Some(&cookie), &encoded(&fields)).await;
    assert_eq!(done.status, 303, "{}", done.body);
    let page = ui.get("/points", Some(&cookie)).await;
    assert!(page.body.contains("site/voltage"), "{}", page.body);
    // A form made before this change is not taken.
    let again = ui.post("/points/0", Some(&cookie), &encoded(&fields)).await;
    assert_eq!(again.status, 409, "{}", again.body);
}

#[tokio::test]
async fn nothing_the_gateway_would_refuse_gets_into_the_list() {
    let ui = ui("refused-points").await;
    with_points(&ui, "partner,domain,name,type\nnorth,D,voltage,real\n");
    let (cookie, _) = ui.sign_in("emil").await;
    let page = ui.get("/points/import", Some(&cookie)).await;
    let csv = "partner,domain,name,type,mqtt_topic\r\nnobody,D,x,real,\r\n\
               north,D,y,float,\r\nnorth,D,z,real,a/#\r\nnorth,D,z,state,\r\n";
    let mut fields = hidden_of(&page.body, "/points/import", &["csrf", "version"]);
    fields.push(("csv".into(), csv.into()));
    let shown = ui
        .post("/points/import", Some(&cookie), &encoded(&fields))
        .await;
    for said in ["nobody D x:", "north D y:", "north D z:", "1 row(s) repeat"] {
        assert!(shown.body.contains(said), "{said}: {}", shown.body);
    }
    let apply = form_of(&shown.body, "/points/import/apply");
    let refused = ui
        .post("/points/import/apply", Some(&cookie), &encoded(&apply))
        .await;
    assert_eq!(refused.status, 422, "{}", refused.body);
    assert!(refused.body.contains("Nothing was changed"));
    let typed = [("mqtt_topic", "a//b")];
    let refused = ui.save(&cookie, "/points/0", "/points/0", &typed).await;
    assert_eq!(refused.status, 422, "{}", refused.body);
    assert!(
        !ui.get("/", Some(&cookie))
            .await
            .body
            .contains("not applied")
    );

    fields.pop();
    fields.push(("csv".into(), "partner,domain,name,type\n\u{fffd}".into()));
    let refused = ui
        .post("/points/import", Some(&cookie), &encoded(&fields))
        .await;
    assert!(refused.body.contains("not UTF-8"), "{}", refused.body);
}

#[tokio::test]
async fn what_a_partner_lists_is_held_against_what_the_gateway_takes() {
    let ui = ui("odd-names").await;
    with_points(&ui, "partner,domain,name,type\nnorth,D,voltage,real\n");
    let exchange = Exchange::new(ui.folder.join("exchange"));
    let listed = |offered: &[&str]| {
        let offered = offered.iter().map(|n| ("D".to_owned(), (*n).to_owned()));
        let names = gw_core::exchange::PartnerNames {
            partner: "north".to_owned(),
            offered: offered.collect(),
            missing: Vec::new(),
        };
        exchange.set_names(&[names]).unwrap();
    };
    listed(&["current", "Grün", " pad", "a b"]);
    let (cookie, token) = ui.sign_in("emil").await;
    // The point of the list is none the partner lists, though it was not
    // found missing when the gateway last connected.
    let page = ui.get("/points", Some(&cookie)).await;
    assert!(page.body.contains("the partner does not have it"));

    let page = ui.get("/points/names?partner=north", Some(&cookie)).await;
    assert!(page.body.contains("1 name(s)") && page.body.contains("3 more cannot"));

    // "All that match" means those of the page, or nothing.
    let lacking = ui.get("/points?lacking=yes", Some(&cookie)).await;
    let mut remove = hidden_of(
        &lacking.body,
        "/points/bulk",
        &["csrf", "version", "lacking", "matched"],
    );
    remove.push(("action".into(), "remove".into()));
    remove.push(("apply".into(), "matching".into()));
    let saving = page
        .body
        .split("method=\"post\" action=\"/points/names\"")
        .nth(1);
    let saving = format!("action=\"saving\"{}", saving.unwrap());
    let mut add = hidden_of(
        &saving,
        "saving",
        &["csrf", "version", "partner", "offered"],
    );
    add.push(("kind".into(), "real".into()));
    add.push(("apply".into(), "all".into()));
    listed(&["voltage", "power"]);
    for (path, fields) in [("/points/bulk", remove), ("/points/names", add)] {
        let answer = ui.post(path, Some(&cookie), &encoded(&fields)).await;
        assert_eq!(answer.status, 409, "{path}: {}", answer.body);
    }

    // A viewer has nothing long to send.
    let (viewer, _) = ui.sign_in("vera").await;
    let long = format!("csrf={token}&x={}", "a".repeat(32 * 1024));
    let answer = ui.post("/points/bulk", Some(&viewer), &long).await;
    assert_eq!(answer.status, 413);
}

/// A partner and one point, written as somebody would by hand.
const CONFIG: &str = "# ours\r\npoints = \"points.csv\"\r\n\r\n[[partner]]\r\n\
                      name = \"north\"\r\ntase2_version = \"2000-08\"\r\n\
                      bilateral_table_id = \"TABLE_1\"   # theirs\r\ndomain = \"D\"\r\n\
                      connect = \"192.0.2.10:102\"\r\ninsecure_without_tls = true";
const POINTS: &str = "partner,domain,name,type\nnorth,D,voltage,real\n";

fn both(ui: &Ui) -> (String, String) {
    (ui.file("gateway.toml"), ui.file("points.csv"))
}

fn kept(ui: &Ui) -> usize {
    std::fs::read_dir(ui.folder.join("state/versions")).map_or(0, |folder| folder.count())
}

/// A change of the partner's domain, not yet applied.
async fn change_domain(ui: &Ui, cookie: &str, domain: &str) {
    let typed = [("f.domain", domain)];
    let saved = ui.save(cookie, "/partners/0", "/partners/0", &typed).await;
    assert_eq!(saved.status, 303, "{}", saved.body);
}

async fn with_config(test: &str) -> Ui {
    let ui = ui(test).await;
    std::fs::write(ui.folder.join("gateway.toml"), CONFIG).unwrap();
    std::fs::write(ui.folder.join("points.csv"), POINTS).unwrap();
    ui
}

#[tokio::test]
async fn a_change_reaches_the_running_gateway() {
    let ui = with_config("applied").await;
    let gateway = gateway(&ui.folder, Outcome::Applied);
    let (cookie, _) = ui.sign_in("emil").await;
    change_domain(&ui, &cookie, "OTHER").await;
    let page = ui.get("/apply", Some(&cookie)).await;
    assert!(page.body.contains("class=\"gone\""), "{}", page.body);
    assert!(page.body.contains("partner &lt;north&gt; reconnects"));
    assert_eq!(both(&ui).0, CONFIG, "a check writes nothing");
    assert!(gateway.reloads().is_empty());

    let applied = ui.apply(&cookie).await;
    assert_eq!(applied.status, 200, "{}", applied.body);
    assert!(applied.body.contains("has taken"), "{}", applied.body);
    // The editor ends the last line, which whoever wrote the file has not.
    let changed = CONFIG.replace("domain = \"D\"", "domain = \"OTHER\"") + "\r\n";
    assert_eq!(both(&ui), (changed.clone(), POINTS.to_owned()));
    let expected = Files {
        config: changed,
        points: POINTS.to_owned(),
    };
    assert_eq!(gateway.reloads(), [Some(expected)]);
    assert_eq!(kept(&ui), 1);
    let page = ui.get("/", Some(&cookie)).await;
    assert!(!page.body.contains("not applied"), "{}", page.body);
}

#[tokio::test]
async fn what_the_gateway_does_not_take_is_put_back() {
    let ui = with_config("put-back").await;
    let gateway = gateway(&ui.folder, Outcome::Failed);
    let (cookie, _) = ui.sign_in("emil").await;
    change_domain(&ui, &cookie, "OTHER").await;
    let refused = ui.apply(&cookie).await;
    assert_eq!(refused.status, 409, "{}", refused.body);
    assert!(refused.body.contains("old files are back"));
    assert_eq!(gateway.reloads().len(), 1);
    assert_eq!(both(&ui), (CONFIG.to_owned(), POINTS.to_owned()));
    assert_eq!(kept(&ui), 0);
    // The change is still there to be mended.
    let page = ui.get("/partners/0", Some(&cookie)).await;
    assert!(page.body.contains("value=\"OTHER\""), "{}", page.body);
}

#[tokio::test]
async fn a_faulty_configuration_changes_nothing() {
    let ui = with_config("faulty").await;
    certificates(&ui.folder);
    let (cookie, _) = ui.sign_in("emil").await;
    // Two faults, told at once, each with the way to its field.
    let typed = [("f.domain", ""), ("f.connect", "nowhere")];
    let saved = ui.save(&cookie, "/partners/0", "/partners/0", &typed).await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    let page = ui.get("/apply", Some(&cookie)).await;
    assert!(page.body.contains("cannot be applied"), "{}", page.body);
    assert!(page.body.contains("/partners/0#f.connect"), "{}", page.body);
    assert!(page.body.contains("/partners/0#f.domain"), "{}", page.body);
    assert!(!page.body.contains("action=\"/apply\""), "{}", page.body);
    assert_eq!(both(&ui), (CONFIG.to_owned(), POINTS.to_owned()));

    // A file that goes between the page and the button.
    let typed = [
        ("f.domain", "D"),
        ("f.connect", "192.0.2.10:102"),
        ("f.insecure_without_tls", ""),
        ("f.tls.certificate", "cert.pem"),
        ("f.tls.key", "key.pem"),
        ("f.tls.ca", "cert.pem"),
    ];
    let saved = ui.save(&cookie, "/partners/0", "/partners/0", &typed).await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    let page = ui.get("/apply", Some(&cookie)).await;
    let fields = encoded(&form_of(&page.body, "/apply"));
    std::fs::remove_file(ui.folder.join("cert.pem")).unwrap();
    let refused = ui.post("/apply", Some(&cookie), &fields).await;
    assert_eq!(refused.status, 422, "{}", refused.body);
    assert_eq!(both(&ui), (CONFIG.to_owned(), POINTS.to_owned()));
    assert_eq!(kept(&ui), 0);
}

#[tokio::test]
async fn files_changed_by_somebody_else_are_not_written_over() {
    let ui = with_config("by-hand").await;
    let (cookie, _) = ui.sign_in("emil").await;
    change_domain(&ui, &cookie, "OTHER").await;
    let page = ui.get("/apply", Some(&cookie)).await;
    let fields = encoded(&form_of(&page.body, "/apply"));
    let by_hand = CONFIG.replace("TABLE_1", "TABLE_9");
    std::fs::write(ui.folder.join("gateway.toml"), &by_hand).unwrap();

    let refused = ui.post("/apply", Some(&cookie), &fields).await;
    assert_eq!(refused.status, 409, "{}", refused.body);
    let page = ui.get("/apply", Some(&cookie)).await;
    assert_eq!(page.status, 409, "{}", page.body);
    assert!(page.body.contains("TABLE_9"), "{}", page.body);
    assert_eq!(ui.file("gateway.toml"), by_hand);
    assert_eq!(kept(&ui), 0);
}

#[tokio::test]
async fn rolling_back_restores_both_files_exactly() {
    let ui = with_config("rollback").await;
    let (cookie, token) = ui.sign_in("emil").await;
    let page = ui.get("/versions", Some(&cookie)).await;
    assert!(page.body.contains("no earlier version"), "{}", page.body);

    change_domain(&ui, &cookie, "OTHER").await;
    let row = "partner,domain,name,type\nnorth,D,current,real\n";
    let shown = ui.get("/points/import", Some(&cookie)).await;
    let mut fields = hidden_of(&shown.body, "/points/import", &["csrf", "version"]);
    fields.push(("csv".into(), row.into()));
    let shown = ui
        .post("/points/import", Some(&cookie), &encoded(&fields))
        .await;
    let fields = encoded(&form_of(&shown.body, "/points/import/apply"));
    let done = ui
        .post("/points/import/apply", Some(&cookie), &fields)
        .await;
    assert_eq!(done.status, 303, "{}", done.body);
    assert_eq!(ui.apply(&cookie).await.status, 200);
    let changed = both(&ui);
    assert!(changed.0 != CONFIG && changed.1 != POINTS, "{changed:?}");

    let page = ui.get("/versions", Some(&cookie)).await;
    assert!(page.body.contains(">emil<"), "{}", page.body);
    let id = page.body.split("href=\"/versions/").nth(1).unwrap();
    let id = id.split('"').next().unwrap().to_owned();
    let page = ui.get(&format!("/versions/{id}"), Some(&cookie)).await;
    assert!(page.body.contains("Roll back"), "{}", page.body);
    let restored = ui
        .post(
            &format!("/versions/{id}/restore"),
            Some(&cookie),
            &format!("csrf={token}"),
        )
        .await;
    assert_eq!(restored.status, 303, "{}", restored.body);
    assert_eq!(
        both(&ui),
        changed,
        "nothing is written before it is checked"
    );
    let page = ui.get("/apply", Some(&cookie)).await;
    assert!(page.body.contains("This rolls back"), "{}", page.body);
    assert_eq!(ui.apply(&cookie).await.status, 200);
    assert_eq!(both(&ui), (CONFIG.to_owned(), POINTS.to_owned()));
    // What was rolled back can be had again.
    assert_eq!(kept(&ui), 2);
}

#[tokio::test]
async fn files_edited_by_hand_can_be_set_back_to_what_runs() {
    let ui = with_config("set-back").await;
    let gateway = gateway(&ui.folder, Outcome::Unchanged);
    gateway
        .exchange
        .set_running(&Files {
            config: CONFIG.replace("domain = \"D\"", "domain = \"RUNS\"") + "\r\n",
            points: POINTS.to_owned(),
        })
        .unwrap();
    let (cookie, _) = ui.sign_in("emil").await;
    change_domain(&ui, &cookie, "RUNS").await;
    let page = ui.get("/apply", Some(&cookie)).await;
    assert!(page.body.contains("runs this already"), "{}", page.body);
    assert_eq!(ui.apply(&cookie).await.status, 200);
    assert!(ui.file("gateway.toml").contains("domain = \"RUNS\""));
    assert_eq!(kept(&ui), 1);
}

/// The two files of [`with_config`] with another domain, as the gateway may run
/// them.
fn running(domain: &str) -> Files {
    Files {
        config: CONFIG.replace("domain = \"D\"", &format!("domain = \"{domain}\"")),
        points: POINTS.to_owned(),
    }
}

#[tokio::test]
async fn what_is_written_while_the_gateway_checks_stays() {
    let ui = with_config("meanwhile").await;
    let by_hand = CONFIG.replace("TABLE_1", "TABLE_9");
    let (file, text) = (ui.folder.join("gateway.toml"), by_hand.clone());
    let (cookie, _) = ui.sign_in("emil").await;
    change_domain(&ui, &cookie, "OTHER").await;
    let page = ui.get("/apply", Some(&cookie)).await;
    let fields = encoded(&form_of(&page.body, "/apply"));
    let gateway = gateway_doing(&ui.folder, Outcome::Applied, move |request, _| {
        if matches!(request, Request::Check { .. }) {
            std::fs::write(&file, &text).unwrap();
        }
    });
    let refused = ui.post("/apply", Some(&cookie), &fields).await;
    assert_eq!(refused.status, 409, "{}", refused.body);
    assert!(refused.body.contains("while this was being checked"));
    assert!(gateway.reloads().is_empty());
    assert_eq!(both(&ui), (by_hand, POINTS.to_owned()));
    assert_eq!(kept(&ui), 0);
}

#[tokio::test]
async fn a_gateway_started_anew_has_the_new_files() {
    let ui = with_config("anew").await;
    let _gateway = gateway_doing(&ui.folder, Outcome::Failed, |request, exchange| {
        if let Request::Reload { expected } = request {
            exchange.set_running(expected.as_ref().unwrap()).unwrap();
        }
    });
    let (cookie, _) = ui.sign_in("emil").await;
    change_domain(&ui, &cookie, "OTHER").await;
    let applied = ui.apply(&cookie).await;
    assert_eq!(applied.status, 200, "{}", applied.body);
    assert!(applied.body.contains("started anew"), "{}", applied.body);
    assert!(ui.file("gateway.toml").contains("OTHER"));
}

#[tokio::test]
async fn what_could_not_be_put_back_is_said_and_kept() {
    let ui = with_config("not-back").await;
    let list = ui.folder.join("points.csv");
    let _gateway = gateway_doing(&ui.folder, Outcome::Refused, move |request, _| {
        if matches!(request, Request::Reload { .. }) {
            std::fs::write(&list, "by hand\n").unwrap();
        }
    });
    let (cookie, _) = ui.sign_in("emil").await;
    // A change of both files.
    let added = "partner,domain,name,type\nnorth,D,current,real\n";
    let shown = ui.get("/points/import", Some(&cookie)).await;
    let mut fields = hidden_of(&shown.body, "/points/import", &["csrf", "version"]);
    fields.push(("csv".into(), added.into()));
    let shown = ui
        .post("/points/import", Some(&cookie), &encoded(&fields))
        .await;
    let fields = encoded(&form_of(&shown.body, "/points/import/apply"));
    ui.post("/points/import/apply", Some(&cookie), &fields)
        .await;
    change_domain(&ui, &cookie, "OTHER").await;

    let refused = ui.apply(&cookie).await;
    assert_eq!(refused.status, 409, "{}", refused.body);
    assert!(refused.body.contains("Not all old files are back"));
    assert_eq!(both(&ui), (CONFIG.to_owned(), "by hand\n".to_owned()));
    assert_eq!(kept(&ui), 1, "the only copy of the old list");
}

#[tokio::test]
async fn an_edit_by_hand_that_is_not_taken_is_not_said_to_be_undone() {
    let ui = with_config("not-undone").await;
    let gateway = gateway(&ui.folder, Outcome::Failed);
    gateway.exchange.set_running(&running("RUNS")).unwrap();
    let (cookie, _) = ui.sign_in("emil").await;
    let refused = ui.apply(&cookie).await;
    assert_eq!(refused.status, 409, "{}", refused.body);
    assert!(
        refused.body.contains("Nothing was written"),
        "{}",
        refused.body
    );
    assert!(!refused.body.contains("Your changes"), "{}", refused.body);
    // What runs can be had back, and is kept once however often one tries.
    assert_eq!(ui.apply(&cookie).await.status, 409);
    assert_eq!(kept(&ui), 1);
}

#[tokio::test]
async fn a_rollback_writes_over_nothing_it_has_not_shown() {
    let ui = with_config("rollback-unseen").await;
    let (cookie, token) = ui.sign_in("emil").await;
    change_domain(&ui, &cookie, "OTHER").await;
    assert_eq!(ui.apply(&cookie).await.status, 200);
    let page = ui.get("/versions", Some(&cookie)).await;
    let id = page.body.split("href=\"/versions/").nth(1).unwrap();
    let restore = format!("/versions/{}/restore", id.split('"').next().unwrap());
    let body = format!("csrf={token}");

    // The list is written between choosing the version and applying it.
    assert_eq!(ui.post(&restore, Some(&cookie), &body).await.status, 303);
    std::fs::write(ui.folder.join("points.csv"), "by hand\n").unwrap();
    assert_eq!(ui.get("/apply", Some(&cookie)).await.status, 409);

    // Another list is named by now, and the version would write over the one
    // it names.
    let other = ui.file("gateway.toml").replace("points.csv", "new.csv");
    std::fs::write(ui.folder.join("gateway.toml"), &other).unwrap();
    std::fs::write(ui.folder.join("new.csv"), POINTS).unwrap();
    assert_eq!(ui.post(&restore, Some(&cookie), &body).await.status, 303);
    let page = ui.get("/apply", Some(&cookie)).await;
    assert!(page.body.contains("holds something else"), "{}", page.body);
    assert_eq!(ui.file("points.csv"), "by hand\n");
    assert_eq!(ui.file("gateway.toml"), other);
}
