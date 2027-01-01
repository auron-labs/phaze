//! Composer discovery, Packagist metadata, constraints, and manifest updates.
use std::{env, fs, io::Write, path::Path, process::Command, time::Duration};

use async_trait::async_trait;
use phaze_core::{
    Cache, Dependency, DependencyKind, Ecosystem, EcosystemError, Mode, Release, Update, cached,
    classify, publish_time, published_by,
};
use regex::Regex;
use reqwest::Client;
use semver::{BuildMetadata, Prerelease, Version};
use serde_json::Value;
use time::OffsetDateTime;
use tokio::sync::Semaphore;
use walkdir::WalkDir;

const SECTIONS: [(&str, DependencyKind); 2] = [
    ("require", DependencyKind::Prod),
    ("require-dev", DependencyKind::Dev),
];

fn error(
    context: impl Into<String>,
    source: impl std::error::Error + Send + Sync + 'static,
) -> EcosystemError {
    EcosystemError {
        context: context.into(),
        source: Box::new(source),
    }
}

/// A single Composer constraint with its original precision and prefix.
#[derive(Debug)]
pub struct Constraint {
    prefix: String,
    operator: String,
    precision: usize,
    version: Version,
}

impl Constraint {
    /// Parse only constraints that can be safely rewritten.
    pub fn parse(input: &str) -> Option<Self> {
        let pattern = Regex::new(
            r"^(\^|~|>=|>|=)?\s*([vV]?)([0-9]+(?:\.[0-9]+){0,2})(?:-([0-9A-Za-z.-]+))?$",
        )
        .ok()?;
        let captures = pattern.captures(input)?;
        let number = captures.get(3)?;
        let precision = number.as_str().split('.').count();
        let mut components = number.as_str().split('.').map(str::parse::<u64>);
        let major = components.next()?.ok()?;
        let minor = components.next().transpose().ok()?.unwrap_or(0);
        let patch = components.next().transpose().ok()?.unwrap_or(0);
        let mut version = Version::new(major, minor, patch);
        if let Some(suffix) = captures.get(4) {
            if suffix.as_str().eq_ignore_ascii_case("dev") {
                return None;
            }
            version = parse_version(&format!("{major}.{minor}.{patch}-{}", suffix.as_str()))?;
        }
        Some(Self {
            prefix: input[..number.start()].to_owned(),
            operator: captures.get(1).map_or("", |m| m.as_str()).to_owned(),
            precision,
            version,
        })
    }

    /// Retain range precision and optional v; pins include the full selected version.
    pub fn bump(&self, version: &Version) -> String {
        let post_release = version.build.as_str().strip_prefix("composer-patch.");
        let precision = if version.pre.is_empty()
            && post_release.is_none()
            && matches!(self.operator.as_str(), "^" | "~" | ">=")
        {
            self.precision
        } else {
            3
        };
        let prefix = if self.operator == ">" {
            self.prefix.replacen('>', ">=", 1)
        } else {
            self.prefix.clone()
        };
        format!("{prefix}{}", render_version(version, precision))
    }

    /// Replace the range with the exact full version, keeping an optional v.
    pub fn pin(&self, version: &Version) -> String {
        let prefix = self
            .prefix
            .strip_prefix(&self.operator)
            .unwrap_or(&self.prefix);
        format!("{}{}", prefix.trim_start(), render_version(version, 3))
    }

    fn matches(&self, version: &Version) -> bool {
        let lower = &self.version;
        if version < lower {
            return false;
        }
        match self.operator.as_str() {
            ">=" => true,
            ">" => version > lower,
            "^" => {
                if lower.major != 0 {
                    version.major == lower.major
                } else if self.precision == 1 {
                    version.major == 0
                } else if lower.minor != 0 || self.precision == 2 {
                    version.major == 0 && version.minor == lower.minor
                } else {
                    version.major == 0 && version.minor == 0 && version.patch == lower.patch
                }
            }
            "~" if self.precision < 3 => version.major == lower.major,
            "~" => version.major == lower.major && version.minor == lower.minor,
            _ => version == lower,
        }
    }

