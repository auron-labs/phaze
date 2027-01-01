//! Ecosystem-independent dependency discovery and version selection contracts.

mod cache;

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub use cache::{Cache, cached};

/// A manifest dependency section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DependencyKind {
    Prod,
    Dev,
    Peer,
    Optional,
    Build,
}

/// A dependency as declared in its source manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dependency {
    pub name: String,
    pub current: String,
    pub kind: DependencyKind,
    pub manifest: PathBuf,
}

/// A non-deprecated available release, optionally marked as the registry latest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    pub latest: bool,
}

/// The maximum permitted version movement.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Default,
    Major,
    Minor,
    Patch,
    Latest,
    Newest,
}

/// The most significant changed version component.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Diff {
    None,
    Patch,
    Minor,
    Major,
}

/// Classify prerelease transitions as patch changes when numeric components match.
pub fn classify(current: &Version, next: &Version) -> Diff {
    if current == next {
        Diff::None
    } else if current.major != next.major {
        Diff::Major
    } else if current.minor != next.minor {
        Diff::Minor
    } else {
        Diff::Patch
    }
}

/// A simple range that can be bumped without losing its operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    prefix: String,
    precision: usize,
    pub version: Version,
}

impl Spec {
    /// Parse exact versions and single ^, ~, >=, >, <=, <, or = ranges.
    pub fn parse(input: &str) -> Option<Self> {
        let input = input.trim();
        let split = input.find(|c: char| c.is_ascii_digit())?;
        let prefix = &input[..split];
        if !["", "^", "~", ">=", ">", "<=", "<", "="].contains(&prefix.trim()) {
            return None;
        }
        let raw = &input[split..];
        let precision = raw.split(['-', '+']).next()?.split('.').count();
        let normalized = match precision {
            1 => format!("{raw}.0.0"),
            2 => format!("{raw}.0"),
            3 => raw.to_owned(),
            _ => return None,
        };
        let version = Version::parse(&normalized).ok()?;
        Some(Self {
            prefix: prefix.to_owned(),
            precision,
            version,
        })
    }

    /// Preserve range operators, making exclusive lower bounds include the selected release.
    pub fn bump(&self, version: &Version) -> String {
        let prefix = if self.prefix.trim() == ">" {
            ">="
        } else {
            &self.prefix
        };
        let value = match self.precision {
            _ if !version.pre.is_empty() => version.to_string(),
            1 => version.major.to_string(),
            2 => format!("{}.{}", version.major, version.minor),
            _ => version.to_string(),
        };
        format!("{prefix}{value}")
    }

    /// Select a newer release; stable tracks exclude prereleases except in newest mode.
    pub fn select<'a>(&self, releases: &'a [Release], mode: Mode) -> Option<&'a Release> {
        if matches!(self.prefix.trim(), "<" | "<=") {
            return None;
        }
        let range_text = if self.prefix.is_empty() {
            format!("={}", self.version)
        } else {
            self.bump(&self.version)
        };
        let range = VersionReq::parse(&range_text).ok()?;
        releases
            .iter()
            .filter(|release| {
                let v = &release.version;
                if v <= &self.version {
                    return false;
                }
                if mode != Mode::Newest
                    && mode != Mode::Latest
                    && self.version.pre.is_empty()
                    && !v.pre.is_empty()
                {
                    return false;
                }
                match mode {
                    Mode::Default if self.version.major == 0 => v.major == 0,
                    Mode::Default => range.matches(v),
                    Mode::Minor => v.major == self.version.major,
                    Mode::Patch => v.major == self.version.major && v.minor == self.version.minor,
                    Mode::Latest => release.latest,
                    Mode::Major | Mode::Newest => true,
                }
            })
            .max_by(|a, b| a.version.cmp(&b.version))
    }

    /// Select the release to pin: the `select` result, else the declared version itself when
    /// published and allowed by the range. Upper bounds are never pinned.
    pub fn select_pin<'a>(&self, releases: &'a [Release], mode: Mode) -> Option<&'a Release> {
        self.select(releases, mode).or_else(|| {
            releases.iter().find(|release| {
                release.version == self.version && !matches!(self.prefix.trim(), "<" | "<=" | ">")
            })
        })
    }
}

/// An update ready to display or apply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Update {
    pub dependency: Dependency,
    pub next: String,
    pub diff: Diff,
}

/// The outcome of checking one dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    Current,
    Update(Update),
    /// The source refused or does not know the dependency, with the reason to report.
    Skipped(String),
}

impl From<Option<Update>> for Check {
    fn from(update: Option<Update>) -> Self {
        update.map_or(Self::Current, Self::Update)
    }
}

/// Shared adapter failures with actionable context.
#[derive(Debug, thiserror::Error)]
#[error("{context}: {source}")]
pub struct EcosystemError {
    pub context: String,
    #[source]
    pub source: Box<dyn std::error::Error + Send + Sync>,
}

/// Read a registry's RFC 3339 publish time.
pub fn publish_time(text: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(text, &Rfc3339).ok()
}

