use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use futures::{StreamExt, TryStreamExt, stream};
use globset::{Glob, GlobMatcher};
use phaze_cargo::Cargo;
use phaze_composer::Composer;
use phaze_core::{DependencyKind, Diff, Ecosystem, Mode, Update};
use phaze_npm::Npm;
use regex::Regex;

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

#[derive(Debug, Parser)]
#[command(
    name = "phaze",
    version,
    about = "Check and update project dependencies"
)]
struct Args {
    #[arg(value_enum, default_value = "default")]
    mode: CliMode,
    #[arg(short, long)]
    write: bool,
    #[arg(short, long)]
    recursive: bool,
    /// Comma-separated package name globs or /regex/ patterns.
    #[arg(long, value_delimiter = ',')]
    include: Vec<String>,
    /// Comma-separated package name globs or /regex/ patterns.
    #[arg(long, value_delimiter = ',')]
    exclude: Vec<String>,
    #[arg(long, default_value = ".")]
    cwd: PathBuf,
    #[arg(long)]
    prod: bool,
    #[arg(long)]
    dev: bool,
    #[arg(long)]
    json: bool,
    #[arg(long, requires = "write")]
    install: bool,
    #[arg(long)]
    fail_on_outdated: bool,
    /// Restrict checks to named ecosystems (comma separated).
    #[arg(long, value_delimiter = ',')]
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

#[tokio::main]
async fn main() -> ExitCode {
    match run(Args::parse()).await {
        Ok(outdated) => {
            if outdated {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(error) => {
            eprintln!("phaze: {error:#}");
            ExitCode::from(2)
        }
    }
}

async fn run(args: Args) -> Result<bool> {
    let directory =
        fs::canonicalize(&args.cwd).with_context(|| format!("opening {}", args.cwd.display()))?;
    let ecosystems = ecosystems(&directory)?;
    for requested in &args.ecosystem {
        anyhow::ensure!(
            ecosystems
                .iter()
                .any(|ecosystem| ecosystem.id() == requested),
            "unknown ecosystem: {requested}"
        );
    }
    let mut manifests = walkdir::WalkDir::new(&directory)
        .max_depth(if args.recursive { usize::MAX } else { 1 })
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            !["vendor", "node_modules", "target", ".git"]
                .iter()
                .any(|name| entry.file_name() == *name)
        });
    let mut supported = false;
    for entry in &mut manifests {
        let entry = entry.context("discovering supported manifests")?;
        if ["package.json", "composer.json", "Cargo.toml"]
            .iter()
            .any(|name| entry.file_name() == *name)
            && entry.path().is_file()
        {
            supported = true;
            break;
        }
    }
    anyhow::ensure!(
        supported,
        "no supported manifest found in {}",
        directory.display()
    );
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
    let mut checked = 0;
    let mut all_updates = Vec::new();
    for ecosystem in ecosystems.iter().filter(|ecosystem| {
        args.ecosystem.is_empty() || args.ecosystem.iter().any(|id| id == ecosystem.id())
    }) {
        let dependencies = ecosystem.detect(&directory, args.recursive).await?;
        let detected = !dependencies.is_empty();
        let dependencies: Vec<_> = dependencies
            .into_iter()
            .filter(|dep| {
                (include.is_empty() || include.iter().any(|f| f.matches(&dep.name)))
                    && !exclude.iter().any(|f| f.matches(&dep.name))
                    && ((!args.prod && !args.dev)
                        || (args.prod
                            && matches!(dep.kind, DependencyKind::Prod | DependencyKind::Optional))
                        || (args.dev && dep.kind == DependencyKind::Dev))
            })
            .collect();
        checked += dependencies.len();
        let mut updates: Vec<Update> = stream::iter(dependencies)
            .map(|dependency| {
                let ecosystem = &ecosystem;
                async move {
                    let releases = ecosystem.resolve(&dependency).await?;
                    Ok::<_, anyhow::Error>(ecosystem.update(
                        &dependency,
                        &releases,
                        args.mode.into(),
                    ))
                }
            })
            .buffer_unordered(16)
            .try_filter_map(|update| async { Ok(update) })
            .try_collect()
            .await?;
        updates.sort_by(|a, b| {
            (&a.dependency.manifest, &a.dependency.name)
                .cmp(&(&b.dependency.manifest, &b.dependency.name))
        });
        let mut manifests: BTreeMap<&Path, Vec<Update>> = BTreeMap::new();
        for update in &updates {
            manifests
                .entry(&update.dependency.manifest)
                .or_default()
                .push(update.clone());
        }
        if args.write {
            for (manifest, updates) in &manifests {
                ecosystem.apply(manifest, updates).await?;
            }
        }
        if !args.json {
            let color = io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none();
            for (manifest, updates) in &manifests {
                println!(
                    "\n[{}] {}",
                    ecosystem.id(),
                    manifest
                        .strip_prefix(&directory)
                        .unwrap_or(manifest)
                        .display()
                );
                for update in updates {
                    let next = if color {
                        let code = match update.diff {
                            Diff::Major => 31,
                            Diff::Minor => 33,
                            Diff::Patch => 32,
                            Diff::None => 0,
                        };
                        format!("\x1b[{code}m{}\x1b[0m", update.next)
                    } else {
                        update.next.clone()
                    };
                    println!(
                        "  {:<30} {:>20}  →  {}",
                        update.dependency.name, update.dependency.current, next
                    );
                }
            }
        }
        if args.install && detected {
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

fn ecosystems(directory: &Path) -> Result<Vec<Box<dyn Ecosystem>>> {
    Ok(vec![
        Box::new(Npm::for_project(directory)?),
        Box::new(Cargo::from_env()?),
        Box::new(Composer::from_env()?),
    ])
}
