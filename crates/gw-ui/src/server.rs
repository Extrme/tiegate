//! The requests and who may make them.
//!
//! The rules are applied here for every request, before it gets anywhere: no
//! page without a session, nothing that changes something from a foreign
//! website or from a viewer. A new page or action is behind them without
//! doing anything for it.

mod points;

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use gw_core::config;
use gw_core::exchange::{Exchange, Files, Outcome, Request as Ask};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use toml_edit::DocumentMut;
use tracing::{info, warn};

use crate::draft::{self, Drafts};
use crate::edit;
use crate::form;
use crate::pages::{self, Viewer};
use crate::schema;
use crate::screens;
use crate::sessions::{Sessions, Throttle, caller};
use crate::settings::Settings;
use crate::users::{self, Role, Users};

/// The `__Host-` prefix has the browser keep it to this host, over HTTPS.
const COOKIE: &str = "__Host-tiegate";
/// How many connections are served at once, and how many of them to one
/// address: one that holds its connections open does not keep the others out.
const CALLERS: usize = 64;
const PER_CALLER: usize = 16;
/// How many passwords are looked at at once: each takes memory and time.
const VERIFYING: usize = 2;
/// The most a request of a user may hold, a long point list among it, and the
/// most anybody may send to sign in.
const LARGEST: usize = 8 * 1024 * 1024;
const LARGEST_SIGN_IN: usize = 16 * 1024;
const HANDSHAKE: Duration = Duration::from_secs(10);
/// How long a connection may last, a slow answer of the gateway included.
const CONNECTION: Duration = Duration::from_secs(5 * 60);
/// How long the gateway is waited for.
const PATIENCE: Duration = Duration::from_secs(180);

pub type Answer = Response<Full<Bytes>>;

pub struct App {
    settings: Settings,
    sessions: Sessions,
    throttle: Throttle,
    verifying: Semaphore,
    /// What a password is held against where there is no such user, so that
    /// this takes as long.
    nobody: String,
    drafts: Drafts,
}

/// The HTTPS of the pages, from the certificate and key of the settings.
pub fn tls(settings: &Settings) -> Result<TlsAcceptor, String> {
    let file = |path: &std::path::Path, error: &dyn std::fmt::Display| {
        format!("{}: {error}", path.display())
    };
    let certificates = CertificateDer::pem_file_iter(&settings.certificate)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(|error| file(&settings.certificate, &error))?;
    let key =
        PrivateKeyDer::from_pem_file(&settings.key).map_err(|error| file(&settings.key, &error))?;
    let server = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_no_client_auth()
        .with_single_cert(certificates, key)
        .map_err(|error| file(&settings.certificate, &error))?;
    Ok(TlsAcceptor::from(Arc::new(server)))
}

impl App {
    pub fn new(settings: Settings) -> Result<Arc<Self>, String> {
        let idle = Duration::from_secs(settings.session_idle_min.saturating_mul(60));
        let nobody = users::hash(&crate::random::token())?;
        Ok(Arc::new(Self {
            settings,
            sessions: Sessions::new(idle),
            throttle: Throttle::default(),
            verifying: Semaphore::new(VERIFYING),
            nobody,
            drafts: Drafts::default(),
        }))
    }
}

/// How many connections each caller has.
#[derive(Clone, Default)]
struct Callers(Arc<Mutex<HashMap<IpAddr, usize>>>);

/// One of the connections of a caller, until dropped.
struct Share {
    callers: Callers,
    caller: IpAddr,
}

impl Callers {
    /// `None` if `caller` has as many as one may.
    fn enter(&self, caller: IpAddr) -> Option<Share> {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let number = held.entry(caller).or_default();
        if *number >= PER_CALLER {
            return None;
        }
        *number += 1;
        Some(Share {
            callers: self.clone(),
            caller,
        })
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        let held = self.callers.0.lock();
        let mut held = held.unwrap_or_else(PoisonError::into_inner);
        if let Some(number) = held.get_mut(&self.caller) {
            *number -= 1;
            if *number == 0 {
                held.remove(&self.caller);
            }
        }
    }
}

