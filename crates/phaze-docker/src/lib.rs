//! Docker Compose image tags and the registry HTTP API.

mod compose;
mod registry;
mod version;

use std::path::Path;
use std::time::Duration;
use std::{env, fs};

use async_trait::async_trait;
use phaze_core::{
    Cache, Check, Dependency, DependencyKind, Diff, Ecosystem, EcosystemError, Mode, Update,
    classify,
};
use reqwest::Client;
use tokio::sync::Semaphore;
use walkdir::WalkDir;

use registry::{Fault, Registry};
use version::Tag;

fn error(
    context: impl Into<String>,
    source: impl std::error::Error + Send + Sync + 'static,
) -> EcosystemError {
    EcosystemError {
        context: context.into(),
        source: Box::new(source),
    }
}

/// Compose file names: `docker-compose.` or `compose.` plus a YAML or Jinja extension.
fn is_compose_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    name.and_then(|name| {
        name.strip_prefix("docker-compose.")
            .or_else(|| name.strip_prefix("compose."))
    })
    .is_some_and(|extension| ["yaml", "yml", "yaml.j2", "yml.j2", "j2"].contains(&extension))
}

/// Docker Compose image tags and the registry HTTP API.
#[derive(Debug)]
pub struct Docker {
    hub: String,
    client: Client,
    permits: Semaphore,
    cache: Option<Cache>,
}

impl Docker {
    /// Use an explicit Docker Hub API base URL.
    pub fn new(hub: &str) -> Result<Self, EcosystemError> {
        Ok(Self {
            hub: hub.trim_end_matches('/').to_owned(),
            client: Client::builder()
                .timeout(Duration::from_secs(30))
                .user_agent(concat!("phaze/", env!("CARGO_PKG_VERSION")))
                .build()
                .map_err(|e| error("creating Docker HTTP client", e))?,
            permits: Semaphore::new(16),
            cache: None,
        })
    }

    /// Use `PHAZE_DOCKER_REGISTRY`, otherwise `https://registry-1.docker.io`.
    pub fn from_env() -> Result<Self, EcosystemError> {
        Self::new(
            &env::var("PHAZE_DOCKER_REGISTRY")
                .unwrap_or_else(|_| "https://registry-1.docker.io".to_owned()),
        )
    }
}

/// Choose the reference to write, or `None` when the current one stands.
async fn plan(
    registry: &mut Registry<'_>,
    dependency: &Dependency,
    mode: Mode,
    pin: bool,
) -> Result<Option<Update>, Fault> {
    let (tag, digest) = match dependency.current.split_once('@') {
        Some((tag, digest)) => (tag, Some(digest)),
        None => (dependency.current.as_str(), None),
    };
    let (selected, diff) = match Tag::parse(tag) {
        Some(current) => {
            let selected = version::select(&current, &registry.tags().await?, mode, pin);
            let diff = classify(&current.version(), &selected.version());
            (selected.raw, diff)
        }
        None => (tag.to_owned(), Diff::None),
    };
    if selected == tag && (!pin || digest.is_some()) {
        return Ok(None);
    }
    let next = if pin || digest.is_some() {
        format!("{selected}@{}", registry.digest(&selected).await?)
    } else {
        selected
    };
    Ok(Some(Update {
        dependency: dependency.clone(),
        next,
        diff,
    }))
}

#[async_trait]
impl Ecosystem for Docker {
    fn id(&self) -> &'static str {
        "docker"
    }

    fn use_cache(&mut self, cache: Cache) {
        self.cache = Some(cache);
    }

    fn install_command(
        &self,
        _root: &Path,
        _updates: &[Update],
    ) -> Result<Option<std::process::Command>, EcosystemError> {
        Ok(None)
    }

    async fn check(
        &self,
        dependency: &Dependency,
        mode: Mode,
        pin: bool,
    ) -> Result<Check, EcosystemError> {
        // Tags that are not versions only ever need a digest, and only when pinning.
        let tag = dependency
            .current
            .split_once('@')
            .map_or(dependency.current.as_str(), |(tag, _)| tag);
        if !pin && Tag::parse(tag).is_none() {
            return Ok(Check::Current);
        }
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|e| error("acquiring Docker registry permit", e))?;
        let mut registry = Registry::new(
            &self.client,
            self.cache.as_ref(),
            &self.hub,
            &dependency.name,
        );
        match plan(&mut registry, dependency, mode, pin).await {
            Ok(update) => Ok(update.into()),
            Err(Fault::Denied(reason)) => Ok(Check::Skipped(reason)),
            Err(Fault::Failed(error)) => Err(error),
        }
    }

    async fn detect(
        &self,
        directory: &Path,
        recursive: bool,
    ) -> Result<Vec<Dependency>, EcosystemError> {
        let mut dependencies = Vec::new();
        for entry in WalkDir::new(directory)
            .max_depth(if recursive { usize::MAX } else { 1 })
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                entry.depth() == 0
                    || !entry.file_type().is_dir()
                    || !(entry.file_name().to_string_lossy().starts_with('.')
                        || ["node_modules", "vendor", "target"]
                            .iter()
                            .any(|name| entry.file_name() == *name))
            })
        {
            let entry = entry.map_err(|e| error("walking Docker Compose files", e))?;
            let path = entry.path();
            if !is_compose_file(path) || !path.is_file() {
                continue;
            }
            let text = fs::read_to_string(path)
                .map_err(|e| error(format!("reading {}", path.display()), e))?;
            match compose::images(&text) {
                Ok(images) => dependencies.extend(images.into_iter().map(|image| Dependency {
                    name: image.name,
                    current: image.current,
                    kind: DependencyKind::Prod,
                    manifest: path.to_owned(),
                })),
                // A template may not be YAML at all, so only one declaring services is a fault.
                Err(_)
                    if path.extension().is_some_and(|extension| extension == "j2")
                        && !text.lines().any(|line| line.starts_with("services:")) => {}
                Err(e) => return Err(error(format!("parsing {}", path.display()), e)),
            }
        }
        dependencies.sort_by(|a, b| {
            (&a.manifest, &a.name, &a.current).cmp(&(&b.manifest, &b.name, &b.current))
        });
        dependencies.dedup();
        Ok(dependencies)
    }

    async fn apply(&self, manifest: &Path, updates: &[Update]) -> Result<(), EcosystemError> {
        let text = fs::read_to_string(manifest)
            .map_err(|e| error(format!("reading {}", manifest.display()), e))?;
        let edits = compose::images(&text)
            .map_err(|e| error(format!("parsing {}", manifest.display()), e))?
            .into_iter()
            .filter_map(|image| {
                let update = updates.iter().find(|update| {
                    update.dependency.name == image.name
                        && update.dependency.current == image.current
                })?;
                Some((image.suffix, format!(":{}", update.next)))
            })
            .collect();
        let output = phaze_yaml::replace_ranges(&text, edits);
        if output != text {
            phaze_yaml::write_atomic(manifest, output.as_bytes())
                .map_err(|e| error(format!("writing {}", manifest.display()), e))?;
        }
        Ok(())
    }
}
