//! The MMS services against libIEC61850's example server and client, running as
//! separate programs. Ignored unless asked for; see
//! `scripts/build-libiec61850.sh`.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use tase2_ber::Oid;
use tase2_mms::connection::{self, Options};
use tase2_mms::data::{Data, Float};
use tase2_mms::identify::{self, Identity};
use tase2_mms::initiate::{Limits, service};
use tase2_mms::link::{self, Link};
use tase2_mms::name_list::{NameClass, Scope};
use tase2_mms::partner;
use tase2_mms::pdu::Pdu;
use tase2_mms::variable::{DataAccessError, ObjectName, TypeSpec, Variables};
use tase2_mms::variable_list::Deletion;
use tase2_mms::{MmsError, ServiceError};
use tase2_osi::association::{Association, AssociationConfig, OsiAddress, Received};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

/// Longest we wait for the server in any one step.
const PATIENCE: Duration = Duration::from_secs(10);

/// The names libIEC61850's programs use unless told otherwise.
fn address(ap_title: &[u32]) -> OsiAddress {
    OsiAddress {
        ap_title: Some(Oid::new(ap_title).unwrap()),
        ae_qualifier: Some(12),
        ..OsiAddress::default()
    }
}

fn called_config() -> AssociationConfig {
    AssociationConfig {
        local: address(&[1, 1, 1, 999, 1]),
        remote: address(&[1, 1, 1, 999]),
        ..AssociationConfig::default()
    }
}

