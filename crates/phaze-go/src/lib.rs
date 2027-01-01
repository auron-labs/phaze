//! Go modules: go.mod manifests and the module proxy protocol.

use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    sync::LazyLock,
    time::Duration,
};

use async_trait::async_trait;
use globset::{GlobBuilder, GlobMatcher};
use phaze_core::{
    Cache, Check, Dependency, DependencyKind, Ecosystem, EcosystemError, Mode, Release, Update,
    cached, classify, publish_time,
};
use regex::Regex;
use reqwest::{Client, StatusCode, Url};
use semver::Version;
use serde_json::Value;
use time::OffsetDateTime;
use tokio::sync::Semaphore;
use walkdir::WalkDir;

const DEFAULT_PROXY: &str = "https://proxy.golang.org";

static PSEUDO: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^v[0-9]+\.(0\.0-|\d+\.\d+-([^+]*\.)?0\.)\d{14}-[A-Za-z0-9]+(\+[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$",
    )
    .ok()
});

fn error(
    context: impl Into<String>,
    source: impl std::error::Error + Send + Sync + 'static,
) -> EcosystemError {
    EcosystemError {
        context: context.into(),
        source: Box::new(source),
    }
}

fn message(context: impl Into<String>, detail: impl Into<String>) -> EcosystemError {
    error(context, std::io::Error::other(detail.into()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Source {
    /// An HTTP(S) proxy; `any_error` is set when it is followed by `|` instead of `,`.
    Proxy {
        url: String,
        /// The URL without credentials, for diagnostics.
        label: String,
        any_error: bool,
    },
    Direct,
    Off,
    /// A non-HTTP entry phaze cannot query, kept so lookups never skip past it silently.
    Unsupported {
        scheme: String,
        any_error: bool,
    },
}

fn sources(value: &str) -> Vec<Source> {
    let mut sources = Vec::new();
    let mut rest = value.trim();
    while !rest.is_empty() {
        let (entry, separator, tail) = match rest.find([',', '|']) {
            Some(index) => (&rest[..index], rest.as_bytes()[index], &rest[index + 1..]),
            None => (rest, b',', ""),
        };
        rest = tail;
        let entry = entry.trim();
        match entry {
            "" => {}
            "direct" => sources.push(Source::Direct),
            "off" => sources.push(Source::Off),
            url if url.starts_with("https://") || url.starts_with("http://") => {
                let url = url.trim_end_matches('/');
                sources.push(Source::Proxy {
                    url: url.to_owned(),
                    label: redact(url),
                    any_error: separator == b'|',
                });
            }
            other => sources.push(Source::Unsupported {
                scheme: other
                    .split_once("://")
                    .map_or(other, |(scheme, _)| scheme)
                    .to_owned(),
                any_error: separator == b'|',
            }),
        }
    }
    if sources.is_empty() {
        sources.push(Source::Proxy {
            url: DEFAULT_PROXY.into(),
            label: DEFAULT_PROXY.into(),
            any_error: false,
        });
        sources.push(Source::Direct);
    }
    sources
}

fn redact(url: &str) -> String {
    match Url::parse(url) {
        Ok(mut parsed) => {
            if parsed.password().is_some() || !parsed.username().is_empty() {
                let _ = parsed.set_password(None);
                let _ = parsed.set_username("");
            }
            parsed.as_str().trim_end_matches('/').to_owned()
        }
        Err(_) => "<invalid proxy URL>".into(),
    }
}

fn patterns(value: &str) -> Vec<(usize, GlobMatcher)> {
    value
        .split(',')
        .map(|pattern| pattern.trim().trim_end_matches('/'))
        .filter(|pattern| !pattern.is_empty())
        .filter_map(|pattern| {
            let glob = GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .ok()?;
            Some((pattern.matches('/').count(), glob.compile_matcher()))
        })
        .collect()
}

/// Go module proxy adapter with sixteen concurrent requests and a thirty-second timeout.
#[derive(Debug)]
pub struct Go {
    sources: Vec<Source>,
    private: Vec<(usize, GlobMatcher)>,
    client: Client,
    permits: Semaphore,
    published_before: Option<OffsetDateTime>,
    cache: Option<Cache>,
}

impl Go {
    /// Read `PHAZE_GOPROXY` or `GOPROXY`, and `GONOPROXY` or `GOPRIVATE`, from the environment.
    pub fn from_env() -> Result<Self, EcosystemError> {
        let proxy = env::var("PHAZE_GOPROXY")
            .or_else(|_| env::var("GOPROXY"))
            .unwrap_or_default();
        let private = env::var("GONOPROXY")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| env::var("GOPRIVATE").ok())
            .unwrap_or_default();
        Self::new(&proxy, &private)
    }

    /// Create an adapter from `GOPROXY`-style and `GOPRIVATE`-style lists.
    pub fn new(proxy: &str, private: &str) -> Result<Self, EcosystemError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(concat!(
                "phaze/",
                env!("CARGO_PKG_VERSION"),
                " (https://github.com/auron-labs/phaze)"
            ))
            .build()
            .map_err(|e| error("creating Go module proxy client", e))?;
        Ok(Self {
            sources: sources(proxy),
            private: patterns(private),
            client,
            permits: Semaphore::new(16),
            published_before: None,
            cache: None,
        })
    }

    /// Whether a module path matches the private patterns, using Go's path-prefix rules.
    pub fn is_private(&self, module: &str) -> bool {
        self.private.iter().any(|(slashes, glob)| {
            let mut remaining = *slashes;
            let mut prefix = module;
            for (index, byte) in module.bytes().enumerate() {
                if byte == b'/' {
                    if remaining == 0 {
                        prefix = &module[..index];
                        break;
                    }
                    remaining -= 1;
                }
            }
            remaining == 0 && glob.is_match(prefix)
        })
    }

    /// When a version's commit was made, the only time the proxy protocol has.
    async fn commit_time(
        &self,
        module: &str,
        version: &str,
    ) -> Result<OffsetDateTime, EcosystemError> {
        let (Some(path), Some(escaped)) = (escape(module), escape(version)) else {
            return Err(message("invalid Go module version", version));
        };
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|e| error("acquiring Go module proxy permit", e))?;
        self.fetch_cached(module, &format!("{path}/@v/{escaped}.info"), |text| {
            let info: Value = serde_json::from_str(text)
                .map_err(|e| error(format!("decoding {module} {version} info"), e))?;
            info.get("Time")
                .and_then(Value::as_str)
                .and_then(publish_time)
                .ok_or_else(|| {
                    message(
                        format!("checking the age of {module} {version}"),
                        "the module proxy gives no time",
                    )
                })
        })
        .await
    }

    /// `fetch` and decode a proxy file, reusing a cached copy.
    async fn fetch_cached<T>(
        &self,
        module: &str,
        path: &str,
        decode: impl Fn(&str) -> Result<T, EcosystemError> + Send,
    ) -> Result<T, EcosystemError> {
        cached(
            self.cache.as_ref(),
            // The whole source list decides where a lookup may go, so all of it is in the key.
            &format!("go {:?} {path}", self.sources),
            async { self.fetch(module, path).await.map(String::into_bytes) },
            |body| {
                decode(
                    str::from_utf8(body)
                        .map_err(|e| error(format!("decoding {module} metadata"), e))?,
                )
            },
        )
        .await
    }

    async fn fetch(&self, module: &str, path: &str) -> Result<String, EcosystemError> {
        let mut missing = None;
        for source in &self.sources {
            let (url, label, any_error) = match source {
                Source::Proxy {
                    url,
                    label,
                    any_error,
                } => (url, label, *any_error),
                Source::Direct => {
                    return Err(message(
                        format!("fetching {module}"),
                        missing.unwrap_or_default()
                            + "phaze does not query version control directly (GOPROXY=direct)",
                    ));
                }
                Source::Off => {
                    return Err(message(
                        format!("fetching {module}"),
                        "module lookups are disabled by GOPROXY=off",
                    ));
                }
                Source::Unsupported { scheme, any_error } => {
                    let detail = format!(
                        "unsupported GOPROXY entry ({scheme}); only HTTP(S) proxies are supported"
                    );
                    if *any_error {
                        missing = Some(format!("{detail}; "));
                        continue;
                    }
                    return Err(message(
                        format!("fetching {module}"),
                        format!("{}{detail}", missing.unwrap_or_default()),
                    ));
                }
            };
            let response = self.client.get(format!("{url}/{path}")).send().await;
            match response {
                Ok(response) if response.status().is_success() => match response.text().await {
                    Ok(body) => return Ok(body),
                    Err(e) if any_error => {
                        missing = Some(format!("{label}: {}; ", e.without_url()));
                    }
                    Err(e) => {
                        return Err(error(format!("reading {module} metadata"), e.without_url()));
                    }
                },
                Ok(response)
                    if any_error
                        || matches!(
                            response.status(),
                            StatusCode::NOT_FOUND | StatusCode::GONE
                        ) =>
                {
                    missing = Some(format!("{label} returned {}; ", response.status()));
                }
                Ok(response) => {
                    return Err(message(
                        format!("fetching {module}"),
                        format!("{label} returned {}", response.status()),
                    ));
                }
                Err(e) if any_error => {
                    missing = Some(format!("{label}: {}; ", e.without_url()));
                }
                Err(e) => {
                    return Err(error(
                        format!("fetching {module} from {label}"),
                        e.without_url(),
                    ));
                }
            }
        }
        Err(message(
            format!("fetching {module}"),
            missing
                .unwrap_or_default()
                .trim_end_matches("; ")
                .to_owned(),
        ))
    }
}