/// Serves whoever connects, until dropped.
pub async fn serve(listener: TcpListener, acceptor: TlsAcceptor, app: Arc<App>) {
    let room = Arc::new(Semaphore::new(CALLERS));
    let callers = Callers::default();
    loop {
        let Ok((stream, peer)) = listener.accept().await else {
            // Out of file handles, say: not to be tried without a pause.
            sleep(Duration::from_millis(100)).await;
            continue;
        };
        let Some(share) = callers.enter(caller(peer.ip())) else {
            continue;
        };
        let Ok(place) = Arc::clone(&room).try_acquire_owned() else {
            continue;
        };
        let (acceptor, app) = (acceptor.clone(), Arc::clone(&app));
        tokio::spawn(async move {
            let _held = (place, share);
            // Plain HTTP and whatever else is no TLS ends here.
            let Ok(Ok(stream)) = timeout(HANDSHAKE, acceptor.accept(stream)).await else {
                return;
            };
            let service = service_fn(move |request| {
                let app = Arc::clone(&app);
                async move { Ok::<_, Infallible>(answer(&app, peer.ip(), request).await) }
            });
            let connection = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HANDSHAKE)
                .max_buf_size(64 * 1024)
                // One request for each connection, so that none is held open.
                .keep_alive(false)
                .serve_connection(TokioIo::new(stream), service);
            // What goes wrong with a caller is the caller's concern.
            let _ = timeout(CONNECTION, connection).await;
        });
    }
}

fn response(status: StatusCode, kind: &'static str, body: impl Into<Bytes>) -> Answer {
    let mut response = Response::new(Full::new(body.into()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    response
}

fn html(status: StatusCode, body: String) -> Answer {
    response(status, "text/html; charset=utf-8", body)
}

fn redirect(to: &str) -> Answer {
    let mut answer = response(StatusCode::SEE_OTHER, "text/plain", "");
    // Only ever a path of ours.
    if let Ok(to) = HeaderValue::from_str(to) {
        answer.headers_mut().insert(header::LOCATION, to);
    }
    answer
}

/// What every answer says to the browser: run and load nothing but what is
/// ours, show us in no frame, and keep nothing.
fn guarded(mut answer: Answer) -> Answer {
    let headers = answer.headers_mut();
    for (name, value) in [
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
        ),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::REFERRER_POLICY, "same-origin"),
        (header::CACHE_CONTROL, "no-store"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    answer
}

pub async fn answer(app: &App, peer: IpAddr, request: Request<Incoming>) -> Answer {
    guarded(route(app, peer, request).await)
}

/// Whether a request comes from a page of ours. A browser says of every POST
/// where it comes from.
fn same_origin(headers: &HeaderMap) -> bool {
    let text = |name| headers.get(name).and_then(|value| value.to_str().ok());
    let origin = text(header::ORIGIN).and_then(|origin| origin.strip_prefix("https://"));
    origin
        .zip(text(header::HOST))
        .is_some_and(|(origin, host)| origin.eq_ignore_ascii_case(host))
}

fn token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|cookies| cookies.split(';'))
        .find_map(|cookie| cookie.trim().strip_prefix(COOKIE)?.strip_prefix('='))
}

/// Who a request is from: the session and, as the users file now has it, the
/// user.
struct SignedIn {
    token: String,
    name: String,
    role: Role,
    csrf: String,
}

impl SignedIn {
    fn edits(&self) -> bool {
        self.role == Role::Editor
    }

    fn viewer(&self) -> Viewer<'_> {
        Viewer {
            name: &self.name,
            role: self.role,
            csrf: &self.csrf,
        }
    }
}

fn signed_in(app: &App, headers: &HeaderMap) -> Option<SignedIn> {
    let token = token(headers)?;
    let session = app.sessions.get(token)?;
    let users = match Users::load(&app.settings.users) {
        Ok(users) => users,
        Err(error) => {
            warn!("{error}");
            return None;
        }
    };
    // One that is gone, or has a new password, is signed out.
    let user = users.find(&session.user);
    let Some(user) = user.filter(|user| user.password == session.password) else {
        app.sessions.close(token);
        return None;
    };
    Some(SignedIn {
        token: token.to_owned(),
        name: session.user,
        role: user.role,
        csrf: session.csrf,
    })
}

async fn body(request: Request<Incoming>, largest: usize) -> Option<Bytes> {
    let body = Limited::new(request.into_body(), largest).collect();
    let body = timeout(HANDSHAKE * 3, body).await.ok()?.ok()?;
    Some(body.to_bytes())
}

fn refused(status: StatusCode, viewer: Option<&Viewer>, why: &str) -> Answer {
    html(status, pages::message("Refused", viewer, why))
}

