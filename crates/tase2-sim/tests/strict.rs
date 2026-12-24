//! The simulator is not lenient where leniency would hide a client's fault.
//! All names and values are invented.

mod common;

use std::time::Duration;

use common::{DOMAIN, LIMIT, Setup, active, next, point, points, setup, until};
use tase2_client::point::Number;
use tase2_client::session::{Event, associate};
use tase2_mms::connection::Connection;
use tase2_mms::data::Data;
use tase2_mms::variable::ObjectName;
use tase2_mms::variable_list::Deletion;
use tase2_sim::Simulator;
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

fn invented(test: &str, reports: &str) -> Setup {
    let mut list = points("real", 2, "real");
    list.extend(points("switch", 1, "state"));
    let more = format!("connect = \"127.0.0.1:102\"\n[partner.reports]\n{reports}");
    setup(test, &more, &list)
}

/// An association on which anything can be asked.
async fn raw(setup: &Setup) -> (Simulator, Connection) {
    let simulator = setup.simulator();
    let address = simulator.listen("127.0.0.1:0").await.unwrap();
    let stream = TcpStream::connect(address).await.unwrap();
    let connection = associate(stream, false, &setup.settings()).await.unwrap();
    (simulator, connection)
}

/// The fields of a transfer set as the client writes them.
fn fields(data_set: &str, enabled: bool) -> Vec<Data> {
    let name = Data::Structure(vec![
        Data::Integer(1),
        Data::VisibleString(DOMAIN.into()),
        Data::VisibleString(data_set.into()),
    ]);
    let mut conditions = tase2_ber::BitString::zeros(5);
    conditions.set(2, true);
    let mut fields = vec![name];
    fields.extend([0, 0, 60, 0, 0].map(Data::Integer));
    fields.push(Data::BitString(conditions));
    fields.extend([false, false, true, true, enabled].map(Data::Boolean));
    fields.push(Data::Integer(0));
    fields
}

#[tokio::test]
async fn a_transfer_set_takes_only_all_its_fields_and_keeps_its_data_set() {
    let setup = invented("strict", "");
    let (simulator, connection) = raw(&setup).await;
    let handle = &connection.handle;
    let set = ObjectName::domain(DOMAIN, "Transfers_1");
    let list = ObjectName::domain(DOMAIN, "list");
    handle.define_list(&list, &[point("real0")]).await.unwrap();
    let write = |value: Vec<Data>| handle.write(&set, Data::Structure(value));

    let mut short = fields("list", true);
    short.pop();
    let mut mistyped = fields("list", true);
    mistyped[5] = Data::Boolean(true);
    for wrong in [vec![Data::Boolean(true)], short, mistyped] {
        assert!(write(wrong).await.unwrap().is_err());
    }
    assert_eq!(simulator.sending(), 0);

    write(fields("list", true)).await.unwrap().unwrap();
    assert!(write(fields("list", true)).await.unwrap().is_err());
    assert_eq!(simulator.sending(), 1);
    let removal = handle.delete_list(&list).await.unwrap();
    assert_eq!(removal, Deletion::NotDeletable);

    write(fields("list", false)).await.unwrap().unwrap();
    assert_eq!(simulator.sending(), 0);
    assert_eq!(handle.delete_list(&list).await.unwrap(), Deletion::Deleted);
}

/// A change that waits out its buffer time must not come after the whole set,
/// which shows a newer one already.
#[tokio::test]
async fn an_integrity_report_does_not_overtake_waiting_changes() {
    let setup = invented("integrity", "buffer_time_s = 3\nintegrity_s = 1\n");
    let (simulator, mut session, _) = setup.dialling().await;
    active(&mut session).await;
    for state in [2, 1] {
        assert!(simulator.set(&point("switch0"), Number::State(state)));
    }
    let mut states = Vec::new();
    let listening = async {
        loop {
            next(&mut session, |event| {
                if let Event::Updates(updates) = event {
                    let ours = updates.iter().filter(|u| u.point == point("switch0"));
                    states.extend(ours.map(|u| u.data.value));
                }
                Some(())
            })
            .await;
        }
    };
    // Past the time the changes are collected.
    let _ = timeout(Duration::from_millis(4500), listening).await;
    assert_eq!(states, [2, 1].map(Number::State));
    assert_eq!(simulator.lost_changes(), 0);
}

#[tokio::test]
async fn a_session_that_is_given_up_leaves_no_transfer_set_sending() {
    let setup = invented("given-up", "buffer_time_s = 0\n");
    let (simulator, mut session, _) = setup.dialling().await;
    active(&mut session).await;
    assert!(simulator.set(&point("real1"), Number::Real(1.0)));
    until(&mut session, |update| update.point == point("real1")).await;
    drop(session);
    let stopped = async {
        while simulator.sending() > 0 {
            sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(LIMIT, stopped).await.unwrap();
}
