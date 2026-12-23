use std::path::{Path, PathBuf};
use std::time::Duration;

use gw_core::config::{self, Endpoint, PointKind, Problem, Security, Tase2Version};
use gw_core::point::PointId;

/// A folder of its own for one test, with the files given.
fn folder(test: &str, files: &[(&str, &str)]) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
    std::fs::create_dir_all(&folder).unwrap();
    for (name, content) in files {
        std::fs::write(folder.join(name), content).unwrap();
    }
    folder
}

const CERTIFICATE: &str = "-----BEGIN CERTIFICATE-----\ninvented\n-----END CERTIFICATE-----\n";
const KEY: &str = "-----BEGIN PRIVATE KEY-----\ninvented\n-----END PRIVATE KEY-----\n";

fn problems(test: &str, toml: &str, points: &str) -> Vec<(String, Option<u64>, String)> {
    let folder = folder(
        test,
        &[
            ("gateway.toml", toml),
            ("points.csv", points),
            ("cert.pem", CERTIFICATE),
            ("key.pem", KEY),
        ],
    );
    let problems = config::load(&folder.join("gateway.toml")).unwrap_err();
    problems
        .into_iter()
        .map(
            |Problem {
                 file,
                 line,
                 message,
             }| {
                let file = file.file_name().unwrap().to_string_lossy().into_owned();
                (file, line, message)
            },
        )
        .collect()
}

#[test]
fn everything_a_partner_can_be_told_is_read() {
    let toml = r#"points = "points.csv"

[[partner]]
name = "north"
tase2_version = "1996-08"
bilateral_table_id = "TABLE_1"
listen = "0.0.0.0:102"
local = { ap_title = "1.3.9999.1", ae_qualifier = 12, t_selector = "000A" }

[partner.remote]
s_selector = "0102"
p_selector = ""

[partner.tls]
certificate = "cert.pem"
key = "key.pem"
ca = "cert.pem"

[partner.limits]
request_timeout_s = 5
backoff_longest_s = 30
max_message = 8192
max_outstanding = 3

[[partner]]
name = "south"
tase2_version = "2000-08"
bilateral_table_id = "TABLE_2"
connect = "south.invalid:102"
insecure_without_tls = true
"#;
    let points = "type, name, domain, partner\n\
                  real, voltage, D, north\n\
                  discrete, tap, D, north\n\
                  state, breaker, , south\n";
    let folder = folder(
        "full",
        &[
            ("gateway.toml", toml),
            ("points.csv", points),
            ("cert.pem", CERTIFICATE),
            ("key.pem", KEY),
        ],
    );
    let config = config::load(&folder.join("gateway.toml")).unwrap();

    let north = &config.partners[0];
    assert_eq!(north.version, Tase2Version::V1996_08);
    assert_eq!(
        north.endpoint,
        Endpoint::Listen("0.0.0.0:102".parse().unwrap())
    );
    assert_eq!(north.local.ap_title, Some("1.3.9999.1".parse().unwrap()));
    assert_eq!(north.local.ae_qualifier, Some(12));
    assert_eq!(north.local.t_selector, [0x00, 0x0a]);
    assert_eq!(north.remote.s_selector, [1, 2]);
    assert!(north.remote.p_selector.is_empty());
    assert_eq!(
        north.security,
        Security::Tls {
            certificate: folder.join("cert.pem"),
            key: folder.join("key.pem"),
            ca: folder.join("cert.pem"),
        }
    );
    assert_eq!(north.limits.request_timeout, Duration::from_secs(5));
    assert_eq!(north.limits.backoff_longest, Duration::from_secs(30));
    assert_eq!(north.limits.backoff_first, Duration::from_secs(1));
    assert_eq!(north.limits.max_message, 8192);
    assert_eq!(north.limits.max_outstanding, 3);

    let south = &config.partners[1];
    assert_eq!(
        south.endpoint,
        Endpoint::Connect("south.invalid:102".into())
    );
    assert_eq!(south.security, Security::Plain);

    let ids: Vec<_> = config.points.iter().map(|p| (&p.id, p.kind)).collect();
    assert_eq!(
        ids,
        [
            (&PointId::new("north", "D", "voltage"), PointKind::Real),
            (&PointId::new("north", "D", "tap"), PointKind::Discrete),
            (&PointId::new("south", "", "breaker"), PointKind::State),
        ]
    );
    assert_eq!(config.warnings().len(), 1);
}