async fn route(app: &App, peer: IpAddr, request: Request<Incoming>) -> Answer {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let query = request.uri().query().unwrap_or_default().to_owned();
    let reads = method == Method::GET || method == Method::HEAD;
    if reads {
        match path.as_str() {
            "/style.css" => {
                let style = include_str!("../assets/style.css");
                return response(StatusCode::OK, "text/css; charset=utf-8", style);
            }
            "/app.js" => {
                let script = include_str!("../assets/app.js");
                return response(StatusCode::OK, "text/javascript; charset=utf-8", script);
            }
            _ => {}
        }
    } else if method != Method::POST {
        return refused(
            StatusCode::METHOD_NOT_ALLOWED,
            None,
            "Not a method of ours.",
        );
    } else if !same_origin(request.headers()) {
        warn!(address = %peer, "a request from a foreign page was refused");
        let why = "The request did not come from a page of this site.";
        return refused(StatusCode::FORBIDDEN, None, why);
    }
    if path == "/login" {
        return match reads {
            true => html(StatusCode::OK, pages::login(None)),
            false => sign_in(app, peer, request).await,
        };
    }
    let Some(user) = signed_in(app, request.headers()) else {
        return match reads {
            true => redirect("/login"),
            false => refused(StatusCode::UNAUTHORIZED, None, "Sign in first."),
        };
    };
    if reads {
        let query = form::parse(query.as_bytes());
        return match segments(&path).as_slice() {
            [""] => overview(app, &user),
            ["partners"] => screen(app, &user, "Partners", |document, _, viewer| {
                Some(screens::partners(document, viewer))
            }),
            ["partners", number] => {
                let number = number.parse().ok();
                screen(app, &user, "Partner", |document, version, viewer| {
                    screens::partner(document, number?, version, viewer)
                })
            }
            ["outputs"] => screen(app, &user, "Outputs", |document, version, viewer| {
                Some(screens::outputs(document, version, viewer))
            }),
            ["points", rest @ ..] => points::get(app, &user, rest, &query),
            ["clients"] => clients(app, &user),
            _ => not_found(&user),
        };
    }
    // Only an editor has anything long to send, a point list.
    let largest = match user.role {
        Role::Editor => LARGEST,
        Role::Viewer => LARGEST_SIGN_IN,
    };
    let Some(body) = body(request, largest).await else {
        let viewer = user.viewer();
        return refused(StatusCode::PAYLOAD_TOO_LARGE, Some(&viewer), "Too much.");
    };
    let fields = form::parse(&body);
    if fields.get("csrf") != Some(&user.csrf) {
        warn!(address = %peer, user = user.name, "a request without its token was refused");
        let why = "The page was out of date. Go back, reload it and try again.";
        return refused(StatusCode::FORBIDDEN, Some(&user.viewer()), why);
    }
    if path == "/logout" {
        app.sessions.close(&user.token);
        info!(user = user.name, "signed out");
        return with_cookie(redirect("/login"), "", "; Max-Age=0");
    }
    // Everything else that is posted changes something.
    if user.role != Role::Editor {
        warn!(
            user = user.name,
            "a change was refused: the user is a viewer"
        );
        let why = "Your role may look, not change anything.";
        return refused(StatusCode::FORBIDDEN, Some(&user.viewer()), why);
    }
    match segments(&path).as_slice() {
        ["points", rest @ ..] => points::post(app, &user, &path, rest, &fields),
        ["reload"] => reload(app, &user).await,
        ["clients", "approve"] => approve(app, &user, &fields).await,
        ["draft", "write"] => write_draft(app, &user),
        ["draft", "discard"] => {
            app.drafts.discard(&user.name);
            redirect("/")
        }
        ["partners"] => change(app, &user, &fields, None, |text| {
            let name = fields.get("name").map(|name| name.trim());
            let name = name.filter(|name| !name.is_empty());
            let name = name.ok_or_else(|| vec!["a partner needs a name".to_owned()])?;
            let (text, number) = edit::add_partner(text, name).map_err(|error| vec![error])?;
            Ok((text, format!("/partners/{number}")))
        }),
        ["partners", number] => match number.parse() {
            Ok(number) => change(app, &user, &fields, Some(&path), |text| {
                let text = edit::partner(text, number, schema::PARTNER, &fields)?;
                Ok((text, path.clone()))
            }),
            Err(_) => not_found(&user),
        },
        ["partners", number, "remove"] => match number.parse() {
            Ok(number) => change(app, &user, &fields, Some(&path), |text| {
                let text = edit::remove_partner(text, number).map_err(|error| vec![error])?;
                Ok((text, "/partners".to_owned()))
            }),
            Err(_) => not_found(&user),
        },
        ["outputs", name @ ("opcua" | "mqtt")] => {
            let groups = match *name {
                "opcua" => schema::OPCUA,
                _ => schema::MQTT,
            };
            change(app, &user, &fields, Some(&path), |text| {
                let text = edit::output(text, name, groups, &fields)?;
                Ok((text, "/outputs".to_owned()))
            })
        }
        _ => {
            let why = "There is no such action.";
            refused(StatusCode::NOT_FOUND, Some(&user.viewer()), why)
        }
    }
}

