//! `list`: the names the partner gives.

use std::io::Write;

use tase2_mms::MmsError;
use tase2_mms::name_list::{NameClass, Scope};

use crate::connect::{Target, within};
use crate::{Failure, show};

pub(crate) async fn list(target: Target, out: &mut dyn Write) -> Result<(), Failure> {
    let (connection, _) = target.connect(out).await?;
    let handle = &connection.handle;
    let settings = &target.settings;
    let domains = handle.name_list(NameClass::Domains, Scope::Vmd);
    let domains = within(settings, domains).await??;
    let scopes = std::iter::once(None).chain(domains.iter().map(Some));
    for domain in scopes {
        let of = match domain {
            Some(domain) => format!("domain {}", show::text(domain)),
            None => "the whole server".to_owned(),
        };
        let scope = || domain.map_or(Scope::Vmd, |d| Scope::Domain(d.clone()));
        for (class, what) in [
            (NameClass::Variables, "variables"),
            (NameClass::VariableLists, "data sets"),
        ] {
            let names = handle.name_list(class, scope());
            match within(settings, names).await? {
                Ok(names) => {
                    writeln!(out, "{what} of {of} ({}):", names.len())?;
                    for name in names {
                        writeln!(out, "  {}", show::text(&name))?;
                    }
                }
                // One list the partner does not give; the others may still come.
                Err(error @ (MmsError::Service(_) | MmsError::Rejected(_))) => {
                    writeln!(out, "{what} of {of}: not listed ({error})")?;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    target.leave(connection).await;
    Ok(())
}