/// A program of libIEC61850 that is stopped when the test ends, however it ends.
struct Server {
    process: Child,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Server {
    async fn start() -> Self {
        let directory = std::env::var_os("LIBIEC61850_DIR")
            .expect("LIBIEC61850_DIR is not set, see scripts/build-libiec61850.sh");
        let program = PathBuf::from(directory)
            .join("examples/server_example_basic_io/server_example_basic_io");
        let port = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let process = Command::new(program)
            .arg(port.to_string())
            .stdout(Stdio::null())
            .spawn()
            .expect("the example server does not start");
        Self { process, port }
    }

    async fn associate(&self) -> Link<TcpStream> {
        self.associate_with(Limits::default()).await
    }

    /// Asks for an association, a few times: the example server now and then
    /// resets a new connection, for a reason we do not know.
    async fn associate_with(&self, limits: Limits) -> Link<TcpStream> {
        let config = AssociationConfig {
            local: address(&[1, 1, 1, 999]),
            remote: address(&[1, 1, 1, 999, 1]),
            ..AssociationConfig::default()
        };
        let mut failed = None;
        for _ in 0..5 {
            let stream = self.connect().await;
            let asking = link::connect(stream, &config, &limits);
            match timeout(PATIENCE, asking).await.expect("no answer") {
                Ok(link) => return link,
                Err(error) => failed = Some(error),
            }
            sleep(Duration::from_millis(500)).await;
        }
        panic!("association: {failed:?}");
    }

    async fn connect(&self) -> TcpStream {
        for _ in 0..100 {
            if let Ok(stream) = TcpStream::connect(("127.0.0.1", self.port)).await {
                return stream;
            }
            sleep(Duration::from_millis(50)).await;
        }
        panic!("the example server does not listen");
    }
}

async fn exchange(link: &mut Link<TcpStream>, request: Pdu) -> Pdu {
    link.association.send(&request.encode()).await.unwrap();
    let received = timeout(PATIENCE, link.association.recv())
        .await
        .expect("silence")
        .unwrap();
    let Received::Data(answer) = received else {
        panic!("{received:?}");
    };
    Pdu::decode(&answer).unwrap()
}

/// A variable of the example server.
fn item(name: &str) -> ObjectName {
    ObjectName::domain("simpleIOGenericIO", name)
}

#[tokio::test]
#[ignore = "needs libIEC61850"]
async fn their_server_is_read_written_and_asked_for_types() {
    let server = Server::start().await;
    let running = connection::spawn(server.associate().await, Options::default());
    let handle = &running.handle;

    // One of several does not exist: the others still arrive.
    let results = handle
        .read(&[
            item("GGIO1$MX$AnIn1$mag$f"),
            item("GGIO1$ST$NoSuchThing$stVal"),
            item("GGIO1$ST$Ind1$stVal"),
        ])
        .await
        .unwrap();
    let [
        Ok(Data::Float(Float::Single(_))),
        Err(missing),
        Ok(Data::Boolean(_)),
    ] = results.as_slice()
    else {
        panic!("{results:?}");
    };
    assert_eq!(*missing, DataAccessError::NON_EXISTENT);

    let analog = handle.variable_type(&item("GGIO1$MX$AnIn1")).await.unwrap();
    let TypeSpec::Structure(components) = &analog.type_spec else {
        panic!("{analog:?}");
    };
    let names: Vec<_> = components
        .iter()
        .filter_map(|(name, _)| name.as_deref())
        .collect();
    assert_eq!(names, ["mag", "q", "t"]);

    let described = item("GGIO1$DC$NamPlt$d");
    let text = Data::VisibleString("written by TieGate".to_owned());
    assert_eq!(
        handle.write(&described, text.clone()).await.unwrap(),
        Ok(())
    );
    let read = handle.read(std::slice::from_ref(&described)).await.unwrap();
    assert_eq!(read, [Ok(text)]);
    let refused = handle
        .write(&item("GGIO1$ST$Ind1$stVal"), Data::Boolean(true))
        .await
        .unwrap();
    assert_eq!(refused, Err(DataAccessError::ACCESS_DENIED));

    handle.conclude().await.unwrap();
}

#[tokio::test]
#[ignore = "needs libIEC61850"]
async fn a_list_is_defined_read_and_deleted_on_their_server() {
    let server = Server::start().await;
    let running = connection::spawn(server.associate().await, Options::default());
    let handle = &running.handle;
    let list = item("LLN0$TieGate_test");
    let members = [
        item("GGIO1$ST$Ind1$stVal"),
        item("GGIO1$MX$AnIn1$mag$f"),
        item("GGIO1$MX$AnIn2$mag$f"),
    ];

    handle.define_list(&list, &members).await.unwrap();
    let attributes = handle.list_attributes(&list).await.unwrap();
    assert!(attributes.deletable);
    assert_eq!(attributes.members, members);
    let values = handle.read_list(&list).await.unwrap();
    assert!(
        matches!(
            values.as_slice(),
            [Ok(Data::Boolean(_)), Ok(Data::Float(_)), Ok(Data::Float(_))]
        ),
        "{values:?}"
    );

    // The name is taken, and a member that does not exist is not accepted. The
    // errors tell the two apart: of definitions, "object exists" and "object
    // undefined".
    let again = handle.define_list(&list, &members).await;
    let exists = ServiceError { class: 2, code: 5 };
    assert!(
        matches!(&again, Err(MmsError::Service(error)) if *error == exists),
        "{again:?}"
    );
    let missing = [item("GGIO1$ST$NoSuchThing$stVal")];
    let refused = handle
        .define_list(&item("LLN0$TieGate_other"), &missing)
        .await;
    let undefined = ServiceError { class: 2, code: 1 };
    assert!(
        matches!(&refused, Err(MmsError::Service(error)) if *error == undefined),
        "{refused:?}"
    );

    assert_eq!(handle.delete_list(&list).await.unwrap(), Deletion::Deleted);
    assert_eq!(handle.delete_list(&list).await.unwrap(), Deletion::NotFound);

    // One the server came with stays.
    let theirs = handle
        .name_list(
            NameClass::VariableLists,
            Scope::Domain("simpleIOGenericIO".to_owned()),
        )
        .await
        .unwrap();
    let built_in = item(theirs.first().expect("no list of their own"));
    assert!(!handle.list_attributes(&built_in).await.unwrap().deletable);
    assert_eq!(
        handle.delete_list(&built_in).await.unwrap(),
        Deletion::NotDeletable
    );
    handle.conclude().await.unwrap();
}

/// Their reports of the IEC 61850 kind are information reports of a named
/// list, which is all of them we can make their server send.
#[tokio::test]
#[ignore = "needs libIEC61850"]
async fn their_report_is_received() {
    let server = Server::start().await;
    let mut running = connection::spawn(server.associate().await, Options::default());
    let handle = &running.handle;
    let domain = Scope::Domain("simpleIOGenericIO".to_owned());
    let names = handle
        .name_list(NameClass::Variables, domain)
        .await
        .unwrap();
    let control = names
        .iter()
        .find_map(|name| name.strip_suffix("$RptEna").filter(|c| c.contains("$RP$")))
        .expect("their server has no unbuffered report control block");

    for attribute in ["RptEna", "GI"] {
        let name = item(&format!("{control}${attribute}"));
        let written = handle.write(&name, Data::Boolean(true)).await.unwrap();
        assert_eq!(written, Ok(()), "{name}");
    }
    let report = timeout(Duration::from_secs(10), running.reports.recv())
        .await
        .expect("no report")
        .unwrap();
    assert!(matches!(report.variables, Variables::List(_)), "{report:?}");
    assert!(!report.results.is_empty());
    handle.conclude().await.unwrap();
}

/// Messages of 1 KiB make the server hand out its list of variables in many
/// parts.
#[tokio::test]
#[ignore = "needs libIEC61850"]
async fn their_long_list_of_names_is_read_in_parts() {
    let server = Server::start().await;
    let small = Limits {
        max_message: 1024,
        ..Limits::default()
    };
    let parted = connection::spawn(server.associate_with(small).await, Options::default());
    let whole = connection::spawn(server.associate().await, Options::default());
    let domain = Scope::Domain("simpleIOGenericIO".to_owned());

    let domains = parted
        .handle
        .name_list(NameClass::Domains, Scope::Vmd)
        .await
        .unwrap();
    assert_eq!(domains, ["simpleIOGenericIO"]);

    let in_parts = parted
        .handle
        .name_list(NameClass::Variables, domain.clone())
        .await
        .unwrap();
    let at_once = whole
        .handle
        .name_list(NameClass::Variables, domain)
        .await
        .unwrap();
    // At least three parts of 1 KiB.
    let size: usize = in_parts.iter().map(|name| name.len() + 2).sum();
    assert!(size > 2 * 1024, "{size}");
    assert_eq!(in_parts, at_once);
    assert!(in_parts.iter().any(|name| name == "GGIO1$MX$AnIn1$mag$f"));
}

/// The association stays up while no data flows, kept by identify, and then
/// concludes. `TIEGATE_SOAK_SECONDS` sets how long; an hour is the aim of the
/// task, the default covers two signs of life.
#[tokio::test]
#[ignore = "needs libIEC61850"]
async fn an_idle_association_stays_up_and_concludes() {
    let seconds = std::env::var("TIEGATE_SOAK_SECONDS")
        .map_or(70, |value| value.parse().expect("a number of seconds"));
    let server = Server::start().await;
    let running = connection::spawn(server.associate().await, Options::default());

    sleep(Duration::from_secs(seconds)).await;
    assert!(!running.task.is_finished(), "the association ended");
    let identity = running.handle.request(identify::request()).await.unwrap();
    assert!(Identity::from_response(&identity).is_ok());

    timeout(PATIENCE, running.handle.conclude())
        .await
        .expect("no conclude")
        .unwrap();
    running.task.await.unwrap().unwrap();
}

/// The other direction: their asynchronous example client connects to us, asks
/// for things we do not offer, concludes and releases.
#[tokio::test]
#[ignore = "needs libIEC61850"]
async fn their_client_gets_a_clean_answer_to_everything() {
    let directory = std::env::var_os("LIBIEC61850_DIR")
        .expect("LIBIEC61850_DIR is not set, see scripts/build-libiec61850.sh");
    let program = PathBuf::from(directory)
        .join("examples/iec61850_client_example_async/client_example_async");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let _client = Server {
        process: Command::new(program)
            .args(["127.0.0.1", &port.to_string()])
            .stdout(Stdio::null())
            .spawn()
            .expect("the client does not start"),
        port,
    };
    let (stream, _) = timeout(PATIENCE, listener.accept())
        .await
        .expect("the client does not connect")
        .unwrap();
    let incoming = timeout(PATIENCE, Association::accept(stream, &called_config()))
        .await
        .expect("no request")
        .unwrap();
    let mut link = link::accept(incoming, &Limits::default()).await.unwrap();

    let identity = Identity {
        vendor: "TieGate".to_owned(),
        model: "test".to_owned(),
        revision: "0".to_owned(),
    };
    let (mut rejected, mut concluded) = (0, false);
    loop {
        match timeout(PATIENCE, link.association.recv())
            .await
            .expect("silence")
            .unwrap()
        {
            Received::Data(bytes) => {
                let request = Pdu::decode(&bytes).expect("a request we cannot read");
                let answer = partner::answer(&request, &identity).expect("a request");
                rejected += usize::from(matches!(answer, Pdu::Reject { .. }));
                concluded |= request == Pdu::ConcludeRequest;
                link.association.send(&answer.encode()).await.unwrap();
            }
            Received::ReleaseRequest => {
                link.association.release_response().await.unwrap();
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(rejected > 0 && concluded, "{rejected} {concluded}");
}

#[tokio::test]
#[ignore = "needs libIEC61850"]
async fn their_server_is_associated_identified_and_concluded() {
    let server = Server::start().await;
    let mut link = server.associate().await;
    let agreed = &link.negotiated;
    assert!((1..=5).contains(&agreed.max_outstanding), "{agreed:?}");
    assert!(agreed.max_message <= 64 * 1024, "{agreed:?}");
    assert!(agreed.peer_services.get(service::READ), "{agreed:?}");

    let request = Pdu::ConfirmedRequest {
        invoke_id: 300,
        modifiers: false,
        service: identify::request(),
    };
    let Pdu::ConfirmedResponse { invoke_id, service } = exchange(&mut link, request).await else {
        panic!("no identify answer");
    };
    assert_eq!(invoke_id, 300);
    let identity = Identity::from_response(&service).unwrap();
    assert!(!identity.vendor.is_empty(), "{identity:?}");

    assert_eq!(
        exchange(&mut link, Pdu::ConcludeRequest).await,
        Pdu::ConcludeResponse
    );
    link.association.release_request().await.unwrap();
    assert_eq!(
        timeout(PATIENCE, link.association.recv())
            .await
            .expect("silence")
            .unwrap(),
        Received::ReleaseResponse
    );
}