/// The parts of a path; the root has one, which is empty.
fn segments(path: &str) -> Vec<&str> {
    path.strip_prefix('/').unwrap_or(path).split('/').collect()
}

fn not_found(user: &SignedIn) -> Answer {
    let viewer = user.viewer();
    let page = pages::message("Not found", Some(&viewer), "There is no such page.");
    html(StatusCode::NOT_FOUND, page)
}

/// A page with why something was not done.
fn not_done(user: &SignedIn, status: StatusCode, complaints: &[String]) -> Answer {
    let viewer = user.viewer();
    let content = format!(
        "{}<p><a href=\"/\">Back</a></p>",
        pages::list("error", complaints)
    );
    html(status, pages::page("Not done", Some(&viewer), &content))
}

/// What a user is to see: their draft where they have one, else the files.
/// With it, the note of the draft.
fn current(app: &App, user: &SignedIn) -> Result<(Files, String), String> {
    let disk = draft::on_disk(&app.settings.config)?;
    let draft = app.drafts.get(&user.name);
    Ok(match draft.filter(|_| user.role == Role::Editor) {
        Some(draft) => {
            let note = screens::draft_note(draft.stale(&disk), &user.viewer());
            (draft.files, note)
        }
        None => (disk, String::new()),
    })
}

/// A screen of what the configuration holds, made by `show`.
fn screen(
    app: &App,
    user: &SignedIn,
    title: &str,
    show: impl FnOnce(&DocumentMut, &str, &Viewer) -> Option<String>,
) -> Answer {
    let read = current(app, user).and_then(|(files, note)| {
        let document = edit::parse(&files.config)?;
        Ok((document, screens::version(&files.config), note))
    });
    let (document, version, note) = match read {
        Ok(read) => read,
        Err(error) => return not_done(user, StatusCode::OK, &[error]),
    };
    let viewer = user.viewer();
    let Some(shown) = show(&document, &version, &viewer) else {
        return not_found(user);
    };
    let content = format!("{note}{shown}");
    html(StatusCode::OK, pages::page(title, Some(&viewer), &content))
}

/// Puts what `edit` makes of the configuration into the draft of the user, and
/// sends them on to where it says. With `shown_at`, only if the form was made
/// from the configuration as it is now.
fn change(
    app: &App,
    user: &SignedIn,
    fields: &HashMap<String, String>,
    shown_at: Option<&str>,
    edit: impl FnOnce(&str) -> Result<(String, String), Vec<String>>,
) -> Answer {
    let disk = match draft::on_disk(&app.settings.config) {
        Ok(disk) => disk,
        Err(error) => return not_done(user, StatusCode::INTERNAL_SERVER_ERROR, &[error]),
    };
    let changed = app.drafts.update(&user.name, disk, |files| {
        if shown_at.is_some() && fields.get("version") != Some(&screens::version(&files.config)) {
            let why = "The page was out of date. Go back, reload it and try again.";
            return Err((StatusCode::CONFLICT, vec![why.to_owned()]));
        }
        let (config, on) =
            edit(&files.config).map_err(|why| (StatusCode::UNPROCESSABLE_ENTITY, why))?;
        let files = Files {
            config,
            points: files.points.clone(),
        };
        Ok((files, on))
    });
    match changed {
        Ok(on) => redirect(&on),
        Err((status, complaints)) => not_done(user, status, &complaints),
    }
}

fn write_draft(app: &App, user: &SignedIn) -> Answer {
    match app.drafts.write(&user.name, &app.settings.config) {
        Ok(()) => {
            info!(user = user.name, "wrote the configuration files");
            redirect("/")
        }
        Err(error) => {
            warn!(user = user.name, %error, "the configuration was not written");
            not_done(user, StatusCode::CONFLICT, &[error])
        }
    }
}

fn clients(app: &App, user: &SignedIn) -> Answer {
    let exchange = Exchange::new(&app.settings.exchange);
    let viewer = user.viewer();
    let content = screens::clients(&exchange.rejected(), exchange.alive(), &viewer);
    let page = pages::page("OPC UA clients", Some(&viewer), &content);
    html(StatusCode::OK, page)
}

