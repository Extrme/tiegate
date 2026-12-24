use tase2_ber::BitString;
use tase2_mms::data::Float;
use tase2_mms::variable::DataAccessError;

use super::*;

const DOMAIN: &str = "D";

fn point(n: usize) -> ObjectName {
    ObjectName::domain(DOMAIN, format!("p{n}"))
}

fn report_variables() -> Vec<ObjectName> {
    vec![ObjectName::domain(DOMAIN, CONDITIONS)]
}

fn set_name() -> ObjectName {
    ObjectName::domain(DOMAIN, "TieGate_1")
}

/// Points 0 to 99 in one data set.
fn points() -> Points {
    let data_set = DataSet {
        name: set_name(),
        report_variables: report_variables(),
        points: (0..100).map(point).collect(),
        states: false,
    };
    let kinds = (0..100).map(|n| (point(n), PointKind::Real));
    Points::new(kinds, &[data_set], Layout::default())
}

fn value(number: f32) -> AccessResult {
    Ok(Data::Float(Float::Single(number)))
}

/// The detected conditions, with `bit` set.
fn conditions(bit: usize) -> AccessResult {
    let mut bits = BitString::zeros(5);
    bits.set(bit, true);
    Ok(Data::BitString(bits))
}

/// A report of the whole data set: each point's number, but `changed` one up.
fn report(bit: usize, changed: Option<usize>) -> InformationReport {
    let mut results = vec![conditions(bit)];
    results.extend((0..100_u16).map(|n| {
        let more = u16::from(changed == Some(usize::from(n)));
        value(f32::from(n + more))
    }));
    InformationReport {
        variables: Variables::List(set_name()),
        results,
    }
}

#[test]
fn one_change_among_a_hundred_points_is_one_update() {
    let mut points = points();
    let first = points.report(&report(1, None)).unwrap();
    assert_eq!(first.updates.len(), 100);
    assert!(first.updates.iter().all(|u| u.cause == Cause::Integrity));

    let taken = points.report(&report(2, Some(42))).unwrap();
    assert_eq!(taken.updates.len(), 1);
    let update = &taken.updates[0];
    assert_eq!(update.point, point(42));
    assert_eq!(update.data.value, Number::Real(43.0));
    assert_eq!(update.cause, Cause::Change);
    assert_eq!(taken.points.len(), 100);
    // The same report again tells nothing.
    assert_eq!(points.report(&report(2, Some(42))).unwrap().updates, []);
}

#[test]
fn a_report_of_what_changed_alone_is_taken() {
    let mut points = points();
    points.report(&report(1, None)).unwrap();
    let named = InformationReport {
        variables: Variables::Each(vec![report_variables()[0].clone(), point(7)]),
        results: vec![conditions(0), value(1000.0)],
    };
    let taken = points.report(&named).unwrap();
    assert_eq!(taken.updates.len(), 1);
    assert_eq!(taken.updates[0].cause, Cause::Interval);
}

#[test]
fn the_cause_is_what_the_partner_detected() {
    for (bit, expected) in [
        (0, Cause::Interval),
        (1, Cause::Integrity),
        (2, Cause::Change),
        (3, Cause::Change),
    ] {
        let taken = points().report(&report(bit, None)).unwrap();
        assert_eq!(taken.updates[0].cause, expected, "bit {bit}");
    }
    // A partner that says nothing of it.
    let named = InformationReport {
        variables: Variables::Each(vec![point(1)]),
        results: vec![value(1.0)],
    };
    let taken = points().report(&named).unwrap();
    assert_eq!(taken.updates[0].cause, Cause::Change);
}

#[test]
fn what_does_not_fit_is_refused_or_counted() {
    let mut points = points();
    let mut unknown = report(2, None);
    unknown.variables = Variables::List(ObjectName::domain(DOMAIN, "Other"));
    assert_eq!(points.report(&unknown), Err(ReportError::UnknownDataSet));
    let mut short = report(2, None);
    short.results.pop();
    assert_eq!(
        points.report(&short),
        Err(ReportError::WrongCount {
            expected: 101,
            got: 100
        })
    );

    let mut named = InformationReport {
        variables: Variables::Each(vec![point(1), point(2), point(200)]),
        results: vec![
            Err(DataAccessError(10)),
            Ok(Data::Boolean(true)),
            value(1.0),
        ],
    };
    let taken = points.report(&named).unwrap();
    assert_eq!(taken.updates, []);
    assert_eq!((taken.refused, taken.unreadable, taken.unknown), (1, 1, 1));

    named.results.pop();
    assert_eq!(
        points.report(&named),
        Err(ReportError::Unmatched {
            expected: 3,
            got: 2
        })
    );
}

/// Two state points in a data set of their own, after the report variables.
fn switches() -> Points {
    let data_set = DataSet {
        name: set_name(),
        report_variables: report_variables(),
        points: vec![point(1), point(2)],
        states: true,
    };
    let kinds = [1, 2].map(|n| (point(n), PointKind::State));
    Points::new(kinds, &[data_set], Layout::default())
}

fn state(byte: u8) -> AccessResult {
    Ok(Data::BitString(BitString::from_byte(byte)))
}

