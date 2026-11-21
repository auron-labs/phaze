use std::ops::Range;
use std::path::Path;
use std::sync::LazyLock;

use phaze_core::{Dependency, DependencyKind, EcosystemError, Update};
use regex::Regex;
use toml_edit::{Document, Item, TableLike, Value};

use crate::error;
use crate::version::{Constraint, Dialect};

static NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?\z").expect("package name")
});
static REQUIREMENT: LazyLock<Regex> = LazyLock::new(|| {
    let name = r"[A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?";
    Regex::new(&format!(
        r"\A\s*(?<name>{name})\s*(?:\[\s*{name}(?:\s*,\s*{name})*\s*\])?\s*(?<spec>[^;]*)(?:;.*)?\z"
    ))
    .expect("requirement")
});
static NAME_SEPARATOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[-_.]+").expect("package name separator"));

pub(crate) fn normalized_name(name: &str) -> Option<String> {
    NAME.is_match(name).then(|| {
        NAME_SEPARATOR
            .replace_all(&name.to_ascii_lowercase(), "-")
            .into_owned()
    })
}

pub(crate) fn is_manifest(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name == "pyproject.toml" || (name.starts_with("requirements") && name.ends_with(".txt"))
        })
}

struct Entry {
    dependency: Dependency,
    span: Range<usize>,
}

fn trimmed_range(text: &str) -> Range<usize> {
    let start = text.len() - text.trim_start().len();
    start..text.trim_end().len().max(start)
}

fn requirement(input: &str) -> Option<(&str, Range<usize>)> {
    let captures = REQUIREMENT.captures(input)?;
    let name = captures.name("name")?.as_str();
    let spec = captures.name("spec")?;
    let mut range = trimmed_range(spec.as_str());
    if let Some(inner) = spec.as_str()[range.clone()]
        .strip_prefix('(')
        .and_then(|value| value.strip_suffix(')'))
    {
        let inner_range = trimmed_range(inner);
        range = (range.start + 1 + inner_range.start)..(range.start + 1 + inner_range.end);
    }
    Some((name, spec.start() + range.start..spec.start() + range.end))
}

fn entry(
    path: &Path,
    name: &str,
    kind: DependencyKind,
    text: &str,
    span: Range<usize>,
    dialect: Dialect,
) -> Option<Entry> {
    let current = &text[span.clone()];
    Constraint::parse(current, dialect)?;
    Some(Entry {
        dependency: Dependency {
            name: name.to_owned(),
            current: current.to_owned(),
            kind,
            manifest: path.to_owned(),
        },
        span,
    })
}

fn requirements(path: &Path, text: &str) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut offset = 0;
    let mut continued = false;
    for line in text.split_inclusive('\n') {
        let next_continued = line.trim_end().ends_with('\\');
        if !continued && !next_continued {
            let line_text = line.trim_end_matches(['\r', '\n']);
            let end = line_text
                .char_indices()
                .find(|&(index, ch)| {
                    ch == '#' && (index == 0 || line_text[..index].ends_with(char::is_whitespace))
                })
                .map_or(line_text.len(), |(index, _)| index);
            let line_text = &line_text[..end];
            if !line_text
                .split_whitespace()
                .any(|part| part == "--hash" || part.starts_with("--hash="))
                && let Some((name, span)) = requirement(line_text)
            {
                entries.extend(entry(
                    path,
                    name,
                    DependencyKind::Prod,
                    text,
                    offset + span.start..offset + span.end,
                    Dialect::Pep,
                ));
            }
        }
        continued = next_continued;
        offset += line.len();
    }
    entries
}

fn toml_span(text: &str, value: &Value, decoded: Range<usize>) -> Option<Range<usize>> {
    let span = value.span()?;
    let raw = &text[span.clone()];
    let prefix = if raw.starts_with("\"\"\"") || raw.starts_with("'''") {
        3 + if raw[3..].starts_with("\r\n") {
            2
        } else {
            usize::from(raw[3..].starts_with('\n'))
        }
    } else {
        1
    };
    let through_spec = value.as_str()?.get(..decoded.end)?;
    raw.get(prefix..)?
        .starts_with(through_spec)
        .then_some(span.start + prefix + decoded.start..span.start + prefix + decoded.end)
}

