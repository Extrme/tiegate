//! Another configuration while `gatewayd run` runs: only what it changes is
//! set up anew. All names and values are invented.

mod common;

use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use gw_core::config;
use gw_core::exchange::{Exchange, Outcome, Request};
use gw_core::point::PointId;
use opcua::client::{DataChangeCallback, Session};
use opcua::types::{
    AttributeId, MonitoredItemCreateRequest, MonitoringMode, MonitoringParameters, NodeId,
    ReadValueId, TimestampsToReturn, Variant,
};
use tase2_client::point::Number;
use tase2_mms::variable::ObjectName;
use tase2_sim::{Description, Simulator};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

const LIMIT: Duration = Duration::from_secs(30);
const DOMAIN: &str = "PARTNER_1";

struct Gateway(Child);

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// An address nobody listens at just now.
fn free() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

struct Setup {
    folder: PathBuf,
    /// Lines of the partner north in place of where it is called.
    north_is: Option<String>,
    /// The certificate of the OPC UA user.
    user: &'static str,
    north: SocketAddr,
    south: SocketAddr,
    opcua: SocketAddr,
}

impl Setup {
    /// Writes a configuration with the state points `points`, as partner and
    /// name.
    fn write(&self, points: &[(&str, &str)]) {
        let mut list = "partner,domain,name,type\n".to_owned();
        for (partner, name) in points {
            list.push_str(&format!("{partner},{DOMAIN},{name},state\n"));
        }
        std::fs::write(self.folder.join("points.csv"), list).unwrap();
        let mut text = format!(
            "points = \"points.csv\"\n\
             [opcua]\n\
             listen = \"{}\"\n\
             host = \"127.0.0.1\"\n\
             pki = \"server\"\n\
             users = [\"{}\"]\n",
            self.opcua, self.user
        );
        for (name, address) in [("north", self.north), ("south", self.south)] {
            text.push_str(&format!(
                "[[partner]]\n\
                 name = \"{name}\"\n\
                 tase2_version = \"2000-08\"\n\
                 bilateral_table_id = \"TABLE_1\"\n\
                 domain = \"{DOMAIN}\"\n\
                 {}\n\
                 insecure_without_tls = true\n\
                 [partner.reports]\n\
                 buffer_time_s = 0\n",
                match &self.north_is {
                    Some(lines) if name == "north" => lines.clone(),
                    _ => format!("connect = \"{address}\""),
                }
            ));
        }
        std::fs::write(self.folder.join("gateway.toml"), text).unwrap();
    }

    fn simulator(&self, partner: &str) -> Simulator {
        let config = config::load(&self.folder.join("gateway.toml")).unwrap();
        let (description, association) = Description::from_config(&config, partner).unwrap();
        Simulator::new(description, association)
    }

    async fn reload(&self) -> Output {
        let exchange = self.folder.join("exchange");
        let running = tokio::task::spawn_blocking(move || {
            Command::new(env!("CARGO_BIN_EXE_gatewayd"))
                .args(["reload", "--exchange"])
                .arg(exchange)
                .output()
                .unwrap()
        });
        timeout(LIMIT, running).await.expect("an answer").unwrap()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.folder.join("gateway.log")).unwrap()
    }
}

fn prepared(test: &str) -> Setup {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(folder.join("exchange")).unwrap();
    Setup {
        folder,
        north_is: None,
        user: "operator.der",
        north: free(),
        south: free(),
        opcua: free(),
    }
}

fn start(setup: &Setup) -> Gateway {
    let log = std::fs::File::create(setup.folder.join("gateway.log")).unwrap();
    Gateway(
        Command::new(env!("CARGO_BIN_EXE_gatewayd"))
            .args(["run", "--log-format", "json", "--config"])
            .arg(setup.folder.join("gateway.toml"))
            .arg("--exchange")
            .arg(setup.folder.join("exchange"))
            .env_remove("STATE_DIRECTORY")
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap(),
    )
}

/// The configuration UI has a certificate trusted that the server has refused:
/// here one that was put there.
async fn trusted_on_request(setup: &Setup) {
    let exchange = Exchange::new(setup.folder.join("exchange"));
    let made = rcgen::generate_simple_self_signed(["scada.example".to_owned()]).unwrap();
    let pki = setup.folder.join("server");
    std::fs::write(pki.join("rejected/scada.der"), made.cert.der()).unwrap();
    until("it is listed", || {
        exchange
            .rejected()
            .certificates
            .iter()
            .any(|c| c.file == "scada.der")
    })
    .await;
    let listed = exchange.rejected().certificates;
    let request = Request::Approve {
        file: "scada.der".to_owned(),
        thumbprint: listed[0].thumbprint.clone(),
    };
    let reply = exchange.request(&request, LIMIT).await.unwrap().unwrap();
    assert_eq!(reply.outcome, Outcome::Applied, "{}", setup.log());
    assert!(pki.join("trusted/scada.der").is_file());
    assert!(exchange.rejected().certificates.is_empty());
}

