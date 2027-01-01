//! npm registry access and formatting-preserving package.json updates.

use std::{env, fs, io::Write, path::Path, time::Duration};

use async_trait::async_trait;
use phaze_core::{
    Cache, Dependency, DependencyKind, Ecosystem, EcosystemError, Mode, Release, Spec, Update,
    cached, classify, latest_kept, publish_time, published_by,
};
use reqwest::{Client, Url};
use semver::Version;
use serde_json::Value;
use time::OffsetDateTime;
use tokio::sync::Semaphore;
use walkdir::WalkDir;

const SECTIONS: [(&str, DependencyKind); 4] = [
    ("dependencies", DependencyKind::Prod),
    ("devDependencies", DependencyKind::Dev),
    ("peerDependencies", DependencyKind::Peer),
    ("optionalDependencies", DependencyKind::Optional),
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

/// npm adapter with bounded registry concurrency and request timeouts.
#[derive(Debug)]
pub struct Npm {
    registry: String,
    client: Client,
    permits: Semaphore,
    published_before: Option<OffsetDateTime>,
    cache: Option<Cache>,
}

impl Npm {
    /// Create an adapter using a registry URL; at most sixteen requests run together.
    pub fn new(registry: &str) -> Result<Self, EcosystemError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| error("creating HTTP client", e))?;
        Ok(Self {
            registry: registry.trim_end_matches('/').to_owned(),
            client,
            permits: Semaphore::new(16),
            published_before: None,
            cache: None,
        })
    }

    /// Resolve registry configuration: environment, project .npmrc, home .npmrc, default.
    pub fn for_project(directory: &Path) -> Result<Self, EcosystemError> {
        let environment = env::var("npm_config_registry").ok();
        let home = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE"));
        let registry = project_registry(
            environment.as_deref(),
            directory,
            home.as_deref().map(Path::new),
        );
        Self::new(&registry)
    }
}

fn project_registry(environment: Option<&str>, directory: &Path, home: Option<&Path>) -> String {
    environment
        .and_then(|value| normalize_registry(value, |key| env::var(key).ok()))
        .or_else(|| read_registry(&directory.join(".npmrc")))
        .or_else(|| home.and_then(|home| read_registry(&home.join(".npmrc"))))
        .unwrap_or_else(|| "https://registry.npmjs.org".to_owned())
}

fn normalize_registry(value: &str, lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    let value = value.trim();
    let value = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .or_else(|| {
            value
                .strip_prefix('\'')
                .and_then(|value| value.strip_suffix('\''))
        })
        .unwrap_or(value);
    let mut expanded = String::new();
    let mut remaining = value;
    while let Some((before, after)) = remaining.split_once("${") {
        expanded.push_str(before);
        let (key, rest) = after.split_once('}')?;
        expanded.push_str(&lookup(key)?);
        remaining = rest;
    }
    expanded.push_str(remaining);
    let url = Url::parse(&expanded).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    Some(url.as_str().trim_end_matches('/').to_owned())
}

fn read_registry(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()?.lines().find_map(|line| {
        let line = line.trim();
        if line.starts_with([';', '#']) {
            return None;
        }
        let (key, value) = line.split_once('=')?;
        if key.trim() != "registry" {
            return None;
        }
        normalize_registry(value, |key| env::var(key).ok())
    })
}

#[cfg(test)]
mod registry_tests {
    use super::*;

    #[test]
    fn normalize_quotes_variables_and_urls() {
        for (value, expected) in [
            (
                " \"https://registry.example/npm/\" ",
                "https://registry.example/npm",
            ),
            ("'http://localhost:1234/'", "http://localhost:1234"),
            ("https://${HOST}/${BASE}/", "https://registry.example/npm"),
        ] {
            let actual = normalize_registry(value, |key| match key {
                "HOST" => Some("registry.example".into()),
                "BASE" => Some("npm".into()),
                _ => None,
            });
            assert_eq!(actual.as_deref(), Some(expected), "{value}");
        }
        for value in [
            "",
            "garbage",
            "ftp://registry.example",
            "https://",
            "https://${MISSING}/",
            "https://${BROKEN/",
            "https://registry.example/?q=1",
            "https://registry.example/#fragment",
        ] {
            assert!(normalize_registry(value, |_| None).is_none(), "{value}");
        }
    }

