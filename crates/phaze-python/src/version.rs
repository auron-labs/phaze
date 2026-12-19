use std::str::FromStr;

use pep440_rs::{Version, VersionSpecifier, VersionSpecifiers};
use phaze_core::{Diff, Mode, Release};
use semver::BuildMetadata;

pub(crate) const CONSTRAINT_SEPARATOR: &str = " | ";
pub(crate) const CONSTRAINT_GUARD_SEPARATOR: &str = " & ";

pub(crate) fn split_guard(spec: &str) -> (&str, Option<&str>) {
    spec.split_once(CONSTRAINT_GUARD_SEPARATOR)
        .map_or((spec, None), |(editable, guard)| (editable, Some(guard)))
}

#[derive(Clone, Copy)]
pub(crate) enum Dialect {
    Pep,
    Poetry,
}

enum Range {
    Pep(VersionSpecifier),
    Caret,
    Tilde,
}

pub(crate) struct Constraint<'a> {
    op: &'a str,
    spacing: &'a str,
    suffix: &'a str,
    rest: VersionSpecifiers,
    range: Range,
    version: Version,
}

impl<'a> Constraint<'a> {
    pub(crate) fn parse(input: &'a str, dialect: Dialect) -> Option<Self> {
        let head = input.split(',').next()?.trim_end();
        let suffix = &input[head.len()..];
        let rest = if suffix.trim().is_empty() {
            VersionSpecifiers::empty()
        } else {
            suffix.trim_start().strip_prefix(',')?.parse().ok()?
        };
        let (op, value) = ["==", ">=", "~=", ">", "^", "~"]
            .into_iter()
            .find_map(|op| head.strip_prefix(op).map(|value| (op, value)))
            .unwrap_or(("", head));
        let raw = value.trim_start();
        let spacing = &value[..value.len() - raw.len()];
        let version: Version = raw.parse().ok()?;
        let range = match (dialect, op) {
            (Dialect::Poetry, "^") => Range::Caret,
            (Dialect::Poetry, "~") => Range::Tilde,
            (Dialect::Poetry, "") => Range::Pep(format!("=={raw}").parse().ok()?),
            (_, "" | "^" | "~") => return None,
            _ => Range::Pep(head.parse().ok()?),
        };
        Some(Self {
            op,
            spacing,
            suffix,
            rest,
            range,
            version,
        })
    }

    fn matches(&self, candidate: &Version) -> bool {
        match &self.range {
            Range::Pep(specifier) => specifier.contains(candidate),
            Range::Caret | Range::Tilde => {
                let release = self.version.release();
                let width = match self.range {
                    Range::Caret => release
                        .iter()
                        .position(|part| *part != 0)
                        .map_or(release.len(), |index| index + 1),
                    _ => release.len().min(2),
                };
                self.version.epoch() == candidate.epoch()
                    && candidate >= &self.version
                    && same_prefix(&self.version, candidate, width)
            }
        }
    }

    fn bump(&self, version: &Version) -> String {
        let op = if self.op == ">" { ">=" } else { self.op };
        let value = if matches!(op, "" | "==") {
            version.to_string()
        } else {
            let width = self.version.release().len();
            let full_width = width.max(version.release().len());
            let with_width = |width| {
                version.clone().with_release(
                    version
                        .release()
                        .iter()
                        .copied()
                        .chain(std::iter::repeat(0))
                        .take(width),
                )
            };
            let rounded = with_width(width);
            if (version.any_prerelease() || version.post().is_some() || !version.local().is_empty())
                || rounded < self.version
                || (self.op == ">" && rounded == self.version)
            {
                with_width(full_width).to_string()
            } else {
                rounded.to_string()
            }
        };
        format!("{op}{}{value}{}", self.spacing, self.suffix)
    }

    /// Replace the whole constraint with an exact version; a Poetry bare version stays bare.
    fn pin(&self, version: &Version) -> String {
        let op = if self.op.is_empty() { "" } else { "==" };
        format!("{op}{}{version}", self.spacing)
    }

    fn is_exact(&self) -> bool {
        matches!(self.op, "" | "==") && self.suffix.trim().is_empty()
    }

