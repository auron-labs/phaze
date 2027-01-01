#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "printing is the command's interface"
)]

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::{Context, Result};
use futures::{StreamExt, TryStreamExt, stream};
use globset::{Glob, GlobMatcher};
use phaze_actions::Actions;
use phaze_cargo::Cargo;
use phaze_composer::Composer;
use phaze_core::{Cache, Check, DependencyKind, Ecosystem, Mode, Update};
use phaze_docker::Docker;
use phaze_go::Go;
use phaze_npm::Npm;
use phaze_python::Python;
use regex::Regex;
use time::{Duration, OffsetDateTime};
use usage_rs::{Cli, ValueEnum};

mod ui;
use ui::{Live, Progress};

#[derive(Debug, Clone, Copy, Default, ValueEnum)]
enum CliMode {
    #[default]
    Default,
    Major,
    Minor,
    Patch,
    Latest,
    Newest,
}

impl From<CliMode> for Mode {
    fn from(mode: CliMode) -> Self {
        match mode {
            CliMode::Default => Self::Default,
            CliMode::Major => Self::Major,
            CliMode::Minor => Self::Minor,
            CliMode::Patch => Self::Patch,
            CliMode::Latest => Self::Latest,
            CliMode::Newest => Self::Newest,
        }
    }
}

#[derive(Debug, Cli)]
#[usage(
    bin = "phaze",
    version,
    unknown_flags = "error",
    args_override_self = false
)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each bool is an independent command-line flag"
)]
/// Check and update project dependencies
struct Args {
    /// How far a version may move.
    #[usage(value_enum, default = "default")]
    mode: CliMode,
    /// Write the updates to your files.
    #[usage(short, long)]
    write: bool,
    /// Pin to exact versions; images and actions also get their digest or commit SHA.
    #[usage(long)]
    pin: bool,
    /// Include nested projects.
    #[usage(short, long)]
    recursive: bool,
    /// Check only packages whose name matches these comma-separated globs or /regex/ patterns.
    #[usage(long, delimiter = ',', value_name = "PATTERNS")]
    include: Vec<String>,
    /// Skip packages whose name matches these comma-separated globs or /regex/ patterns.
    #[usage(long, delimiter = ',', value_name = "PATTERNS")]
    exclude: Vec<String>,
    /// Check this directory instead of the current one.
    #[usage(long, default = ".", value_name = "DIR")]
    cwd: PathBuf,
    /// Check production and optional dependencies.
    #[usage(long)]
    prod: bool,
    /// Check development dependencies.
    #[usage(long)]
    dev: bool,
    /// Print the updates as JSON.
    #[usage(long)]
    json: bool,
    /// Run the package manager after writing.
    #[usage(long, requires("write"))]
    install: bool,
    /// Exit with code 1 when there are updates, including ones just written.
    #[usage(long)]
    fail_on_outdated: bool,
    /// Ignore releases published in the last DAYS days. Not for docker or actions.
    #[usage(long, value_name = "DAYS")]
    min_age: Option<u16>,
    /// Reuse registry responses for this many minutes; 0 fetches them again.
    #[usage(long, default = "10", value_name = "MINUTES")]
    cache_ttl: u16,
    /// Check only these comma-separated ecosystems.
    #[usage(long, delimiter = ',', value_name = "IDS")]
    ecosystem: Vec<String>,
}

#[derive(Debug)]
enum Filter {
    Glob(GlobMatcher),
    Regex(Regex),
}
impl Filter {
    fn parse(pattern: &str) -> Result<Self> {
        if let Some(regex) = pattern.strip_prefix('/').and_then(|s| s.strip_suffix('/')) {
            Ok(Self::Regex(
                Regex::new(regex).context("invalid name regex")?,
            ))
        } else {
            Ok(Self::Glob(
                Glob::new(pattern)
                    .context("invalid name glob")?
                    .compile_matcher(),
            ))
        }
    }
    fn matches(&self, name: &str) -> bool {
        match self {
            Self::Glob(glob) => glob.is_match(name),
            Self::Regex(regex) => regex.is_match(name),
        }
    }
}

fn main() -> ExitCode {
    // Initialised before the runtime starts so its worker threads share the client.
    let _sentry = error_reporting();
    execute()
}