async fn approve(app: &App, user: &SignedIn, fields: &HashMap<String, String>) -> Answer {
    let exchange = Exchange::new(&app.settings.exchange);
    let field = |name| fields.get(name).cloned().unwrap_or_default();
    let (file, thumbprint) = (field("file"), field("thumbprint"));
    if !exchange.alive() {
        let why = "The gateway does not run: nothing was asked of it.";
        return not_done(user, StatusCode::SERVICE_UNAVAILABLE, &[why.to_owned()]);
    }
    info!(user = user.name, "asked the gateway to trust a client");
    let request = Ask::Approve { file, thumbprint };
    match exchange.request(&request, PATIENCE).await {
        Ok(Some(reply)) if reply.outcome == Outcome::Applied => redirect("/clients"),
        Ok(Some(reply)) => not_done(user, StatusCode::CONFLICT, &reply.messages),
        Ok(None) => {
            let why = "The gateway has not answered; see its log.";
            not_done(user, StatusCode::GATEWAY_TIMEOUT, &[why.to_owned()])
        }
        Err(error) => {
            warn!(%error, "the request cannot be written");
            let why = "The request cannot be written to the exchange folder.";
            not_done(user, StatusCode::INTERNAL_SERVER_ERROR, &[why.to_owned()])
        }
    }
}

