//! Cargo manifests and the crates.io sparse registry protocol.

use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use async_trait::async_trait;
use phaze_core::{
    Cache, Dependency, DependencyKind, Ecosystem, EcosystemError, Mode, Release, Spec, Update,
    cached, classify, publish_time, published_by,
};
use reqwest::Client;
use semver::{Version, VersionReq};
use serde_json::Value;
use time::OffsetDateTime;
use tokio::sync::Semaphore;
use toml_edit::{DocumentMut, Item, TableLike};
use walkdir::WalkDir;

fn error(
    context: impl Into<String>,
    source: impl std::error::Error + Send + Sync + 'static,
) -> EcosystemError {
    EcosystemError {
        context: context.into(),
        source: Box::new(source),
    }
}

/// crates.io adapter with sixteen concurrent requests and a thirty-second timeout.
#[derive(Debug)]
pub struct Cargo {
    index: String,
    client: Client,
    permits: Semaphore,
    published_before: Option<OffsetDateTime>,
    cache: Option<Cache>,
}

impl Cargo {
    /// Use the default sparse index, overridden by `PHAZE_CARGO_INDEX`.
    pub fn from_env() -> Result<Self, EcosystemError> {
        Self::new(
            &env::var("PHAZE_CARGO_INDEX").unwrap_or_else(|_| "https://index.crates.io".into()),
        )
    }

    /// Create an adapter using an explicit sparse index base URL.
    pub fn new(index: &str) -> Result<Self, EcosystemError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(concat!(
                "phaze/",
                env!("CARGO_PKG_VERSION"),
                " (https://github.com/auron-labs/phaze)"
            ))
            .build()
            .map_err(|e| error("creating Cargo registry client", e))?;
        Ok(Self {
            index: index.trim_end_matches('/').to_owned(),
            client,
            permits: Semaphore::new(16),
            published_before: None,
            cache: None,
        })
    }
}

/// Compute a lowercase crates.io sparse-index path for a valid ASCII crate name.
pub fn index_path(name: &str) -> Option<String> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        return None;
    }
    let name = name.to_ascii_lowercase();
    Some(match name.len() {
        1 => format!("1/{name}"),
        2 => format!("2/{name}"),
        3 => format!("3/{}/{name}", &name[..1]),
        _ => format!("{}/{}/{name}", &name[..2], &name[2..4]),
    })
}

fn dependency(item: &Item, alias: &str) -> Option<(String, String)> {
    if let Some(version) = item.as_str() {
        Spec::parse(version)?;
        return Some((alias.to_owned(), version.to_owned()));
    }
    let table = item.as_table_like()?;
    if table.get("git").is_some()
        || table.get("workspace").and_then(Item::as_bool) == Some(true)
        || table
            .get("registry")
            .and_then(Item::as_str)
            .is_some_and(|registry| registry != "crates-io")
    {
        return None;
    }
    let version = table.get("version")?.as_str()?;
    Spec::parse(version)?;
    let name = table.get("package").and_then(Item::as_str).unwrap_or(alias);
    Some((name.to_owned(), version.to_owned()))
}

fn sections(
    table: &mut dyn TableLike,
    path: &mut Vec<String>,
    visit: &mut impl FnMut(DependencyKind, &mut dyn TableLike),
) {
    let is_scope = path.is_empty()
        || path.as_slice() == ["workspace"]
        || (path.len() == 2 && path[0] == "target");
    for (key, item) in table.iter_mut() {
        let key = key.get();
        if is_scope {
            let kind = match key {
                "dependencies" => Some(DependencyKind::Prod),
                "dev-dependencies" => Some(DependencyKind::Dev),
                "build-dependencies" => Some(DependencyKind::Build),
                _ => None,
            };
            if let Some(kind) = kind
                && let Some(table) = item.as_table_like_mut()
            {
                visit(kind, table);
                continue;
            }
        }
        if ((path.is_empty() && matches!(key, "workspace" | "target"))
            || path.as_slice() == ["target"])
            && let Some(table) = item.as_table_like_mut()
        {
            path.push(key.to_owned());
            sections(table, path, visit);
            path.pop();
        }
    }
}