/// Mark the highest stable version as latest, preferring ones that aren't `+incompatible`.
fn mark_latest(releases: &mut [Release]) {
    let latest = {
        let compatible = |v: &&Version| v.build.as_str() != "incompatible";
        let all = || releases.iter().map(|release| &release.version);
        all()
            .filter(compatible)
            .filter(|v| v.pre.is_empty())
            .max()
            .or_else(|| all().filter(|v| v.pre.is_empty()).max())
            .or_else(|| all().max())
            .cloned()
    };
    for release in releases {
        release.latest = Some(&release.version) == latest.as_ref();
    }
}

/// Escape a module path or version for the proxy protocol (`!` before lowercased capitals).
pub fn escape(value: &str) -> Option<String> {
    if value.is_empty()
        || value.starts_with('/')
        || value
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return None;
    }
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            'A'..='Z' => {
                escaped.push('!');
                escaped.push(c.to_ascii_lowercase());
            }
            'a'..='z' | '0'..='9' | '-' | '.' | '_' | '~' | '/' | '+' => escaped.push(c),
            _ => return None,
        }
    }
    Some(escaped)
}

/// Parse a canonical `vMAJOR.MINOR.PATCH` module version.
pub fn parse_version(raw: &str) -> Option<Version> {
    Version::parse(raw.strip_prefix('v')?).ok()
}

