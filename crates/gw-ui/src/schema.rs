//! The settings of `gateway.toml` that the forms cover: what a partner and the
//! outputs need. What is not here is left in the file as it is.

/// How a setting is written in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
    Number,
    Switch,
    /// One of these words.
    Choice(&'static [&'static str]),
    /// Several texts, one a line in the form.
    List,
}

#[derive(Debug, Clone, Copy)]
pub struct Field {
    /// The key, with its table before a dot if it is in one of its own.
    pub key: &'static str,
    pub label: &'static str,
    pub kind: Kind,
    /// What holds while the key is not in the file; empty where nothing does.
    pub default: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct Group {
    pub title: &'static str,
    /// Rarely needed: shown only when opened.
    pub folded: bool,
    pub fields: &'static [Field],
}

const fn field(key: &'static str, label: &'static str, kind: Kind, default: &'static str) -> Field {
    Field {
        key,
        label,
        kind,
        default,
    }
}

const fn text(key: &'static str, label: &'static str, default: &'static str) -> Field {
    field(key, label, Kind::Text, default)
}

const fn number(key: &'static str, label: &'static str, default: &'static str) -> Field {
    field(key, label, Kind::Number, default)
}

pub const PARTNER: &[Group] = &[
    Group {
        title: "Partner",
        folded: false,
        fields: &[
            text("name", "Our name for it", ""),
            field(
                "tase2_version",
                "TASE.2 version",
                Kind::Choice(&["2000-08", "1996-08"]),
                "",
            ),
            text("bilateral_table_id", "ID of the bilateral table", ""),
            text("domain", "Their domain that holds the table", ""),
        ],
    },
    Group {
        title: "Address: who opens the TCP connection (one of the two)",
        folded: false,
        fields: &[
            text("connect", "We do, to host:port", ""),
            text("listen", "They do, we wait at address:port", ""),
        ],
    },
    Group {
        title: "TLS (paths of PEM files)",
        folded: false,
        fields: &[
            text("tls.certificate", "Our certificate", ""),
            text("tls.key", "Our private key", ""),
            text("tls.ca", "Authority of the partner's certificate", ""),
            text("tls.crl", "Revocation list (optional)", ""),
            text(
                "tls.partner_name",
                "Name in the partner's certificate (needed when they connect)",
                "",
            ),
            field(
                "insecure_without_tls",
                "Without TLS (test benches only)",
                Kind::Switch,
                "false",
            ),
        ],
    },
    Group {
        title: "Our AP title and selectors",
        folded: false,
        fields: &[
            text("local.ap_title", "AP title", ""),
            number("local.ae_qualifier", "AE qualifier", ""),
            text("local.t_selector", "Transport selector (hex)", "0001"),
            text("local.s_selector", "Session selector (hex)", "0001"),
            text(
                "local.p_selector",
                "Presentation selector (hex)",
                "00000001",
            ),
        ],
    },
    Group {
        title: "Their AP title and selectors",
        folded: false,
        fields: &[
            text("remote.ap_title", "AP title", ""),
            number("remote.ae_qualifier", "AE qualifier", ""),
            text("remote.t_selector", "Transport selector (hex)", "0001"),
            text("remote.s_selector", "Session selector (hex)", "0001"),
            text(
                "remote.p_selector",
                "Presentation selector (hex)",
                "00000001",
            ),
        ],
    },
    Group {
        title: "Differences of this partner",
        folded: true,
        fields: &[
            text("data_set_prefix", "Prefix of our data sets", "TieGate_"),
            field(
                "discrete_time_first",
                "Time comes before the value",
                Kind::Switch,
                "false",
            ),
            number(
                "tls.expiry_warning_days",
                "Warn of expiry, days before",
                "30",
            ),
            number("tls.reload_s", "Look for new certificates, seconds", "30"),
        ],
    },
    Group {
        title: "Limits",
        folded: true,
        fields: &[
            number("limits.connect_timeout_s", "Connect timeout, s", "10"),
            number("limits.setup_timeout_s", "Setup timeout, s", "10"),
            number("limits.request_timeout_s", "Request timeout, s", "10"),
            number("limits.keepalive_s", "Keepalive, s", "30"),
            number("limits.backoff_first_s", "First wait to reconnect, s", "1"),
            number(
                "limits.backoff_longest_s",
                "Longest wait to reconnect, s",
                "60",
            ),
            number(
                "limits.time_tolerance_s",
                "Tolerance of their timestamps, s",
                "60",
            ),
            number("limits.max_message", "Largest message, bytes", "65536"),
            number("limits.max_outstanding", "Requests outstanding", "5"),
        ],
    },
    Group {
        title: "Reports",
        folded: true,
        fields: &[
            number("reports.interval_s", "Interval, s (0: none)", "0"),
            number("reports.time_limit_s", "Time limit, s", "60"),
            number("reports.buffer_time_s", "Buffer time, s", "1"),
            number("reports.integrity_s", "Integrity, s (0: none)", "300"),
        ],
    },
];

pub const OPCUA: &[Group] = &[Group {
    title: "OPC UA server",
    folded: false,
    fields: &[
        text("host", "Name clients reach it by", ""),
        text("listen", "Listens at", "0.0.0.0:4840"),
        field(
            "users",
            "Certificates of its users, one path a line",
            Kind::List,
            "",
        ),
        text("pki", "Folder of its certificates", "pki"),
    ],
}];

pub const MQTT: &[Group] = &[
    Group {
        title: "MQTT broker",
        folded: false,
        fields: &[
            text("host", "Host", ""),
            number("port", "Port", "8883"),
            text("client_id", "Client id", "tiegate"),
            text("ca", "Authority of the broker's certificate (path)", ""),
            text("certificate", "Our certificate (path)", ""),
            text("key", "Our private key (path)", ""),
        ],
    },
    Group {
        title: "Buffer and replay",
        folded: true,
        fields: &[
            text("buffer", "Buffer file", "buffer.redb"),
            number("buffer_limit_mb", "Limit for each partner, MB", "512"),
            number("replay_per_second", "Replay per second", "1000"),
            number("replay_unanswered", "Replay unanswered", "16"),
        ],
    },
];

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use gw_core::config::{self, Texts};

