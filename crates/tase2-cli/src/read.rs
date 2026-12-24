//! `read`: one point, as sent and as it is understood.

use std::io::Write;

use tase2_client::point::{PointKind, decode};
use tase2_mms::variable::ObjectName;

use crate::connect::{Target, within};
use crate::{Failure, Kind, show};

/// The variable `point` stands for, and its kind if the point list has it.
fn resolve(target: &Target, point: &str) -> Result<(ObjectName, Option<PointKind>), Failure> {
    let (domain, item) = match point.split_once('/') {
        Some((domain, item)) => (Some(domain), item),
        None => (None, point),
    };
    let listed: Vec<_> = target
        .settings
        .points
        .iter()
        .filter(|mapped| match &mapped.name {
            ObjectName::Domain {
                domain: at,
                item: name,
            } => name == item && domain.is_none_or(|domain| domain == at),
            ObjectName::Vmd(name) | ObjectName::Association(name) => {
                name == item && domain.is_none_or(str::is_empty)
            }
        })
        .collect();
    match listed.as_slice() {
        [mapped] => Ok((mapped.name.clone(), Some(mapped.kind))),
        [] => {
            let domain = domain.unwrap_or(&target.settings.expected.domain);
            let name = match domain {
                "" => ObjectName::Vmd(item.to_owned()),
                domain => ObjectName::domain(domain, item),
            };
            Ok((name, None))
        }
        _ => Err(Failure::Profile(format!(
            "the point list has {point} in several domains; write DOMAIN/NAME"
        ))),
    }
}

pub(crate) async fn read(
    target: Target,
    point: &str,
    kind: Option<Kind>,
    out: &mut dyn Write,
) -> Result<(), Failure> {
    let (name, listed) = resolve(&target, point)?;
    let kind = kind.map(|kind| match kind {
        Kind::Real => PointKind::Real,
        Kind::Discrete => PointKind::Discrete,
        Kind::State => PointKind::State,
    });
    let (connection, _) = target.connect(out).await?;
    let names = [name.clone()];
    let reading = connection.handle.read(&names);
    let result = within(&target.settings, reading).await??.into_iter().next();
    target.leave(connection).await;
    let shown = show::name(&name);
    let data = match result {
        Some(Ok(data)) => data,
        Some(Err(error)) => {
            let reason = format!("{shown} cannot be read: access error {}", error.0);
            return Err(Failure::Partner(reason));
        }
        None => return Err(Failure::Partner("the answer holds no value".to_owned())),
    };
    writeln!(out, "{shown}")?;
    writeln!(out, "  as sent: {}", show::data(&data))?;
    match kind.or(listed) {
        Some(kind) => {
            let point = decode(kind, &data, target.settings.layout);
            let point = point.map_err(|error| Failure::Partner(format!("{shown}: {error}")))?;
            writeln!(out, "  as {}: {}", show::kind(kind), show::point(&point))?;
        }
        None => writeln!(
            out,
            "  not in the point list; say what it is with --kind to have it decoded"
        )?,
    }
    Ok(())
}
