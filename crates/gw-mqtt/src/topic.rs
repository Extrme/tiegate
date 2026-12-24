//! The topics, `tase2/v1/<partner>/<domain>/<point>` for values and
//! `tase2/v1/<partner>/$status` for the connection. The number is the version
//! of the format.

use gw_core::point::PointId;

const ROOT: &str = "tase2/v1";

/// A name must not be able to pass for a level of the topic or a wildcard of a
/// subscription, and a topic must not hold a NUL.
fn escape(part: &str) -> String {
    let mut escaped = String::with_capacity(part.len());
    for c in part.chars() {
        match c {
            '%' => escaped.push_str("%25"),
            '/' => escaped.push_str("%2F"),
            '+' => escaped.push_str("%2B"),
            '#' => escaped.push_str("%23"),
            '\0' => escaped.push_str("%00"),
            c => escaped.push(c),
        }
    }
    escaped
}

/// Where the values of a point go. What the partner holds outside of any domain
/// has an empty level in the place of the domain.
pub fn value(point: &PointId) -> String {
    format!(
        "{ROOT}/{}/{}/{}",
        escape(point.partner()),
        escape(point.domain()),
        escape(point.name())
    )
}

/// Where the state of the connection to a partner goes. It has one level less
/// than the topic of any point.
pub fn status(partner: &str) -> String {
    format!("{ROOT}/{}/$status", escape(partner))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn names_cannot_change_the_shape_of_a_topic() {
        let point = PointId::new("a/b", "+", "#%\0");
        assert_eq!(value(&point), "tase2/v1/a%2Fb/%2B/%23%25%00");
        assert_eq!(status("#"), "tase2/v1/%23/$status");
        let outside = PointId::new("a", "", "$status");
        assert_eq!(value(&outside), "tase2/v1/a//$status");
        assert_ne!(value(&outside), status("a"));
    }

    proptest! {
        #[test]
        fn different_points_have_different_topics(
            a in any::<(String, String, String)>(),
            b in any::<(String, String, String)>(),
        ) {
            let topic = |p: &(String, String, String)| value(&PointId::new(&p.0, &p.1, &p.2));
            prop_assert_eq!(a == b, topic(&a) == topic(&b));
            prop_assert_eq!(topic(&a).split('/').count(), 5);
            prop_assert!(!topic(&a).contains(['+', '#', '\0']));
        }
    }
}