#[test]
fn every_problem_of_both_files_is_reported_at_once() {
    let toml = r#"points = "points.csv"
colour = "blue"

[[partner]]
name = "north"
tase2_version = "2004"
connect = "nowhere"
[partner.tls]
certificate = "missing.pem"
key = "cert.pem"
ca = "-----BEGIN CERTIFICATE-----"

[[partner]]
name = "north"
tase2_version = "2000-08"
bilateral_table_id = "T"
connect = "a:102"
listen = "0.0.0.0:102"
"#;
    let points = "partner,domain,name,type\n\
                  north,D,a,real\n\
                  north,D,a,real\n\
                  west,D,b,real\n\
                  north,D,c,float\n\
                  north,D,,state\n\
                  north,D\n";
    let found = problems("many", toml, points);
    let expected = [
        ("gateway.toml", Some(6), "tase2_version is"),
        ("gateway.toml", Some(4), "bilateral_table_id is missing"),
        ("gateway.toml", Some(7), "connect must be host:port"),
        ("gateway.toml", Some(9), "certificate:"),
        ("gateway.toml", Some(10), "no PEM file"),
        ("gateway.toml", Some(11), "not its content"),
        ("gateway.toml", Some(14), "used by another partner"),
        (
            "gateway.toml",
            Some(13),
            "exactly one of connect and listen",
        ),
        ("gateway.toml", Some(13), "insecure_without_tls"),
        ("gateway.toml", Some(2), "unknown key colour"),
        ("points.csv", Some(3), "there already, on line 2"),
        ("points.csv", Some(4), "no partner is called west"),
        ("points.csv", Some(5), "unknown type float"),
        ("points.csv", Some(6), "has no name"),
        ("points.csv", Some(7), "found record with 2 fields"),
    ];
    for ((file, line, message), (expected_file, expected_line, part)) in found.iter().zip(expected)
    {
        assert_eq!(
            (file.as_str(), *line),
            (expected_file, expected_line),
            "{message}"
        );
        assert!(message.contains(part), "{message} lacks {part}");
    }
    assert_eq!(found.len(), expected.len(), "{found:#?}");
}

#[test]
fn a_damaged_file_names_the_line_and_not_the_content() {
    let toml = "points = \"points.csv\"\n\n[[partner]]\npassword = \"hunter2\n";
    let found = problems("damaged", toml, "");
    assert!(!found.is_empty());
    assert_eq!(found[0].1, Some(4));
    for (_, _, message) in &found {
        assert!(!message.contains("hunter2"), "{message}");
    }
}

#[test]
fn a_secret_written_into_the_file_is_not_repeated() {
    let toml = "points = \"points.csv\"\npassword = \"hunter2\"\n[[partner]]\n\
                name = \"north\"\nkey = \"hunter2\"\n";
    let found = problems("secret", toml, "partner,domain,name,type\n");
    assert!(
        found
            .iter()
            .any(|(_, _, m)| m.contains("unknown key password"))
    );
    for (_, _, message) in &found {
        assert!(!message.contains("hunter2"), "{message}");
    }
}

#[test]
fn the_example_configuration_is_in_order() {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/gateway.example.toml");
    let config = config::load(&example).unwrap();
    assert_eq!(config.points.len(), 3);
}

#[test]
fn what_is_not_there_is_said() {
    let found = problems("empty", "", "");
    let messages: Vec<_> = found.iter().map(|(_, _, m)| m.as_str()).collect();
    assert_eq!(messages, ["points is missing", "there is no [[partner]]"]);

    let toml = "points = \"points.csv\"\n[[partner]]\n";
    let found = problems("bare", toml, "partner,domain,name\n");
    assert!(
        found
            .iter()
            .any(|(_, _, m)| m == "partner: name is missing")
    );
    assert!(found.iter().any(|(_, _, m)| m == "column type is missing"));

    let found = problems("no-list", "points = \"nowhere.csv\"\n[[partner]]\n", "");
    assert!(
        found
            .iter()
            .any(|(file, _, m)| file == "nowhere.csv" && m.contains("cannot be read")),
        "{found:#?}"
    );

    let missing = config::load(Path::new("no/such/gateway.toml")).unwrap_err();
    assert_eq!(missing.len(), 1);
}