fn toml_requirements(path: &Path, text: &str, item: &Item, kind: DependencyKind) -> Vec<Entry> {
    let Some(array) = item.as_array() else {
        return Vec::new();
    };
    array
        .iter()
        .filter_map(|value| {
            let (name, decoded) = requirement(value.as_str()?)?;
            entry(
                path,
                name,
                kind,
                text,
                toml_span(text, value, decoded)?,
                Dialect::Pep,
            )
        })
        .collect()
}

fn poetry_dependencies(
    path: &Path,
    text: &str,
    table: &dyn TableLike,
    kind: DependencyKind,
) -> Vec<Entry> {
    table
        .iter()
        .filter_map(|(name, item)| {
            if name.eq_ignore_ascii_case("python") || !NAME.is_match(name) {
                return None;
            }
            let (value, optional) = if let Some(fields) = item.as_table_like() {
                if ["git", "path", "url", "source"]
                    .iter()
                    .any(|key| fields.contains_key(key))
                {
                    return None;
                }
                (
                    fields.get("version")?.as_value()?,
                    fields.get("optional").and_then(Item::as_bool) == Some(true),
                )
            } else {
                (item.as_value()?, false)
            };
            let span = toml_span(text, value, trimmed_range(value.as_str()?))?;
            let kind = if optional && kind == DependencyKind::Prod {
                DependencyKind::Optional
            } else {
                kind
            };
            entry(path, name, kind, text, span, Dialect::Poetry)
        })
        .collect()
}

fn table<'a>(root: &'a Item, keys: &[&str]) -> Option<&'a dyn TableLike> {
    keys.iter()
        .try_fold(root, |item, key| item.get(key))?
        .as_table_like()
}

fn pyproject(path: &Path, text: &str) -> Result<Vec<Entry>, EcosystemError> {
    let doc = Document::parse(text).map_err(|e| error(format!("parsing {}", path.display()), e))?;
    let root = doc.as_item();
    let mut entries = Vec::new();
    if let Some(item) = table(root, &["project"]).and_then(|project| project.get("dependencies")) {
        entries.extend(toml_requirements(path, text, item, DependencyKind::Prod));
    }
    for (keys, kind) in [
        (
            &["project", "optional-dependencies"][..],
            DependencyKind::Optional,
        ),
        (&["dependency-groups"][..], DependencyKind::Dev),
    ] {
        if let Some(groups) = table(root, keys) {
            for (_, item) in groups.iter() {
                entries.extend(toml_requirements(path, text, item, kind));
            }
        }
    }
    for (section, kind) in [
        ("dependencies", DependencyKind::Prod),
        ("dev-dependencies", DependencyKind::Dev),
    ] {
        if let Some(dependencies) = table(root, &["tool", "poetry", section]) {
            entries.extend(poetry_dependencies(path, text, dependencies, kind));
        }
    }
    if let Some(groups) = table(root, &["tool", "poetry", "group"]) {
        for (_, group) in groups.iter() {
            if let Some(dependencies) = table(group, &["dependencies"]) {
                entries.extend(poetry_dependencies(
                    path,
                    text,
                    dependencies,
                    DependencyKind::Dev,
                ));
            }
        }
    }
    Ok(entries)
}

fn entries(path: &Path, text: &str) -> Result<Vec<Entry>, EcosystemError> {
    if path
        .file_name()
        .is_some_and(|name| name == "pyproject.toml")
    {
        pyproject(path, text)
    } else {
        Ok(requirements(path, text))
    }
}

/// Read supported Python dependencies from one manifest.
pub fn parse_manifest(path: &Path, text: &str) -> Result<Vec<Dependency>, EcosystemError> {
    Ok(entries(path, text)?
        .into_iter()
        .map(|entry| entry.dependency)
        .collect())
}

/// Replace only the original version specifiers, leaving the other bytes intact.
pub fn rewrite_manifest(
    path: &Path,
    text: &str,
    updates: &[Update],
) -> Result<String, EcosystemError> {
    let mut output = text.to_owned();
    let mut entries = entries(path, text)?;
    entries.sort_unstable_by_key(|entry| entry.span.start);
    for entry in entries.into_iter().rev() {
        if let Some(update) = updates
            .iter()
            .find(|update| update.dependency == entry.dependency)
        {
            output.replace_range(entry.span, &update.next);
        }
    }
    Ok(output)
}