fn point(name: &str) -> ObjectName {
    ObjectName::domain(DOMAIN, name)
}

/// Every value of `points` the server tells, as the name and the state.
async fn subscribe(
    session: &Session,
    points: &[(&str, &str)],
    told: mpsc::UnboundedSender<(String, u8)>,
) {
    let index = common::namespace(session).await;
    let nodes: Vec<(NodeId, String)> = points
        .iter()
        .map(|(partner, name)| {
            let id = PointId::new(partner, DOMAIN, name);
            let node = NodeId::new(index, gw_opcua::identifier(&id).as_str());
            (node, (*name).to_owned())
        })
        .collect();
    let names = nodes.clone();
    let callback = DataChangeCallback::new(move |value, item| {
        let node = &item.item_to_monitor().node_id;
        let good = value.status.is_none_or(|status| status.is_good());
        if let Some((_, name)) = names.iter().find(|(id, _)| id == node)
            && let Some(Variant::Byte(state)) = value.value
            && good
        {
            let _ = told.send((name.clone(), state));
        }
    });
    let publishing = Duration::from_millis(100);
    let subscription = session
        .create_subscription(publishing, 100, 20, 0, 0, true, callback)
        .await
        .unwrap();
    let items = nodes
        .iter()
        .map(|(node, _)| MonitoredItemCreateRequest {
            item_to_monitor: ReadValueId {
                node_id: node.clone(),
                attribute_id: AttributeId::Value as u32,
                ..Default::default()
            },
            monitoring_mode: MonitoringMode::Reporting,
            requested_parameters: MonitoringParameters {
                sampling_interval: 0.0,
                queue_size: 1000,
                discard_oldest: true,
                ..Default::default()
            },
        })
        .collect();
    let created = session
        .create_monitored_items(subscription, TimestampsToReturn::Both, items)
        .await
        .unwrap();
    assert!(created.iter().all(|c| c.result.status_code.is_good()));
}

/// The next state told of `name`.
async fn next(told: &mut mpsc::UnboundedReceiver<(String, u8)>, name: &str) -> u8 {
    let waiting = async {
        loop {
            let (of, state) = told.recv().await.expect("the subscription");
            if of == name {
                return state;
            }
        }
    };
    timeout(LIMIT, waiting).await.expect(name)
}