/// Keep the releases of `name` published by `cutoff`, or all of them without one.
///
/// A release without a time can't be shown to be old enough, so it is dropped. When no release has
/// one, the registry doesn't provide them, and dropping everything would pass as "up to date".
pub fn published_by<T>(
    name: &str,
    releases: Vec<(T, Option<OffsetDateTime>)>,
    cutoff: Option<OffsetDateTime>,
) -> Result<Vec<T>, EcosystemError> {
    if cutoff.is_some()
        && !releases.is_empty()
        && releases.iter().all(|(_, published)| published.is_none())
    {
        return Err(EcosystemError {
            context: format!("checking the age of {name}"),
            source: "the registry gives no publish dates".into(),
        });
    }
    Ok(releases
        .into_iter()
        .filter(|(_, published)| {
            cutoff.is_none_or(|cutoff| published.is_some_and(|published| published <= cutoff))
        })
        .map(|(release, _)| release)
        .collect())
}

/// The version a registry tags as latest or, when that one was too new to keep, the highest stable
/// version below it.
pub fn latest_kept<'a, V: Ord>(
    kept: &'a [V],
    tagged: Option<&V>,
    stable: impl Fn(&V) -> bool,
) -> Option<&'a V> {
    let tagged = tagged?;
    kept.iter()
        .filter(|version| *version == tagged || (*version < tagged && stable(version)))
        .max()
}

/// Implement this contract in a separate crate for each package ecosystem.
#[async_trait]
pub trait Ecosystem: Send + Sync {
    /// Stable ecosystem name used for dispatch and machine-readable output.
    fn id(&self) -> &'static str;
    /// Ignore releases published after `cutoff` from now on. Returns false, changing nothing, when
    /// the ecosystem has no publish times to go by.
    fn require_published_before(&mut self, _cutoff: OffsetDateTime) -> bool {
        false
    }
    /// Reuse registry responses held in `cache` from now on, and store new ones there.
    fn use_cache(&mut self, _cache: Cache) {}
    /// Roots needing independent lock refreshes; most ecosystems install once at the supplied root.
    fn install_roots(&self, root: &Path, _updates: &[Update]) -> Vec<PathBuf> {
        vec![root.to_owned()]
    }
    /// Build a minimal lock refresh command after writing updates.
    fn install_command(
        &self,
        root: &Path,
        updates: &[Update],
    ) -> Result<Option<std::process::Command>, EcosystemError>;
    /// Select an update using the ecosystem's requirement semantics.
    fn update(&self, dependency: &Dependency, releases: &[Release], mode: Mode) -> Option<Update> {
        let spec = Spec::parse(&dependency.current)?;
        let release = spec.select(releases, mode)?;
        let next = spec.bump(&release.version);
        (next != dependency.current).then(|| Update {
            dependency: dependency.clone(),
            next,
            diff: classify(&spec.version, &release.version),
        })
    }
    /// Like `update`, but write the selected release (or the declared version when nothing newer
    /// qualifies) as an exact requirement, even when it already satisfies the declared range.
    /// Ecosystems that only declare exact versions keep the default.
    fn pin(&self, dependency: &Dependency, releases: &[Release], mode: Mode) -> Option<Update> {
        self.update(dependency, releases, mode)
    }
    /// Look up a dependency and select its update. Adapters whose references are tags and digests
    /// rather than semver requirements override this instead of `resolve`, `update`, and `pin`.
    async fn check(
        &self,
        dependency: &Dependency,
        mode: Mode,
        pin: bool,
    ) -> Result<Check, EcosystemError> {
        let releases = self.resolve(dependency).await?;
        Ok(if pin {
            self.pin(dependency, &releases, mode)
        } else {
            self.update(dependency, &releases, mode)
        }
        .into())
    }
    /// Discover dependency declarations, optionally walking nested projects.
    async fn detect(
        &self,
        directory: &Path,
        recursive: bool,
    ) -> Result<Vec<Dependency>, EcosystemError>;
    /// Resolve non-deprecated releases for a dependency.
    async fn resolve(&self, _dependency: &Dependency) -> Result<Vec<Release>, EcosystemError> {
        Ok(Vec::new())
    }
    /// Apply updates belonging to one manifest.
    async fn apply(&self, manifest: &Path, updates: &[Update]) -> Result<(), EcosystemError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_version_precision() {
        for (input, version, expected) in [
            ("1", Version::new(2, 5, 8), "2"),
            ("0.4", Version::new(0, 5, 9), "0.5"),
            ("1.0", Version::new(1, 4, 9), "1.4"),
            ("^1.2", Version::new(2, 5, 9), "^2.5"),
        ] {
            assert_eq!(
                Spec::parse(input).expect("partial fixture").bump(&version),
                expected
            );
        }
        assert!(Spec::parse("1.x").is_none());
        assert!(Spec::parse("").is_none());
    }

