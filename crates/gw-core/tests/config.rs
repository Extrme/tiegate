use std::path::{Path, PathBuf};
use std::time::Duration;

use gw_core::config::{self, Endpoint, Mapping, PointKind, Problem, Security, Tase2Version};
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
domain = "PARTNER_1"
listen = "0.0.0.0:102"
local = { ap_title = "1.3.9999.1", ae_qualifier = 12, t_selector = "000A" }

[partner.remote]
s_selector = "0102"
p_selector = ""

[partner.tls]
certificate = "cert.pem"
key = "key.pem"
ca = "cert.pem"
crl = "list.pem"
partner_name = "north.invalid"
expiry_warning_days = 60
reload_s = 5

[partner.limits]
request_timeout_s = 5
backoff_longest_s = 30
max_message = 8192
max_outstanding = 3

[partner.reports]
interval_s = 30
time_limit_s = 90
buffer_time_s = 0
integrity_s = 600

[[partner]]
name = "south"
tase2_version = "2000-08"
bilateral_table_id = "TABLE_2"
domain = "PARTNER_2"
data_set_prefix = "Second_"
discrete_time_first = true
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
            (
                "list.pem",
                "-----BEGIN X509 CRL-----\nAAAA\n-----END X509 CRL-----\n",
            ),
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
            crl: Some(folder.join("list.pem")),
            partner_name: Some("north.invalid".to_owned()),
            warn_before: Duration::from_secs(60 * 24 * 60 * 60),
            reload_every: Duration::from_secs(5),
        }
    );
    assert_eq!(north.limits.request_timeout, Duration::from_secs(5));
    assert_eq!(north.limits.backoff_longest, Duration::from_secs(30));
    assert_eq!(north.limits.backoff_first, Duration::from_secs(1));
    assert_eq!(north.limits.max_message, 8192);
    assert_eq!(north.limits.max_outstanding, 3);
    assert_eq!(north.reports.interval, Duration::from_secs(30));
    assert_eq!(north.reports.buffer_time, Duration::ZERO);
    assert_eq!(north.reports.time_limit, Duration::from_secs(90));
    assert_eq!(north.reports.integrity, Duration::from_secs(600));

    let south = &config.partners[1];
    assert_eq!(
        south.endpoint,
        Endpoint::Connect("south.invalid:102".into())
    );
    assert_eq!(south.security, Security::Plain);
    assert_eq!(south.domain, "PARTNER_2");
    assert_eq!(south.data_set_prefix.as_str(), "Second_");
    assert!(south.layout.discrete_time_first && !north.layout.discrete_time_first);
    assert_eq!(north.data_set_prefix.as_str(), "TieGate_");

    let ids: Vec<_> = config.points.iter().map(|p| (&p.id, p.kind)).collect();
    assert_eq!(
        ids,
        [
            (&PointId::new("north", "D", "voltage"), PointKind::Real),
            (&PointId::new("north", "D", "tap"), PointKind::Discrete),
            (&PointId::new("south", "", "breaker"), PointKind::State),
        ]
    );
    // North is waited for without a name, south is reached without TLS.
    assert_eq!(config.warnings().len(), 2);
    assert_eq!(config.state_change_limit, config::STATE_CHANGE_LIMIT);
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
        ("gateway.toml", Some(4), "domain is missing"),
        ("gateway.toml", Some(7), "connect must be host:port"),
        ("gateway.toml", Some(9), "certificate:"),
        ("gateway.toml", Some(10), "no PEM file"),
        ("gateway.toml", Some(11), "not its content"),
        ("gateway.toml", Some(14), "used by another partner"),
        ("gateway.toml", Some(13), "domain is missing"),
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
        ("points.csv", Some(7), "2 fields, where the header has 4"),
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

const PLAIN_PARTNER: &str = "points = \"points.csv\"\n[[partner]]\nname = \"north\"\n\
                             tase2_version = \"2000-08\"\nbilateral_table_id = \"T\"\ndomain = \"D\"\n\
                             connect = \"a:102\"\ninsecure_without_tls = true\n";

