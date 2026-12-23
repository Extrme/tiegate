use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Class {
    Universal,
    Application,
    Context,
    Private,
}

/// The identifier of a BER value: class, constructed bit and number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Tag {
    pub class: Class,
    pub constructed: bool,
    pub number: u32,
}

impl Tag {
    pub const BOOLEAN: Tag = Tag::universal(1);
    pub const INTEGER: Tag = Tag::universal(2);
    pub const BIT_STRING: Tag = Tag::universal(3);
    pub const OCTET_STRING: Tag = Tag::universal(4);
    pub const NULL: Tag = Tag::universal(5);
    pub const OID: Tag = Tag::universal(6);
    pub const EXTERNAL: Tag = Tag::universal(8).constructed();
    pub const SEQUENCE: Tag = Tag::universal(16).constructed();
    pub const SET: Tag = Tag::universal(17).constructed();
    pub const VISIBLE_STRING: Tag = Tag::universal(26);

    const fn new(class: Class, number: u32) -> Self {
        Self {
            class,
            constructed: false,
            number,
        }
    }

    /// A primitive universal tag.
    pub const fn universal(number: u32) -> Self {
        Self::new(Class::Universal, number)
    }

    /// A primitive application tag.
    pub const fn application(number: u32) -> Self {
        Self::new(Class::Application, number)
    }

    /// A primitive context-specific tag.
    pub const fn context(number: u32) -> Self {
        Self::new(Class::Context, number)
    }

    /// The same tag with the constructed bit set.
    pub const fn constructed(self) -> Self {
        Self {
            class: self.class,
            constructed: true,
            number: self.number,
        }
    }
}

impl fmt::Display for Tag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let class = match self.class {
            Class::Universal => "universal",
            Class::Application => "application",
            Class::Context => "context",
            Class::Private => "private",
        };
        let form = if self.constructed {
            "constructed"
        } else {
            "primitive"
        };
        write!(f, "[{class} {}, {form}]", self.number)
    }
}
