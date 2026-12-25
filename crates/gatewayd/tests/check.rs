//! The binary itself: what `check` rejects, `run` refuses too.

#[allow(dead_code)]
#[path = "../../tase2-sim/tests/common/certificates.rs"]
mod certificates;

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use certificates::Authority;

/// A folder of its own for one test, with the files given.
fn folder(test: &str, files: &[(&str, &str)]) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
    std::fs::create_dir_all(&folder).unwrap();
    for (name, content) in files {
        std::fs::write(folder.join(name), content).unwrap();
    }
    folder
}

fn gatewayd(command: &str, folder: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gatewayd"))
        .arg(command)
        .arg("--config")
        .arg(folder.join("gateway.toml"))
        .output()
        .unwrap()
}

const POINTS: &str = "partner,domain,name,type\nnorth,D,voltage,real\n";

const GOOD: &str = r#"points = "points.csv"

[[partner]]
name = "north"
tase2_version = "2000-08"
bilateral_table_id = "TABLE_1"
domain = "PARTNER_1"
connect = "192.0.2.10:102"
insecure_without_tls = true
"#;

/// The server would not start with it: a service that tried would be started
/// over and over.
#[test]
fn a_user_of_opc_ua_who_could_never_log_in_is_found_by_check() {
    let opcua = "[opcua]\nhost = \"localhost\"\nusers = [\"operator.pem\"]\n\n[[partner]]";
    let text = GOOD.replace("[[partner]]", opcua);
    let folder = folder("user", &[("gateway.toml", &text), ("points.csv", POINTS)]);
    // An elliptic curve key, where RSA is asked for.
    Authority::new()
        .issue("operator.invalid")
        .write(&folder, "operator");

    for (command, status) in [("check", 1), ("run", 78)] {
        let refused = gatewayd(command, &folder);
        assert_eq!(refused.status.code(), Some(status), "{command}");
        let errors = String::from_utf8_lossy(&refused.stderr);
        assert!(errors.contains("RSA"), "{command}: {errors}");
    }
}

#[test]
fn certificates_that_cannot_be_used_are_found_before_anything_starts() {
    let tls = "tls = { certificate = \"own.pem\", key = \"own.key\", ca = \"ca.pem\" }";
    let text = GOOD.replace("insecure_without_tls = true", tls);
    let folder = folder("tls", &[("gateway.toml", &text), ("points.csv", POINTS)]);
    let authority = Authority::new();
    authority.write_ca(&folder, "ca.pem");
    authority.issue("north.invalid").write(&folder, "own");

    let check = gatewayd("check", &folder);
    let errors = String::from_utf8_lossy(&check.stderr);
    assert!(check.status.success(), "{errors}");
    assert!(!errors.contains("without TLS"), "{errors}");

    // The key of another certificate.
    let other = authority.issue("north.invalid");
    std::fs::write(folder.join("own.key"), other.key).unwrap();
    for command in ["check", "run"] {
        let refused = gatewayd(command, &folder);
        let errors = String::from_utf8_lossy(&refused.stderr);
        assert!(!refused.status.success(), "{command}: {errors}");
        let said = "partner north: certificate and key cannot be used";
        assert!(errors.contains(said), "{command}: {errors}");
    }
}

#[test]
fn a_good_configuration_passes_and_is_warned_about() {
    let folder = folder("good", &[("gateway.toml", GOOD), ("points.csv", POINTS)]);
    let check = gatewayd("check", &folder);
    let out = String::from_utf8_lossy(&check.stdout);
    let errors = String::from_utf8_lossy(&check.stderr);
    assert!(check.status.success(), "{errors}");
    assert!(out.contains("1 partner(s), 1 point(s)"), "{out}");
    // Without TLS every start says so.
    assert!(errors.contains("without TLS"), "{errors}");
    let mut run = Command::new(env!("CARGO_BIN_EXE_gatewayd"))
        .args(["run", "--config"])
        .arg(folder.join("gateway.toml"))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // It runs on until it is ended, which the line that says so is read before.
    let lines = BufReader::new(run.stderr.take().unwrap()).lines();
    let warned = lines
        .map_while(Result::ok)
        .take_while(|line| !line.contains("running"))
        .any(|line| line.contains("without TLS"));
    run.kill().unwrap();
    run.wait().unwrap();
    assert!(warned);
}

#[test]
fn what_check_rejects_is_not_run() {
    let broken = GOOD.replace("TABLE_1", "");
    let folder = folder("bad", &[("gateway.toml", &broken), ("points.csv", POINTS)]);
    let check = gatewayd("check", &folder);
    let run = gatewayd("run", &folder);
    assert_eq!(check.status.code(), Some(1));
    // A status of its own, so that a service is not started over for it.
    assert_eq!(run.status.code(), Some(78));
    assert_eq!(run.stderr, check.stderr);
    let errors = String::from_utf8_lossy(&check.stderr);
    assert!(errors.contains("gateway.toml:6:"), "{errors}");
}

#[test]
fn check_names_a_point_that_reaches_no_output_with_file_and_line() {
    let points = "partner,domain,name,type,opcua,mqtt\nnorth,D,voltage,real,no,no\n";
    let folder = folder("nowhere", &[("gateway.toml", GOOD), ("points.csv", points)]);
    let check = gatewayd("check", &folder);
    let errors = String::from_utf8_lossy(&check.stderr);
    assert!(check.status.success(), "{errors}");
    let named = "points.csv:2: point north/D/voltage is switched off for OPC UA and for MQTT";
    assert!(errors.contains(named), "{errors}");
}