/// Whether a version is a pseudo-version naming an untagged commit.
pub fn is_pseudo(raw: &str) -> bool {
    PSEUDO.as_ref().is_some_and(|regex| regex.is_match(raw))
}

#[derive(Debug)]
struct Line<'a> {
    index: usize,
    verb: &'a str,
    rest: &'a str,
    offset: usize,
    comment: &'a str,
}

fn directives(text: &str) -> Vec<Line<'_>> {
    let mut lines = Vec::new();
    let mut block: Option<&str> = None;
    for (index, raw) in text.lines().enumerate() {
        let (code, comment) = match raw.find("//") {
            Some(at) => (&raw[..at], raw[at + 2..].trim()),
            None => (raw, ""),
        };
        let start = code.len() - code.trim_start().len();
        let code = code.trim();
        if let Some(verb) = block {
            if code == ")" {
                block = None;
            } else if !code.is_empty() {
                lines.push(Line {
                    index,
                    verb,
                    rest: code,
                    offset: start,
                    comment,
                });
            }
            continue;
        }
        if let Some(verb) = code.strip_suffix('(').map(str::trim)
            && !verb.is_empty()
            && !verb.contains(char::is_whitespace)
        {
            block = Some(verb);
            continue;
        }
        let (verb, rest) = code.split_once(char::is_whitespace).unwrap_or((code, ""));
        if verb.is_empty() {
            continue;
        }
        let trimmed = rest.trim_start();
        lines.push(Line {
            index,
            verb,
            rest: trimmed.trim_end(),
            offset: start + code.len() - trimmed.len(),
            comment,
        });
    }
    lines
}

