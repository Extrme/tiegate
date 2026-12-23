//! Named variable lists, which are what TASE.2 calls data sets: define one,
//! ask for its members, delete it.

use tase2_ber::{Reader, Tag, Writer};

use crate::connection::Handle;
use crate::pdu::Service;
use crate::variable::{ObjectName, decode_member, encode_member};
use crate::{MmsError, ServiceError};

pub(crate) const DEFINE_NAMED_VARIABLE_LIST: u32 = 11;
pub(crate) const GET_NAMED_VARIABLE_LIST_ATTRIBUTES: u32 = 12;
pub(crate) const DELETE_NAMED_VARIABLE_LIST: u32 = 13;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListAttributes {
    /// Whether the peer lets the list be deleted.
    pub deletable: bool,
    /// The members, in the order their values come in.
    pub members: Vec<ObjectName>,
}

/// How many lists a deletion found, and how many of them are gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeleteCount {
    pub matched: u32,
    pub deleted: u32,
}

/// What became of the deletion of one list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deletion {
    Deleted,
    /// It exists, but the peer does not delete it.
    NotDeletable,
    NotFound,
}

fn encode_members(writer: &mut Writer, tag: u32, members: &[ObjectName]) {
    writer.constructed(Tag::context(tag).constructed(), |writer| {
        for member in members {
            encode_member(writer, member);
        }
    });
}

fn decode_members(mut reader: Reader<'_>) -> Result<Vec<ObjectName>, MmsError> {
    let mut members = Vec::new();
    while !reader.is_empty() {
        members.push(decode_member(&reader.expect(Tag::SEQUENCE)?)?);
    }
    Ok(members)
}

pub fn define_request(name: &ObjectName, members: &[ObjectName]) -> Service {
    Service::constructed(DEFINE_NAMED_VARIABLE_LIST, |writer| {
        name.encode(writer);
        encode_members(writer, 0, members);
    })
}

pub fn parse_define_request(service: &Service) -> Result<(ObjectName, Vec<ObjectName>), MmsError> {
    let mut fields = service.parameters()?;
    let name = ObjectName::decode(&fields.read()?)?;
    let members = fields.expect(Tag::context(0).constructed())?;
    fields.finish()?;
    Ok((name, decode_members(members.children()?)?))
}

/// The answer to a definition carries nothing.
pub fn define_response() -> Service {
    Service::primitive(DEFINE_NAMED_VARIABLE_LIST, Vec::new())
}

pub fn attributes_request(name: &ObjectName) -> Service {
    Service::constructed(GET_NAMED_VARIABLE_LIST_ATTRIBUTES, |writer| {
        name.encode(writer);
    })
}

pub fn parse_attributes_request(service: &Service) -> Result<ObjectName, MmsError> {
    let mut fields = service.parameters()?;
    let name = ObjectName::decode(&fields.read()?)?;
    fields.finish()?;
    Ok(name)
}

pub fn attributes_response(attributes: &ListAttributes) -> Service {
    Service::constructed(GET_NAMED_VARIABLE_LIST_ATTRIBUTES, |writer| {
        writer.boolean(Tag::context(0), attributes.deletable);
        encode_members(writer, 1, &attributes.members);
    })
}

pub fn parse_attributes_response(service: &Service) -> Result<ListAttributes, MmsError> {
    let mut fields = service.parameters()?;
    let deletable = fields.expect(Tag::context(0))?.as_bool()?;
    let members = fields.expect(Tag::context(1).constructed())?;
    // Later editions of MMS may name an access control list, which says
    // nothing about the members.
    fields.optional(Tag::context(2))?;
    fields.optional(Tag::context(2).constructed())?;
    fields.finish()?;
    Ok(ListAttributes {
        deletable,
        members: decode_members(members.children()?)?,
    })
}

/// Asks to delete the lists named. The scope of the deletion, "those named",
/// is the default and left out.
pub fn delete_request(names: &[ObjectName]) -> Service {
    Service::constructed(DELETE_NAMED_VARIABLE_LIST, |writer| {
        writer.constructed(Tag::context(1).constructed(), |writer| {
            for name in names {
                name.encode(writer);
            }
        });
    })
}

/// Reads a request to delete lists by name. Deleting a whole scope is refused:
/// we never ask for it.
pub fn parse_delete_request(service: &Service) -> Result<Vec<ObjectName>, MmsError> {
    let mut fields = service.parameters()?;
    if let Some(scope) = fields.optional(Tag::context(0))?
        && scope.as_i64()? != 0
    {
        return Err(MmsError::Protocol("deleting a whole scope".to_owned()));
    }
    let mut list = fields.expect(Tag::context(1).constructed())?.children()?;
    fields.finish()?;
    let mut names = Vec::new();
    while !list.is_empty() {
        names.push(ObjectName::decode(&list.read()?)?);
    }
    Ok(names)
}

pub fn delete_response(count: DeleteCount) -> Service {
    Service::constructed(DELETE_NAMED_VARIABLE_LIST, |writer| {
        writer.unsigned(Tag::context(0), count.matched.into());
        writer.unsigned(Tag::context(1), count.deleted.into());
    })
}

pub fn parse_delete_response(service: &Service) -> Result<DeleteCount, MmsError> {
    let mut fields = service.parameters()?;
    let count = DeleteCount {
        matched: fields.expect(Tag::context(0))?.as_u32()?,
        deleted: fields.expect(Tag::context(1))?.as_u32()?,
    };
    fields.finish()?;
    Ok(count)
}

/// "Object undefined" among the errors of definitions, and "object does not
/// exist" among those of access.
fn says_no_such_object(error: ServiceError) -> bool {
    matches!((error.class, error.code), (2, 1) | (7, 2))
}

impl Handle {
    /// Defines a list of `members`. The peer refuses with a service error if
    /// the name is taken or a member does not exist.
    pub async fn define_list(
        &self,
        name: &ObjectName,
        members: &[ObjectName],
    ) -> Result<(), MmsError> {
        self.request(define_request(name, members)).await?;
        Ok(())
    }

    pub async fn list_attributes(&self, name: &ObjectName) -> Result<ListAttributes, MmsError> {
        parse_attributes_response(&self.request(attributes_request(name)).await?)
    }

    /// Deletes one list. A peer may refuse with a service error instead of a
    /// count; one that says there is no such list counts as
    /// [`Deletion::NotFound`].
    pub async fn delete_list(&self, name: &ObjectName) -> Result<Deletion, MmsError> {
        let request = delete_request(std::slice::from_ref(name));
        let answer = match self.request(request).await {
            Err(MmsError::Service(error)) if says_no_such_object(error) => {
                return Ok(Deletion::NotFound);
            }
            answer => answer?,
        };
        let count = parse_delete_response(&answer)?;
        // We named one list. A count beyond that would mean that something
        // else was deleted, which must not pass as success.
        if count.matched > 1 || count.deleted > count.matched {
            return Err(MmsError::Protocol(format!(
                "one list was to be deleted: {} matched, {} deleted",
                count.matched, count.deleted
            )));
        }
        Ok(if count.deleted > 0 {
            Deletion::Deleted
        } else if count.matched > 0 {
            Deletion::NotDeletable
        } else {
            Deletion::NotFound
        })
    }
}