    /// Select without downgrades; Composer ranges never use npm's special 0.x rule.
    pub fn select<'a>(&self, releases: &'a [Release], mode: Mode) -> Option<&'a Release> {
        releases
            .iter()
            .filter(|release| {
                let v = &release.version;
                v > &self.version
                    && (mode == Mode::Newest || !self.version.pre.is_empty() || v.pre.is_empty())
                    && match mode {
                        Mode::Default => self.matches(v),
                        Mode::Minor => v.major == self.version.major,
                        Mode::Patch => {
                            v.major == self.version.major && v.minor == self.version.minor
                        }
                        Mode::Latest => release.latest,
                        Mode::Major | Mode::Newest => true,
                    }
            })
            .max_by(|a, b| a.version.cmp(&b.version))
    }

    /// Like `select`, but a pin may keep the declared version when nothing newer qualifies.
    pub fn select_pin<'a>(&self, releases: &'a [Release], mode: Mode) -> Option<&'a Release> {
        self.select(releases, mode).or_else(|| {
            releases
                .iter()
                .find(|r| r.version == self.version && self.operator != ">")
        })
    }
}

fn render_version(version: &Version, precision: usize) -> String {
    let numbers = match precision {
        1 => version.major.to_string(),
        2 => format!("{}.{}", version.major, version.minor),
        _ => format!("{}.{}.{}", version.major, version.minor, version.patch),
    };
    let suffix = if let Some(number) = version.build.as_str().strip_prefix("composer-patch.") {
        format!("-patch{number}")
    } else if version.pre.is_empty() {
        String::new()
    } else {
        format!("-{}", version.pre)
    };
    format!("{numbers}{suffix}")
}

/// Convert representable Composer release suffixes to semver.
fn parse_version(input: &str) -> Option<Version> {
    let input = input.strip_prefix(['v', 'V']).unwrap_or(input);
    let lower = input.to_ascii_lowercase();
    if lower.starts_with("dev-") || lower.ends_with("-dev") {
        return None;
    }
    let pattern =
        Regex::new(r"(?i)^(\d+(?:\.\d+){0,2})(?:[-_.]?(alpha|a|beta|b|rc|patch|pl|p)[.-]?(\d*))?$")
            .ok()?;
    let Some(captures) = pattern.captures(input) else {
        return Version::parse(input).ok();
    };
    let mut components = captures.get(1)?.as_str().split('.').map(str::parse::<u64>);
    let mut version = Version::new(
        components.next()?.ok()?,
        components.next().transpose().ok()?.unwrap_or(0),
        components.next().transpose().ok()?.unwrap_or(0),
    );
    let Some(suffix) = captures.get(2) else {
        return Some(version);
    };
    let label = match suffix.as_str().to_ascii_lowercase().as_str() {
        "alpha" | "a" => "alpha",
        "beta" | "b" => "beta",
        "rc" => "rc",
        _ => "patch",
    };
    let raw_count = captures.get(3)?.as_str();
    let count = raw_count.trim_start_matches('0');
    let count = if count.is_empty() { "0" } else { count };
    if label == "patch" {
        // Version's total ordering places build metadata above the same stable base.
        version.build = BuildMetadata::new(&format!("composer-patch.{count}")).ok()?;
    } else {
        let suffix = if raw_count.is_empty() {
            label.to_owned()
        } else {
            format!("{label}.{count}")
        };
        version.pre = Prerelease::new(&suffix).ok()?;
    }
    Some(version)
}