#[test]
fn lines_of_the_point_list_are_counted_as_an_editor_does() {
    // Windows line ends and blank lines.
    let points = "\r\npartner,domain,name,type\r\nnorth,D,a,real\r\n\r\n\r\n\
                  north,D,b,float\r\nnorth,D,a,real\r\nnorth,D\r\n";
    let found = problems("crlf", PLAIN_PARTNER, points);
    let lines: Vec<_> = found.iter().map(|(_, line, _)| *line).collect();
    assert_eq!(lines, [Some(6), Some(7), Some(8)], "{found:#?}");
    assert!(found[1].2.ends_with("on line 3"), "{}", found[1].2);
}

#[test]
fn one_mistake_does_not_hide_the_others() {
    // A misspelled column, and rows with mistakes in the other columns.
    let points = "partner,domian,name,type\nwest,D,,float\n";
    let found = problems("column", PLAIN_PARTNER, points);
    let messages: Vec<_> = found.iter().map(|(_, _, m)| m.as_str()).collect();
    for part in [
        "unknown column",
        "missing",
        "called west",
        "no name",
        "float",
    ] {
        assert!(
            messages.iter().any(|m| m.contains(part)),
            "{part}: {messages:?}"
        );
    }

    // Both kinds of security, and a missing file.
    let toml = format!(
        "{PLAIN_PARTNER}[partner.tls]\ncertificate = \"none.pem\"\n\
         key = \"key.pem\"\nca = \"cert.pem\"\n"
    );
    let found = problems("both", &toml, "partner,domain,name,type\nnorth,D,a,real\n");
    assert_eq!(found.len(), 2, "{found:#?}");

    // A partner without a name is one problem, not one for every point.
    let toml = PLAIN_PARTNER.replace("name = \"north\"\n", "");
    let found = problems(
        "unnamed",
        &toml,
        "partner,domain,name,type\nnorth,D,a,real\n",
    );
    assert_eq!(found.len(), 1, "{found:#?}");

    let toml = PLAIN_PARTNER.replace("\"a:102\"", "5");
    let found = problems(
        "number",
        &toml,
        "partner,domain,name,type\nnorth,D,a,real\n",
    );
    assert_eq!(found.len(), 1, "{found:#?}");
}

#[test]
fn a_partner_that_calls_over_tls_needs_the_name_its_certificate_carries() {
    let points = "partner,domain,name,type\nnorth,D,a,real\n";
    let tls = "[partner.tls]\ncertificate = \"cert.pem\"\nkey = \"key.pem\"\nca = \"cert.pem\"\n";
    let base = PLAIN_PARTNER.replace("insecure_without_tls = true\n", "");
    let listening = base.replace("connect = \"a:102\"", "listen = \"0.0.0.0:102\"");
    let found = |test: &str, toml: &str| {
        let files = [
            ("gateway.toml", toml),
            ("points.csv", points),
            ("cert.pem", CERTIFICATE),
            ("key.pem", KEY),
        ];
        let folder = folder(test, &files);
        let problems = config::load(&folder.join("gateway.toml")).err();
        let problems = problems.unwrap_or_default().into_iter();
        problems.map(|p| p.message).collect::<Vec<_>>()
    };
    // Where we dial, the host will do.
    assert_eq!(found("tls-dialled", &format!("{base}{tls}")), [""; 0]);

    let toml = format!("{base}{tls}");
    let files = [
        ("gateway.toml", toml.as_str()),
        ("points.csv", points),
        ("cert.pem", CERTIFICATE),
        ("key.pem", KEY),
    ];
    let folder_of = folder("tls-defaults", &files);
    let config = config::load(&folder_of.join("gateway.toml")).unwrap();
    let Security::Tls {
        warn_before,
        reload_every,
        ..
    } = &config.partners[0].security
    else {
        panic!("TLS is set");
    };
    assert_eq!(*warn_before, Duration::from_secs(30 * 24 * 60 * 60));
    assert_eq!(*reload_every, Duration::from_secs(30));
    let unnamed = found("tls-unnamed", &format!("{listening}{tls}"));
    assert_eq!(unnamed.len(), 1, "{unnamed:?}");
    assert!(unnamed[0].contains("partner_name"), "{unnamed:?}");
    let named = format!("{listening}{tls}partner_name = \"north.invalid\"\n");
    assert_eq!(found("tls-named", &named), [""; 0]);

    for (test, line) in [
        ("tls-spaced", "partner_name = \"two words\""),
        ("tls-days", "expiry_warning_days = 0"),
        ("tls-reload", "reload_s = 0"),
        ("tls-list", "crl = \"cert.pem\""),
    ] {
        let found = found(test, &format!("{base}{tls}{line}\n"));
        assert_eq!(found.len(), 1, "{line}: {found:?}");
    }
}

