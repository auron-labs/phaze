use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use futures::{StreamExt, TryStreamExt, stream};
use globset::{Glob, GlobMatcher};
use phaze_core::{DependencyKind, Diff, Ecosystem, Mode, Spec, Update, classify};
use phaze_npm::{Npm, registry_spec, updated_spec};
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
    let npm = Npm::for_project(&directory)?;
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
    let dependencies = npm.detect(&directory, args.recursive).await?;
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
    let checked = dependencies.len();
    let mut updates: Vec<Update> = stream::iter(dependencies)
        .map(|dependency| {
            let npm = &npm;
            async move {
                let releases = npm.resolve(&dependency).await?;
                let Some((_, current)) = registry_spec(&dependency.name, &dependency.current)
                else {
                    return Ok::<_, anyhow::Error>(None);
                };
                let Some(spec) = Spec::parse(current) else {
                    return Ok(None);
                };
                Ok(spec
                    .select(&releases, args.mode.into())
                    .map(|release| Update {
                        next: updated_spec(&dependency.current, &spec.bump(&release.version)),
                        diff: classify(&spec.version, &release.version),
                        dependency,
                    }))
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
            npm.apply(manifest, updates).await?;
        }
    }
    if args.json {
        println!("{}", serde_json::to_string_pretty(&updates)?);
    } else {
        let color = io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none();
        for (manifest, updates) in &manifests {
            println!(
                "\n{}",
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
        println!(
            "\n{} update(s) {} across {} manifest(s); {checked} dependencies checked.",
            updates.len(),
            if args.write { "written" } else { "available" },
            manifests.len()
        );
        if !args.write && !updates.is_empty() {
            println!("Run again with -w to write updates.");
        }
    }
    if args.install {
        let manager = package_manager(&directory)?;
        let mut command = if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/C", manager, "install"]);
            command
        } else {
            let mut command = Command::new(manager);
            command.arg("install");
            command
        };
        command.current_dir(&directory);
        if args.json {
            command.stdout(std::process::Stdio::from(io::stderr()));
        }
        let status = command
            .status()
            .with_context(|| format!("running {manager} install"))?;
        anyhow::ensure!(status.success(), "{manager} install failed: {status}");
    }
    Ok(args.fail_on_outdated && !updates.is_empty())
}

fn package_manager(directory: &Path) -> Result<&'static str> {
    for (lockfile, manager) in [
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
        let value: serde_json::Value = serde_json::from_str(&text)?;
        if let Some(manager) = value
            .get("packageManager")
            .and_then(serde_json::Value::as_str)
            .and_then(|s| s.split('@').next())
        {
            for known in ["npm", "pnpm", "yarn", "bun"] {
                if manager == known {
                    return Ok(known);
                }
            }
        }
    }
    Ok("npm")
}