/// Expand composer/metadata-minifier entries in their original order.
fn expand_versions(entries: &[Value]) -> Vec<Value> {
    let mut previous = serde_json::Map::new();
    entries
        .iter()
        .filter_map(|entry| {
            for (key, value) in entry.as_object()? {
                if value == "__unset" {
                    previous.remove(key);
                } else {
                    previous.insert(key.clone(), value.clone());
                }
            }
            Some(Value::Object(previous.clone()))
        })
        .collect()
}

/// Packagist adapter with bounded concurrency.
#[derive(Debug)]
pub struct Composer {
    repository: String,
    client: Client,
    permits: Semaphore,
    published_before: Option<OffsetDateTime>,
    cache: Option<Cache>,
}

impl Composer {
    /// Use an explicit Packagist-compatible repository.
    pub fn new(repository: &str) -> Result<Self, EcosystemError> {
        Ok(Self {
            repository: repository.trim_end_matches('/').to_owned(),
            client: Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .map_err(|e| error("creating HTTP client", e))?,
            permits: Semaphore::new(16),
            published_before: None,
            cache: None,
        })
    }

    /// Read the Packagist override, otherwise use the public repository.
    pub fn from_env() -> Result<Self, EcosystemError> {
        Self::new(
            &env::var("PHAZE_PACKAGIST_URL")
                .unwrap_or_else(|_| "https://repo.packagist.org".to_owned()),
        )
    }

    /// Update the stale lockfile for only the changed packages.
    pub fn install_command(&self, root: &Path, updates: &[Update]) -> Option<Command> {
        let mut names: Vec<_> = updates.iter().map(|u| u.dependency.name.clone()).collect();
        names.sort();
        names.dedup();
        if names.is_empty() {
            return None;
        }
        let mut command = if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/C", "composer"]);
            command
        } else {
            Command::new("composer")
        };
        command.arg("update").args(names).current_dir(root);
        Some(command)
    }
}

fn package(name: &str) -> bool {
    name.contains('/')
}

/// Read supported require and require-dev declarations.
pub fn parse_manifest(path: &Path, text: &str) -> Result<Vec<Dependency>, EcosystemError> {
    let value: Value =
        serde_json::from_str(text).map_err(|e| error(format!("parsing {}", path.display()), e))?;
    let mut dependencies = Vec::new();
    for (section, kind) in SECTIONS {
        if let Some(values) = value.get(section).and_then(Value::as_object) {
            for (name, value) in values {
                if let Some(current) = value
                    .as_str()
                    .filter(|s| package(name) && Constraint::parse(s).is_some())
                {
                    dependencies.push(Dependency {
                        name: name.clone(),
                        current: current.to_owned(),
                        kind,
                        manifest: path.to_owned(),
                    });
                }
            }
        }
    }
    Ok(dependencies)
}

fn select(dependency: &Dependency, releases: &[Release], mode: Mode, pin: bool) -> Option<Update> {
    let constraint = Constraint::parse(&dependency.current)?;
    let (release, next) = if pin {
        let release = constraint.select_pin(releases, mode)?;
        (release, constraint.pin(&release.version))
    } else {
        let release = constraint.select(releases, mode)?;
        (release, constraint.bump(&release.version))
    };
    (next != dependency.current).then(|| Update {
        dependency: dependency.clone(),
        next,
        diff: classify(&constraint.version, &release.version),
    })
}