fn tokens(text: &str) -> Vec<(usize, &str)> {
    let mut tokens = Vec::new();
    let mut start = None;
    for (index, c) in text.char_indices() {
        match (c.is_whitespace(), start) {
            (true, Some(begin)) => {
                tokens.push((begin, &text[begin..index]));
                start = None;
            }
            (false, None) => start = Some(index),
            _ => {}
        }
    }
    if let Some(begin) = start {
        tokens.push((begin, &text[begin..]));
    }
    tokens
}

fn unquote(token: &str) -> &str {
    for quote in ['"', '`'] {
        if let Some(inner) = token
            .strip_prefix(quote)
            .and_then(|token| token.strip_suffix(quote))
        {
            return inner;
        }
    }
    token
}

fn requirement<'a>(line: &Line<'a>) -> Option<(&'a str, usize, &'a str)> {
    if line.verb != "require" {
        return None;
    }
    let tokens = tokens(line.rest);
    let [(_, path), (at, version), ..] = tokens.as_slice() else {
        return None;
    };
    parse_version(version)?;
    Some((unquote(path), line.offset + at, version))
}

fn indirect(comment: &str) -> bool {
    comment == "indirect" || comment.starts_with("indirect;")
}

/// Read direct requirements, skipping indirect, replaced and non-canonical ones.
pub fn parse_manifest(path: &Path, text: &str) -> Vec<Dependency> {
    let lines = directives(text);
    let replaced: Vec<(&str, Option<&str>)> = lines
        .iter()
        .filter(|line| line.verb == "replace")
        .filter_map(|line| {
            let (old, _) = line.rest.split_once("=>")?;
            let tokens = tokens(old);
            let (_, module) = tokens.first()?;
            Some((unquote(module), tokens.get(1).map(|(_, version)| *version)))
        })
        .collect();
    let mut dependencies = Vec::new();
    for line in &lines {
        let Some((name, _, current)) = requirement(line) else {
            continue;
        };
        if indirect(line.comment)
            || replaced
                .iter()
                .any(|(module, version)| *module == name && version.is_none_or(|v| v == current))
        {
            continue;
        }
        let dependency = Dependency {
            name: name.to_owned(),
            current: current.to_owned(),
            kind: DependencyKind::Prod,
            manifest: path.to_owned(),
        };
        if !dependencies.contains(&dependency) {
            dependencies.push(dependency);
        }
    }
    dependencies
}

/// Versions of a module listed in `exclude` directives.
pub fn excluded(text: &str, module: &str) -> Vec<String> {
    directives(text)
        .iter()
        .filter(|line| line.verb == "exclude")
        .filter_map(|line| match tokens(line.rest).as_slice() {
            [(_, path), (_, version), ..] if unquote(path) == module => Some((*version).to_owned()),
            _ => None,
        })
        .collect()
}

/// Inclusive version intervals from `retract` directives.
pub fn retractions(text: &str) -> Vec<(Version, Version)> {
    directives(text)
        .iter()
        .filter(|line| line.verb == "retract")
        .filter_map(|line| {
            let rest = line.rest.trim();
            if let Some(interval) = rest.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
                let (low, high) = interval.split_once(',')?;
                Some((parse_version(low.trim())?, parse_version(high.trim())?))
            } else {
                let version = parse_version(unquote(rest))?;
                Some((version.clone(), version))
            }
        })
        .collect()
}