#[test]
fn addresses_that_cannot_work_are_refused() {
    let points = "partner,domain,name,type\nnorth,D,a,real\n";
    let bad = [
        ("connect", "2001:db8::1"),
        ("connect", "http://h:102"),
        ("connect", "h/x:102"),
        ("connect", "a:b:102"),
        ("connect", "[::1:102"),
        ("connect", "h:+102"),
        ("connect", "h:0"),
        ("listen", "0.0.0.0:0"),
        ("listen", "h:102"),
    ];
    for (number, (key, address)) in bad.into_iter().enumerate() {
        let toml = PLAIN_PARTNER.replace("connect = \"a:102\"", &format!("{key} = {address:?}"));
        let found = problems(&format!("address{number}"), &toml, points);
        assert_eq!(found.len(), 1, "{key} {address}: {found:#?}");
    }
    let toml = PLAIN_PARTNER.replace("a:102", "[2001:db8::1]:102");
    let folder = folder("v6", &[("gateway.toml", &toml), ("points.csv", points)]);
    assert!(config::load(&folder.join("gateway.toml")).is_ok());

    let toml = PLAIN_PARTNER.replace("\"T\"", "\"T \"");
    assert_eq!(problems("spaced-id", &toml, points).len(), 1);
}

#[test]
fn waiting_for_a_partner_without_a_name_is_warned_about() {
    let points = "partner,domain,name,type\nnorth,D,a,real\n";
    let listening = PLAIN_PARTNER.replace("connect = \"a:102\"", "listen = \"0.0.0.0:102\"");
    assert_ne!(listening, PLAIN_PARTNER);
    let warnings = |remote: &str| {
        let toml = format!("{listening}{remote}");
        let folder = folder("caller", &[("gateway.toml", &toml), ("points.csv", points)]);
        config::load(&folder.join("gateway.toml"))
            .unwrap()
            .warnings()
    };
    let unnamed = warnings("");
    assert!(
        unnamed.iter().any(|w| w.contains("ap_title")),
        "{unnamed:#?}"
    );
    let named = warnings("[partner.remote]\nap_title = \"1.3.9999.2\"\n");
    assert!(!named.iter().any(|w| w.contains("ap_title")), "{named:#?}");
}

#[test]
fn report_times_that_contradict_each_other_are_warned_about() {
    let points = "partner,domain,name,type\nnorth,D,a,real\n";
    let warnings = |reports: &str| {
        let toml = format!("{PLAIN_PARTNER}[partner.reports]\n{reports}");
        let folder = folder("times", &[("gateway.toml", &toml), ("points.csv", points)]);
        config::load(&folder.join("gateway.toml"))
            .unwrap()
            .warnings()
    };
    // The one about plain text is always there.
    assert_eq!(warnings("interval_s = 10\n").len(), 1);
    let late = warnings("buffer_time_s = 3600\ntime_limit_s = 1\n");
    assert!(late[1].contains("time_limit_s"), "{late:#?}");
    let often = warnings("interval_s = 1\nbuffer_time_s = 5\n");
    assert!(often[1].contains("interval_s"), "{often:#?}");
}

#[test]
fn the_limit_of_the_queues_is_a_setting() {
    let points = "partner,domain,name,type\nnorth,D,a,real\n";
    let toml = PLAIN_PARTNER.replace("[[partner]]", "[queues]\nstate_changes = 7\n[[partner]]");
    let folder = folder("queues", &[("gateway.toml", &toml), ("points.csv", points)]);
    let config = config::load(&folder.join("gateway.toml")).unwrap();
    assert_eq!(config.state_change_limit, 7);

    let toml = toml.replace("= 7", "= -1\nother = 1");
    assert_eq!(problems("queues-bad", &toml, points).len(), 2);
}

