//! Authorities and certificates made for one test run. Nothing of this is kept.

use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, date_time_ymd,
};

/// Signs certificates.
pub struct Authority {
    certificate: Certificate,
    issuer: Issuer<'static, KeyPair>,
}

/// A certificate with its key, both as PEM.
pub struct Issued {
    pub certificate: String,
    pub key: String,
}

impl Issued {
    /// As `name.pem` and `name.key` in `folder`.
    pub fn write(&self, folder: &Path, name: &str) {
        std::fs::write(folder.join(format!("{name}.pem")), &self.certificate).unwrap();
        std::fs::write(folder.join(format!("{name}.key")), &self.key).unwrap();
    }
}

impl Authority {
    pub fn new() -> Self {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        // Each its own name, so that a stranger is told from a forger.
        static MADE: AtomicU32 = AtomicU32::new(1);
        let made = MADE.fetch_add(1, Ordering::Relaxed);
        let name = &mut params.distinguished_name;
        name.push(
            DnType::CommonName,
            format!("invented test authority {made}"),
        );
        let certificate = params.self_signed(&key).unwrap();
        let issuer = Issuer::new(params, key);
        Self {
            certificate,
            issuer,
        }
    }

    pub fn write_ca(&self, folder: &Path, file: &str) {
        std::fs::write(folder.join(file), self.certificate.pem()).unwrap();
    }

    /// For the host `name`, valid long enough, for either role of TLS.
    pub fn issue(&self, name: &str) -> Issued {
        self.issue_between(name, 2020, 2200)
    }

    /// Valid from the start of the year `from` to the start of the year `to`.
    pub fn issue_between(&self, name: &str, from: i32, to: i32) -> Issued {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec![name.to_owned()]).unwrap();
        params.not_before = date_time_ymd(from, 1, 1);
        params.not_after = date_time_ymd(to, 1, 1);
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let subject = &mut params.distinguished_name;
        subject.push(DnType::CommonName, name);
        let certificate = params.signed_by(&key, &self.issuer).unwrap();
        Issued {
            certificate: certificate.pem(),
            key: key.serialize_pem(),
        }
    }
}
