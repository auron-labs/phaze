//! GitHub Actions `uses` references and Git ref discovery.

mod refs;
mod uses;

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;
use std::{env, fs};

use async_trait::async_trait;
use phaze_core::{
    Cache, Check, Dependency, DependencyKind, Diff, Ecosystem, EcosystemError, Mode, Update,
    cached, classify,
};
use phaze_yaml::{replace_ranges, write_atomic};
use reqwest::{Client, StatusCode};
use tokio::sync::Semaphore;
use walkdir::{DirEntry, WalkDir};

use refs::{Refs, Tag, parse_refs, parse_tag, select_tag};
use uses::{Use, is_manifest, parse_uses};

pub(crate) fn error(
    context: impl Into<String>,
    source: impl std::error::Error + Send + Sync + 'static,
) -> EcosystemError {
    EcosystemError {
        context: context.into(),
        source: Box::new(source),
    }
}

/// Why a refs request produced no refs.
enum Fault {
    Refused(StatusCode),
    Failed(EcosystemError),
}

impl From<EcosystemError> for Fault {
    fn from(error: EcosystemError) -> Self {
        Self::Failed(error)
    }
}

/// GitHub Actions adapter reading refs over Git's smart HTTP protocol.
#[derive(Debug)]
pub struct Actions {
    base: String,
    client: Client,
    permits: Semaphore,
    cache: Option<Cache>,
}

impl Actions {
    /// Use an explicit GitHub-compatible base URL.
    pub fn new(base: &str) -> Result<Self, EcosystemError> {
        Ok(Self {
            base: base.trim_end_matches('/').to_owned(),
            client: Client::builder()
                .timeout(Duration::from_secs(30))
                .user_agent(concat!("phaze/", env!("CARGO_PKG_VERSION")))
                .build()
                .map_err(|e| error("creating GitHub HTTP client", e))?,
            permits: Semaphore::new(16),
            cache: None,
        })
    }

    /// Use `PHAZE_GITHUB_URL`, otherwise `https://github.com`.
    pub fn from_env() -> Result<Self, EcosystemError> {
        Self::new(&env::var("PHAZE_GITHUB_URL").unwrap_or_else(|_| "https://github.com".to_owned()))
    }

    /// Fetch a repository's refs, or the status of a refusal that should skip the dependency.
    async fn refs(&self, name: &str) -> Result<Result<Refs, StatusCode>, EcosystemError> {
        let repo = name.splitn(3, '/').take(2).collect::<Vec<_>>().join("/");
        let context = |action: &str| format!("{action} refs for {repo}");
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|e| error("acquiring GitHub permit", e))?;
        let url = format!("{}/{repo}.git/info/refs?service=git-upload-pack", self.base);
        let refs = cached(
            self.cache.as_ref(),
            &format!("actions {url}"),
            async {
                let response = self
                    .client
                    .get(&url)
                    .send()
                    .await
                    .map_err(|e| error(context("fetching"), e))?;
                let status = response.status();
                if matches!(status.as_u16(), 401 | 403 | 404) {
                    return Err(Fault::Refused(status));
                }
                Ok(response
                    .error_for_status()
                    .map_err(|e| error(context("fetching"), e))?
                    .bytes()
                    .await
                    .map_err(|e| error(context("reading"), e))?
                    .into())
            },
            |body| parse_refs(body).map_err(|e| error(context("parsing"), e).into()),
        )
        .await;
        match refs {
            Ok(refs) => Ok(Ok(refs)),
            Err(Fault::Refused(status)) => Ok(Err(status)),
            Err(Fault::Failed(error)) => Err(error),
        }
    }
}

/// How a dependency's current reference is written.
enum Current {
    Tag(Tag),
    /// A commit SHA annotated with its version tag.
    Pinned(Tag),
    Branch(String),
}

impl Current {
    fn parse(current: &str) -> Self {
        if let Some(tag) = current.split_once(" # ").and_then(|(_, c)| parse_tag(c)) {
            return Self::Pinned(tag);
        }
        parse_tag(current).map_or_else(|| Self::Branch(current.to_owned()), Self::Tag)
    }
}