    #[test]
    fn partial_bumps_retain_selected_prereleases() {
        let target = Version::parse("2.0.0-beta.1").expect("prerelease fixture");
        for (input, expected) in [
            ("1", "2.0.0-beta.1"),
            ("0.4", "2.0.0-beta.1"),
            ("^1.2", "^2.0.0-beta.1"),
            (">1", ">=2.0.0-beta.1"),
        ] {
            let spec = Spec::parse(input).expect("partial fixture");
            let releases = [Release {
                version: target.clone(),
                latest: true,
            }];
            for mode in [Mode::Newest, Mode::Latest] {
                let selected = spec.select(&releases, mode).expect("selected prerelease");
                let next = spec.bump(&selected.version);
                assert_eq!(next, expected);
                assert!(
                    VersionReq::parse(&next)
                        .expect("bumped requirement")
                        .matches(&target)
                );
            }
        }
    }

    fn releases() -> Vec<Release> {
        ["0.9.0", "1.2.4", "1.9.0", "2.0.0", "3.0.0-beta.1"]
            .into_iter()
            .map(|v| Release {
                version: Version::parse(v).expect("valid fixture"),
                latest: v == "2.0.0",
            })
            .collect()
    }

    #[test]
    fn modes_and_prefixes() {
        let releases = releases();
        for (spec, mode, expected) in [
            ("^1.2.3", Mode::Default, "1.9.0"),
            ("~1.2.3", Mode::Default, "1.2.4"),
            ("1.2.3", Mode::Default, ""),
            ("^0.1.0", Mode::Default, "0.9.0"),
            ("^1.2.3", Mode::Major, "2.0.0"),
            ("^1.2.3", Mode::Minor, "1.9.0"),
            ("^1.2.3", Mode::Patch, "1.2.4"),
            ("^1.2.3", Mode::Latest, "2.0.0"),
            ("^1.2.3", Mode::Newest, "3.0.0-beta.1"),
        ] {
            let actual = Spec::parse(spec)
                .expect("valid fixture")
                .select(&releases, mode)
                .map(|r| r.version.to_string())
                .unwrap_or_default();
            assert_eq!(actual, expected, "{spec} {mode:?}");
        }
        for prefix in ["^", "~", ">=", "", "=", "<", "<="] {
            let spec = Spec::parse(&format!("{prefix}1.2.3")).expect("valid fixture");
            assert_eq!(spec.bump(&Version::new(2, 3, 4)), format!("{prefix}2.3.4"));
        }
    }

    #[test]
    fn pin_selects_newest_or_keeps_declared_version() {
        let releases = releases();
        for (spec, mode, expected) in [
            ("^1.2.3", Mode::Default, Some("1.9.0")),
            ("^1.9.0", Mode::Default, Some("1.9.0")),
            ("1.9.0", Mode::Default, Some("1.9.0")),
            ("^1.9.0", Mode::Latest, Some("2.0.0")),
            ("^1.5.0", Mode::Patch, None),
            (">2.0.0", Mode::Major, None),
            ("<2.0.0", Mode::Major, None),
            ("<=2.0.0", Mode::Default, None),
        ] {
            let actual = Spec::parse(spec)
                .expect("valid fixture")
                .select_pin(&releases, mode)
                .map(|r| r.version.to_string());
            assert_eq!(actual.as_deref(), expected, "{spec} {mode:?}");
        }
    }

    #[test]
    fn exclusive_lower_and_upper_bounds() {
        let releases = releases();
        let spec = Spec::parse(">1.0.0").expect("valid lower bound");
        let selected = spec.select(&releases, Mode::Major).expect("new release");
        let bumped = spec.bump(&selected.version);
        assert_eq!(bumped, ">=2.0.0");
        assert!(
            VersionReq::parse(&bumped)
                .expect("valid bumped range")
                .matches(&selected.version)
        );
        assert!(spec.select(&[], Mode::Major).is_none());
        for bound in ["<1.0.0", "<=1.0.0", "<0.1.0", "<=0.1.0"] {
            let spec = Spec::parse(bound).expect("valid upper bound");
            for mode in [
                Mode::Default,
                Mode::Major,
                Mode::Minor,
                Mode::Patch,
                Mode::Latest,
                Mode::Newest,
            ] {
                assert!(spec.select(&releases, mode).is_none(), "{bound} {mode:?}");
            }
        }
    }

    #[test]
    fn empty_invalid_and_prerelease() {
        assert!(Spec::parse("latest").is_none());
        assert!(Spec::parse("^1.0.0 || ^2.0.0").is_none());
        let spec = Spec::parse("1.0.0-beta.1").expect("valid fixture");
        assert!(spec.select(&[], Mode::Major).is_none());
        let stable = Version::new(1, 0, 0);
        assert_eq!(classify(&spec.version, &stable), Diff::Patch);
        assert_eq!(classify(&stable, &stable), Diff::None);
        assert_eq!(classify(&stable, &Version::new(1, 1, 0)), Diff::Minor);
        assert_eq!(classify(&stable, &Version::new(2, 0, 0)), Diff::Major);
    }
}
