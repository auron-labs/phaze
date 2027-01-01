//! Python manifest discovery, PyPI metadata, and dependency updates.

mod manifest;
mod version;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::time::Duration;
use std::{env, fs};

use async_trait::async_trait;
use pep440_rs::Version;
use phaze_core::{
    Cache, Dependency, Ecosystem, EcosystemError, Mode, Release, Update, cached, latest_kept,
    publish_time, published_by,
};
use reqwest::Client;
use serde::Deserialize;
use time::OffsetDateTime;
use tokio::sync::Semaphore;
use walkdir::WalkDir;

use manifest::{is_manifest, normalized_name, read_text};
pub use manifest::{parse_manifest, rewrite_manifest};
use version::{encode, select_update};

fn error(
    context: impl Into<String>,
    source: impl std::error::Error + Send + Sync + 'static,
) -> EcosystemError {
    EcosystemError {
        context: context.into(),
        source: Box::new(source),
    }
}

/// Python adapter for PyPI's project JSON API.
#[derive(Debug)]
pub struct Python {
    registry: String,
    client: Client,
    permits: Semaphore,
    published_before: Option<OffsetDateTime>,
    cache: Option<Cache>,
}

impl Python {
    /// Use an explicit PyPI-compatible registry base URL.
    pub fn new(registry: &str) -> Result<Self, EcosystemError> {
        Ok(Self {
            registry: registry.trim_end_matches('/').to_owned(),
            client: Client::builder()
                .timeout(Duration::from_secs(30))
                .user_agent(concat!("phaze/", env!("CARGO_PKG_VERSION")))
                .build()
                .map_err(|e| error("creating Python HTTP client", e))?,
            permits: Semaphore::new(16),
            published_before: None,
            cache: None,
        })
    }

    /// Use the PyPI override or the public registry.
    pub fn from_env() -> Result<Self, EcosystemError> {
        Self::new(&env::var("PHAZE_PYPI_URL").unwrap_or_else(|_| "https://pypi.org".to_owned()))
    }
}

#[derive(Deserialize)]
struct Project {
    info: ProjectInfo,
    releases: BTreeMap<String, Vec<Distribution>>,
}

#[derive(Deserialize)]
struct ProjectInfo {
    version: String,
}

#[derive(Deserialize)]
struct Distribution {
    #[serde(default)]
    yanked: bool,
    upload_time_iso_8601: Option<String>,
}

fn select(dependency: &Dependency, releases: &[Release], mode: Mode, pin: bool) -> Option<Update> {
    let (next, diff) = select_update(&dependency.current, releases, mode, pin)?;
    Some(Update {
        dependency: dependency.clone(),
        next,
        diff,
    })
}

#[async_trait]
impl Ecosystem for Python {
    fn id(&self) -> &'static str {
        "python"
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
        _root: &Path,
        _updates: &[Update],
    ) -> Result<Option<std::process::Command>, EcosystemError> {
        Ok(None)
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
        let mut dependencies = Vec::new();
        for candidate in WalkDir::new(directory)
            .max_depth(if recursive { usize::MAX } else { 1 })
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                entry.depth() == 0
                    || !entry.file_type().is_dir()
                    || !(entry.file_name().to_string_lossy().starts_with('.')
                        || ["node_modules", "vendor", "target", "__pycache__"]
                            .iter()
                            .any(|name| entry.file_name() == *name)
                        || entry.path().join("pyvenv.cfg").is_file())
            })
        {
            let candidate = candidate.map_err(|e| error("walking Python projects", e))?;
            let path = candidate.path();
            if is_manifest(path)
                && (candidate.file_type().is_file()
                    || (!recursive && candidate.file_type().is_symlink() && path.is_file()))
            {
                let (text, _) = read_text(path, path)?;
                dependencies.extend(parse_manifest(path, &text)?);
            }
        }
        dependencies.sort_by(|a, b| (&a.manifest, &a.name).cmp(&(&b.manifest, &b.name)));
        Ok(dependencies)
    }

    async fn resolve(&self, dependency: &Dependency) -> Result<Vec<Release>, EcosystemError> {
        let name = normalized_name(&dependency.name).ok_or_else(|| {
            error(
                "invalid Python package name",
                std::io::Error::other(dependency.name.clone()),
            )
        })?;
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|e| error("acquiring PyPI registry permit", e))?;
        let url = format!("{}/pypi/{name}/json", self.registry);
        let decoding = || format!("decoding PyPI metadata for {}", dependency.name);
        let project = cached(
            self.cache.as_ref(),
            &format!("python {url}"),
            async {
                self.client
                    .get(&url)
                    .send()
                    .await
                    .and_then(reqwest::Response::error_for_status)
                    .map_err(|e| {
                        error(format!("fetching PyPI metadata for {}", dependency.name), e)
                    })?
                    .bytes()
                    .await
                    .map(Vec::from)
                    .map_err(|e| error(decoding(), e))
            },
            |body| serde_json::from_slice::<Project>(body).map_err(|e| error(decoding(), e)),
        )
        .await?;
        let releases: Vec<_> = project
            .releases
            .into_iter()
            .filter_map(|(raw, files)| {
                if !files.iter().any(|file| !file.yanked) {
                    return None;
                }
                // Files can be added to a release later, so its first one dates it.
                let published = files
                    .iter()
                    .filter(|file| !file.yanked)
                    .filter_map(|file| publish_time(file.upload_time_iso_8601.as_deref()?))
                    .min();
                Some((raw.parse::<Version>().ok()?, published))
            })
            .collect();
        let tagged = project
            .info
            .version
            .parse::<Version>()
            .ok()
            .filter(|tagged| releases.iter().any(|(version, _)| version == tagged));
        let versions = published_by(&dependency.name, releases, self.published_before)?;
        let latest = latest_kept(&versions, tagged.as_ref(), |v| !v.any_prerelease());
        Ok(versions
            .iter()
            .filter_map(|version| {
                Some(Release {
                    latest: Some(version) == latest,
                    version: encode(version)?,
                })
            })
            .collect())
    }

    async fn apply(&self, manifest: &Path, updates: &[Update]) -> Result<(), EcosystemError> {
        let target = fs::canonicalize(manifest)
            .map_err(|e| error(format!("resolving {}", manifest.display()), e))?;
        let (text, encoding) = read_text(&target, manifest)?;
        let output = rewrite_manifest(manifest, &text, updates)?;
        if output == text {
            return Ok(());
        }
        let permissions = fs::metadata(&target)
            .map_err(|e| error("reading Python manifest permissions", e))?
            .permissions();
        let mut temporary =
            tempfile::NamedTempFile::new_in(target.parent().unwrap_or(Path::new(".")))
                .map_err(|e| error("creating temporary Python manifest", e))?;
        temporary
            .write_all(&encoding.encode(output))
            .and_then(|()| temporary.as_file().set_permissions(permissions))
            .and_then(|()| temporary.as_file().sync_all())
            .map_err(|e| error("writing temporary Python manifest", e))?;
        temporary
            .persist(target)
            .map_err(|e| error(format!("replacing {}", manifest.display()), e.error))?;
        Ok(())
    }
}
