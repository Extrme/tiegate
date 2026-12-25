//! The certificates of OPC UA clients that the server has refused. It keeps
//! them in `rejected` of its folder; a person has one trusted by moving it into
//! `trusted`, by hand or through the configuration UI.
//!
//! What is in these files was sent by whoever reached the server's port.

use std::fmt::{self, Write};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use aws_lc_rs::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
use gw_core::exchange::{Rejected, RejectedList};
use x509_cert::Certificate;
use x509_cert::der::Decode;

/// The most the OPC UA server keeps: with that many files in the folder, no
/// further certificate is written there. All of them are listed, so that none
/// can be pushed out of sight.
const KEPT: usize = 200;
/// Nothing longer is taken for a certificate. A client's has a few thousand
/// bytes, and all of them are read every few seconds.
const LARGEST: u64 = 16 * 1024;
/// The most of a subject that is passed on, in characters.
const SUBJECT: usize = 300;

/// The name of a file that may be in such a folder: one name, nothing that
/// leads elsewhere.
fn plain(name: &str) -> bool {
    !name.starts_with('.')
        && name.ends_with(".der")
        && Path::new(name).file_name().is_some_and(|only| only == name)
}

/// The certificate in the file at `path`, if it is an ordinary file that holds
/// one.
fn read(path: &Path) -> Option<(Vec<u8>, Certificate)> {
    let found = fs::symlink_metadata(path).ok()?;
    if !found.is_file() || found.len() > LARGEST {
        return None;
    }
    let content = fs::read(path).ok()?;
    let certificate = Certificate::from_der(&content).ok()?;
    Some((content, certificate))
}

fn thumbprint(content: &[u8]) -> String {
    let digest = digest(&SHA1_FOR_LEGACY_USE_ONLY, content);
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// The start of a text, and no more of it: who writes it is stopped there.
struct Start {
    text: String,
    left: usize,
}

impl fmt::Write for Start {
    fn write_str(&mut self, more: &str) -> fmt::Result {
        for c in more.chars().filter(|c| !c.is_control()) {
            self.left = self.left.checked_sub(1).ok_or(fmt::Error)?;
            self.text.push(c);
        }
        Ok(())
    }
}

/// Who the certificate says it is. A certificate can name thousands of things,
/// each of which takes a while to put into words: only the first are.
fn subject(certificate: &Certificate) -> String {
    let mut start = Start {
        text: String::new(),
        left: SUBJECT,
    };
    // Ends with an error where the subject is longer.
    let _ = write!(start, "{}", certificate.tbs_certificate().subject());
    start.text
}

/// What the folder `pki` holds as rejected, newest first.
pub(crate) fn rejected(pki: &Path) -> RejectedList {
    let Ok(entries) = fs::read_dir(pki.join("rejected")) else {
        return RejectedList::default();
    };
    let mut held = 0;
    let mut files: Vec<(SystemTime, PathBuf, String)> = entries
        .flatten()
        .filter_map(|entry| {
            held += 1;
            let name = entry.file_name().into_string().ok()?;
            let at = entry.metadata().ok()?.modified().ok()?;
            plain(&name).then(|| (at, entry.path(), name))
        })
        .collect();
    files.sort_by(|a, b| b.cmp(a));
    let certificates = files
        .into_iter()
        .take(KEPT)
        .filter_map(|(_, path, file)| {
            let (content, certificate) = read(&path)?;
            Some(Rejected {
                file,
                subject: subject(&certificate),
                thumbprint: thumbprint(&content),
            })
        })
        .collect();
    RejectedList {
        certificates,
        full: held >= KEPT,
    }
}

/// Moves `file` from the rejected to the trusted certificates, if it is still
/// the one with `expected` as its thumbprint. Gives the subject.
pub(crate) fn approve(pki: &Path, file: &str, expected: &str) -> Result<String, &'static str> {
    if !plain(file) {
        return Err("that is not the name of a certificate");
    }
    let from = pki.join("rejected").join(file);
    let Some((content, certificate)) = read(&from) else {
        return Err("there is no such certificate among the rejected ones");
    };
    if thumbprint(&content) != expected {
        return Err("the file holds another certificate by now");
    }
    fs::rename(&from, pki.join("trusted").join(file))
        .map_err(|_| "the certificate cannot be moved to the trusted ones")?;
    Ok(subject(&certificate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_certificate_is_listed_and_trusted_once() {
        let pki = std::env::temp_dir().join(format!("tiegate-clients-{}", std::process::id()));
        let _ = fs::remove_dir_all(&pki);
        for folder in ["rejected", "trusted"] {
            fs::create_dir_all(pki.join(folder)).unwrap();
        }
        let made = rcgen::generate_simple_self_signed(["client.example".to_owned()]).unwrap();
        let content = made.cert.der().to_vec();
        fs::write(pki.join("rejected/client.der"), &content).unwrap();
        // Neither a certificate nor to be listed.
        fs::write(pki.join("rejected/junk.der"), "junk").unwrap();
        fs::write(pki.join("elsewhere.der"), &content).unwrap();

        let listed = rejected(&pki).certificates;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].file, "client.der");
        assert!(
            listed[0].subject.starts_with("CN="),
            "{}",
            listed[0].subject
        );
        assert_eq!(listed[0].thumbprint.len(), 40);

        let thumbprint = listed[0].thumbprint.clone();
        for name in ["../elsewhere.der", "junk.der", "other.der", "..", ""] {
            assert!(approve(&pki, name, &thumbprint).is_err(), "{name}");
        }
        assert!(approve(&pki, "client.der", "0000").is_err());
        assert!(approve(&pki, "client.der", &thumbprint).is_ok());
        assert_eq!(fs::read(pki.join("trusted/client.der")).unwrap(), content);
        assert!(rejected(&pki).certificates.is_empty());
        assert!(approve(&pki, "client.der", &thumbprint).is_err());
        fs::remove_dir_all(&pki).unwrap();
    }
}