    fn render(
        &self,
        original: &str,
        version: &Version,
        mode: Mode,
        latest: bool,
        pin: bool,
    ) -> Option<String> {
        if version < &self.version
            || (self.op == ">" && version == &self.version)
            || !self.rest.contains(version)
        {
            return None;
        }
        if !matches!(mode, Mode::Newest | Mode::Latest)
            && !self.version.any_prerelease()
            && version.any_prerelease()
        {
            return None;
        }
        let permitted = match mode {
            Mode::Default => self.matches(version),
            Mode::Minor => same_version_line(&self.version, version, 1),
            Mode::Patch => same_version_line(&self.version, version, 2),
            Mode::Latest => latest,
            Mode::Major | Mode::Newest => true,
        };
        if !permitted {
            return None;
        }
        let next = if version == &self.version && (!pin || self.is_exact()) {
            original.to_owned()
        } else if pin {
            self.pin(version)
        } else {
            self.bump(version)
        };
        let includes_release = Constraint::parse(&next, Dialect::Poetry)?.matches(version);
        includes_release.then_some(next)
    }
}

pub(crate) fn select_update(
    current: &str,
    releases: &[Release],
    mode: Mode,
    pin: bool,
) -> Option<(String, Diff)> {
    let (editable, guard) = split_guard(current);
    let guard_check = match guard {
        Some(guard) => Some(Constraint::parse(guard, Dialect::Poetry)?),
        None => None,
    };
    let constraints = editable
        .split(CONSTRAINT_SEPARATOR)
        .map(|part| Some((part, Constraint::parse(part, Dialect::Poetry)?)))
        .collect::<Option<Vec<_>>>()?;
    let (version, mut next, baseline) = releases
        .iter()
        .filter_map(|release| {
            let version = decode(&release.version)?;
            if guard_check.as_ref().is_some_and(|constraint| {
                !constraint.matches(&version) || !constraint.rest.contains(&version)
            }) {
                return None;
            }
            let mut baseline = None;
            let mut specs = Vec::new();
            for (original, constraint) in &constraints {
                let next = constraint.render(original, &version, mode, release.latest, pin)?;
                if &next != original {
                    let anchor = &constraint.version;
                    baseline =
                        Some(baseline.map_or(anchor, |current| std::cmp::min(current, anchor)));
                }
                specs.push(next);
            }
            Some((version, specs.join(CONSTRAINT_SEPARATOR), baseline))
        })
        .max_by(|a, b| a.0.cmp(&b.0))?;
    let baseline = baseline?;
    let diff = if baseline == &version {
        Diff::None
    } else if !same_version_line(baseline, &version, 1) {
        Diff::Major
    } else if !same_version_line(baseline, &version, 2) {
        Diff::Minor
    } else {
        Diff::Patch
    };
    if let Some(guard) = guard {
        next.push_str(CONSTRAINT_GUARD_SEPARATOR);
        next.push_str(guard);
    }
    Some((next, diff))
}

fn same_prefix(left: &Version, right: &Version, width: usize) -> bool {
    (0..width).all(|index| {
        left.release().get(index).copied().unwrap_or(0)
            == right.release().get(index).copied().unwrap_or(0)
    })
}

fn same_version_line(left: &Version, right: &Version, width: usize) -> bool {
    left.epoch() == right.epoch() && same_prefix(left, right, width)
}

// The core release container uses semver; keep the exact PEP 440 version in build
// metadata and only order these releases by their decoded PEP 440 versions.
pub(crate) fn encode(version: &Version) -> Option<semver::Version> {
    let mut parts = version
        .release()
        .iter()
        .copied()
        .chain(std::iter::repeat(0));
    let mut release = semver::Version::new(parts.next()?, parts.next()?, parts.next()?);
    let encoded = version
        .to_string()
        .replace('!', "-epoch-")
        .replace('+', "-local-");
    release.build = BuildMetadata::new(&format!("pypi.{encoded}")).ok()?;
    Some(release)
}

fn decode(version: &semver::Version) -> Option<Version> {
    Version::from_str(
        &version
            .build
            .as_str()
            .strip_prefix("pypi.")?
            .replace("-epoch-", "!")
            .replace("-local-", "+"),
    )
    .ok()
}
