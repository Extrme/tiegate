//! The tool against the scripted partner, over TCP; run again over TLS by
//! `tool_tls.rs`. All names and values are invented.

#[allow(dead_code)]
#[path = "../../tase2-sim/tests/common/certificates.rs"]
mod certificates;
#[path = "../../tase2-client/tests/peer/mod.rs"]
mod peer;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use certificates::{Authority, Issued};
use clap::Parser;
use peer::{DOMAIN, Peer, TABLE};
use tase2_cli::{Arguments, Failure, run};
use tase2_client::tls::{Material, Stream, Tls};
use tase2_mms::data::{Data, Float};
use tase2_mms::variable::ObjectName;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

const LIMIT: Duration = Duration::from_secs(20);

fn over_tls() -> bool {
    env!("CARGO_CRATE_NAME").ends_with("_tls")
}

/// What the tool and the partner show each other.
struct Certificates {
    authority: Authority,
    tool: Issued,
    partner: Issued,
}

static CERTIFICATES: LazyLock<Certificates> = LazyLock::new(|| {
    let authority = Authority::new();
    let (tool, partner) = (authority.issue("127.0.0.1"), authority.issue("127.0.0.1"));
    Certificates {
        authority,
        tool,
        partner,
    }
});

/// The TLS of the partner, if this test program uses any.
fn partner_tls() -> Option<Tls> {
    static MADE: AtomicU32 = AtomicU32::new(0);
    over_tls().then(|| {
        let made = MADE.fetch_add(1, Ordering::Relaxed);
        let name = format!("tase2-cli-{}-partner-{made}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&folder).unwrap();
        CERTIFICATES.authority.write_ca(&folder, "ca.pem");
        CERTIFICATES.partner.write(&folder, "own");
        let material = Material {
            certificate: folder.join("own.pem"),
            key: folder.join("own.key"),
            ca: folder.join("ca.pem"),
            crl: None,
            partner_name: None,
        };
        let tls = Tls::load(material, LIMIT).unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        tls
    })
}

/// What the profile says of TLS, with its files put into `folder`.
fn security(folder: &Path) -> &'static str {
    if !over_tls() {
        return "insecure_without_tls = true";
    }
    CERTIFICATES.authority.write_ca(folder, "ca.pem");
    CERTIFICATES.tool.write(folder, "tool");
    "tls = { certificate = \"tool.pem\", key = \"tool.key\", ca = \"ca.pem\", \
     partner_name = \"127.0.0.1\" }"
}

/// What the tool has written so far.
#[derive(Clone, Default)]
struct Written(Arc<Mutex<Vec<u8>>>);

impl Write for Written {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Written {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

/// Puts `peer` behind a TCP port.
async fn listening(peer: Peer) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let tls = partner_tls();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mut behind = peer.accept();
            let tls = tls.clone();
            tokio::spawn(async move {
                let mut stream = match tls {
                    Some(tls) => tls.accept(stream).await?,
                    None => Stream::Plain(stream),
                };
                tokio::io::copy_bidirectional(&mut stream, &mut behind).await
            });
        }
    });
    address
}

/// A profile in a folder of its own, which goes with it.
struct Profile(PathBuf);

impl std::ops::Deref for Profile {
    type Target = std::path::Path;

    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        if let Some(folder) = self.0.parent() {
            let _ = std::fs::remove_dir_all(folder);
        }
    }
}

/// A profile, and a point list if `points` has one.
fn profile(test: &str, address: &str, table: &str, points: Option<&str>) -> Profile {
    profile_reached(test, &format!("connect = \"{address}\""), table, points)
}