fn with_cookie(mut answer: Answer, token: &str, more: &str) -> Answer {
    let cookie = format!("{COOKIE}={token}; Path=/; Secure; HttpOnly; SameSite=Strict{more}");
    if let Ok(cookie) = HeaderValue::from_str(&cookie) {
        answer.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    answer
}

async fn sign_in(app: &App, peer: IpAddr, request: Request<Incoming>) -> Answer {
    let Some(body) = body(request, LARGEST_SIGN_IN).await else {
        return refused(StatusCode::PAYLOAD_TOO_LARGE, None, "Too much.");
    };
    let mut fields = form::parse(&body);
    let name = fields.remove("name").unwrap_or_default();
    let password = fields.remove("password").unwrap_or_default();
    if let Err(left) = app.throttle.attempt(peer) {
        let text = format!(
            "Too many wrong passwords. Try again in {} seconds.",
            left.as_secs() + 1
        );
        return html(StatusCode::TOO_MANY_REQUESTS, pages::login(Some(&text)));
    }
    let users = Users::load(&app.settings.users).unwrap_or_else(|error| {
        warn!("{error}");
        Users::default()
    });
    let user = users.find(&name).cloned();
    let kept = user.as_ref().map_or(&app.nobody, |user| &user.password);
    let kept = kept.clone();
    let right = {
        let _turn = app.verifying.acquire().await;
        let verifying = tokio::task::spawn_blocking(move || users::verify(&kept, &password));
        verifying.await.unwrap_or(false)
    };
    // What is typed as a name may be a password: only what can be a name is
    // logged, and only of a user there is.
    match user {
        Some(user) if right => {
            app.throttle.succeeded(peer);
            info!(address = %peer, user = user.name, "signed in");
            let token = app.sessions.open(&user.name, &user.password);
            with_cookie(redirect("/"), &token, "")
        }
        user => {
            app.throttle.failed(peer);
            let user = user.map_or_else(|| "unknown".to_owned(), |user| user.name);
            warn!(address = %peer, user, "a sign-in was refused");
            let page = pages::login(Some("Name or password is wrong."));
            html(StatusCode::UNAUTHORIZED, page)
        }
    }
}

/// A key belongs in a file of its own. A file with one in it, by mistake or
/// because it is the key's, is shown to nobody.
fn shown(text: &str) -> &str {
    match text.contains("PRIVATE KEY") {
        true => "Not shown: a private key is written into this file.",
        false => text,
    }
}

/// The gateway's state and its files.
fn overview(app: &App, user: &SignedIn) -> Answer {
    let exchange = Exchange::new(&app.settings.exchange);
    let viewer = user.viewer();
    let alive = exchange.alive();
    let mut content = String::new();
    content.push_str(match alive {
        true => "<p class=\"good\">The gateway runs.</p>\n",
        false => "<p class=\"error\">The gateway does not run, or cannot be reached.</p>\n",
    });
    if viewer.edits()
        && let Some(draft) = app.drafts.get(&user.name)
    {
        let stale = draft::on_disk(&app.settings.config).is_ok_and(|disk| draft.stale(&disk));
        content.push_str(&screens::draft_note(stale, &viewer));
    }
    match config::read_texts(&app.settings.config) {
        Err(_) if !app.settings.config.exists() => content.push_str(
            "<p>There is no configuration yet. Begin with a \
             <a href=\"/partners\">partner</a>.</p>\n",
        ),
        Ok(texts) => {
            let points = texts.points.unwrap_or_default();
            let points = String::from_utf8_lossy(&points);
            let differs = exchange.running().is_some_and(|running| {
                running.files.config != texts.config || running.files.points != points
            });
            if alive && differs {
                content.push_str(
                    "<p class=\"warning\">The files differ from what the gateway runs.</p>\n",
                );
            }
            if viewer.edits() {
                content.push_str(&format!(
                    "<form method=\"post\" action=\"/reload\" data-busy=\"Waiting for the \
                     gateway…\">{}<button>Have the gateway take over the files</button></form>\n",
                    viewer.csrf_field()
                ));
            }
            content.push_str(&format!(
                "<h2>Configuration</h2>\n<pre>{}</pre>\n<h2>Point list</h2>\n<pre>{}</pre>\n",
                pages::escape(shown(&texts.config)),
                pages::escape(shown(&points))
            ));
        }
        Err(problems) => {
            let problems: Vec<_> = problems.iter().map(ToString::to_string).collect();
            content.push_str(&pages::list("error", &problems));
        }
    }
    html(
        StatusCode::OK,
        pages::page("Overview", Some(&viewer), &content),
    )
}

/// Has the gateway take over the files as they are.
async fn reload(app: &App, user: &SignedIn) -> Answer {
    let exchange = Exchange::new(&app.settings.exchange);
    let viewer = user.viewer();
    let say =
        |status, title: &str, text: &str| html(status, pages::message(title, Some(&viewer), text));
    if !exchange.alive() {
        let text = "The gateway does not run: nothing was asked of it.";
        return say(StatusCode::SERVICE_UNAVAILABLE, "Not applied", text);
    }
    info!(user = user.name, "asked the gateway to take over the files");
    let request = Ask::Reload { expected: None };
    let reply = match exchange.request(&request, PATIENCE).await {
        Ok(Some(reply)) => reply,
        Ok(None) => {
            let text = "The gateway has not answered; see its log.";
            return say(StatusCode::GATEWAY_TIMEOUT, "No answer", text);
        }
        Err(error) => {
            warn!(%error, "the request cannot be written");
            let text = "The request cannot be written to the exchange folder.";
            return say(StatusCode::INTERNAL_SERVER_ERROR, "Not applied", text);
        }
    };
    let title = match reply.outcome {
        Outcome::Applied => "Taken over",
        Outcome::Unchanged => "Nothing differs",
        Outcome::Passed => "In order",
        Outcome::Refused => "Not taken over: the files have problems",
        Outcome::Failed => "Not taken over",
    };
    let problems: Vec<_> = reply.problems.iter().map(ToString::to_string).collect();
    let content = format!(
        "{}{}<p><a href=\"/\">Back</a></p>",
        pages::list("error", &problems),
        pages::list("messages", &reply.messages)
    );
    html(StatusCode::OK, pages::page(title, Some(&viewer), &content))
}

#[cfg(test)]
mod tests {
    use hyper::header::{self, HeaderMap, HeaderValue};

    use super::{same_origin, token};

    fn headers(all: &[(header::HeaderName, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in all {
            headers.append(name, HeaderValue::from_static(value));
        }
        headers
    }

    #[test]
    fn only_a_page_of_ours_may_post() {
        let ours = |origin| headers(&[(header::HOST, "gw:8443"), (header::ORIGIN, origin)]);
        assert!(same_origin(&ours("https://gw:8443")));
        assert!(!same_origin(&ours("http://gw:8443")));
        assert!(!same_origin(&ours("https://gw:8443.example.com")));
        assert!(!same_origin(&ours("https://example.com")));
        assert!(!same_origin(&ours("null")));
        assert!(!same_origin(&headers(&[(header::HOST, "gw:8443")])));
    }

    #[test]
    fn the_token_is_taken_from_its_own_cookie() {
        let all = headers(&[(header::COOKIE, "a=1; __Host-tiegate=abc; b=2")]);
        assert_eq!(token(&all), Some("abc"));
        assert_eq!(token(&headers(&[(header::COOKIE, "tiegate=abc")])), None);
    }
}