/// Change only required version tokens, retaining comments, layout and line endings.
pub fn rewrite_manifest(text: &str, updates: &[Update]) -> String {
    let mut edits = Vec::new();
    for line in directives(text) {
        let Some((name, at, current)) = requirement(&line) else {
            continue;
        };
        if let Some(update) = updates
            .iter()
            .find(|update| update.dependency.name == name && update.dependency.current == current)
        {
            edits.push((line.index, at, current.len(), update.next.as_str()));
        }
    }
    let mut output = String::with_capacity(text.len());
    for (index, segment) in text.split_inclusive('\n').enumerate() {
        match edits.iter().find(|edit| edit.0 == index) {
            Some((_, at, len, next)) => {
                output.push_str(&segment[..*at]);
                output.push_str(next);
                output.push_str(&segment[at + len..]);
            }
            None => output.push_str(segment),
        }
    }
    output
}

#[async_trait]
impl Ecosystem for Go {
    fn id(&self) -> &'static str {
        "go"
    }

    fn use_cache(&mut self, cache: Cache) {
        self.cache = Some(cache);
    }

    fn require_published_before(&mut self, cutoff: OffsetDateTime) -> bool {
        self.published_before = Some(cutoff);
        true
    }

    fn install_roots(&self, _root: &Path, updates: &[Update]) -> Vec<PathBuf> {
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
        if !updates
            .iter()
            .any(|u| u.dependency.manifest.parent() == Some(root))
        {
            return Ok(None);
        }
        let mut command = Command::new("go");
        command.args(["mod", "tidy"]).current_dir(root);
        Ok(Some(command))
    }

    fn update(&self, dependency: &Dependency, releases: &[Release], mode: Mode) -> Option<Update> {
        let current = parse_version(&dependency.current)?;
        let stable_track = current.pre.is_empty() || is_pseudo(&dependency.current);
        let incompatible = current.build.as_str() == "incompatible";
        let release = releases
            .iter()
            .filter(|release| {
                let v = &release.version;
                if (v.build.as_str() == "incompatible") != incompatible || v <= &current {
                    return false;
                }
                if stable_track
                    && !v.pre.is_empty()
                    && mode != Mode::Newest
                    && !(mode == Mode::Latest && release.latest)
                {
                    return false;
                }
                match mode {
                    Mode::Default | Mode::Minor => v.major == current.major,
                    Mode::Patch => v.major == current.major && v.minor == current.minor,
                    Mode::Latest => release.latest,
                    Mode::Major | Mode::Newest => true,
                }
            })
            .max_by(|a, b| a.version.cmp(&b.version))?;
        Some(Update {
            dependency: dependency.clone(),
            next: format!("v{}", release.version),
            diff: classify(&current, &release.version),
        })
    }

    /// The version list has no times and each one costs a request, so only selected versions are
    /// looked up, moving down until one is old enough.
    async fn check(
        &self,
        dependency: &Dependency,
        mode: Mode,
        pin: bool,
    ) -> Result<Check, EcosystemError> {
        let mut releases = self.resolve(dependency).await?;
        loop {
            let selected = if pin {
                self.pin(dependency, &releases, mode)
            } else {
                self.update(dependency, &releases, mode)
            };
            let (Some(update), Some(cutoff)) = (&selected, self.published_before) else {
                return Ok(selected.into());
            };
            if self.commit_time(&dependency.name, &update.next).await? <= cutoff {
                return Ok(selected.into());
            }
            releases.retain(|release| format!("v{}", release.version) != update.next);
            mark_latest(&mut releases);
        }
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
                    let name = entry.file_name().to_string_lossy();
                    entry.depth() == 0
                        || !entry.file_type().is_dir()
                        || (!["vendor", "testdata", "node_modules"].contains(&name.as_ref())
                            && !name.starts_with(['.', '_']))
                })
                .filter_map(|entry| match entry {
                    Ok(entry) if entry.file_type().is_file() && entry.file_name() == "go.mod" => {
                        Some(Ok(entry.into_path()))
                    }
                    Ok(_) => None,
                    Err(e) => Some(Err(error("walking Go modules", e))),
                })
                .collect::<Result<_, _>>()?
        } else if directory.join("go.mod").is_file() {
            vec![directory.join("go.mod")]
        } else {
            Vec::new()
        };
        let mut dependencies = Vec::new();
        for manifest in manifests {
            let text = fs::read_to_string(&manifest)
                .map_err(|e| error(format!("reading {}", manifest.display()), e))?;
            dependencies.extend(parse_manifest(&manifest, &text));
        }
        dependencies.sort_by(|a, b| (&a.manifest, &a.name).cmp(&(&b.manifest, &b.name)));
        Ok(dependencies)
    }

    async fn resolve(&self, dependency: &Dependency) -> Result<Vec<Release>, EcosystemError> {
        let module = &dependency.name;
        if self.is_private(module) {
            return Ok(Vec::new());
        }
        let escaped =
            escape(module).ok_or_else(|| message("invalid Go module path", module.clone()))?;
        let manifest = fs::read_to_string(&dependency.manifest)
            .map_err(|e| error(format!("reading {}", dependency.manifest.display()), e))?;
        let excluded = excluded(&manifest, module);
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|e| error("acquiring Go module proxy permit", e))?;
        let mut versions: Vec<(String, Version)> = self
            .fetch_cached(module, &format!("{escaped}/@v/list"), |list| {
                Ok(list
                    .lines()
                    .map(str::trim)
                    .filter(|raw| !is_pseudo(raw))
                    .filter_map(|raw| Some((raw.to_owned(), parse_version(raw)?)))
                    .collect())
            })
            .await?;
        let highest = versions
            .iter()
            .filter(|(_, v)| v.pre.is_empty())
            .max_by(|a, b| a.1.cmp(&b.1))
            .or_else(|| versions.iter().max_by(|a, b| a.1.cmp(&b.1)))
            .map(|(raw, _)| raw.clone());
        versions.retain(|(raw, _)| !excluded.contains(raw));
        if let Some(highest) = highest {
            let version = escape(&highest)
                .ok_or_else(|| message("invalid Go module version", highest.clone()))?;
            let retracted = self
                .fetch_cached(module, &format!("{escaped}/@v/{version}.mod"), |go_mod| {
                    Ok(retractions(go_mod))
                })
                .await?;
            versions.retain(|(_, v)| !retracted.iter().any(|(low, high)| low <= v && v <= high));
        }
        let mut releases: Vec<_> = versions
            .into_iter()
            .map(|(_, version)| Release {
                version,
                latest: false,
            })
            .collect();
        mark_latest(&mut releases);
        Ok(releases)
    }

    async fn apply(&self, manifest: &Path, updates: &[Update]) -> Result<(), EcosystemError> {
        let target = fs::canonicalize(manifest).map_err(|e| error("resolving go.mod", e))?;
        let text = fs::read_to_string(&target).map_err(|e| error("reading go.mod", e))?;
        let output = rewrite_manifest(&text, updates);
        let permissions = fs::metadata(&target)
            .map_err(|e| error("reading go.mod permissions", e))?
            .permissions();
        let mut temporary =
            tempfile::NamedTempFile::new_in(target.parent().unwrap_or(Path::new(".")))
                .map_err(|e| error("creating temporary go.mod", e))?;
        temporary
            .write_all(output.as_bytes())
            .and_then(|()| temporary.as_file().set_permissions(permissions))
            .and_then(|()| temporary.as_file().sync_all())
            .map_err(|e| error("writing temporary go.mod", e))?;
        temporary
            .persist(target)
            .map_err(|e| error("replacing go.mod", e.error))?;
        Ok(())
    }
}