async fn until(what: &str, holds: impl Fn() -> bool) {
    let waiting = async {
        while !holds() {
            sleep(Duration::from_millis(50)).await;
        }
    };
    timeout(LIMIT, waiting).await.expect(what);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_what_changed_is_set_up_anew() {
    let setup = prepared("reload");
    let operator = common::operator(&setup.folder);
    // The partners have all the points there will be.
    setup.write(&[
        ("north", "a"),
        ("north", "c"),
        ("south", "b"),
        ("south", "d"),
    ]);
    let (north, south) = (setup.simulator("north"), setup.simulator("south"));
    north.listen(&setup.north.to_string()).await.unwrap();
    south.listen(&setup.south.to_string()).await.unwrap();
    assert!(north.set(&point("a"), Number::State(1)));
    assert!(north.set(&point("c"), Number::State(2)));
    assert!(south.set(&point("b"), Number::State(1)));
    assert!(south.set(&point("d"), Number::State(2)));

    setup.write(&[("north", "a"), ("south", "b")]);
    let _gateway = start(&setup);
    let url = format!("opc.tcp://127.0.0.1:{}/", setup.opcua.port());
    let (_client, session) = common::session(&setup.folder, &url, &operator).await;
    trusted_on_request(&setup).await;
    let (told, mut south_told) = mpsc::unbounded_channel();
    subscribe(&session, &[("south", "b")], told).await;
    assert_eq!(next(&mut south_told, "b").await, 1);
    until("north is read", || north.sending() > 0).await;
    assert_eq!((north.connections(), south.connections()), (1, 1));

    // The other partner changes all along.
    let changing = {
        let south = south.clone();
        tokio::spawn(async move {
            let mut changes = Vec::new();
            for number in 0..60 {
                let state = if number % 2 == 0 { 2 } else { 1 };
                assert!(south.set(&point("b"), Number::State(state)));
                changes.push(state);
                sleep(Duration::from_millis(50)).await;
            }
            changes
        })
    };
    sleep(Duration::from_millis(500)).await;
    setup.write(&[("north", "a"), ("north", "c"), ("south", "b")]);
    let answer = setup.reload().await;
    let said = String::from_utf8(answer.stdout).unwrap();
    assert!(answer.status.success(), "{said}{}", setup.log());
    assert!(said.contains("partner north reconnects"), "{said}");
    assert!(said.contains("1 point is added"), "{said}");
    assert!(!said.contains("partner south reconnects"), "{said}");

    // Every change of state, in its order, over the same subscription.
    for (number, state) in changing.await.unwrap().into_iter().enumerate() {
        assert_eq!(next(&mut south_told, "b").await, state, "change {number}");
    }
    assert_eq!(south.connections(), 1, "{}", setup.log());
    until("north reconnects", || north.connections() == 2).await;
    let (told, mut north_told) = mpsc::unbounded_channel();
    subscribe(&session, &[("north", "c")], told).await;
    assert_eq!(next(&mut north_told, "c").await, 2);

    // A faulty configuration changes nothing.
    let file = setup.folder.join("gateway.toml");
    let good = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, format!("{good}no_such_setting = 1\n")).unwrap();
    let answer = setup.reload().await;
    let problems = String::from_utf8(answer.stderr).unwrap();
    assert!(!answer.status.success(), "{problems}");
    assert!(problems.contains("no_such_setting"), "{problems}");
    assert!(south.set(&point("b"), Number::State(3)));
    assert_eq!(next(&mut south_told, "b").await, 3);
    assert_eq!((north.connections(), south.connections()), (2, 1));
    std::fs::write(&file, &good).unwrap();
    let answer = setup.reload().await;
    let said = String::from_utf8(answer.stdout).unwrap();
    assert!(said.contains("nothing differs"), "{said}");

    // A locked connection stays locked.
    south.set_table_id("TABLE_2");
    south.cut();
    until("south is locked", || {
        setup.log().contains("locked until a person releases it")
    })
    .await;
    let connections = south.connections();
    setup.write(&[
        ("north", "a"),
        ("north", "c"),
        ("south", "b"),
        ("south", "d"),
    ]);
    let answer = setup.reload().await;
    let said = String::from_utf8(answer.stdout).unwrap();
    assert!(said.contains("partner south stays locked"), "{said}");
    sleep(Duration::from_secs(3)).await;
    assert_eq!(south.connections(), connections, "{}", setup.log());
}

