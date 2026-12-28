use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::Path;
use std::sync::LazyLock;
use std::{fs, io};

use phaze_core::{Dependency, DependencyKind, EcosystemError, Update};
use regex::Regex;
use reqwest::Url;
use toml_edit::{Document, Item, TableLike, Value};

use crate::error;
use crate::version::{
    CONSTRAINT_GUARD_SEPARATOR, CONSTRAINT_SEPARATOR, Constraint, Dialect, split_guard,
};

#[expect(clippy::expect_used, reason = "the pattern is a constant")]
static NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?\z").expect("package name")
});
#[expect(clippy::expect_used, reason = "the pattern is a constant")]
static REQUIREMENT: LazyLock<Regex> = LazyLock::new(|| {
    let name = r"[A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?";
    Regex::new(&format!(
        r"\A\s*(?<name>{name})\s*(?:\[\s*{name}(?:\s*,\s*{name})*\s*\])?\s*(?<spec>[^;]*)(?:;.*)?\z"
    ))
    .expect("requirement")
});
#[expect(clippy::expect_used, reason = "the pattern is a constant")]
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
            name == "pyproject.toml"
                || (name.starts_with("requirements")
                    && Path::new(name)
                        .extension()
                        .is_some_and(|extension| extension == "txt"))
        })
}

fn is_pyproject(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == "pyproject.toml")
}

pub(crate) enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}

impl Encoding {
    pub(crate) fn encode(self, text: String) -> Vec<u8> {
        let bytes = match self {
            Self::Utf8 => return text.into_bytes(),
            Self::Utf16Le => u16::to_le_bytes,
            Self::Utf16Be => u16::to_be_bytes,
        };
        std::iter::once(0xfeff)
            .chain(text.encode_utf16())
            .flat_map(bytes)
            .collect()
    }
}

type ReadCodeUnit = fn([u8; 2]) -> u16;

pub(crate) fn read_text(
    path: &Path,
    manifest: &Path,
) -> Result<(String, Encoding), EcosystemError> {
    let context = || format!("reading {}", manifest.display());
    let bytes = fs::read(path).map_err(|e| error(context(), e))?;
    let (encoding, read_unit): (_, ReadCodeUnit) = match bytes.as_slice() {
        [0xff, 0xfe, ..] if !is_pyproject(manifest) => (Encoding::Utf16Le, u16::from_le_bytes),
        [0xfe, 0xff, ..] if !is_pyproject(manifest) => (Encoding::Utf16Be, u16::from_be_bytes),
        _ => {
            return String::from_utf8(bytes)
                .map(|text| (text, Encoding::Utf8))
                .map_err(|e| error(context(), e));
        }
    };
    let (units, remainder) = bytes[2..].as_chunks::<2>();
    if !remainder.is_empty() {
        let invalid = io::Error::new(io::ErrorKind::InvalidData, "truncated UTF-16 code unit");
        return Err(error(context(), invalid));
    }
    let text = char::decode_utf16(units.iter().copied().map(read_unit))
        .collect::<Result<String, _>>()
        .map_err(|e| error(context(), e))?;
    Ok((text, encoding))
}

struct Entry {
    dependency: Dependency,
    spans: Vec<Range<usize>>,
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
        spans: vec![span],
    })
}

fn without_comment(line: &str) -> &str {
    let end = line
        .char_indices()
        .find(|&(index, ch)| {
            ch == '#' && (index == 0 || line[..index].ends_with(char::is_whitespace))
        })
        .map_or(line.len(), |(index, _)| index);
    &line[..end]
}

enum PrimaryIndex {
    Pypi,
    Alternate,
    Disabled,
}

impl PrimaryIndex {
    fn read_options(&mut self, line: &str) {
        let options = without_comment(line).trim_start();
        if matches!(self, Self::Disabled) || !options.starts_with('-') {
            return;
        }
        let mut words = options.split_whitespace();
        while let Some(option) = words.next() {
            let index = match option {
                "--no-index" => {
                    *self = Self::Disabled;
                    return;
                }
                "--index-url" | "-i" => words.next().unwrap_or_default(),
                option => {
                    let Some(index) = option.strip_prefix("--index-url=").or_else(|| {
                        option
                            .strip_prefix("-i")
                            .map(|index| index.trim_start_matches('='))
                    }) else {
                        continue;
                    };
                    index
                }
            };
            let is_pypi = Url::parse(index.trim_matches(['\'', '"'])).is_ok_and(|url| {
                matches!(url.scheme(), "https" | "http")
                    && matches!(url.host_str(), Some("pypi.org" | "pypi.python.org"))
                    && matches!(url.path(), "/simple" | "/simple/")
            });
            *self = if is_pypi { Self::Pypi } else { Self::Alternate };
        }
    }
}