#[async_trait]
impl Ecosystem for Composer {
    fn id(&self) -> &'static str {
        "composer"
    }

    fn use_cache(&mut self, cache: Cache) {
        self.cache = Some(cache);
    }

    fn require_published_before(&mut self, cutoff: OffsetDateTime) -> bool {
        self.published_before = Some(cutoff);
        true
    }

    fn install_roots(&self, _root: &Path, updates: &[Update]) -> Vec<std::path::PathBuf> {
        let mut roots: Vec<_> = updates
            .iter()
            .filter_map(|u| u.dependency.manifest.parent().map(Path::to_owned))
            .collect();
        roots.sort();
        roots.dedup();
        roots
    }

    fn install_command(
        &self,
        root: &Path,
        updates: &[Update],
    ) -> Result<Option<Command>, EcosystemError> {
        let updates: Vec<_> = updates
            .iter()
            .filter(|u| u.dependency.manifest.parent() == Some(root))
            .cloned()
            .collect();
        Ok(Composer::install_command(self, root, &updates))
    }
    fn update(&self, dependency: &Dependency, releases: &[Release], mode: Mode) -> Option<Update> {
        select(dependency, releases, mode, false)
    }
    fn pin(&self, dependency: &Dependency, releases: &[Release], mode: Mode) -> Option<Update> {
        select(dependency, releases, mode, true)
    }

    async fn detect(
        &self,
        directory: &Path,
        recursive: bool,
    ) -> Result<Vec<Dependency>, EcosystemError> {
        let mut manifests = Vec::new();
        if recursive {
            for entry in WalkDir::new(directory)
                .follow_links(false)
                .into_iter()
                .filter_entry(|entry| {
                    !["vendor", "node_modules", ".git"]
                        .iter()
                        .any(|name| entry.file_name() == *name)
                })
            {
                let entry = entry.map_err(|e| error("walking project", e))?;
                if entry.file_type().is_file() && entry.file_name() == "composer.json" {
                    manifests.push(entry.into_path());
                }
            }
        } else if directory.join("composer.json").is_file() {
            manifests.push(directory.join("composer.json"));
        }
        manifests.sort();
        let mut dependencies = Vec::new();
        for path in manifests {
            let text = fs::read_to_string(&path)
                .map_err(|e| error(format!("reading {}", path.display()), e))?;
            dependencies.extend(parse_manifest(&path, &text)?);
        }
        Ok(dependencies)
    }

    async fn resolve(&self, dependency: &Dependency) -> Result<Vec<Release>, EcosystemError> {
        if !package(&dependency.name) || Constraint::parse(&dependency.current).is_none() {
            return Ok(Vec::new());
        }
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|e| error("acquiring registry permit", e))?;
        let name = &dependency.name;
        let url = format!("{}/p2/{name}.json", self.repository);
        let metadata: Value = cached(
            self.cache.as_ref(),
            &format!("composer {url}"),
            async {
                self.client
                    .get(&url)
                    .send()
                    .await
                    .and_then(reqwest::Response::error_for_status)
                    .map_err(|e| error(format!("fetching {name}"), e))?
                    .bytes()
                    .await
                    .map(Vec::from)
                    .map_err(|e| error(format!("decoding {name}"), e))
            },
            |body| serde_json::from_slice(body).map_err(|e| error(format!("decoding {name}"), e)),
        )
        .await?;
        let entries = metadata
            .get("packages")
            .and_then(|v| v.get(name))
            .and_then(Value::as_array);
        let expanded = entries
            .map(|entries| {
                if metadata.get("minified").and_then(Value::as_str) == Some("composer/2.0") {
                    expand_versions(entries)
                } else {
                    entries.clone()
                }
            })
            .unwrap_or_default();
        let releases = expanded
            .iter()
            .filter_map(|entry| {
                let release = Release {
                    version: parse_version(entry.get("version")?.as_str()?)?,
                    latest: false,
                };
                let published = entry
                    .get("time")
                    .and_then(Value::as_str)
                    .and_then(publish_time);
                Some((release, published))
            })
            .collect();
        let mut releases = published_by(name, releases, self.published_before)?;
        let latest = releases
            .iter()
            .filter(|r| r.version.pre.is_empty())
            .map(|r| &r.version)
            .max()
            .cloned();
        for release in &mut releases {
            release.latest = latest.as_ref() == Some(&release.version);
        }
        Ok(releases)
    }

    async fn apply(&self, manifest: &Path, updates: &[Update]) -> Result<(), EcosystemError> {
        let text = fs::read_to_string(manifest)
            .map_err(|e| error(format!("reading {}", manifest.display()), e))?;
        atomic_write(manifest, rewrite_manifest(&text, updates)?.as_bytes())
    }
}