fn profile_reached(test: &str, reached: &str, table: &str, points: Option<&str>) -> Profile {
    let folder = std::env::temp_dir().join(format!("tase2-cli-{}-{test}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let mut text = String::new();
    if let Some(points) = points {
        let list = format!("partner,domain,name,type\n{points}");
        std::fs::write(folder.join("points.csv"), list).unwrap();
        text.push_str("points = \"points.csv\"\n");
    }
    let security = security(&folder);
    text.push_str(&format!(
        "[[partner]]\n\
         name = \"test\"\n\
         tase2_version = \"2000-08\"\n\
         bilateral_table_id = \"{table}\"\n\
         domain = \"{DOMAIN}\"\n\
         {reached}\n\
         {security}\n"
    ));
    let path = folder.join("partner.toml");
    std::fs::write(&path, text).unwrap();
    Profile(path)
}

fn arguments(profile: &std::path::Path, command: &[&str]) -> Arguments {
    let profile = profile.to_str().unwrap();
    let line = ["tase2-cli", "--profile", profile];
    Arguments::try_parse_from(line.iter().chain(command)).unwrap()
}

async fn ran(profile: &std::path::Path, command: &[&str]) -> (Result<(), Failure>, String) {
    let written = Written::default();
    let mut out = written.clone();
    let done = run(
        arguments(profile, command),
        &mut out,
        std::future::ready(()),
    )
    .await;
    (done, written.text())
}

fn holding_a_value() -> Peer {
    let peer = Peer::default();
    peer.change(|holds| {
        let first = ObjectName::domain(DOMAIN, "first");
        holds
            .variables
            .insert(first, Data::Float(Float::Single(1.5)));
    });
    peer
}

#[tokio::test]
async fn list_names_what_the_partner_has_without_a_point_list() {
    let peer = holding_a_value();
    let address = listening(peer.clone()).await;
    let profile = profile("list", &address, TABLE, None);
    let (done, written) = ran(&profile, &["list"]).await;
    done.unwrap();
    for expected in [
        "TASE.2 2000-08, bilateral table \"table-1\"",
        "supported blocks: 1,2",
        "variables of the whole server (1):\n  serverWide",
        "variables of domain TestDomain (2):\n  first\n  second",
        "data sets of domain TestDomain (0):",
    ] {
        assert!(written.contains(expected), "{expected} not in:\n{written}");
    }
    assert_eq!(peer.seen.lock().unwrap().writes, 0);
}

#[tokio::test]
async fn read_shows_a_point_as_sent_and_as_understood() {
    let peer = holding_a_value();
    let address = listening(peer.clone()).await;
    let bare = profile("read", &address, TABLE, None);

    let (done, written) = ran(&bare, &["read", "first"]).await;
    done.unwrap();
    assert!(
        written.contains("TestDomain/first\n  as sent: float 1.5"),
        "{written}"
    );
    assert!(written.contains("--kind"), "{written}");

    let (done, written) = ran(&bare, &["read", "first", "--kind", "real"]).await;
    done.unwrap();
    assert!(
        written.contains("as real: 1.5, without quality"),
        "{written}"
    );

    let listed = format!("test,{DOMAIN},first,real\n");
    let listed = profile("read-listed", &address, TABLE, Some(&listed));
    let (done, written) = ran(&listed, &["read", "first"]).await;
    done.unwrap();
    assert!(written.contains("as real: 1.5"), "{written}");
    // What is asked for on the line goes before the list.
    let (done, _) = ran(&listed, &["read", "first", "--kind", "state"]).await;
    assert!(done.is_err());

    let (done, _) = ran(&bare, &["read", "nothing"]).await;
    let failure = done.unwrap_err().to_string();
    assert!(failure.contains("access error"), "{failure}");
    assert_eq!(peer.seen.lock().unwrap().writes, 0);
}

#[tokio::test]
async fn a_wrong_table_id_is_said_and_nothing_more_is_asked() {
    let peer = Peer::default();
    let address = listening(peer.clone()).await;
    let profile = profile("table", &address, "another", None);
    let (done, _) = ran(&profile, &["list"]).await;
    let failure = done.unwrap_err().to_string();
    assert!(failure.contains("table-1"), "{failure}");
    // The version and the table ID, and nothing else.
    assert_eq!(peer.seen.lock().unwrap().reads.len(), 2);
}

#[tokio::test]
async fn a_lock_ends_watching() {
    let peer = Peer::default();
    let address = listening(peer.clone()).await;
    let points = format!("test,{DOMAIN},first,real\n");
    let profile = profile("lock", &address, "another", Some(&points));
    let mut out = Written::default();
    let watching = run(
        arguments(&profile, &["watch"]),
        &mut out,
        std::future::pending(),
    );
    let done = timeout(LIMIT, watching).await.unwrap();
    let failure = done.unwrap_err().to_string();
    assert!(failure.contains("table-1"), "{failure}");
    assert_eq!(peer.seen.lock().unwrap().writes, 0);
}

/// Watches until what is written says `until`, and gives the end of it.
async fn watched(profile: &std::path::Path, until: &str) -> (Result<(), Failure>, String) {
    let written = Written::default();
    let mut out = written.clone();
    let seen = written.clone();
    let until = until.to_owned();
    let stop = async move {
        while !seen.text().contains(&until) {
            sleep(Duration::from_millis(10)).await;
        }
    };
    let watching = run(arguments(profile, &["watch"]), &mut out, stop);
    let done = timeout(LIMIT, watching).await.unwrap();
    (done, written.text())
}

#[tokio::test]
async fn watching_that_never_gets_going_leaves_no_data_set_behind() {
    type Trouble = fn(&mut peer::Holds);
    let troubles: [(&str, Trouble, &str); 3] = [
        (
            "no-read",
            |holds| holds.refuses_list_reads = true,
            "failed:",
        ),
        (
            "no-set",
            |holds| holds.refuses_write_to = vec!["Transfers_1".into()],
            "failed:",
        ),
        // Stopped in the middle of the setup, the data set defined.
        (
            "no-answer",
            |holds| holds.ignores_write_to = vec!["Transfers_1".into()],
            "setting up",
        ),
    ];
    for (test, trouble, until) in troubles {
        let peer = holding_a_value();
        peer.change(trouble);
        let address = listening(peer.clone()).await;
        let points = format!("test,{DOMAIN},first,real\n");
        let profile = profile(test, &address, TABLE, Some(&points));
        // Short, so that a request without an answer is given up soon.
        let mut text = std::fs::read_to_string(&*profile).unwrap();
        text.push_str("[partner.limits]\nsetup_timeout_s = 2\nrequest_timeout_s = 1\n");
        std::fs::write(&*profile, text).unwrap();
        let (_, written) = watched(&profile, until).await;
        let holds = peer.holds.lock().unwrap();
        assert!(holds.data_sets.is_empty(), "{test}: {written}");
        assert_eq!(holds.sending(), Vec::<String>::new(), "{test}");
    }
}

#[tokio::test]
async fn what_cannot_be_taken_back_is_said() {
    let peer = holding_a_value();
    peer.change(|holds| holds.kept = vec!["tiegate_cli_1".into()]);
    let address = listening(peer.clone()).await;
    let points = format!("test,{DOMAIN},first,real\n");
    let profile = profile("kept", &address, TABLE, Some(&points));
    let (done, written) = watched(&profile, "state: active").await;
    let failure = done.unwrap_err().to_string();
    assert!(
        failure.contains("tiegate_cli_") && failure.contains("may remain"),
        "{failure}: {written}"
    );
}

#[tokio::test]
async fn what_the_partner_names_is_escaped_and_refused_lists_are_passed_over() {
    let peer = holding_a_value();
    peer.change(|holds| {
        holds
            .lists
            .insert(None, vec!["bad\u{1b}[2Jname".to_owned()]);
        holds.refuses_domains = true;
    });
    let address = listening(peer).await;
    let points = format!("test,{DOMAIN},first,real\ntest,{DOMAIN},third,real\n");
    let profile = profile("hostile", &address, TABLE, Some(&points));
    let (done, written) = ran(&profile, &["list"]).await;
    done.unwrap();
    assert!(!written.contains('\u{1b}'), "{written}");
    assert!(written.contains("bad\\u{1b}"), "{written}");
    assert!(written.contains("domains: not listed"), "{written}");
    assert!(
        written.contains("variables of domain TestDomain (2)"),
        "{written}"
    );
    assert!(
        written.contains("the partner lacks TestDomain/third"),
        "{written}"
    );
    assert!(!written.contains("lacks TestDomain/first"), "{written}");
}

#[tokio::test]
async fn a_partner_that_calls_can_be_read() {
    let peer = holding_a_value();
    // A port that is free now.
    let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = free.local_addr().unwrap();
    drop(free);
    let reached = format!("listen = \"{address}\"");
    let profile = profile_reached("called", &reached, TABLE, None);
    let tls = partner_tls();
    let partner = tokio::spawn(async move {
        let stream = loop {
            match TcpStream::connect(address).await {
                Ok(stream) => break stream,
                Err(_) => sleep(Duration::from_millis(10)).await,
            }
        };
        let mut stream = match tls {
            Some(tls) => tls.connect(stream, &address.to_string()).await.unwrap(),
            None => Stream::Plain(stream),
        };
        let mut behind = peer.call();
        let _ = tokio::io::copy_bidirectional(&mut stream, &mut behind).await;
    });
    let reading = ran(&profile, &["read", "first"]);
    let (done, written) = timeout(LIMIT, reading).await.unwrap();
    done.unwrap();
    assert!(written.contains("as sent: float 1.5"), "{written}");
    partner.abort();
}

#[tokio::test]
async fn watch_shows_the_values_and_leaves_the_partner_clean() {
    let peer = holding_a_value();
    let address = listening(peer.clone()).await;
    let points = format!("test,{DOMAIN},first,real\n");
    let profile = profile("watch", &address, TABLE, Some(&points));
    let written = Written::default();
    let mut out = written.clone();
    let seen = written.clone();
    let stop = async move {
        while !seen.text().contains("state: active") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let watching = run(arguments(&profile, &["watch"]), &mut out, stop);
    let limit = Duration::from_secs(20);
    tokio::time::timeout(limit, watching)
        .await
        .unwrap()
        .unwrap();
    let text = written.text();
    assert!(
        text.contains("TestDomain/first: 1.5, without quality (read)"),
        "{text}"
    );
    assert!(
        text.contains("data set TestDomain/tiegate_cli_1: 1 points"),
        "{text}"
    );
    let holds = peer.holds.lock().unwrap();
    assert_eq!(holds.sending(), Vec::<String>::new());
    assert!(holds.data_sets.is_empty(), "{:?}", holds.data_sets);
}

#[tokio::test]
async fn what_the_profile_lacks_is_said_before_anything_is_connected() {
    let peer = Peer::default();
    let address = listening(peer.clone()).await;
    let bare = profile("lacks", &address, TABLE, None);
    let (done, _) = ran(&bare, &["watch"]).await;
    let failure = done.unwrap_err().to_string();
    assert!(failure.contains("points"), "{failure}");
    let (done, _) = ran(&bare, &["--partner", "other", "list"]).await;
    let failure = done.unwrap_err().to_string();
    assert!(failure.contains("it has: test"), "{failure}");
    assert_eq!(peer.connections(), 0);
}

#[test]
fn there_is_no_command_that_writes() {
    for command in ["write", "set", "control", "operate"] {
        let line = ["tase2-cli", "--profile", "x.toml", command];
        assert!(Arguments::try_parse_from(line).is_err(), "{command}");
    }
}