fn requirements(path: &Path, text: &str) -> Vec<Entry> {
    let mut entries = Vec::new();
    let content = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut offset = text.len() - content.len();
    let mut continuation = None::<String>;
    let mut index = PrimaryIndex::Pypi;
    for line in content.split_inclusive('\n') {
        let line_text = line.trim_end_matches(['\r', '\n']);
        if !line_text.trim_start().starts_with('#')
            && let Some(fragment) = line_text.trim_end().strip_suffix('\\')
        {
            continuation
                .get_or_insert_with(String::new)
                .push_str(fragment);
        } else if let Some(mut logical_line) = continuation.take() {
            logical_line.push_str(line_text);
            index.read_options(&logical_line);
        } else {
            index.read_options(line_text);
            let line_text = without_comment(line_text);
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
        offset += line.len();
    }
    if let Some(logical_line) = continuation {
        index.read_options(&logical_line);
    }
    if matches!(index, PrimaryIndex::Pypi) {
        entries
    } else {
        Vec::new()
    }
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

fn poetry_uses_pypi(fields: &dyn TableLike) -> bool {
    !["git", "path", "url"]
        .iter()
        .any(|key| fields.contains_key(key))
        && fields.get("source").is_none_or(|source| {
            source
                .as_str()
                .is_some_and(|source| source.eq_ignore_ascii_case("pypi"))
        })
}

fn poetry_metadata_only(item: &Item) -> bool {
    item.as_table_like()
        .is_some_and(|fields| poetry_uses_pypi(fields) && !fields.contains_key("version"))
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
                if !poetry_uses_pypi(fields) {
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

fn shared_dependencies(
    project: Vec<Entry>,
    project_names: &BTreeMap<String, usize>,
    poetry: Option<&dyn TableLike>,
    path: &Path,
    text: &str,
) -> Vec<Entry> {
    let Some(poetry) = poetry else {
        return project;
    };
    let shared: BTreeSet<_> = poetry
        .iter()
        .filter(|(name, item)| !name.eq_ignore_ascii_case("python") && !poetry_metadata_only(item))
        .filter_map(|(name, _)| normalized_name(name))
        .filter(|name| project_names.contains_key(name))
        .collect();
    let mut entries = Vec::new();
    let mut groups: BTreeMap<String, Vec<Entry>> = BTreeMap::new();
    for entry in project {
        if let Some(name) = normalized_name(&entry.dependency.name)
            && shared.contains(&name)
            && entry.dependency.kind != DependencyKind::Dev
        {
            groups.entry(name).or_default().push(entry);
        } else {
            entries.push(entry);
        }
    }
    for entry in poetry_dependencies(path, text, poetry, DependencyKind::Prod) {
        if let Some(name) = normalized_name(&entry.dependency.name)
            && shared.contains(&name)
        {
            let Some(mut declarations) = groups.remove(&name) else {
                continue;
            };
            if project_names[&name] > 1 {
                for mut declaration in declarations {
                    declaration
                        .dependency
                        .current
                        .push_str(CONSTRAINT_GUARD_SEPARATOR);
                    declaration
                        .dependency
                        .current
                        .push_str(&entry.dependency.current);
                    entries.push(declaration);
                }
                continue;
            }
            let Some(mut combined) = declarations.pop() else {
                continue;
            };
            combined.dependency.current.push_str(CONSTRAINT_SEPARATOR);
            combined
                .dependency
                .current
                .push_str(&entry.dependency.current);
            if entry.dependency.kind == DependencyKind::Prod {
                combined.dependency.kind = DependencyKind::Prod;
            }
            combined.spans.extend(entry.spans);
            entries.push(combined);
        } else {
            entries.push(entry);
        }
    }
    entries
}

fn pyproject(path: &Path, text: &str) -> Result<Vec<Entry>, EcosystemError> {
    let doc = Document::parse(text).map_err(|e| error(format!("parsing {}", path.display()), e))?;
    let root = doc.as_item();
    let mut project = Vec::new();
    let mut project_names = BTreeMap::new();
    let primary = table(root, &["project"]).and_then(|project| project.get("dependencies"));
    let optional = table(root, &["project", "optional-dependencies"]);
    for (item, kind) in primary
        .into_iter()
        .map(|item| (item, DependencyKind::Prod))
        .chain(optional.into_iter().flat_map(|groups| {
            groups
                .iter()
                .map(|(_, item)| (item, DependencyKind::Optional))
        }))
    {
        project.extend(toml_requirements(path, text, item, kind));
        if let Some(array) = item.as_array() {
            for name in array.iter().filter_map(|value| {
                let (name, _) = requirement(value.as_str()?)?;
                normalized_name(name)
            }) {
                *project_names.entry(name).or_default() += 1;
            }
        }
    }
    if let Some(groups) = table(root, &["dependency-groups"]) {
        for (_, item) in groups.iter() {
            project.extend(toml_requirements(path, text, item, DependencyKind::Dev));
        }
    }
    let mut entries = shared_dependencies(
        project,
        &project_names,
        table(root, &["tool", "poetry", "dependencies"]),
        path,
        text,
    );
    if let Some(dependencies) = table(root, &["tool", "poetry", "dev-dependencies"]) {
        entries.extend(poetry_dependencies(
            path,
            text,
            dependencies,
            DependencyKind::Dev,
        ));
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
    if is_pyproject(path) {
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
    let mut replacements = Vec::new();
    for entry in entries(path, text)? {
        if let Some(update) = updates
            .iter()
            .find(|update| update.dependency == entry.dependency)
        {
            let (editable, _) = split_guard(&update.next);
            let values: Vec<_> = editable.split(CONSTRAINT_SEPARATOR).collect();
            if values.len() == entry.spans.len() {
                replacements.extend(entry.spans.into_iter().zip(values));
            }
        }
    }
    replacements.sort_unstable_by_key(|(span, _)| span.start);
    for (span, value) in replacements.into_iter().rev() {
        output.replace_range(span, value);
    }
    Ok(output)
}
