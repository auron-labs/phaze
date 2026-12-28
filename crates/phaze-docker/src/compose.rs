//! Find image references in Compose files, including Jinja templates of them.

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;
use saphyr_parser::ScanError;

#[expect(clippy::expect_used, reason = "the pattern is a constant")]
static JINJA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)\{\{.*?\}\}|\{%.*?%\}|\{#.*?#\}").expect("valid Jinja pattern")
});

/// An `image:` value that phaze can update.
#[derive(Debug, PartialEq, Eq)]
pub struct Image {
    /// The reference without tag or digest.
    pub name: String,
    /// The tag, `tag@digest`, or `latest` when untagged.
    pub current: String,
    /// Byte range from the end of the name to the end of the reference.
    pub suffix: Range<usize>,
}

/// Blank out Jinja so the text parses as YAML, keeping every byte offset and line break.
/// An expression sharing its line with other text becomes word characters so it still
/// reads as part of the surrounding scalar or key. Its continuation lines stay blank, since
/// Jinja does not follow YAML indentation.
fn mask(text: &str) -> String {
    let mut masked = String::with_capacity(text.len());
    let mut copied = 0;
    for construct in JINJA.find_iter(text) {
        masked.push_str(&text[copied..construct.start()]);
        let mut filler =
            if construct.as_str().starts_with("{{") && !alone_on_line(text, &construct.range()) {
                'x'
            } else {
                ' '
            };
        for c in construct.as_str().chars() {
            if matches!(c, '\n' | '\r') {
                masked.push(c);
                filler = ' ';
            } else {
                masked.extend(std::iter::repeat_n(filler, c.len_utf8()));
            }
        }
        copied = construct.end();
    }
    masked.push_str(&text[copied..]);
    masked
}

fn alone_on_line(text: &str, range: &Range<usize>) -> bool {
    let before = &text[..range.start];
    let after = &text[range.end..];
    before[before.rfind('\n').map_or(0, |i| i + 1)..]
        .trim()
        .is_empty()
        && after[..after.find('\n').unwrap_or(after.len())]
            .trim()
            .is_empty()
}

/// List the updatable images of `services.<name>.image`, skipping services that also build.
pub fn images(text: &str) -> Result<Vec<Image>, ScanError> {
    let scalars = phaze_yaml::scalars(&mask(text))?;
    let is_service_key =
        |path: &[String], key: &str| path.len() >= 3 && path[0] == "services" && path[2] == key;
    let building: Vec<&str> = scalars
        .iter()
        .filter(|scalar| is_service_key(&scalar.path, "build"))
        .map(|scalar| scalar.path[1].as_str())
        .collect();
    Ok(scalars
        .iter()
        .filter(|scalar| {
            scalar.path.len() == 3
                && is_service_key(&scalar.path, "image")
                && !building.contains(&scalar.path[1].as_str())
        })
        .filter_map(|scalar| {
            let range = scalar.range.clone()?;
            // Templated and interpolated references cannot be resolved statically.
            let reference = &text[range.clone()];
            if ["{{", "{%", "{#", "$"]
                .iter()
                .any(|marker| reference.contains(marker))
            {
                return None;
            }
            parse_reference(reference, range.start)
        })
        .collect())
}

/// Split `[registry/]repo[:tag][@sha256:digest]`; `start` is the reference's byte offset.
fn parse_reference(reference: &str, start: usize) -> Option<Image> {
    if reference.is_empty() || reference.contains(char::is_whitespace) {
        return None;
    }
    let (rest, digest) = match reference.split_once('@') {
        Some((rest, digest)) => (rest, Some(digest)),
        None => (reference, None),
    };
    if digest.is_some_and(|digest| !digest.starts_with("sha256:")) {
        return None;
    }
    // A colon before the last slash belongs to a registry port.
    let (name, tag) = match rest.rfind(':').filter(|&i| !rest[i..].contains('/')) {
        Some(i) => (&rest[..i], Some(&rest[i + 1..])),
        None => (rest, None),
    };
    if name.is_empty() || tag == Some("") {
        return None;
    }
    let current = match (tag, digest) {
        (Some(tag), Some(digest)) => format!("{tag}@{digest}"),
        (Some(tag), None) => tag.to_owned(),
        (None, None) => "latest".to_owned(),
        (None, Some(_)) => return None,
    };
    Some(Image {
        name: name.to_owned(),
        current,
        suffix: start + name.len()..start + reference.len(),
    })
}
