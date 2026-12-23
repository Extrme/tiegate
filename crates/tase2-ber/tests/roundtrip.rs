//! What the writer produces, the reader gives back.

use proptest::prelude::*;
use tase2_ber::{BitString, Class, Oid, Reader, Tag, Writer};

#[derive(Debug, Clone, PartialEq)]
enum Node {
    Primitive(Tag, Vec<u8>),
    Constructed(Tag, Vec<Node>),
}

fn tag() -> impl Strategy<Value = Tag> {
    let class = prop_oneof![
        Just(Class::Universal),
        Just(Class::Application),
        Just(Class::Context),
        Just(Class::Private),
    ];
    (class, 1_u32..100_000).prop_map(|(class, number)| Tag {
        class,
        constructed: false,
        number,
    })
}

fn node() -> impl Strategy<Value = Node> {
    let leaf = (tag(), proptest::collection::vec(any::<u8>(), 0..300))
        .prop_map(|(tag, content)| Node::Primitive(tag, content));
    leaf.prop_recursive(6, 64, 8, |inner| {
        (tag(), proptest::collection::vec(inner, 0..8))
            .prop_map(|(tag, children)| Node::Constructed(tag.constructed(), children))
    })
}

fn encode(node: &Node, writer: &mut Writer) {
    match node {
        Node::Primitive(tag, content) => writer.primitive(*tag, content),
        Node::Constructed(tag, children) => writer.constructed(*tag, |writer| {
            for child in children {
                encode(child, writer);
            }
        }),
    }
}

fn decode(reader: &mut Reader<'_>) -> Node {
    let value = reader.read().unwrap();
    if !value.tag.constructed {
        return Node::Primitive(value.tag, value.value().to_vec());
    }
    let mut children = value.children().unwrap();
    let mut nodes = Vec::new();
    while !children.is_empty() {
        nodes.push(decode(&mut children));
    }
    Node::Constructed(value.tag, nodes)
}

/// Reads everything that can be read, whatever the bytes are.
fn walk(mut reader: Reader<'_>) {
    while let Ok(value) = reader.read() {
        let _ = (
            value.as_bool(),
            value.as_i64(),
            value.as_u64(),
            value.as_bit_string(),
            value.as_oid(),
            value.as_str(),
        );
        if let Ok(children) = value.children() {
            walk(children);
        }
    }
}

proptest! {
    #[test]
    fn trees(tree in node()) {
        let mut writer = Writer::new();
        encode(&tree, &mut writer);
        let bytes = writer.into_bytes();
        let mut reader = Reader::new(&bytes);
        prop_assert_eq!(decode(&mut reader), tree);
        prop_assert!(reader.is_empty());
    }

    #[test]
    fn numbers(signed in any::<i64>(), unsigned in any::<u64>()) {
        let mut writer = Writer::new();
        writer.integer(Tag::INTEGER, signed);
        writer.unsigned(Tag::INTEGER, unsigned);
        let bytes = writer.into_bytes();
        let mut reader = Reader::new(&bytes);
        prop_assert_eq!(reader.read().unwrap().as_i64(), Ok(signed));
        prop_assert_eq!(reader.read().unwrap().as_u64(), Ok(unsigned));
    }

    #[test]
    fn bit_strings(set in proptest::collection::vec(any::<bool>(), 0..80)) {
        let mut bits = BitString::zeros(set.len());
        for (index, value) in set.iter().enumerate() {
            bits.set(index, *value);
        }
        let mut writer = Writer::new();
        writer.bit_string(Tag::BIT_STRING, &bits);
        let bytes = writer.into_bytes();
        let decoded = Reader::new(&bytes).read().unwrap().as_bit_string().unwrap();
        prop_assert_eq!(decoded.len(), set.len());
        for (index, value) in set.iter().enumerate() {
            prop_assert_eq!(decoded.get(index), *value);
        }
    }

    #[test]
    fn object_identifiers(first in 0_u32..3, second in 0_u32..40,
                          rest in proptest::collection::vec(any::<u32>(), 0..20)) {
        let mut arcs = vec![first, second];
        arcs.extend(rest);
        let oid = Oid::new(&arcs).unwrap();
        let mut writer = Writer::new();
        writer.oid(Tag::OID, &oid);
        let bytes = writer.into_bytes();
        prop_assert_eq!(Reader::new(&bytes).read().unwrap().as_oid(), Ok(oid));
    }

    #[test]
    fn random_bytes_never_panic(input in proptest::collection::vec(any::<u8>(), 0..512)) {
        walk(Reader::new(&input));
    }
}