#[test]
fn a_private_key_is_never_repeated() {
    let points = "partner,domain,name,type\nnorth,D,a,real\n";
    let tls = |key: &str| {
        PLAIN_PARTNER.replace(
            "insecure_without_tls = true\n",
            &format!(
                "[partner.tls]\ncertificate = \"cert.pem\"\nkey = {key:?}\nca = \"cert.pem\"\n"
            ),
        )
    };
    // The body of a key without its first line, taken for a path.
    let found = problems("pasted", &tls("MIIEvQIBADANsecret"), points);
    assert_eq!(found.len(), 1);
    assert!(!found[0].2.contains("secret"), "{}", found[0].2);

    let encrypted =
        "-----BEGIN ENCRYPTED PRIVATE KEY-----\nx\n-----END ENCRYPTED PRIVATE KEY-----\n";
    for (number, content) in [encrypted, "junk PRIVATE KEY-----\n"]
        .into_iter()
        .enumerate()
    {
        let test = format!("key{number}");
        folder(&test, &[("other.pem", content)]);
        let found = problems(&test, &tls("other.pem"), points);
        assert_eq!(found.len(), 1, "{found:#?}");
    }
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

/// A gateway with one partner and one point; `outputs` are the tables of the
/// outputs.
fn with_outputs(outputs: &str) -> String {
    format!(
        "points = \"points.csv\"\n\
         [[partner]]\n\
         name = \"north\"\n\
         tase2_version = \"2000-08\"\n\
         bilateral_table_id = \"TABLE_1\"\n\
         domain = \"PARTNER_1\"\n\
         connect = \"192.0.2.10:102\"\n\
         insecure_without_tls = true\n\
         {outputs}"
    )
}

const ONE_POINT: &str = "partner,domain,name,type\nnorth,D,voltage,real\n";

#[test]
fn the_outputs_are_read_with_their_defaults() {
    let outputs = "[opcua]\nhost = \"gateway.example\"\nusers = [\"cert.pem\"]\n\
                   [mqtt]\nhost = \"broker.example\"\nca = \"cert.pem\"\n\
                   certificate = \"cert.pem\"\nkey = \"key.pem\"\n";
    let folder = folder(
        "outputs",
        &[
            ("gateway.toml", &with_outputs(outputs)),
            ("points.csv", ONE_POINT),
            ("cert.pem", CERTIFICATE),
            ("key.pem", KEY),
        ],
    );
    let config = config::load(&folder.join("gateway.toml")).unwrap();
    let opcua = config.opcua.unwrap();
    assert_eq!(opcua.listen, "0.0.0.0:4840".parse().unwrap());
    assert_eq!(opcua.pki, folder.join("pki"));
    assert_eq!(opcua.users, [folder.join("cert.pem")]);
    let mqtt = config.mqtt.unwrap();
    assert_eq!((mqtt.port, mqtt.client_id.as_str()), (8883, "tiegate"));
    assert_eq!(mqtt.buffer, folder.join("buffer.redb"));
    assert_eq!(mqtt.buffer_limit, 512 * 1024 * 1024);
    assert_eq!(mqtt.replay_per_second.get(), 1_000);
    assert_eq!(mqtt.replay_unanswered.get(), 16);
    assert_eq!(config.metrics, None);
    assert_eq!(config.capture, None);
}

#[test]
fn a_service_writes_below_its_state_folder_and_reads_next_to_its_configuration() {
    let outputs = "[capture]\ndirectory = \"seen\"\n";
    let files = [
        ("gateway.toml", with_outputs(outputs)),
        ("points.csv", ONE_POINT.to_owned()),
    ];
    let files = files.each_ref().map(|(name, text)| (*name, text.as_str()));
    let folder = folder("state-folder", &files);
    let path = folder.join("gateway.toml");
    let state = folder.join("state");
    let captures = |config: config::Config| config.capture.unwrap().directory;
    let service = config::load_writing_to(&path, &state).unwrap();
    // The point list is still read next to the configuration.
    assert_eq!(service.points.len(), 1);
    assert_eq!(captures(service), state.join("seen"));
    assert_eq!(captures(config::load(&path).unwrap()), folder.join("seen"));
}

#[test]
fn the_ntp_server_is_asked_on_its_port_unless_said_otherwise() {
    for (number, (written, server)) in [
        ("192.0.2.1", "192.0.2.1:123"),
        ("192.0.2.1:1123", "192.0.2.1:1123"),
        ("2001:db8::1", "[2001:db8::1]:123"),
        ("[2001:db8::1]:1123", "[2001:db8::1]:1123"),
        ("time.example", "time.example:123"),
    ]
    .into_iter()
    .enumerate()
    {
        let outputs = format!("[clock]\nntp_server = \"{written}\"\n");
        let files = [
            ("gateway.toml", with_outputs(&outputs)),
            ("points.csv", ONE_POINT.to_owned()),
        ];
        let files = files.each_ref().map(|(name, text)| (*name, text.as_str()));
        let folder = folder(&format!("clock-{number}"), &files);
        let config = config::load(&folder.join("gateway.toml")).unwrap();
        let expected = config::Clock {
            server: server.to_owned(),
            max_offset: Duration::from_secs(1),
            every: Duration::from_secs(64),
        };
        assert_eq!(config.clock, Some(expected), "{written}");
        let tolerance = config.partners[0].limits.time_tolerance;
        assert_eq!(tolerance, Duration::from_secs(60));
    }

    for (number, written) in [
        "",
        ":123",
        "time.example:",
        "time.example:0",
        "time.example:99999",
        "ntp://time.example",
        "time example",
    ]
    .into_iter()
    .enumerate()
    {
        let outputs = format!("[clock]\nntp_server = \"{written}\"\n");
        let files = [
            ("gateway.toml", with_outputs(&outputs)),
            ("points.csv", ONE_POINT.to_owned()),
        ];
        let files = files.each_ref().map(|(name, text)| (*name, text.as_str()));
        let folder = folder(&format!("clock-wrong-{number}"), &files);
        let refused = config::load(&folder.join("gateway.toml"));
        assert!(refused.is_err(), "{written}");
    }
}

#[test]
fn captures_are_kept_within_what_is_set() {
    let load = |test: &str, outputs: &str| {
        let files = [
            ("gateway.toml", with_outputs(outputs)),
            ("points.csv", ONE_POINT.to_owned()),
        ];
        let files = files.each_ref().map(|(name, text)| (*name, text.as_str()));
        let folder = folder(test, &files);
        (config::load(&folder.join("gateway.toml")).unwrap(), folder)
    };
    let (by_default, folder) = load("capture-default", "[capture]\n");
    let expected = config::Capture {
        directory: folder.join("captures"),
        keep: Duration::from_secs(72 * 3_600),
        buffer: 4_096 * 1024,
        files: 20,
        pause: Duration::from_secs(600),
    };
    assert_eq!(by_default.capture, Some(expected));
    let set = "[capture]\ndirectory = \"seen\"\nkeep_hours = 1\nbuffer_kb = 64\n\
               files = 2\npause_s = 0\n";
    let (set, folder) = load("capture-set", set);
    let expected = config::Capture {
        directory: folder.join("seen"),
        keep: Duration::from_secs(3_600),
        buffer: 64 * 1024,
        files: 2,
        pause: Duration::ZERO,
    };
    assert_eq!(set.capture, Some(expected));
}

#[test]
fn metrics_are_for_this_host_unless_said_otherwise() {
    let load = |test: &str, outputs: &str| {
        let files = [
            ("gateway.toml", with_outputs(outputs)),
            ("points.csv", ONE_POINT.to_owned()),
        ];
        let files = files.each_ref().map(|(name, text)| (*name, text.as_str()));
        config::load(&folder(test, &files).join("gateway.toml")).unwrap()
    };
    let by_default = load("metrics-default", "[metrics]\n");
    assert_eq!(by_default.metrics, Some("127.0.0.1:9464".parse().unwrap()));
    let open = |warnings: Vec<String>| warnings.iter().any(|w| w.starts_with("metrics"));
    assert!(!open(by_default.warnings()));
    let shown = load("metrics-open", "[metrics]\nlisten = \"0.0.0.0:9000\"\n");
    assert_eq!(shown.metrics, Some("0.0.0.0:9000".parse().unwrap()));
    assert!(open(shown.warnings()));
}

#[test]
fn mistakes_in_the_outputs_are_all_reported() {
    let outputs = "[opcua]\nhost = \"::1\"\nlisten = \"nowhere\"\n\
                   users = [\"nobody.der\"]\n\
                   [mqtt]\nport = 0\nca = \"cert.pem\"\ncertificate = \"key.pem\"\n\
                   key = \"nothing.pem\"\npasword = \"x\"\n";
    let found = problems("outputs-wrong", &with_outputs(outputs), ONE_POINT);
    let messages: Vec<_> = found.iter().map(|(_, _, m)| m.as_str()).collect();
    for expected in [
        "opcua: listen must be",
        "opcua: host is a name or an IPv4 address",
        "opcua: users: ",
        "mqtt: host is missing",
        "mqtt: port must be",
        "mqtt: certificate: ",
        "mqtt: key: the file cannot be read",
        "mqtt: unknown key pasword",
    ] {
        let said = messages.iter().any(|m| m.starts_with(expected));
        assert!(said, "{expected}: {messages:#?}");
    }
    assert_eq!(messages.len(), 8, "{messages:#?}");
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

#[test]
fn a_prefix_that_would_take_in_data_sets_of_others_is_refused() {
    let points = "partner,domain,name,type\nnorth,D,a,real\n";
    for prefix in ["", "T", "1abc", "TieGate"] {
        let setting = format!("{PLAIN_PARTNER}data_set_prefix = \"{prefix}\"\n");
        let found = problems("prefix", &setting, points);
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(found[0].2.contains("data_set_prefix"), "{found:#?}");
    }
}

#[test]
fn two_partners_that_would_remove_each_others_data_sets_are_refused() {
    let points = "partner,domain,name,type\nnorth,D,a,real\neast,D,a,real\n";
    let second = PLAIN_PARTNER
        .replace("points = \"points.csv\"\n", "")
        .replace("\"north\"", "\"east\"");
    let both = format!("{PLAIN_PARTNER}{second}");
    let found = problems("shared", &both, points);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(found[0].2.contains("partner north reaches"), "{found:#?}");
}

const ONE_PARTNER: &str = r#"points = "points.csv"

[[partner]]
name = "north"
tase2_version = "2000-08"
bilateral_table_id = "T1"
domain = "D"
connect = "north.invalid:102"
insecure_without_tls = true
"#;

#[test]
fn a_point_list_without_the_mapping_columns_maps_every_point_as_before() {
    let folder = folder(
        "unmapped",
        &[
            ("gateway.toml", ONE_PARTNER),
            ("points.csv", "partner,domain,name,type\nnorth,D,a,real\n"),
        ],
    );
    let config = config::load(&folder.join("gateway.toml")).unwrap();
    let point = &config.points[0];
    assert_eq!(point.mapping, Mapping::default());
    assert_eq!(point.display_name(), "a");
    assert_eq!(point.topic(), "tase2/v1/north/D/a");
    assert!(config.remarks.is_empty());
}

#[test]
fn each_point_can_be_switched_off_renamed_and_moved() {
    let points = "partner,domain,name,type,opcua,mqtt,opcua_name,mqtt_topic\n\
                  north,D,a,real,no,yes,,plant/a\n\
                  north,D,b,state,yes,no,Breaker 1,\n\
                  north,D,c,real,,,,\n\
                  north,D,d,real,no,no,,\n";
    let folder = folder(
        "mapped",
        &[("gateway.toml", ONE_PARTNER), ("points.csv", points)],
    );
    let config = config::load(&folder.join("gateway.toml")).unwrap();
    let [a, b, c, d] = &config.points[..] else {
        panic!("four points");
    };
    assert!(!a.mapping.opcua && a.mapping.mqtt);
    assert_eq!(a.topic(), "plant/a");
    assert!(b.mapping.opcua && !b.mapping.mqtt);
    assert_eq!(b.display_name(), "Breaker 1");
    assert_eq!(b.id, PointId::new("north", "D", "b"));
    assert_eq!(c.mapping, Mapping::default());
    assert!(!d.mapping.opcua && !d.mapping.mqtt);
    // Allowed, and said, with file and line.
    let [remark] = &config.remarks[..] else {
        panic!("{:?}", config.remarks);
    };
    assert_eq!(remark.line, Some(5));
    assert!(remark.file.ends_with("points.csv"));
    assert!(remark.message.contains("point north/D/d is switched off"));
    // The log of the running gateway gets their number only.
    let warnings = config.warnings().join("\n");
    assert!(
        warnings.contains("1 point(s) are switched off"),
        "{warnings}"
    );
    assert!(!warnings.contains("north/D/d"), "{warnings}");
}

#[test]
fn every_edge_case_of_the_mapping_is_named_with_its_line() {
    let points = "partner,domain,name,type,opcua,mqtt,opcua_name,mqtt_topic\n\
                  north,D,a,real,maybe,,,\n\
                  north,D,b,real,,,,plant/+\n\
                  north,D,c,real,,,,plant/#\n\
                  north,D,d,real,,,,plant//d\n\
                  north,D,e,real,,,,/plant\n\
                  north,D,f,real,,,,$SYS/f\n\
                  north,D,g,real,,,,same\n\
                  north,D,h,real,,,,same\n\
                  north,D,i,real,,,,tase2/v1/north/$status\n\
                  north,D,j,real,,,,tase2/v1/north/D/k\n\
                  north,D,k,real,,,,\n\
                  north,D,l,real,,no,,same\n";
    let found = problems("mapping_edges", ONE_PARTNER, points);
    let lines: Vec<_> = found
        .iter()
        .map(|(file, line, message)| {
            assert_eq!(file, "points.csv");
            (line.unwrap(), message.as_str())
        })
        .collect();
    let expected = [
        (2, "opcua is yes or no"),
        (3, "wildcards"),
        (4, "wildcards"),
        (5, "empty level"),
        (6, "empty level"),
        (7, "begin with $"),
        (9, "which point north/D/g has on line 8"),
        (10, "state of a connection"),
        (12, "which point north/D/j has on line 11"),
    ];
    assert_eq!(lines.len(), expected.len(), "{lines:#?}");
    for ((line, message), (at, part)) in lines.iter().zip(expected) {
        assert_eq!(*line, at, "{message}");
        assert!(message.contains(part), "{message}");
    }
}

/// The configuration UI may not read the gateway's keys: what it cannot open it
/// leaves to the gateway, and what it can read it judges.
#[cfg(unix)]
#[test]
fn a_key_that_may_not_be_read_is_left_to_the_gateway() {
    use std::os::unix::fs::PermissionsExt;

    let toml = "points = \"points.csv\"\n[[partner]]\nname = \"north\"\n\
                tase2_version = \"2000-08\"\nbilateral_table_id = \"T\"\n\
                domain = \"D\"\nconnect = \"a:102\"\n[partner.tls]\n\
                ca = \"cert.pem\"\ncertificate = \"cert.pem\"\nkey = \"secret/key.pem\"\n";
    let points = "partner,domain,name,type\n";
    let folder = folder(
        "unprivileged",
        &[
            ("gateway.toml", toml),
            ("points.csv", points),
            ("cert.pem", CERTIFICATE),
        ],
    );
    let secret = folder.join("secret");
    let shut = |mode| std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(mode));
    std::fs::create_dir_all(&secret).unwrap();
    shut(0o700).unwrap();
    std::fs::write(secret.join("key.pem"), KEY).unwrap();
    shut(0o000).unwrap();
    // Root reads whatever it likes: nothing to see then.
    let hidden = std::fs::read(secret.join("key.pem")).is_err();
    let path = folder.join("gateway.toml");
    let texts = config::read_texts(&path).unwrap();
    let checked = config::load_texts_unprivileged(&path, &texts);
    let strict = config::load(&path);
    shut(0o700).unwrap();
    assert!(checked.is_ok(), "{checked:?}");
    assert_eq!(strict.is_err(), hidden);

    // A file that is not there is missed by both.
    std::fs::remove_file(secret.join("key.pem")).unwrap();
    assert!(config::load_texts_unprivileged(&path, &texts).is_err());
}
