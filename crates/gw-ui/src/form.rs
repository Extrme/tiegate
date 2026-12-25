//! What a browser sends of a form, `application/x-www-form-urlencoded`.

use std::collections::HashMap;

/// The fields of a form. Of a name that comes twice the last one stands.
pub fn parse(body: &[u8]) -> HashMap<String, String> {
    body.split(|&byte| byte == b'&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let mut halves = pair.splitn(2, |&byte| byte == b'=');
            let name = decode(halves.next().unwrap_or_default());
            (name, decode(halves.next().unwrap_or_default()))
        })
        .collect()
}

/// The query of an address with these fields.
pub fn encode<'a>(fields: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let encoded = |text: &str| {
        let mut out = String::new();
        for byte in text.bytes() {
            match byte {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                    out.push(char::from(byte));
                }
                _ => out.push_str(&format!("%{byte:02X}")),
            }
        }
        out
    };
    let pairs = fields
        .into_iter()
        .map(|(name, value)| format!("{}={}", encoded(name), encoded(value)));
    pairs.collect::<Vec<_>>().join("&")
}

fn decode(text: &[u8]) -> String {
    let hex = |byte: u8| char::from(byte).to_digit(16);
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text;
    while let Some((&first, after)) = rest.split_first() {
        rest = after;
        match first {
            b'+' => bytes.push(b' '),
            b'%' => match after {
                [high, low, after @ ..] if hex(*high).zip(hex(*low)).is_some() => {
                    let both = hex(*high).zip(hex(*low)).unwrap_or_default();
                    bytes.push(u8::try_from(both.0 * 16 + both.1).unwrap_or_default());
                    rest = after;
                }
                _ => bytes.push(b'%'),
            },
            other => bytes.push(other),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::{encode, parse};

    #[test]
    fn what_is_encoded_is_read_back() {
        let query = encode([("search", "a b&c=ä+%"), ("page", "2")]);
        assert_eq!(parse(query.as_bytes())["search"], "a b&c=ä+%");
        assert_eq!(parse(query.as_bytes())["page"], "2");
    }

    #[test]
    fn fields_are_read_as_a_browser_writes_them() {
        let fields = parse(b"name=anna&password=a+b%26c%3D%C3%A4&empty=&odd=%zz%2&flag");
        assert_eq!(fields["name"], "anna");
        assert_eq!(fields["password"], "a b&c=ä");
        assert_eq!(fields["empty"], "");
        assert_eq!(fields["odd"], "%zz%2");
        assert_eq!(fields["flag"], "");
    }
}
