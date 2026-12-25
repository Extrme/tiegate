//! The pages, written as HTML. Everything that is not of the page itself goes
//! through [`escape`].

use std::fmt::Write;

use crate::users::Role;

/// `text` as it may stand in HTML, between tags and within `"`.
pub fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            c => escaped.push(c),
        }
    }
    escaped
}

/// Who a page is for.
pub struct Viewer<'a> {
    pub name: &'a str,
    pub role: Role,
    pub csrf: &'a str,
}

impl Viewer<'_> {
    pub fn edits(&self) -> bool {
        self.role == Role::Editor
    }

    /// The field every form that changes something carries.
    pub fn csrf_field(&self) -> String {
        let csrf = escape(self.csrf);
        format!("<input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">")
    }
}

/// A whole page around `content`, which is HTML.
pub fn page(title: &str, viewer: Option<&Viewer>, content: &str) -> String {
    let title = escape(title);
    let mut head = String::new();
    if let Some(viewer) = viewer {
        let name = escape(viewer.name);
        let role = viewer.role;
        let csrf = viewer.csrf_field();
        let _ = write!(
            head,
            "<nav><a href=\"/\">Overview</a><a href=\"/partners\">Partners</a>\
             <a href=\"/points\">Points</a>\
             <a href=\"/outputs\">Outputs</a><a href=\"/clients\">OPC UA clients</a>\
             <a href=\"/versions\">Versions</a></nav>\
             <form method=\"post\" action=\"/logout\">{csrf}\
             <span>{name} ({role})</span> <button>Sign out</button></form>"
        );
    }
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>{title} · TieGate</title>\n\
         <link rel=\"stylesheet\" href=\"/style.css\">\n\
         <script src=\"/app.js\" defer></script>\n</head>\n<body>\n\
         <header><strong>TieGate</strong>{head}</header>\n\
         <main>\n<h1>{title}</h1>\n{content}\n</main>\n</body>\n</html>\n"
    )
}

/// The sign-in page; `complaint` says why the last try did not get in.
pub fn login(complaint: Option<&str>) -> String {
    let complaint = complaint.map_or_else(String::new, |text| {
        format!("<p class=\"error\">{}</p>\n", escape(text))
    });
    let content = format!(
        "{complaint}<form method=\"post\" action=\"/login\" class=\"login\">\n\
         <label>Name <input name=\"name\" autocomplete=\"username\" required autofocus></label>\n\
         <label>Password <input type=\"password\" name=\"password\" \
         autocomplete=\"current-password\" required></label>\n\
         <button>Sign in</button>\n</form>"
    );
    page("Sign in", None, &content)
}

/// A page that only says something.
pub fn message(title: &str, viewer: Option<&Viewer>, text: &str) -> String {
    let content = format!("<p>{}</p>\n<p><a href=\"/\">Back</a></p>", escape(text));
    page(title, viewer, &content)
}

/// A list of lines, or nothing for none.
pub fn list(class: &str, lines: &[String]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut list = format!("<ul class=\"{}\">\n", escape(class));
    for line in lines {
        let _ = writeln!(list, "<li>{}</li>", escape(line));
    }
    list.push_str("</ul>\n");
    list
}

#[cfg(test)]
mod tests {
    use super::{escape, list, login};

    #[test]
    fn what_comes_from_outside_stays_text() {
        assert_eq!(
            escape("<a href=\"x\">&'"),
            "&lt;a href=&quot;x&quot;&gt;&amp;&#39;"
        );
        assert!(login(Some("<script>")).contains("&lt;script&gt;"));
        assert!(!list("x", &["<b>".to_owned()]).contains("<b>"));
        assert_eq!(list("x", &[]), "");
    }
}