/// Parse supported dependency tables, including target-specific and workspace declarations.
pub fn parse_manifest(path: &Path, text: &str) -> Result<Vec<Dependency>, EcosystemError> {
    let mut document: DocumentMut = text
        .parse()
        .map_err(|e| error(format!("parsing {}", path.display()), e))?;
    let mut dependencies = Vec::new();
    sections(
        document.as_table_mut(),
        &mut Vec::new(),
        &mut |kind, table| {
            for (alias, item) in table.iter() {
                if let Some((name, current)) = dependency(item, alias) {
                    let dep = Dependency {
                        name,
                        current,
                        kind,
                        manifest: path.to_owned(),
                    };
                    if !dependencies.contains(&dep) {
                        dependencies.push(dep);
                    }
                }
            }
        },
    );
    Ok(dependencies)
}

/// Change only version values in a TOML document, retaining comments and decoration.
pub fn rewrite_manifest(text: &str, updates: &[Update]) -> Result<String, EcosystemError> {
    let mut document: DocumentMut = text
        .parse()
        .map_err(|e| error("parsing Cargo manifest", e))?;
    sections(
        document.as_table_mut(),
        &mut Vec::new(),
        &mut |kind, table| {
            for (alias, item) in table.iter_mut() {
                let Some((name, current)) = dependency(item, alias.get()) else {
                    continue;
                };
                let Some(update) = updates.iter().find(|update| {
                    update.dependency.name == name
                        && update.dependency.current == current
                        && update.dependency.kind == kind
                }) else {
                    continue;
                };
                let version = if item.is_str() {
                    Some(item)
                } else {
                    item.as_table_like_mut()
                        .and_then(|table| table.get_mut("version"))
                };
                if let Some(value) = version.and_then(Item::as_value_mut) {
                    let decor = value.decor().clone();
                    *value = toml_edit::Value::from(&update.next);
                    *value.decor_mut() = decor;
                }
            }
        },
    );
    Ok(document.to_string())
}

/// A release with its publish time, when the index gives one.
type Dated = (Release, Option<OffsetDateTime>);

/// Read the versions in a sparse index file that aren't yanked, with their publish times.
fn parse_index(body: &[u8]) -> Result<Vec<Dated>, EcosystemError> {
    let mut releases = Vec::new();
    for line in body
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.trim_ascii().is_empty())
    {
        let value: Value =
            serde_json::from_slice(line).map_err(|e| error("decoding sparse metadata", e))?;
        if value.get("yanked").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if let Some(version) = value
            .get("vers")
            .and_then(Value::as_str)
            .and_then(|version| Version::parse(version).ok())
        {
            let published = value
                .get("pubtime")
                .and_then(Value::as_str)
                .and_then(publish_time);
            releases.push((
                Release {
                    version,
                    latest: false,
                },
                published,
            ));
        }
    }
    Ok(releases)
}

/// A bare Cargo version is a caret range, so pins need the explicit `=` operator.
fn select(dependency: &Dependency, releases: &[Release], mode: Mode, pin: bool) -> Option<Update> {
    let spec = Spec::parse(&dependency.current)?;
    let (releases, selection_mode) = if mode == Mode::Default {
        let requirement = VersionReq::parse(&dependency.current).ok()?;
        (
            releases
                .iter()
                .filter(|release| requirement.matches(&release.version))
                .cloned()
                .collect::<Vec<_>>(),
            Mode::Major,
        )
    } else {
        (releases.to_vec(), mode)
    };
    let (release, next) = if pin {
        let release = spec.select_pin(&releases, selection_mode)?;
        (release, format!("={}", release.version))
    } else {
        let release = spec.select(&releases, selection_mode)?;
        (release, spec.bump(&release.version))
    };
    (next != dependency.current).then(|| Update {
        dependency: dependency.clone(),
        next,
        diff: classify(&spec.version, &release.version),
    })
}

