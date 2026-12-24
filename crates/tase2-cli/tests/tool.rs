//! The tool against the scripted partner, over TCP. All names and values are
//! invented.

#[path = "../../tase2-client/tests/peer/mod.rs"]
mod peer;

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::Parser;
use peer::{DOMAIN, Peer, TABLE};
use tase2_cli::{Arguments, Failure, run};
use tase2_mms::data::{Data, Float};
use tase2_mms::variable::ObjectName;
use tokio::net::TcpListener;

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
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut behind = peer.accept();
            tokio::spawn(async move {
                let _ = tokio::io::copy_bidirectional(&mut stream, &mut behind).await;
            });
        }
    });
    address
}

/// A folder of its own with a profile, and a point list if `points` has one.
fn profile(test: &str, address: &str, table: &str, points: Option<&str>) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("tase2-cli-{}-{test}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let mut text = String::new();
    if let Some(points) = points {
        let list = format!("partner,domain,name,type\n{points}");
        std::fs::write(folder.join("points.csv"), list).unwrap();
        text.push_str("points = \"points.csv\"\n");
    }
    text.push_str(&format!(
        "[[partner]]\n\
         name = \"test\"\n\
         tase2_version = \"2000-08\"\n\
         bilateral_table_id = \"{table}\"\n\
         domain = \"{DOMAIN}\"\n\
         connect = \"{address}\"\n\
         insecure_without_tls = true\n"
    ));
    let path = folder.join("partner.toml");
    std::fs::write(&path, text).unwrap();
    path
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
