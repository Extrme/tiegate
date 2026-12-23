//! Turns a refusal into an instruction: which setting to check, and what was
//! sent for it, so that no packet capture is needed.

use std::fmt::Display;

use crate::acse::Diagnostic;
use crate::association::AssociationConfig;
use crate::cotp::Refusal;
use crate::{Layer, OsiError};

/// A setting of the partner profile that goes onto the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Setting {
    TSelector,
    TpduSize,
    SSelector,
    PSelector,
    ContextNumbers,
    CalledApTitle,
    CalledAeQualifier,
    CallingApTitle,
    CallingAeQualifier,
}

const ALL_NAMES: &[Setting] = &[
    Setting::CalledApTitle,
    Setting::CalledAeQualifier,
    Setting::CallingApTitle,
    Setting::CallingAeQualifier,
];

/// What a peer that reached the session layer may have taken offence at.
const ABOVE_TRANSPORT: &[Setting] = &[
    Setting::SSelector,
    Setting::PSelector,
    Setting::CalledApTitle,
    Setting::CalledAeQualifier,
    Setting::CallingApTitle,
    Setting::CallingAeQualifier,
];

/// The same once the session selector is known to be right.
const ABOVE_SESSION: &[Setting] = &[
    Setting::PSelector,
    Setting::CalledApTitle,
    Setting::CalledAeQualifier,
    Setting::CallingApTitle,
    Setting::CallingAeQualifier,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Advice {
    Check(&'static [Setting]),
    /// Changing a setting will not help.
    Nothing(&'static str),
}

const BUSY: Advice = Advice::Nothing("the peer is busy, no setting to change");

/// `refusal` is how the peer turned the connection request down, if it did.
pub(crate) fn for_transport(refusal: Option<Refusal>) -> Advice {
    match refusal {
        // Congestion, at the TSAP or at connection request time.
        Some(Refusal::Disconnect(1 | 129)) => BUSY,
        // Negotiation failed: we always ask for class 0, so it is the size.
        Some(Refusal::Disconnect(130)) => Advice::Check(&[Setting::TpduSize]),
        Some(Refusal::Invalid) => Advice::Check(&[Setting::TpduSize, Setting::TSelector]),
        _ => Advice::Check(&[Setting::TSelector]),
    }
}

/// For a peer that breaks the setup off above the transport layer without
/// saying which part it did not like.
pub(crate) fn after_transport() -> Advice {
    Advice::Check(ABOVE_TRANSPORT)
}

pub(crate) fn for_session(reason: Option<u8>) -> Advice {
    match reason {
        Some(1 | 131) => BUSY,
        Some(132) => Advice::Nothing("the peer does not speak session protocol version 2"),
        Some(134) => Advice::Nothing("the peer cannot handle this request, no setting to change"),
        Some(129 | 130) => Advice::Check(&[Setting::SSelector]),
        // The user of the session answered, so the S selector reached it.
        Some(0 | 2) => Advice::Check(ABOVE_SESSION),
        _ => Advice::Check(ABOVE_TRANSPORT),
    }
}

pub(crate) fn for_presentation(provider_reason: i64) -> Advice {
    match provider_reason {
        1 | 2 => BUSY,
        // Version, default context, user data.
        4..=6 => Advice::Nothing("the peer cannot take our connect, no setting to change"),
        _ => Advice::Check(&[Setting::PSelector]),
    }
}

pub(crate) fn for_context() -> Advice {
    Advice::Check(&[Setting::PSelector, Setting::ContextNumbers])
}

pub(crate) fn for_acse(diagnostic: Diagnostic) -> Advice {
    match diagnostic {
        Diagnostic::User(2) => {
            Advice::Nothing("the peer does not offer MMS at this address, or not this version")
        }
        Diagnostic::User(3) => Advice::Check(&[Setting::CallingApTitle]),
        Diagnostic::User(5) => Advice::Check(&[Setting::CallingAeQualifier]),
        Diagnostic::User(7) => Advice::Check(&[Setting::CalledApTitle]),
        Diagnostic::User(9) => Advice::Check(&[Setting::CalledAeQualifier]),
        Diagnostic::User(4 | 6 | 8 | 10) => {
            Advice::Nothing("the peer asks for an invocation identifier, which we do not send")
        }
        Diagnostic::User(11..=14) => {
            Advice::Nothing("the peer asks for ACSE authentication, which is not supported")
        }
        Diagnostic::Provider(2) => {
            Advice::Nothing("the peer speaks another ACSE version, no setting to change")
        }
        _ => Advice::Check(ALL_NAMES),
    }
}

/// A refusal by the peer, with what to do about it.
pub(crate) fn refused(
    layer: Layer,
    reason: &str,
    advice: Advice,
    config: &AssociationConfig,
) -> OsiError {
    OsiError::Refused {
        layer,
        reason: explain(reason, advice, config),
    }
}

/// `reason`, followed by what to do about it.
pub(crate) fn explain(reason: &str, advice: Advice, config: &AssociationConfig) -> String {
    let advice = match advice {
        Advice::Nothing(text) => text.to_owned(),
        Advice::Check(settings) => {
            let sent: Vec<String> = settings
                .iter()
                .map(|setting| describe(*setting, config))
                .collect();
            format!("sent {}", sent.join(", "))
        }
    };
    format!("{reason} ({advice})")
}

/// The name of a setting and the value it has.
fn describe(setting: Setting, config: &AssociationConfig) -> String {
    let (local, remote) = (&config.local, &config.remote);
    match setting {
        Setting::TSelector => format!("remote.t_selector={}", hex(&remote.t_selector)),
        Setting::TpduSize => format!("tpdu_size={}", config.tpdu_size),
        Setting::SSelector => format!("remote.s_selector={}", hex(&remote.s_selector)),
        Setting::PSelector => format!("remote.p_selector={}", hex(&remote.p_selector)),
        Setting::ContextNumbers => format!(
            "acse_context={}, mms_context={}",
            config.acse_context, config.mms_context
        ),
        Setting::CalledApTitle => {
            format!("remote.ap_title={}", value(remote.ap_title.as_ref()))
        }
        Setting::CalledAeQualifier => {
            format!(
                "remote.ae_qualifier={}",
                value(remote.ae_qualifier.as_ref())
            )
        }
        Setting::CallingApTitle => format!("local.ap_title={}", value(local.ap_title.as_ref())),
        Setting::CallingAeQualifier => {
            format!("local.ae_qualifier={}", value(local.ae_qualifier.as_ref()))
        }
    }
}

pub(crate) fn value<T: Display>(value: Option<&T>) -> String {
    value.map_or_else(|| "none".to_owned(), ToString::to_string)
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(layer: Layer, advice: Advice) -> String {
        refused(layer, "no", advice, &AssociationConfig::default()).to_string()
    }

    /// The settings named, or nothing at all if changing one will not help.
    fn named(advice: Advice) -> &'static [Setting] {
        match advice {
            Advice::Check(settings) => settings,
            Advice::Nothing(_) => &[],
        }
    }

    #[test]
    fn each_reason_names_the_settings_that_fit_it() {
        use Setting::*;
        let transport = |refusal| named(for_transport(refusal));
        assert_eq!(transport(None), [TSelector]);
        assert_eq!(transport(Some(Refusal::Disconnect(3))), [TSelector]);
        assert_eq!(transport(Some(Refusal::Disconnect(1))), []);
        assert_eq!(transport(Some(Refusal::Disconnect(129))), []);
        assert_eq!(transport(Some(Refusal::Disconnect(130))), [TpduSize]);
        assert_eq!(transport(Some(Refusal::Invalid)), [TpduSize, TSelector]);

        let session = |code| named(for_session(code));
        assert_eq!(session(Some(129)), [SSelector]);
        assert_eq!(session(Some(130)), [SSelector]);
        assert_eq!(session(Some(0)), ABOVE_SESSION);
        assert_eq!(session(Some(2)), ABOVE_SESSION);
        assert_eq!(session(Some(133)), ABOVE_TRANSPORT);
        assert_eq!(session(None), ABOVE_TRANSPORT);
        for code in [1, 131, 132, 134] {
            assert_eq!(session(Some(code)), [], "{code}");
        }

        let presentation = |code| named(for_presentation(code));
        for code in [0, 3, 7] {
            assert_eq!(presentation(code), [PSelector], "{code}");
        }
        for code in [1, 2, 4, 5, 6] {
            assert_eq!(presentation(code), [], "{code}");
        }

        let user = |code| named(for_acse(Diagnostic::User(code)));
        assert_eq!(user(1), ALL_NAMES);
        assert_eq!(user(3), [CallingApTitle]);
        assert_eq!(user(5), [CallingAeQualifier]);
        assert_eq!(user(7), [CalledApTitle]);
        assert_eq!(user(9), [CalledAeQualifier]);
        for code in [2, 4, 6, 8, 10, 11, 14] {
            assert_eq!(user(code), [], "{code}");
        }
        assert_eq!(named(for_acse(Diagnostic::Provider(2))), []);
    }

    #[test]
    fn the_setting_and_its_value_are_shown() {
        assert_eq!(
            text(Layer::Session, for_session(Some(129))),
            "layer=Session refused: no (sent remote.s_selector=0001)"
        );
        assert_eq!(
            text(Layer::Acse, for_acse(Diagnostic::User(7))),
            "layer=ACSE refused: no (sent remote.ap_title=none)"
        );
    }
}
