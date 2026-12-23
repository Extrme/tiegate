//! GetNameList: which domains, variables and variable lists a peer has. Long
//! lists come in parts; the next one is asked for by the last name received.

use std::collections::HashSet;

use tase2_ber::Tag;

use crate::MmsError;
use crate::connection::Handle;
use crate::pdu::Service;

pub(crate) const GET_NAME_LIST: u32 = 1;

/// How far a list may go before it is not believed. The defaults are more than
/// any peer of ours will need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NameListLimits {
    pub names: usize,
    /// The space the names take together.
    pub bytes: usize,
    /// Parts one list may come in, which also bounds how long it takes.
    pub parts: usize,
}

impl Default for NameListLimits {
    fn default() -> Self {
        Self {
            names: 100_000,
            bytes: 8 * 1024 * 1024,
            parts: 2_000,
        }
    }
}

/// What kind of object to list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameClass {
    Variables,
    VariableLists,
    Domains,
}

impl NameClass {
    fn code(self) -> i64 {
        match self {
            NameClass::Variables => 0,
            NameClass::VariableLists => 2,
            NameClass::Domains => 9,
        }
    }
}

/// Where to look.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// The whole server.
    Vmd,
    Domain(String),
    /// This association.
    Association,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameListRequest {
    pub class: NameClass,
    pub scope: Scope,
    /// The last name already received.
    pub continue_after: Option<String>,
}

/// One part of a list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameListPart {
    pub names: Vec<String>,
    pub more_follows: bool,
}

pub fn name_list_request(request: &NameListRequest) -> Service {
    Service::constructed(GET_NAME_LIST, |writer| {
        writer.constructed(Tag::context(0).constructed(), |writer| {
            writer.integer(Tag::context(0), request.class.code());
        });
        writer.constructed(Tag::context(1).constructed(), |writer| {
            match &request.scope {
                Scope::Vmd => writer.null(Tag::context(0)),
                Scope::Domain(domain) => writer.string(Tag::context(1), domain),
                Scope::Association => writer.null(Tag::context(2)),
            }
        });
        if let Some(after) = &request.continue_after {
            writer.string(Tag::context(2), after);
        }
    })
}

pub fn parse_name_list_request(service: &Service) -> Result<NameListRequest, MmsError> {
    let mut fields = service.parameters()?;
    let mut class = fields.expect(Tag::context(0).constructed())?.children()?;
    let class = match class.expect(Tag::context(0))?.as_i64()? {
        0 => NameClass::Variables,
        2 => NameClass::VariableLists,
        9 => NameClass::Domains,
        other => {
            return Err(MmsError::Protocol(format!("object class {other}")));
        }
    };
    let scope = fields
        .expect(Tag::context(1).constructed())?
        .children()?
        .read()?;
    let scope = match scope.tag {
        tag if tag == Tag::context(0) => Scope::Vmd,
        tag if tag == Tag::context(1) => Scope::Domain(scope.as_str()?.to_owned()),
        tag if tag == Tag::context(2) => Scope::Association,
        tag => return Err(MmsError::Protocol(format!("no scope, but {tag}"))),
    };
    let continue_after = fields
        .optional(Tag::context(2))?
        .map(|name| name.as_str().map(str::to_owned))
        .transpose()?;
    // A field we would read over could change what is asked for.
    fields.finish()?;
    Ok(NameListRequest {
        class,
        scope,
        continue_after,
    })
}

pub fn name_list_response(part: &NameListPart) -> Service {
    Service::constructed(GET_NAME_LIST, |writer| {
        writer.constructed(Tag::context(0).constructed(), |writer| {
            for name in &part.names {
                writer.string(Tag::VISIBLE_STRING, name);
            }
        });
        writer.boolean(Tag::context(1), part.more_follows);
    })
}

pub fn parse_name_list_response(service: &Service) -> Result<NameListPart, MmsError> {
    let mut fields = service.parameters()?;
    let mut list = fields.expect(Tag::context(0).constructed())?.children()?;
    let mut names = Vec::new();
    while !list.is_empty() {
        let name = list.expect(Tag::VISIBLE_STRING)?;
        let name = name.as_str().map_err(|error| {
            MmsError::Protocol(format!("name {} of a list: {error}", names.len() + 1))
        })?;
        names.push(name.to_owned());
    }
    // Left out, it means that more follows.
    let more_follows = match fields.optional(Tag::context(1))? {
        Some(value) => value.as_bool()?,
        None => true,
    };
    fields.finish()?;
    Ok(NameListPart {
        names,
        more_follows,
    })
}

impl Handle {
    /// The whole list of names, in the order the peer gives them.
    pub async fn name_list(&self, class: NameClass, scope: Scope) -> Result<Vec<String>, MmsError> {
        let mut request = NameListRequest {
            class,
            scope,
            continue_after: None,
        };
        let mut names = Vec::new();
        let mut seen = HashSet::new();
        let mut bytes = 0_usize;
        let limits = self.name_list_limits();
        for _ in 0..limits.parts {
            let answer = self.request(name_list_request(&request)).await?;
            let part = parse_name_list_response(&answer)?;
            let before = names.len();
            for name in part.names {
                if seen.insert(name.clone()) {
                    bytes = bytes.saturating_add(name.len());
                    names.push(name);
                }
            }
            if !part.more_follows {
                return Ok(names);
            }
            // A part without anything new would be asked for again and again.
            if names.len() == before {
                return Err(MmsError::Protocol(
                    "the peer says more names follow, but sends no new ones".to_owned(),
                ));
            }
            if names.len() > limits.names || bytes > limits.bytes {
                return Err(MmsError::Protocol(format!(
                    "a list of more than {} names or {} bytes",
                    limits.names, limits.bytes
                )));
            }
            request.continue_after = names.last().cloned();
        }
        Err(MmsError::Protocol(format!(
            "a list in more than {} parts",
            limits.parts
        )))
    }
}