fn error_reporting() -> Option<sentry::ClientInitGuard> {
    let dsn = env::var("PHAZE_SENTRY_DSN")
        .or_else(|_| env::var("SENTRY_DSN"))
        .ok()?
        .parse()
        .ok()?;
    let mut options = sentry::ClientOptions::default().maybe_release(sentry::release_name!());
    options.dsn = Some(dsn);
    Some(sentry::init(options))
}

#[tokio::main]
async fn execute() -> ExitCode {
    match run(Args::parse()).await {
        Ok(outdated) => {
            if outdated {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(error) => {
            sentry::capture_error(AsRef::<dyn std::error::Error>::as_ref(&error));
            eprintln!("phaze: {error:#}");
            ExitCode::from(2)
        }
    }
}

async fn run(args: Args) -> Result<bool> {
    let directory =
        fs::canonicalize(&args.cwd).with_context(|| format!("opening {}", args.cwd.display()))?;
    let mut ecosystems = ecosystems(&directory)?;
    for requested in &args.ecosystem {
        anyhow::ensure!(
            ecosystems
                .iter()
                .any(|ecosystem| ecosystem.id() == requested),
            "unknown ecosystem: {requested}"
        );
    }
    if let Some(dir) = cache_dir(|name| env::var_os(name)) {
        let ttl = std::time::Duration::from_mins(args.cache_ttl.into());
        let cache = Cache::new(dir, ttl);
        cache.prune();
        for ecosystem in &mut ecosystems {
            ecosystem.use_cache(cache.clone());
        }
    }
    let mut undated = Vec::new();
    if let Some(days) = args.min_age {
        let cutoff = OffsetDateTime::now_utc() - Duration::days(days.into());
        for ecosystem in &mut ecosystems {
            if !ecosystem.require_published_before(cutoff) {
                undated.push(ecosystem.id());
            }
        }
    }
    let include: Vec<_> = args
        .include
        .iter()
        .map(|s| Filter::parse(s))
        .collect::<Result<_>>()?;
    let exclude: Vec<_> = args
        .exclude
        .iter()
        .map(|s| Filter::parse(s))
        .collect::<Result<_>>()?;
    let selected: Vec<&dyn Ecosystem> = ecosystems
        .iter()
        .map(AsRef::as_ref)
        .filter(|ecosystem| {
            args.ecosystem.is_empty() || args.ecosystem.iter().any(|id| id == ecosystem.id())
        })
        .collect();
    let progress = Progress::default();
    progress.detecting();
    let live = if args.json {
        None
    } else {
        Live::start(&progress, selected.len())
    };
    let mut checked = 0;
    let mut found = Vec::new();
    for &ecosystem in &selected {
        let mut dependencies = ecosystem.detect(&directory, args.recursive).await?;
        if dependencies.is_empty() {
            continue;
        }
        progress.found(ecosystem.id());
        dependencies.retain(|dep| {
            (include.is_empty() || include.iter().any(|f| f.matches(&dep.name)))
                && !exclude.iter().any(|f| f.matches(&dep.name))
                && ((!args.prod && !args.dev)
                    || (args.prod
                        && matches!(dep.kind, DependencyKind::Prod | DependencyKind::Optional))
                    || (args.dev && dep.kind == DependencyKind::Dev))
        });
        anyhow::ensure!(
            dependencies.is_empty() || !undated.contains(&ecosystem.id()),
            "--min-age doesn't support {}; choose the others with --ecosystem",
            ecosystem.id()
        );
        found.push((ecosystem, dependencies));
    }
    progress.detection_done();
    let mut results = Vec::new();
    let mut skipped = BTreeSet::new();
    for (ecosystem, dependencies) in found {
        checked += dependencies.len();
        progress.checking(ecosystem.id(), dependencies.len());
        let checks: Vec<_> = stream::iter(dependencies)
            .map(|dependency| {
                let progress = &progress;
                async move {
                    let check = ecosystem
                        .check(&dependency, args.mode.into(), args.pin)
                        .await?;
                    progress.checked_one(ecosystem.id());
                    Ok::<_, anyhow::Error>((dependency.name, check))
                }
            })
            .buffer_unordered(16)
            .try_collect()
            .await?;
        let mut updates: Vec<Update> = Vec::new();
        for (name, check) in checks {
            match check {
                Check::Current => {}
                Check::Update(update) => updates.push(update),
                Check::Skipped(reason) => {
                    skipped.insert(format!("{name}: {reason}"));
                }
            }
        }
        updates.sort_by(|a, b| {
            (&a.dependency.manifest, &a.dependency.name)
                .cmp(&(&b.dependency.manifest, &b.dependency.name))
        });
        progress.done(ecosystem.id());
        results.push((ecosystem, updates));
    }
    drop(live);
    if args.write {
        write_updates(&results).await?;
    }
    for skip in &skipped {
        eprintln!("phaze: skipped {skip}");
    }
    if !args.json {
        let color = ui::use_color();
        for (ecosystem, updates) in &results {
            if updates.is_empty() {
                println!("\n{}: up to date", ecosystem.id());
            } else {
                println!(
                    "\n{}",
                    ui::updates_table(ecosystem.id(), updates, &directory, color)
                );
            }
        }
    }
    let mut all_updates = Vec::new();
    for (ecosystem, updates) in results {
        if args.install {
            for root in ecosystem.install_roots(&directory, &updates) {
                let Some(mut command) = ecosystem.install_command(&root, &updates)? else {
                    continue;
                };
                if args.json {
                    command.stdout(std::process::Stdio::from(io::stderr()));
                }
                let status = command
                    .status()
                    .with_context(|| format!("running {} lock refresh", ecosystem.id()))?;
                anyhow::ensure!(
                    status.success(),
                    "{} lock refresh failed: {status}",
                    ecosystem.id()
                );
            }
        }
        for update in updates {
            let mut value = serde_json::to_value(update)?;
            value["ecosystem"] = ecosystem.id().into();
            all_updates.push(value);
        }
    }
    if args.json {
        println!("{}", serde_json::to_string_pretty(&all_updates)?);
    } else {
        println!(
            "\n{} update(s) {}; {checked} dependencies checked.",
            all_updates.len(),
            if args.write { "written" } else { "available" }
        );
        if !args.write && !all_updates.is_empty() {
            println!("Run again with -w to write updates.");
        }
    }
    Ok(args.fail_on_outdated && !all_updates.is_empty())
}

/// Write every manifest, or restore the ones already written if any write fails.
async fn write_updates(results: &[(&dyn Ecosystem, Vec<Update>)]) -> Result<()> {
    let mut writes = Vec::new();
    for &(ecosystem, ref updates) in results {
        let mut manifests: BTreeMap<&Path, Vec<Update>> = BTreeMap::new();
        for update in updates {
            manifests
                .entry(&update.dependency.manifest)
                .or_default()
                .push(update.clone());
        }
        for (manifest, updates) in manifests {
            let original =
                fs::read(manifest).with_context(|| format!("reading {}", manifest.display()))?;
            writes.push((ecosystem, manifest, updates, original));
        }
    }
    for (index, (ecosystem, manifest, updates, _)) in writes.iter().enumerate() {
        if let Err(error) = ecosystem.apply(manifest, updates).await {
            for (_, written, _, original) in &writes[..index] {
                if let Err(restore) = phaze_yaml::write_atomic(written, original) {
                    eprintln!("phaze: could not restore {}: {restore}", written.display());
                }
            }
            return Err(error.into());
        }
    }
    Ok(())
}

/// Where to cache registry responses, or `None` to run without a cache. An empty `PHAZE_CACHE_DIR`
/// turns the cache off.
fn cache_dir(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if let Some(dir) = var("PHAZE_CACHE_DIR") {
        return (!dir.is_empty()).then(|| dir.into());
    }
    // A relative path would put the cache inside whichever project phaze runs in.
    let base = |name| {
        var(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    if let Some(cache) = base("XDG_CACHE_HOME") {
        return Some(cache.join("phaze"));
    }
    if cfg!(windows)
        && let Some(local) = base("LOCALAPPDATA")
    {
        return Some(local.join("phaze").join("cache"));
    }
    base("HOME").map(|home| home.join(".cache").join("phaze"))
}

fn ecosystems(directory: &Path) -> Result<Vec<Box<dyn Ecosystem>>> {
    Ok(vec![
        Box::new(Npm::for_project(directory)?),
        Box::new(Cargo::from_env()?),
        Box::new(Composer::from_env()?),
        Box::new(Go::from_env()?),
        Box::new(Python::from_env()?),
        Box::new(Docker::from_env()?),
        Box::new(Actions::from_env()?),
    ])
}