    #[test]
    fn comments_and_invalid_sources_fall_through() {
        let project = tempfile::tempdir().expect("project fixture");
        let home = tempfile::tempdir().expect("home fixture");
        let npmrc = project.path().join(".npmrc");
        fs::write(&npmrc, " ;registry=https://ignored.example\n # registry=https://ignored.example\nregistry=bad\n").expect("project npmrc");
        fs::write(
            home.path().join(".npmrc"),
            "registry='https://home.example/npm/'\n",
        )
        .expect("home npmrc");
        assert_eq!(
            project_registry(Some("invalid"), project.path(), Some(home.path())),
            "https://home.example/npm"
        );
        assert_eq!(
            project_registry(Some("invalid"), project.path(), None),
            "https://registry.npmjs.org"
        );
        fs::write(&npmrc, "registry = \"https://project.example/base/\"\n").expect("project npmrc");
        assert_eq!(
            project_registry(None, project.path(), Some(home.path())),
            "https://project.example/base"
        );
        assert_eq!(
            project_registry(
                Some("https://env.example/"),
                project.path(),
                Some(home.path())
            ),
            "https://env.example"
        );
    }
}

/// Split a simple npm alias into registry name and supported version range.
pub fn registry_spec<'a>(name: &'a str, current: &'a str) -> Option<(&'a str, &'a str)> {
    let (name, spec) = if let Some(alias) = current.strip_prefix("npm:") {
        alias.rsplit_once('@')?
    } else {
        (name, current)
    };
    Spec::parse(spec)?;
    Some((name, spec))
}

/// Keep an npm alias wrapper while replacing its inner version range.
pub fn updated_spec(current: &str, next: &str) -> String {
    current
        .strip_prefix("npm:")
        .and_then(|alias| alias.rsplit_once('@'))
        .map_or_else(|| next.to_owned(), |(name, _)| format!("npm:{name}@{next}"))
}

fn select(dependency: &Dependency, releases: &[Release], mode: Mode, pin: bool) -> Option<Update> {
    let (_, current) = registry_spec(&dependency.name, &dependency.current)?;
    let spec = Spec::parse(current)?;
    let (release, version) = if pin {
        let release = spec.select_pin(releases, mode)?;
        (release, release.version.to_string())
    } else {
        let release = spec.select(releases, mode)?;
        (release, spec.bump(&release.version))
    };
    let next = updated_spec(&dependency.current, &version);
    (next != dependency.current).then(|| Update {
        dependency: dependency.clone(),
        next,
        diff: classify(&spec.version, &release.version),
    })
}

