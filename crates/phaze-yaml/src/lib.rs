//! Locate scalars in YAML manifests and edit them without reformatting the rest of the file.

use std::{fs, io, io::Write, ops::Range, path::Path};

use saphyr_parser::{Event, Parser, ScalarStyle, ScanError};

/// A scalar mapping value or sequence item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scalar {
    /// Mapping keys and sequence indexes leading to the scalar.
    pub path: Vec<String>,
    pub value: String,
    /// Byte range of the value without quotes, or `None` when the source spells it differently
    /// (escapes, folding, block scalars).
    pub range: Option<Range<usize>>,
}

enum Frame {
    /// The key whose value comes next, or `None` when a key comes next.
    Mapping(Option<String>),
    Sequence(usize),
}

/// List every scalar value in document order. Duplicate keys are all reported.
pub fn scalars(text: &str) -> Result<Vec<Scalar>, ScanError> {
    // The parser reports character positions.
    let offsets: Vec<usize> = text
        .char_indices()
        .map(|(index, _)| index)
        .chain([text.len()])
        .collect();
    let mut frames: Vec<Frame> = Vec::new();
    let mut scalars = Vec::new();
    for event in Parser::new_from_str(text) {
        let (event, span) = event?;
        match event {
            Event::Scalar(value, style, ..) => {
                if let Some(Frame::Mapping(key @ None)) = frames.last_mut() {
                    *key = Some(value.into_owned());
                    continue;
                }
                let range = if matches!(style, ScalarStyle::Literal | ScalarStyle::Folded) {
                    None
                } else {
                    let start = offsets[span.start.index()];
                    let end = offsets[span.end.index()];
                    text[start..end]
                        .find(value.as_ref())
                        .map(|offset| start + offset..start + offset + value.len())
                };
                scalars.push(Scalar {
                    path: path(&frames),
                    value: value.into_owned(),
                    range,
                });
                finish_value(&mut frames);
            }
            Event::Alias(_) => finish_value(&mut frames),
            Event::MappingStart(..) => frames.push(Frame::Mapping(None)),
            Event::SequenceStart(..) => frames.push(Frame::Sequence(0)),
            Event::MappingEnd | Event::SequenceEnd => {
                frames.pop();
                finish_value(&mut frames);
            }
            _ => {}
        }
    }
    Ok(scalars)
}

fn path(frames: &[Frame]) -> Vec<String> {
    frames
        .iter()
        .map(|frame| match frame {
            Frame::Mapping(key) => key.clone().unwrap_or_default(),
            Frame::Sequence(index) => index.to_string(),
        })
        .collect()
}

fn finish_value(frames: &mut [Frame]) {
    match frames.last_mut() {
        // A collection or alias used as a key has no usable name.
        Some(Frame::Mapping(key @ None)) => *key = Some(String::new()),
        Some(Frame::Mapping(key)) => *key = None,
        Some(Frame::Sequence(index)) => *index += 1,
        None => {}
    }
}

/// Replace non-overlapping byte ranges, leaving every other byte alone.
pub fn replace_ranges(text: &str, mut edits: Vec<(Range<usize>, String)>) -> String {
    edits.sort_by_key(|(range, _)| range.start);
    let mut output = text.to_owned();
    for (range, replacement) in edits.into_iter().rev() {
        output.replace_range(range, &replacement);
    }
    output
}

/// Atomically replace a manifest, following symlinks and keeping its permissions.
pub fn write_atomic(manifest: &Path, output: &str) -> io::Result<()> {
    let target = fs::canonicalize(manifest)?;
    let permissions = fs::metadata(&target)?.permissions();
    let mut temporary = tempfile::NamedTempFile::new_in(target.parent().unwrap_or(Path::new(".")))?;
    temporary.write_all(output.as_bytes())?;
    temporary.as_file().set_permissions(permissions)?;
    temporary.as_file().sync_all()?;
    temporary.persist(target).map_err(|failure| failure.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locates_values_across_styles() {
        let text = "é: ü\nservices:\n  web: &web\n    image: &img nginx:1.2 # note\n    ports: ['80', \"81\"]\n  db: {image: \"pg:16\"}\n";
        let found = scalars(text).expect("valid YAML");
        let literal = |scalar: &Scalar| text[scalar.range.clone().expect("range")].to_owned();
        let images: Vec<_> = found
            .iter()
            .filter(|scalar| scalar.path.last().is_some_and(|key| key == "image"))
            .map(|scalar| (scalar.path.join("."), literal(scalar)))
            .collect();
        assert_eq!(
            images,
            [
                ("services.web.image".to_owned(), "nginx:1.2".to_owned()),
                ("services.db.image".to_owned(), "pg:16".to_owned()),
            ]
        );
        assert_eq!(found[3].path, ["services", "web", "ports", "1"]);
        assert_eq!(literal(&found[3]), "81");
    }

    #[test]
    fn values_without_a_literal_source_have_no_range() {
        let found = scalars("a: |\n  text\nb: \"x\\ty\"\nc: *x\n? [k]\n: v\nd: end\n");
        assert!(found.is_err(), "unknown alias");
        let found = scalars("a: &x |\n  text\nb: \"x\\ty\"\nc: *x\n? [k]\n: v\nd: end\n")
            .expect("valid YAML");
        assert_eq!(found[0].range, None);
        assert_eq!(found[1].range, None);
        assert_eq!(found.last().expect("last").path, ["d"]);
    }

    #[test]
    fn replaces_ranges_in_any_order() {
        assert_eq!(
            replace_ranges("a b c", vec![(4..5, "long".into()), (0..1, "x".into())]),
            "x b long"
        );
    }
}
