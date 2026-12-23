//! Turns a refusal into an instruction: which setting to check, and what was
//! sent for it, so that no packet capture is needed.

use std::fmt::Display;

use crate::acse::Diagnostic;
use crate::association::AssociationConfig;
use crate::{Layer, OsiError};

/// A setting of the partner profile that goes onto the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Setting {
    TSelector,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Advice {
    Check(&'static [Setting]),
    /// Changing a setting will not help.
    Nothing(&'static str),
}

const BUSY: Advice = Advice::Nothing("the peer is busy, no setting to change");

pub(crate) fn for_transport() -> Advice {
    Advice::Check(&[Setting::TSelector])
}

pub(crate) fn for_session(reason: Option<u8>) -> Advice {
    match reason {
        Some(1 | 131) => BUSY,
        Some(132) => Advice::Nothing("the peer does not speak session protocol version 2"),
        _ => Advice::Check(&[Setting::SSelector]),
    }
}

pub(crate) fn for_presentation(provider_reason: i64) -> Advice {
    match provider_reason {
        1 | 2 => BUSY,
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
        Diagnostic::User(3 | 4) => Advice::Check(&[Setting::CallingApTitle]),
        Diagnostic::User(5 | 6) => Advice::Check(&[Setting::CallingAeQualifier]),
        Diagnostic::User(7 | 8) => Advice::Check(&[Setting::CalledApTitle]),
        Diagnostic::User(9 | 10) => Advice::Check(&[Setting::CalledAeQualifier]),
        Diagnostic::User(11..=14) => {
            Advice::Nothing("the peer asks for ACSE authentication, which is not supported")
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
    OsiError::Refused {
        layer,
        reason: format!("{reason} ({advice})"),
    }
}

/// The name of a setting and the value it has.
fn describe(setting: Setting, config: &AssociationConfig) -> String {
    let (local, remote) = (&config.local, &config.remote);
    match setting {
        Setting::TSelector => format!("remote.t_selector={}", hex(&remote.t_selector)),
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

    #[test]
    fn every_refusal_says_what_to_check_or_that_nothing_helps() {
        let mut advices = vec![for_transport(), for_context(), for_session(None)];
        advices.extend((0..=255).map(|code| for_session(Some(code))));
        advices.extend((0..=8).map(for_presentation));
        advices.extend((0..=15).map(|code| for_acse(Diagnostic::User(code))));
        advices.extend((0..=3).map(|code| for_acse(Diagnostic::Provider(code))));
        for advice in advices {
            let message = text(Layer::Acse, advice);
            let says_nothing_helps = matches!(advice, Advice::Nothing(_));
            assert!(says_nothing_helps || message.contains("sent "), "{message}");
        }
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
