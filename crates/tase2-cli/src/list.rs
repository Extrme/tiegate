//! `list`: the names the partner gives.

use std::collections::{HashMap, HashSet};
use std::io::Write;

use tase2_mms::MmsError;
use tase2_mms::name_list::{NameClass, Scope};
use tase2_mms::variable::ObjectName;

use crate::connect::{Target, within};
use crate::{Failure, show};

/// The names, or `None` if the partner refuses this one list; others may still
/// come.
async fn names(
    target: &Target,
    listing: impl Future<Output = Result<Vec<String>, MmsError>>,
    what: &str,
    out: &mut dyn Write,
) -> Result<Option<Vec<String>>, Failure> {
    match within(&target.settings, listing).await? {
        Ok(names) => Ok(Some(names)),
        Err(error @ (MmsError::Service(_) | MmsError::Rejected(_))) => {
            writeln!(out, "{what}: not listed ({error})")?;
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// The domain of a point, `None` for one of the whole server, and its name.
fn place(point: &ObjectName) -> (Option<&String>, &String) {
    match point {
        ObjectName::Vmd(item) | ObjectName::Association(item) => (None, item),
        ObjectName::Domain { domain, item } => (Some(domain), item),
    }
}

pub(crate) async fn list(target: Target, out: &mut dyn Write) -> Result<(), Failure> {
    let connection = target.connect(out).await?;
    let handle = &connection.handle;
    let settings = &target.settings;
    let listing = handle.name_list(NameClass::Domains, Scope::Vmd);
    let listed = names(&target, listing, "domains", out).await?;
    let mut domains = listed.unwrap_or_default();
    // Those the profile names are asked about whether or not they are listed.
    let points = settings.points.iter();
    let named = points.filter_map(|point| place(&point.name).0);
    for domain in std::iter::once(&settings.expected.domain).chain(named) {
        if !domains.contains(domain) {
            domains.push(domain.clone());
        }
    }
    let mut variables: HashMap<Option<&String>, HashSet<String>> = HashMap::new();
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
            let listing = handle.name_list(class, scope());
            let what = format!("{what} of {of}");
            let Some(listed) = names(&target, listing, &what, out).await? else {
                continue;
            };
            writeln!(out, "{what} ({}):", listed.len())?;
            for name in &listed {
                writeln!(out, "  {}", show::text(name))?;
            }
            if class == NameClass::Variables {
                variables.insert(domain, listed.into_iter().collect());
            }
        }
    }
    for point in &settings.points {
        let (domain, item) = place(&point.name);
        if variables
            .get(&domain)
            .is_some_and(|all| !all.contains(item))
        {
            let name = show::name(&point.name);
            writeln!(out, "warning: the partner lacks {name}")?;
        }
    }
    target.leave(connection).await;
    Ok(())
}