    use super::*;
    use crate::edit;

    /// A form that types every default of `groups` in.
    fn typed(groups: &[Group], prefix: &str) -> HashMap<String, String> {
        let fields = groups.iter().flat_map(|group| group.fields);
        fields
            .filter(|field| !field.default.is_empty())
            .map(|field| (format!("{prefix}{}", field.key), field.default.to_owned()))
            .collect()
    }

    #[test]
    fn the_defaults_shown_are_the_ones_that_hold() {
        let folder = std::env::temp_dir().join(format!("tiegate-schema-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let made = rcgen::generate_simple_self_signed(["partner.example".to_owned()]).unwrap();
        std::fs::write(folder.join("cert.pem"), made.cert.pem()).unwrap();
        std::fs::write(folder.join("key.pem"), made.signing_key.serialize_pem()).unwrap();
        let plain = "points = \"points.csv\"\n\
                     [opcua]\nhost = \"gateway.example\"\nusers = [\"cert.pem\"]\n\
                     [mqtt]\nhost = \"broker.example\"\n\
                     ca = \"cert.pem\"\ncertificate = \"cert.pem\"\nkey = \"key.pem\"\n\
                     [[partner]]\nname = \"north\"\ntase2_version = \"2000-08\"\n\
                     bilateral_table_id = \"TABLE_1\"\ndomain = \"NORTH\"\n\
                     connect = \"192.0.2.10:3782\"\n\
                     [partner.tls]\ncertificate = \"cert.pem\"\nkey = \"key.pem\"\n\
                     ca = \"cert.pem\"\n";
        let mut spelled = edit::partner(plain, 0, PARTNER, &typed(PARTNER, "f.")).unwrap();
        for (name, groups) in [("opcua", OPCUA), ("mqtt", MQTT)] {
            let mut form = typed(groups, &format!("{name}.f."));
            form.insert(format!("{name}.present"), "yes".to_owned());
            spelled = edit::output(&spelled, name, groups, &form).unwrap();
        }
        assert!(spelled.len() > plain.len() + 500, "{spelled}");
        let load = |config: &str| {
            let texts = Texts {
                config: config.to_owned(),
                points: Some(b"partner,domain,name,type\nnorth,NORTH,a,real\n".to_vec()),
            };
            config::load_texts(&folder.join("gateway.toml"), &texts, None).unwrap()
        };
        let (plain, spelled) = (load(plain), load(&spelled));
        assert_eq!(plain.partners, spelled.partners);
        assert_eq!(plain.opcua, spelled.opcua);
        assert_eq!(plain.mqtt, spelled.mqtt);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