fn named(variables: &[ObjectName], results: Vec<AccessResult>) -> InformationReport {
    InformationReport {
        variables: Variables::Each(variables.to_vec()),
        results,
    }
}

#[test]
fn a_state_change_the_partner_tells_of_is_never_left_out() {
    let closed = || state(0b1000_0000);
    let count = |points: &mut Points, report: &InformationReport| {
        points.report(report).unwrap().updates.len()
    };
    let mut points = switches();
    // Sent again because it changed, and changed back in between.
    let one = named(&[point(1)], vec![closed()]);
    assert_eq!(count(&mut points, &one), 1);
    assert_eq!(count(&mut points, &one), 1);
    // Three changes in one report.
    let thrice = named(
        &[point(1), point(1), point(1)],
        vec![state(0x40), state(0x40), closed()],
    );
    assert_eq!(count(&mut points, &thrice), 3);
    // A whole data set does not say which changed, however it is named.
    let members = [report_variables()[0].clone(), point(1), point(2)];
    let results = vec![conditions(2), closed(), closed()];
    assert_eq!(count(&mut points, &named(&members, results.clone())), 1);
    assert_eq!(count(&mut points, &named(&members, results)), 0);
    // Nor does an integrity report tell of a change.
    let checked = named(
        &[report_variables()[0].clone(), point(1)],
        vec![conditions(1), closed()],
    );
    assert_eq!(count(&mut points, &checked), 0);
}

#[test]
fn after_a_loss_or_a_refusal_the_next_value_is_told() {
    let mut points = points();
    points.report(&report(1, None)).unwrap();
    points.forget();
    assert_eq!(points.report(&report(1, None)).unwrap().updates.len(), 100);

    let refused = named(&[point(7)], vec![Err(DataAccessError(10))]);
    assert_eq!(points.report(&refused).unwrap().refused, 1);
    assert_eq!(points.report(&report(1, None)).unwrap().updates.len(), 1);
}

/// A closed switch with a time of `millis` after second 100; `flags` are its
/// other bits.
fn fine(millis: i64, flags: u8) -> Data {
    Data::Structure(vec![
        Data::Structure(vec![Data::Integer(100), Data::Integer(millis)]),
        Data::BitString(BitString::from_byte(0x80 | flags)),
    ])
}

fn counted(counter: u64) -> Data {
    Data::Structure(vec![
        Data::BitString(BitString::from_byte(0x80)),
        Data::Unsigned(counter),
    ])
}

#[test]
fn a_state_report_sent_twice_is_told_once_where_time_or_counter_show_it() {
    for (one, next) in [(fine(1, 0), fine(2, 0)), (counted(1), counted(2))] {
        let mut points = switches();
        let mut count = |value: &Data| {
            let report = named(&[point(1)], vec![Ok(value.clone())]);
            points.report(&report).unwrap().updates.len()
        };
        assert_eq!(count(&one), 1);
        assert_eq!(count(&one), 0, "{one:?}");
        // Changed and changed back, as the new time or counter says.
        assert_eq!(count(&next), 1, "{next:?}");
    }
}

#[test]
fn a_state_value_that_may_be_a_change_and_back_is_told_again() {
    let whole = Data::Structure(vec![
        Data::Integer(100),
        Data::BitString(BitString::from_byte(0x80)),
    ]);
    // Bit 7: the partner does not vouch for the time.
    let unvouched = fine(1, 0x01);
    for value in [whole, fine(0, 0), unvouched] {
        let mut points = switches();
        for _ in 0..2 {
            let report = named(&[point(1)], vec![Ok(value.clone())]);
            let updates = points.report(&report).unwrap().updates;
            assert_eq!(updates.len(), 1, "{value:?}");
        }
    }
    // A report that holds a point twice tells two changes, whatever they show.
    let twice = vec![Ok(fine(1, 0)), Ok(fine(1, 0))];
    let report = named(&[point(1), point(1)], twice);
    assert_eq!(switches().report(&report).unwrap().updates.len(), 2);
}

#[test]
fn a_change_of_quality_alone_counts_and_no_number_is_the_same_as_itself() {
    let mut points = points();
    let held = |flags| {
        let parts = vec![
            Data::Float(Float::Single(1.0)),
            Data::BitString(BitString::from_byte(flags)),
        ];
        named(&[point(1)], vec![Ok(Data::Structure(parts))])
    };
    for flags in [0x00, 0x10] {
        assert_eq!(points.report(&held(flags)).unwrap().updates.len(), 1);
    }
    let none = named(&[point(2)], vec![value(f32::NAN)]);
    assert_eq!(points.report(&none).unwrap().updates.len(), 1);
    assert_eq!(points.report(&none).unwrap().updates, []);
}

#[test]
fn a_read_leaves_alone_what_a_report_has_told() {
    let mut points = points();
    let results: Vec<AccessResult> = report(2, None).results;
    let newer = HashSet::from([point(3)]);
    let taken = points.read(&set_name(), &results, &newer).unwrap();
    assert_eq!(taken.updates.len(), 99);
    assert!(taken.updates.iter().all(|u| u.cause == Cause::Read));
    assert!(taken.updates.iter().all(|u| u.point != point(3)));
}