/// Skip hidden directories except `.github`, and dependency or build output directories.
fn walks_into(entry: &DirEntry, recursive: bool) -> bool {
    if entry.depth() == 0 || !entry.file_type().is_dir() {
        return true;
    }
    let name = entry.file_name().to_string_lossy();
    if ["node_modules", "vendor", "target"].contains(&name.as_ref())
        || (name.starts_with('.') && name != ".github")
    {
        return false;
    }
    recursive
        || match entry.depth() {
            1 => name == ".github",
            2 => name == "actions" || name == "workflows",
            _ => true,
        }
}

#[async_trait]
impl Ecosystem for Actions {
    fn id(&self) -> &'static str {
        "actions"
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
        let current = Current::parse(&dependency.current);
        if matches!(current, Current::Branch(_)) && !pin {
            return Ok(Check::Current);
        }
        let refs = match self.refs(&dependency.name).await? {
            Ok(refs) => refs,
            Err(status) => {
                return Ok(Check::Skipped(format!(
                    "not found or private ({})",
                    status.as_u16()
                )));
            }
        };
        let update = |next: String, diff| {
            Check::Update(Update {
                dependency: dependency.clone(),
                next,
                diff,
            })
        };
        let (tag, pinned) = match &current {
            Current::Tag(tag) => (tag, false),
            Current::Pinned(tag) => (tag, true),
            Current::Branch(name) => {
                return Ok(match refs.tags.get(name).or_else(|| refs.heads.get(name)) {
                    Some(sha) => update(format!("{sha} # {name}"), Diff::None),
                    None => Check::Skipped(format!("ref {name} not found")),
                });
            }
        };
        let sha_output = pin || pinned;
        let Some((selected, sha)) = select_tag(tag, &refs, mode, sha_output) else {
            return Ok(Check::Current);
        };
        if pinned && selected.name == tag.name {
            return Ok(Check::Current);
        }
        let next = if sha_output {
            format!("{sha} # {}", selected.name)
        } else {
            selected.name.clone()
        };
        Ok(update(next, classify(&tag.version, &selected.version)))
    }

    async fn detect(
        &self,
        directory: &Path,
        recursive: bool,
    ) -> Result<Vec<Dependency>, EcosystemError> {
        let mut dependencies = Vec::new();
        for entry in WalkDir::new(directory)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| walks_into(entry, recursive))
        {
            let entry = entry.map_err(|e| error("walking GitHub Actions files", e))?;
            let path = entry.path();
            let relative = path.strip_prefix(directory).unwrap_or(path);
            if !entry.file_type().is_file() || !is_manifest(relative, recursive) {
                continue;
            }
            let text = fs::read_to_string(path)
                .map_err(|e| error(format!("reading {}", path.display()), e))?;
            let found = parse_uses(path, &text)?;
            let mut seen = BTreeSet::new();
            for Use { name, current, .. } in found {
                if seen.insert((name.clone(), current.clone())) {
                    dependencies.push(Dependency {
                        name,
                        current,
                        kind: DependencyKind::Dev,
                        manifest: path.to_owned(),
                    });
                }
            }
        }
        dependencies.sort_by(|a, b| (&a.manifest, &a.name).cmp(&(&b.manifest, &b.name)));
        Ok(dependencies)
    }

    async fn apply(&self, manifest: &Path, updates: &[Update]) -> Result<(), EcosystemError> {
        let text = fs::read_to_string(manifest)
            .map_err(|e| error(format!("reading {}", manifest.display()), e))?;
        let found = parse_uses(manifest, &text)?;
        let mut edits = Vec::new();
        for usage in found {
            let Some(update) = updates
                .iter()
                .find(|u| u.dependency.name == usage.name && u.dependency.current == usage.current)
            else {
                continue;
            };
            match update.next.split_once(" # ") {
                None => edits.push((usage.reference, update.next.clone())),
                Some((sha, tag)) => {
                    edits.push((usage.reference, sha.to_owned()));
                    edits.push(match usage.version {
                        Some(version) => (version, tag.to_owned()),
                        None => (usage.comment_at..usage.comment_at, format!(" # {tag}")),
                    });
                }
            }
        }
        let output = replace_ranges(&text, edits);
        if output != text {
            write_atomic(manifest, output.as_bytes())
                .map_err(|e| error(format!("writing {}", manifest.display()), e))?;
        }
        Ok(())
    }
}