#[async_trait]
impl Ecosystem for Cargo {
    fn id(&self) -> &'static str {
        "cargo"
    }

    fn use_cache(&mut self, cache: Cache) {
        self.cache = Some(cache);
    }

    fn require_published_before(&mut self, cutoff: OffsetDateTime) -> bool {
        self.published_before = Some(cutoff);
        true
    }

    fn install_roots(&self, _root: &Path, updates: &[Update]) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        for update in updates {
            let Some(parent) = update.dependency.manifest.parent() else {
                continue;
            };
            let workspace = Command::new("cargo")
                .args([
                    "locate-project",
                    "--workspace",
                    "--message-format",
                    "plain",
                    "--manifest-path",
                ])
                .arg(&update.dependency.manifest)
                .current_dir(parent)
                .output()
                .ok()
                .filter(|output| output.status.success())
                .and_then(|output| String::from_utf8(output.stdout).ok())
                .and_then(|manifest| Path::new(manifest.trim()).parent().map(Path::to_owned))
                .unwrap_or_else(|| parent.to_owned());
            if !roots.contains(&workspace) {
                roots.push(workspace);
            }
        }
        roots
    }

    fn install_command(
        &self,
        root: &Path,
        updates: &[Update],
    ) -> Result<Option<Command>, EcosystemError> {
        if updates.is_empty() {
            return Ok(None);
        }
        let manifest = if root.join("Cargo.toml").is_file() {
            root.join("Cargo.toml")
        } else {
            updates[0].dependency.manifest.clone()
        };
        let mut command = Command::new("cargo");
        command
            .args(["metadata", "--format-version", "1", "--manifest-path"])
            .arg(manifest)
            .current_dir(root)
            .stdout(Stdio::null());
        Ok(Some(command))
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
        let manifests: Vec<PathBuf> = if recursive {
            WalkDir::new(directory)
                .follow_links(false)
                .into_iter()
                .filter_entry(|entry| {
                    entry.depth() == 0
                        || !entry.file_type().is_dir()
                        || (!["target", "node_modules", "vendor"]
                            .iter()
                            .any(|name| entry.file_name() == *name)
                            && !entry.file_name().to_string_lossy().starts_with('.'))
                })
                .filter_map(|entry| match entry {
                    Ok(entry)
                        if entry.file_type().is_file() && entry.file_name() == "Cargo.toml" =>
                    {
                        Some(Ok(entry.into_path()))
                    }
                    Ok(_) => None,
                    Err(e) => Some(Err(error("walking Cargo projects", e))),
                })
                .collect::<Result<_, _>>()?
        } else if directory.join("Cargo.toml").is_file() {
            vec![directory.join("Cargo.toml")]
        } else {
            Vec::new()
        };
        let mut dependencies = Vec::new();
        for manifest in manifests {
            let text = fs::read_to_string(&manifest)
                .map_err(|e| error(format!("reading {}", manifest.display()), e))?;
            dependencies.extend(parse_manifest(&manifest, &text)?);
        }
        dependencies.sort_by(|a, b| (&a.manifest, &a.name).cmp(&(&b.manifest, &b.name)));
        Ok(dependencies)
    }

    async fn resolve(&self, dependency: &Dependency) -> Result<Vec<Release>, EcosystemError> {
        let path = index_path(&dependency.name).ok_or_else(|| {
            error(
                "invalid Cargo package name",
                std::io::Error::other(dependency.name.clone()),
            )
        })?;
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|e| error("acquiring Cargo registry permit", e))?;
        let url = format!("{}/{path}", self.index);
        let releases = cached(
            self.cache.as_ref(),
            &format!("cargo {url}"),
            async {
                self.client
                    .get(&url)
                    .send()
                    .await
                    .and_then(reqwest::Response::error_for_status)
                    .map_err(|e| error(format!("fetching {}", dependency.name), e))?
                    .bytes()
                    .await
                    .map(Vec::from)
                    .map_err(|e| error("reading sparse metadata", e))
            },
            parse_index,
        )
        .await?;
        let mut releases = published_by(&dependency.name, releases, self.published_before)?;
        let latest = releases
            .iter()
            .filter(|release| release.version.pre.is_empty())
            .map(|release| &release.version)
            .max()
            .cloned();
        for release in &mut releases {
            release.latest = Some(&release.version) == latest.as_ref();
        }
        Ok(releases)
    }

    async fn apply(&self, manifest: &Path, updates: &[Update]) -> Result<(), EcosystemError> {
        let write = || -> Result<(), EcosystemError> {
            let target =
                fs::canonicalize(manifest).map_err(|e| error("resolving Cargo manifest", e))?;
            let text =
                fs::read_to_string(&target).map_err(|e| error("reading Cargo manifest", e))?;
            let output = rewrite_manifest(&text, updates)?;
            let permissions = fs::metadata(&target)
                .map_err(|e| error("reading manifest permissions", e))?
                .permissions();
            let mut temporary =
                tempfile::NamedTempFile::new_in(target.parent().unwrap_or(Path::new(".")))
                    .map_err(|e| error("creating temporary manifest", e))?;
            temporary
                .write_all(output.as_bytes())
                .and_then(|()| temporary.as_file().set_permissions(permissions))
                .and_then(|()| temporary.as_file().sync_all())
                .map_err(|e| error("writing temporary manifest", e))?;
            temporary
                .persist(target)
                .map_err(|e| error("replacing Cargo manifest", e.error))?;
            Ok(())
        };
        write()
    }
}