/// A port is taken and a file of the old configuration is gone: the partners
/// go on as before all the same, and the next reload puts the rest right.
#[tokio::test(flavor = "multi_thread")]
async fn what_cannot_be_applied_leaves_the_partners_as_they_were() {
    let mut setup = prepared("reload-back");
    let operator = common::operator(&setup.folder);
    setup.write(&[("north", "a"), ("south", "b")]);
    let (north, south) = (setup.simulator("north"), setup.simulator("south"));
    north.listen(&setup.north.to_string()).await.unwrap();
    south.listen(&setup.south.to_string()).await.unwrap();
    assert!(north.set(&point("a"), Number::State(1)));
    assert!(south.set(&point("b"), Number::State(1)));
    let mut gateway = start(&setup);
    let beat = setup.folder.join("exchange/alive.json");
    until("requests are taken", || beat.exists()).await;
    until("both are read", || {
        north.sending() > 0 && south.sending() > 0
    })
    .await;

    // A port that another program holds is found out before anything that
    // runs is touched.
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap();
    setup.north_is = Some(format!("listen = \"{port}\""));
    setup.write(&[("north", "a"), ("south", "b")]);
    let answer = setup.reload().await;
    let said = String::from_utf8(answer.stdout).unwrap();
    assert!(!answer.status.success(), "{said}");
    assert!(said.contains("cannot listen at"), "{said}");
    assert_eq!((north.connections(), south.connections()), (1, 1));

    // Where it shows only after something was taken down, the gateway goes
    // back: here the OPC UA server and north are to listen at one port, and
    // the user's certificate of the old configuration is gone.
    let user = setup.folder.join("operator.der");
    let other = setup.folder.join("other.der");
    std::fs::rename(&user, &other).unwrap();
    setup.user = "other.der";
    setup.north_is = Some(format!("listen = \"{}\"", setup.opcua));
    setup.write(&[("north", "a"), ("south", "b")]);
    let answer = setup.reload().await;
    let said = String::from_utf8(answer.stdout).unwrap();
    assert!(!answer.status.success(), "{said}");
    assert!(said.contains("OPC UA: cannot listen"), "{said}");
    assert!(said.contains("could not be started again"), "{said}");
    until("north is back", || north.connections() == 2).await;
    assert_eq!(south.connections(), 1, "{}", setup.log());
    assert!(gateway.0.try_wait().unwrap().is_none(), "{}", setup.log());

    // With the files put right, the server is started again.
    std::fs::rename(&other, &user).unwrap();
    setup.user = "operator.der";
    setup.north_is = None;
    setup.write(&[("north", "a"), ("south", "b")]);
    let answer = setup.reload().await;
    let said = String::from_utf8(answer.stdout).unwrap();
    assert!(said.contains("the OPC UA server is started"), "{said}");
    let url = format!("opc.tcp://127.0.0.1:{}/", setup.opcua.port());
    let (_client, session) = common::session(&setup.folder, &url, &operator).await;
    let (told, mut values) = mpsc::unbounded_channel();
    subscribe(&session, &[("south", "b")], told).await;
    assert_eq!(next(&mut values, "b").await, 1);

    // A partner that is taken out and put back leaves the other alone.
    let north_only = [("north", "a")];
    setup.write(&[("north", "a"), ("south", "b")]);
    let both = std::fs::read_to_string(setup.folder.join("gateway.toml")).unwrap();
    let one = &both[..both.rfind("[[partner]]").unwrap()];
    std::fs::write(setup.folder.join("gateway.toml"), one).unwrap();
    std::fs::write(
        setup.folder.join("points.csv"),
        format!(
            "partner,domain,name,type\n{},{DOMAIN},{},state\n",
            north_only[0].0, north_only[0].1
        ),
    )
    .unwrap();
    let before = north.connections();
    let answer = setup.reload().await;
    let said = String::from_utf8(answer.stdout).unwrap();
    assert!(said.contains("partner south is disconnected"), "{said}");
    setup.write(&[("north", "a"), ("south", "b")]);
    let answer = setup.reload().await;
    let said = String::from_utf8(answer.stdout).unwrap();
    assert!(said.contains("partner south is connected to"), "{said}");
    until("south is back", || south.connections() == 2).await;
    assert_eq!(north.connections(), before, "{}", setup.log());
}

/// A partner is connected before it has any point, and what it lists is put
/// where the configuration UI adds points from.
#[tokio::test(flavor = "multi_thread")]
async fn names_are_listed_before_there_are_points() {
    let setup = prepared("names");
    common::operator(&setup.folder);
    // The partners have points; the gateway's list has none yet.
    setup.write(&[("north", "a"), ("south", "b")]);
    let (north, south) = (setup.simulator("north"), setup.simulator("south"));
    north.listen(&setup.north.to_string()).await.unwrap();
    setup.write(&[]);
    let exchange = Exchange::new(setup.folder.join("exchange"));
    // What was listed before a start is not forgotten by it.
    std::fs::write(
        setup.folder.join("exchange/names.json"),
        r#"[{"partner":"south","offered":[["OLD","kept"]],"missing":[]},
            {"partner":"gone","offered":[["OLD","dropped"]],"missing":[]}]"#,
    )
    .unwrap();
    let _gateway = start(&setup);
    let listed = |partner: &str, domain: &str, name: &str| {
        let wanted = (domain.to_owned(), name.to_owned());
        let names = exchange.names();
        names
            .iter()
            .any(|each| each.partner == partner && each.offered.contains(&wanted))
    };
    until("north is listed", || listed("north", DOMAIN, "a")).await;
    // South cannot be reached yet, and a partner of another time is not
    // carried along.
    assert!(listed("south", "OLD", "kept"), "{:?}", exchange.names());
    assert!(!listed("gone", "OLD", "dropped"), "{:?}", exchange.names());
    south.listen(&setup.south.to_string()).await.unwrap();
    until("south is listed", || listed("south", DOMAIN, "b")).await;

    // The connection stays, and reads a point once it is configured.
    sleep(Duration::from_secs(3)).await;
    assert_eq!(
        (north.connections(), south.connections()),
        (1, 1),
        "{}",
        setup.log()
    );
    setup.write(&[("north", "a")]);
    let answer = setup.reload().await;
    assert!(answer.status.success(), "{}", setup.log());
    until("north is read", || north.sending() > 0).await;
}
