//! Authorities, certificates and revocation lists made for one test run.
//! Nothing of this is kept.

use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use rcgen::{
    BasicConstraints, Certificate, CertificateParams, CertificateRevocationListParams, DnType,
    ExtendedKeyUsagePurpose, IsCa, Issuer, KeyIdMethod, KeyPair, KeyUsagePurpose,
    RevokedCertParams, SerialNumber, date_time_ymd,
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
    serial: u64,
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
        Self::between(2000, 2300)
    }

    /// Itself valid from the start of the year `from` to the start of `to`.
    pub fn between(from: i32, to: i32) -> Self {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.not_before = date_time_ymd(from, 1, 1);
        params.not_after = date_time_ymd(to, 1, 1);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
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
        static ISSUED: AtomicU64 = AtomicU64::new(1);
        let serial = ISSUED.fetch_add(1, Ordering::Relaxed);
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec![name.to_owned()]).unwrap();
        params.serial_number = Some(SerialNumber::from(serial));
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
            serial,
        }
    }

    /// The list of those no longer to be trusted, as PEM; the next one is due
    /// at the start of the year `next`.
    pub fn revocations(&self, revoked: &[&Issued], next: i32) -> String {
        let revoked_certs = revoked
            .iter()
            .map(|issued| RevokedCertParams {
                serial_number: SerialNumber::from(issued.serial),
                revocation_time: date_time_ymd(2021, 1, 1),
                reason_code: None,
                invalidity_date: None,
            })
            .collect();
        let params = CertificateRevocationListParams {
            this_update: date_time_ymd(2021, 1, 1),
            next_update: date_time_ymd(next, 1, 1),
            crl_number: SerialNumber::from(1),
            issuing_distribution_point: None,
            revoked_certs,
            key_identifier_method: KeyIdMethod::Sha256,
        };
        params.signed_by(&self.issuer).unwrap().pem().unwrap()
    }
}
