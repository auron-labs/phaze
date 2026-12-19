//! Locate `uses` references in workflows and composite actions.

use std::ops::Range;
use std::path::Path;

use phaze_core::EcosystemError;
use phaze_yaml::Scalar;

/// A remote `uses` reference with the byte ranges needed to rewrite it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Use {
    pub name: String,
    /// `v4`, or `<sha> # v4.1.0` for SHA-pinned references.
    pub current: String,
    /// The text after `@`.
    pub reference: Range<usize>,
    /// The version word of a SHA pin's trailing comment.
    pub version: Option<Range<usize>>,
    /// Where a new version comment goes: after the value and its closing quote.
    pub comment_at: usize,
}

/// Whether `relative` (to the searched directory) holds `uses` references.
pub(crate) fn is_manifest(relative: &Path, recursive: bool) -> bool {
    if !matches!(
        relative.extension().and_then(|e| e.to_str()),
        Some("yml" | "yaml")
    ) {
        return false;
    }
    let directory = relative.parent().unwrap_or(Path::new(""));
    if directory.ends_with(".github/workflows") {
        return recursive || directory == Path::new(".github/workflows");
    }
    relative.file_stem().is_some_and(|stem| stem == "action")
        && (recursive
            || directory.as_os_str().is_empty()
            || directory.starts_with(".github/actions"))
}

fn is_uses_path(path: &[String]) -> bool {
    let path: Vec<&str> = path.iter().map(String::as_str).collect();
    matches!(
        path.as_slice(),
        ["jobs", _, "uses"] | ["jobs", _, "steps", _, "uses"] | ["runs", "steps", _, "uses"]
    )
}

pub(crate) fn parse_uses(path: &Path, text: &str) -> Result<Vec<Use>, EcosystemError> {
    let scalars = phaze_yaml::scalars(text)
        .map_err(|e| crate::error(format!("parsing {}", path.display()), e))?;
    Ok(scalars
        .into_iter()
        .filter(|scalar| is_uses_path(&scalar.path))
        .filter_map(|scalar| parse_use(text, scalar))
        .collect())
}

fn parse_use(text: &str, scalar: Scalar) -> Option<Use> {
    let range = scalar.range?;
    let value = scalar.value.as_str();
    if ["./", "../", "docker://"]
        .iter()
        .any(|p| value.starts_with(p))
        || value.contains("${{")
    {
        return None;
    }
    let (name, reference) = value.split_once('@')?;
    if !name.contains('/') {
        return None;
    }
    let reference_range = range.start + name.len() + 1..range.end;
    let quote = text[..range.start]
        .chars()
        .next_back()
        .filter(|c| matches!(c, '"' | '\''));
    let comment_at = range.end + quote.map_or(0, char::len_utf8);
    let line = text[comment_at..].lines().next().unwrap_or_default();
    let tail = line.trim_start();
    // Anything but a comment after the value (a flow mapping) leaves no room for a version comment.
    if !tail.is_empty() && !tail.starts_with('#') {
        return None;
    }
    if !is_sha(reference) {
        return Some(Use {
            name: name.to_owned(),
            current: reference.to_owned(),
            reference: reference_range,
            version: None,
            comment_at,
        });
    }
    let comment = tail.strip_prefix('#')?.trim_start();
    let word = comment.split_whitespace().next()?;
    crate::refs::parse_tag(word)?;
    // `comment` is a suffix of `line`.
    let start = comment_at + line.len() - comment.len();
    Some(Use {
        name: name.to_owned(),
        current: format!("{reference} # {word}"),
        reference: reference_range,
        version: Some(start..start + word.len()),
        comment_at,
    })
}

fn is_sha(reference: &str) -> bool {
    reference.len() == 40 && reference.bytes().all(|b| b.is_ascii_hexdigit())
}