/// Parse supported registry dependencies, skipping unsupported protocols and ranges.
pub fn parse_manifest(path: &Path, text: &str) -> Result<Vec<Dependency>, EcosystemError> {
    let value: Value =
        serde_json::from_str(text).map_err(|e| error(format!("parsing {}", path.display()), e))?;
    let mut dependencies = Vec::new();
    for (section, kind) in SECTIONS {
        if let Some(values) = value.get(section).and_then(Value::as_object) {
            for (name, spec) in values {
                if let Some(current) = spec
                    .as_str()
                    .filter(|spec| registry_spec(name, spec).is_some())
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

#[async_trait]
impl Ecosystem for Npm {
    fn id(&self) -> &'static str {
        "npm"
    }

    fn use_cache(&mut self, cache: Cache) {
        self.cache = Some(cache);
    }

    fn require_published_before(&mut self, cutoff: OffsetDateTime) -> bool {
        self.published_before = Some(cutoff);
        true
    }

    fn install_command(
        &self,
        root: &Path,
        _updates: &[Update],
    ) -> Result<Option<std::process::Command>, EcosystemError> {
        let manager = package_manager(root)?;
        let mut command = if cfg!(windows) {
            let mut command = std::process::Command::new("cmd");
            command.args(["/C", manager, "install"]);
            command
        } else {
            let mut command = std::process::Command::new(manager);
            command.arg("install");
            command
        };
        command.current_dir(root);
        Ok(Some(command))
    }
    fn update(&self, dependency: &Dependency, releases: &[Release], mode: Mode) -> Option<Update> {
        select(dependency, releases, mode, false)
    }
    fn pin(&self, dependency: &Dependency, releases: &[Release], mode: Mode) -> Option<Update> {
        // Peer ranges express compatibility, so they are never narrowed to one version.
        select(
            dependency,
            releases,
            mode,
            dependency.kind != DependencyKind::Peer,
        )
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
                    !["node_modules", ".git"]
                        .iter()
                        .any(|name| entry.file_name() == *name)
                })
            {
                let entry = entry.map_err(|e| error("walking project", e))?;
                if entry.file_type().is_file() && entry.file_name() == "package.json" {
                    manifests.push(entry.into_path());
                }
            }
        } else if directory.join("package.json").is_file() {
            manifests.push(directory.join("package.json"));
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
        let Some((name, _)) = registry_spec(&dependency.name, &dependency.current) else {
            return Ok(Vec::new());
        };
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|e| error("acquiring registry permit", e))?;
        let encoded = name.replace('/', "%2f");
        // Only the full metadata has publish times, and it can be several times larger.
        let accept = if self.published_before.is_some() {
            "application/json"
        } else {
            "application/vnd.npm.install-v1+json"
        };
        let url = format!("{}/{encoded}", self.registry);
        let metadata: Value = cached(
            self.cache.as_ref(),
            // The two formats differ, so each has its own entry.
            &format!("npm {accept} {url}"),
            async {
                self.client
                    .get(&url)
                    .header("Accept", accept)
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
        let releases: Vec<_> = metadata
            .get("versions")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(version, data)| {
                if data
                    .get("deprecated")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                {
                    return None;
                }
                let published = metadata
                    .get("time")
                    .and_then(|times| times.get(version))
                    .and_then(Value::as_str)
                    .and_then(publish_time);
                Some((Version::parse(version).ok()?, published))
            })
            .collect();
        let tagged = metadata
            .pointer("/dist-tags/latest")
            .and_then(Value::as_str)
            .and_then(|version| Version::parse(version).ok())
            .filter(|tagged| releases.iter().any(|(version, _)| version == tagged));
        let versions = published_by(name, releases, self.published_before)?;
        let latest = latest_kept(&versions, tagged.as_ref(), |v| v.pre.is_empty()).cloned();
        Ok(versions
            .into_iter()
            .map(|version| Release {
                latest: Some(&version) == latest.as_ref(),
                version,
            })
            .collect())
    }

    async fn apply(&self, manifest: &Path, updates: &[Update]) -> Result<(), EcosystemError> {
        let text = fs::read_to_string(manifest)
            .map_err(|e| error(format!("reading {}", manifest.display()), e))?;
        let output = rewrite_manifest(&text, updates)?;
        atomic_write(manifest, output.as_bytes())
    }
}

fn package_manager(directory: &Path) -> Result<&'static str, EcosystemError> {
    for (lockfile, manager) in [
        ("aube-lock.yaml", "aube"),
        ("pnpm-lock.yaml", "pnpm"),
        ("yarn.lock", "yarn"),
        ("bun.lock", "bun"),
        ("bun.lockb", "bun"),
        ("package-lock.json", "npm"),
        ("npm-shrinkwrap.json", "npm"),
    ] {
        if directory.join(lockfile).is_file() {
            return Ok(manager);
        }
    }
    if let Ok(text) = fs::read_to_string(directory.join("package.json")) {
        let value: Value =
            serde_json::from_str(&text).map_err(|e| error("detecting npm package manager", e))?;
        if let Some(manager) = value
            .get("packageManager")
            .and_then(Value::as_str)
            .and_then(|s| s.split('@').next())
        {
            for known in ["npm", "pnpm", "yarn", "bun", "aube"] {
                if manager == known {
                    return Ok(known);
                }
            }
        }
    }
    Ok("npm")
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

#[cfg(test)]
mod package_manager_tests {
    use super::*;

    #[test]
    fn detects_aube_lockfile_and_install_command() {
        let directory = tempfile::tempdir().expect("fixture directory");
        fs::write(directory.path().join("aube-lock.yaml"), "").expect("lockfile");
        fs::write(directory.path().join("pnpm-lock.yaml"), "").expect("other lockfile");
        assert_eq!(package_manager(directory.path()).expect("manager"), "aube");
        let npm = Npm::new("https://registry.npmjs.org").expect("client");
        let command = npm
            .install_command(directory.path(), &[])
            .expect("install command")
            .expect("command");
        let args: Vec<_> = command.get_args().collect();
        if cfg!(windows) {
            assert_eq!(command.get_program(), "cmd");
            assert_eq!(args, ["/C", "aube", "install"]);
        } else {
            assert_eq!(command.get_program(), "aube");
            assert_eq!(args, ["install"]);
        }
        assert_eq!(command.get_current_dir(), Some(directory.path()));
    }

    #[test]
    fn package_manager_fallbacks_and_errors() {
        let directory = tempfile::tempdir().expect("fixture directory");
        let manifest = directory.path().join("package.json");
        assert_eq!(package_manager(directory.path()).expect("default"), "npm");
        for manager in ["aube", "npm", "pnpm", "yarn", "bun"] {
            fs::write(
                &manifest,
                format!(r#"{{"packageManager":"{manager}@1.2.3"}}"#),
            )
            .expect("manifest");
            assert_eq!(package_manager(directory.path()).expect("manager"), manager);
        }
        fs::write(&manifest, r#"{"packageManager":"aube@1.2.3"}"#).expect("manifest");
        fs::write(directory.path().join("package-lock.json"), "").expect("lockfile");
        assert_eq!(
            package_manager(directory.path()).expect("lockfile wins"),
            "npm"
        );
        fs::remove_file(directory.path().join("package-lock.json")).expect("remove lockfile");
        for text in ["{}", r#"{"packageManager":"unknown@1"}"#] {
            fs::write(&manifest, text).expect("manifest");
            assert_eq!(package_manager(directory.path()).expect("default"), "npm");
        }
        fs::write(&manifest, "invalid json").expect("manifest");
        assert!(package_manager(directory.path()).is_err());
    }
}

#[cfg(test)]
mod atomic_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn symlink_updates_target_without_replacing_link() {
        let directory = tempfile::tempdir().expect("fixture directory");
        let target_directory = directory.path().join("actual");
        fs::create_dir(&target_directory).expect("target directory");
        let target = target_directory.join("package.json");
        fs::write(&target, "original").expect("fixture manifest");
        let link = directory.path().join("package.json");
        std::os::unix::fs::symlink("actual/package.json", &link).expect("manifest symlink");

        atomic_write(&link, b"updated").expect("atomic replacement through symlink");

        assert!(
            fs::symlink_metadata(&link)
                .expect("link metadata")
                .is_symlink()
        );
        assert_eq!(
            fs::read_link(&link).expect("link target"),
            Path::new("actual/package.json")
        );
        assert_eq!(
            fs::read_to_string(&target).expect("target content"),
            "updated"
        );
        assert_eq!(
            fs::read_to_string(&link).expect("linked content"),
            "updated"
        );
    }

    #[test]
    fn replacement_and_failure_preserve_original() {
        let directory = tempfile::tempdir().expect("fixture directory");
        let manifest = directory.path().join("package.json");
        fs::write(&manifest, "original").expect("fixture manifest");
        let permissions = fs::metadata(&manifest).expect("metadata").permissions();
        atomic_write(&manifest, b"updated").expect("atomic replacement");
        assert_eq!(
            fs::read_to_string(&manifest).expect("updated manifest"),
            "updated"
        );
        assert_eq!(
            fs::metadata(&manifest).expect("metadata").permissions(),
            permissions
        );
        assert!(atomic_write(&directory.path().join("missing/package.json"), b"failure").is_err());
        assert_eq!(
            fs::read_to_string(&manifest).expect("unchanged manifest"),
            "updated"
        );
        atomic_write(&manifest, b"").expect("empty replacement");
        assert_eq!(fs::read(&manifest).expect("empty manifest"), [] as [u8; 0]);
    }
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