fn atomic_write(manifest: &Path, output: &[u8]) -> Result<(), EcosystemError> {
    let write = || -> std::io::Result<()> {
        let target = fs::canonicalize(manifest)?;
        let manifest = target.as_path();
        let parent = manifest
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let permissions = fs::metadata(manifest)?.permissions();
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        temporary.write_all(output)?;
        temporary.as_file().set_permissions(permissions)?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(manifest)
            .map_err(|failure| failure.error)?;
        Ok(())
    };
    write().map_err(|e| error(format!("writing {}", manifest.display()), e))
}

/// Rewrite only version string tokens, preserving all other bytes of valid JSON.
pub fn rewrite_manifest(text: &str, updates: &[Update]) -> Result<String, EcosystemError> {
    let _: Value =
        serde_json::from_str(text).map_err(|e| error("parsing manifest before writing", e))?;
    let mut tokens = Vec::new();
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'"' {
            let start = index;
            index += 1;
            while index < bytes.len() {
                match bytes[index] {
                    b'\\' => index += 2,
                    b'"' => {
                        index += 1;
                        break;
                    }
                    _ => index += 1,
                }
            }
            tokens.push((start, index));
        } else {
            if !bytes[index].is_ascii_whitespace() {
                tokens.push((index, index + 1));
            }
            index += 1;
        }
    }
    let mut depth = 0usize;
    let mut section = None;
    let mut edits = Vec::new();
    for (i, &(start, end)) in tokens.iter().enumerate() {
        let token = &text[start..end];
        if token == "{" {
            depth += 1;
        }
        if token == "}" {
            depth = depth.saturating_sub(1);
            if depth == 1 {
                section = None;
            }
        }
        if !token.starts_with('"') {
            continue;
        }
        let key: String =
            serde_json::from_str(token).map_err(|e| error("decoding manifest key", e))?;
        if tokens.get(i + 1).is_none_or(|&(s, e)| &text[s..e] != ":") {
            continue;
        }
        if depth == 1 {
            section = SECTIONS
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, kind)| *kind);
        }
        if depth == 2
            && let Some(kind) = section
            && let Some(&(s, e)) = tokens.get(i + 2)
        {
            for update in updates
                .iter()
                .filter(|u| u.dependency.kind == kind && u.dependency.name == key)
            {
                let old: String = serde_json::from_str(&text[s..e])
                    .map_err(|e| error("decoding dependency version", e))?;
                if old != update.dependency.current {
                    return Err(error(
                        "manifest changed since discovery",
                        std::io::Error::other(key.clone()),
                    ));
                }
                let replacement = serde_json::to_string(&update.next)
                    .map_err(|e| error("encoding version", e))?;
                edits.push((s, e, replacement));
            }
        }
    }
    let mut output = text.to_owned();
    for (start, end, replacement) in edits.into_iter().rev() {
        output.replace_range(start..end, &replacement);
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn releases() -> Vec<Release> {
        [
            "0.3.9",
            "0.4.0",
            "1.2.9",
            "1.3.0",
            "1.9.0",
            "2.0.0",
            "3.0.0-beta.1",
        ]
        .into_iter()
        .map(|v| Release {
            version: Version::parse(v).expect("fixture"),
            latest: v == "2.0.0",
        })
        .collect()
    }

    #[test]
    fn pins_use_exact_versions() {
        let releases = releases();
        for (input, expected) in [
            ("^1.2", Some("1.9.0")),
            ("~1.2.3", Some("1.2.9")),
            ("^v1.2", Some("v1.9.0")),
            ("v1.9.0", None),
            ("1.9", Some("1.9.0")),
            (">=1.2", Some("2.0.0")),
            (">2.0.0", None),
        ] {
            let dependency = Dependency {
                name: "acme/pkg".into(),
                current: input.into(),
                kind: DependencyKind::Prod,
                manifest: "composer.json".into(),
            };
            let actual = Composer::new("http://unused.test")
                .expect("client")
                .pin(&dependency, &releases, Mode::Default)
                .map(|update| update.next);
            assert_eq!(actual.as_deref(), expected, "{input}");
        }
    }

    #[test]
    fn constraints_and_modes() {
        let releases = releases();
        for (input, mode, expected) in [
            ("^1.2", Mode::Default, "1.9.0"),
            ("~1.2", Mode::Default, "1.9.0"),
            ("~1.2.3", Mode::Default, "1.2.9"),
            ("^0.3", Mode::Default, "0.3.9"),
            ("^0.0.1", Mode::Default, ""),
            ("^1", Mode::Major, "2.0.0"),
            ("^1.2", Mode::Minor, "1.9.0"),
            ("^1.2", Mode::Patch, "1.2.9"),
            ("^1.2", Mode::Latest, "2.0.0"),
            ("^1.2", Mode::Newest, "3.0.0-beta.1"),
            (">=1.2", Mode::Default, "2.0.0"),
            (">1.2", Mode::Default, "2.0.0"),
            ("=1.2.3", Mode::Default, ""),
            ("v1.2.3", Mode::Default, ""),
            ("1.2.3", Mode::Major, "2.0.0"),
            ("1.2.3-beta1", Mode::Major, "3.0.0-beta.1"),
        ] {
            let constraint = Constraint::parse(input).expect("supported constraint");
            let result = constraint
                .select(&releases, mode)
                .map(|r| r.version.to_string())
                .unwrap_or_default();
            assert_eq!(result, expected, "{input} {mode:?}");
        }
        let spec = Constraint::parse("^2").expect("constraint");
        assert!(spec.select(&[], Mode::Major).is_none());
        assert!(spec.select(&releases[..5], Mode::Major).is_none());
    }

    #[test]
    fn precision_and_unsupported_constraints() {
        let version = Version::new(8, 2, 1);
        for (input, expected) in [
            ("^7.4", "^8.2"),
            ("^2", "^8"),
            ("~1.2.3", "~8.2.1"),
            ("v1.2.3", "v8.2.1"),
            ("V1.2.3", "V8.2.1"),
            (">=5.4", ">=8.2"),
            (">1", ">=8.2.1"),
            ("=1.2", "=8.2.1"),
        ] {
            assert_eq!(
                Constraint::parse(input).expect("constraint").bump(&version),
                expected
            );
        }
        for input in [
            "",
            "*",
            "1.2.*",
            "^1.0 || ^2.0",
            ">=1.0 <2.0",
            "^1.0@stable",
            "1.2@dev",
            "dev-main",
            "1.2-dev",
            "<1.2",
            "<=1.2",
            "1.2.3.4",
            "foo",
        ] {
            assert!(Constraint::parse(input).is_none(), "{input}");
        }
        let composer = Composer::new("http://localhost").expect("client");
        let dependency = Dependency {
            name: "a/b".into(),
            current: "^7.4".into(),
            kind: DependencyKind::Prod,
            manifest: "composer.json".into(),
        };
        let releases = [Release {
            version: Version::new(7, 4, 9),
            latest: true,
        }];
        assert!(
            composer
                .update(&dependency, &releases, Mode::Default)
                .is_none()
        );
    }

    #[test]
    fn exclusive_lower_bound_includes_selected_release() {
        let constraint = Constraint::parse(">1.0.0").expect("constraint");
        assert_eq!(constraint.bump(&Version::new(2, 0, 0)), ">=2.0.0");
    }

    #[test]
    fn partial_exact_pins_include_full_selected_version() {
        for (input, expected) in [("=1.2", "=2.3.4"), ("1.2", "2.3.4"), ("v1", "v2.3.4")] {
            let constraint = Constraint::parse(input).expect("constraint");
            assert_eq!(constraint.bump(&Version::new(2, 3, 4)), expected);
        }
    }

    #[test]
    fn platform_filter_keeps_php_vendors() {
        for name in ["php-http/discovery", "php-di/php-di", "vendor/package"] {
            assert!(package(name), "{name}");
        }
        for name in [
            "php",
            "php-64bit",
            "hhvm",
            "ext-json",
            "lib-curl",
            "composer",
            "composer-plugin-api",
            "composer-runtime-api",
            "other",
        ] {
            assert!(!package(name), "{name}");
        }
    }

    #[test]
    fn minifier_and_version_suffixes() {
        let expanded = expand_versions(&[
            json!({"version":"2.0.0", "name":"a/b", "description":"old", "dist":{"url":"a"}}),
            json!({"version":"1.0.0", "description":"__unset", "dist":{"url":"b"}}),
            json!({"version":"0.9.0"}),
        ]);
        assert_eq!(expanded[1]["name"], "a/b");
        assert!(expanded[1].get("description").is_none());
        assert_eq!(expanded[2]["dist"]["url"], "b");
        assert_eq!(expand_versions(&[]), [] as [serde_json::Value; 0]);
        for (input, expected) in [
            ("v1.2.3", "1.2.3"),
            ("V1.2.3", "1.2.3"),
            ("1.2.3-alpha1", "1.2.3-alpha.1"),
            ("1.2.3-beta2", "1.2.3-beta.2"),
            ("1.2.3-RC1", "1.2.3-rc.1"),
            ("1.2.3-p", "1.2.3+composer-patch.0"),
            ("1.2.3-p2", "1.2.3+composer-patch.2"),
        ] {
            assert_eq!(parse_version(input).expect("version").to_string(), expected);
        }
        for input in ["dev-main", "1.2.x-dev", "1.2.3.4", "garbage"] {
            assert!(parse_version(input).is_none());
        }
    }

    #[test]
    fn post_releases_rank_above_stable_and_never_downgrade() {
        let base = parse_version("1.2.3").expect("stable version");
        let patched = parse_version("1.2.3-p1").expect("patch version");
        assert!(patched > base);
        assert!(patched.pre.is_empty());
        for input in ["1.2.3-p1", "1.2.3-patch1", "1.2.3-pl1"] {
            assert_eq!(parse_version(input).expect("patch alias"), patched);
        }
        let later = parse_version("1.2.3-p10").expect("later patch");
        let earlier = parse_version("1.2.3-p2").expect("earlier patch");
        assert!(later > earlier);
        let releases = [
            Release {
                version: base.clone(),
                latest: false,
            },
            Release {
                version: patched.clone(),
                latest: true,
            },
        ];
        let constraint = Constraint::parse("^1.2.3").expect("stable constraint");
        for mode in [Mode::Default, Mode::Major, Mode::Latest] {
            let selected = constraint
                .select(&releases, mode)
                .expect("stable patch update");
            assert_eq!(selected.version, patched);
            assert_eq!(constraint.bump(&selected.version), "^1.2.3-patch1");
        }
        let current = Constraint::parse("1.2.3-p1").expect("patched constraint");
        assert!(current.select(&releases[..1], Mode::Major).is_none());
        let partial = Constraint::parse("^1.2").expect("partial constraint");
        let bumped = partial.bump(&patched);
        assert_eq!(bumped, "^1.2.3-patch1");
        assert_eq!(
            Constraint::parse(&bumped)
                .expect("round trip patch")
                .version,
            patched
        );
    }

    #[test]
    fn stability_aliases_use_numeric_ordering() {
        for (input, expected) in [
            ("1.2.3-b10", "1.2.3-beta.10"),
            ("1.2.3-a2", "1.2.3-alpha.2"),
            ("1.2.3-rc1", "1.2.3-rc.1"),
            ("1.2.3-beta.2", "1.2.3-beta.2"),
            ("1.2.3-BETA02", "1.2.3-beta.2"),
        ] {
            assert_eq!(
                parse_version(input).expect("stability version").to_string(),
                expected
            );
        }
        let beta2 = parse_version("1.2.3-b2").expect("beta2");
        let beta10 = parse_version("1.2.3-b10").expect("beta10");
        assert!(beta10 > beta2);
        let releases = [
            Release {
                version: beta2,
                latest: false,
            },
            Release {
                version: beta10.clone(),
                latest: false,
            },
        ];
        let constraint = Constraint::parse("^1.2.3-b2").expect("beta constraint");
        assert_eq!(
            constraint
                .select(&releases, Mode::Newest)
                .expect("newer beta")
                .version,
            beta10
        );
        let bumped = Constraint::parse("^1.2")
            .expect("partial constraint")
            .bump(&beta10);
        assert_eq!(bumped, "^1.2.3-beta.10");
        assert_eq!(
            Constraint::parse(&bumped).expect("round trip beta").version,
            beta10
        );
    }

    #[test]
    fn partial_release_tags_are_padded() {
        for (input, expected) in [
            ("v1.2", "1.2.0"),
            ("1", "1.0.0"),
            ("V2", "2.0.0"),
            ("1.2-b10", "1.2.0-beta.10"),
        ] {
            assert_eq!(
                parse_version(input).expect("partial tag").to_string(),
                expected
            );
        }
        for input in ["", "v", "1.x", "1.2.3.4", "dev-main", "1.2-dev"] {
            assert!(parse_version(input).is_none(), "{input}");
        }
    }

    #[test]
    fn install_is_targeted_and_empty_is_noop() {
        let composer = Composer::new("http://localhost").expect("client");
        assert!(composer.install_command(Path::new("."), &[]).is_none());
        let dep = Dependency {
            name: "a/b".into(),
            current: "^1".into(),
            kind: DependencyKind::Prod,
            manifest: "composer.json".into(),
        };
        let update = Update {
            dependency: dep,
            next: "^2".into(),
            diff: phaze_core::Diff::Major,
        };
        let command = composer
            .install_command(Path::new("."), &[update.clone(), update])
            .expect("command");
        let args: Vec<_> = command
            .get_args()
            .map(|s| s.to_str().expect("UTF-8"))
            .collect();
        assert!(args.ends_with(&["update", "a/b"]));
    }

    #[test]
    fn recursive_install_groups_packages_by_changed_manifest() {
        let composer = Composer::new("http://localhost").expect("client");
        assert_eq!(
            composer.install_roots(Path::new("root"), &[]),
            [] as [std::path::PathBuf; 0]
        );
        let updates: Vec<_> = [
            ("root/composer.json", "a/b"),
            ("root/child/composer.json", "c/d"),
            ("root/composer.json", "a/b"),
        ]
        .into_iter()
        .map(|(manifest, name)| Update {
            dependency: Dependency {
                name: name.into(),
                current: "^1".into(),
                kind: DependencyKind::Prod,
                manifest: manifest.into(),
            },
            next: "^2".into(),
            diff: phaze_core::Diff::Major,
        })
        .collect();
        assert_eq!(
            composer.install_roots(Path::new("root"), &updates),
            vec![
                std::path::PathBuf::from("root"),
                std::path::PathBuf::from("root/child")
            ]
        );
        let command = Ecosystem::install_command(&composer, Path::new("root/child"), &updates)
            .expect("command result")
            .expect("command");
        let args: Vec<_> = command
            .get_args()
            .map(|s| s.to_str().expect("UTF-8"))
            .collect();
        assert!(args.ends_with(&["update", "c/d"]));
        assert!(
            Ecosystem::install_command(&composer, Path::new("other"), &updates)
                .expect("command result")
                .is_none()
        );
    }
}
