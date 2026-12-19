# phaze

A Rust dependency updater inspired by [taze](https://github.com/antfu-collective/taze).
Check a project's dependencies, review newer versions, then write the updates.
Supports npm `package.json`, Rust `Cargo.toml`, PHP Composer `composer.json`, Go `go.mod`,
Python `pyproject.toml` and `requirements*.txt`, Docker Compose files, and GitHub Actions
workflows, including mixed repositories.
No ecosystem runtime is needed to check or write manifests.

## Install

Requires stable Rust (1.88 or newer).

```sh
cargo install --git https://github.com/auron-labs/phaze phaze-cli
# From a local checkout:
cargo install --path crates/phaze-cli
```

## Usage

```sh
phaze                        # respect declared ranges (0.x stays within major 0)
phaze major                  # newest stable release, including breaking changes
phaze minor                  # stay within the current major
phaze patch                  # stay within the current major and minor
phaze latest                 # use the registry's latest release
phaze newest                 # highest version, including prereleases (not publish date)
phaze major -w               # write updates, retaining range operators
phaze --pin -w               # write exact versions, plus digests for images and actions
phaze major -rw --install    # recursive updates, then package-manager install
phaze --cwd ./frontend --dev
phaze --prod --include 'react*,@types/*' --exclude '/^react-native/'
phaze --json --fail-on-outdated
phaze major --ecosystem cargo # restrict to Cargo (also npm, composer, go, python, docker, actions)
```

In a terminal, phaze shows which package managers it found and what it is doing while it
checks. Results are then printed as one table per package manager. Output is plain text when
piped; `--json` prints only the JSON.

For npm, the default mode keeps the declared range, except `0.x` dependencies may move to newer
`0.x` minors. Exact versions therefore only move in explicit modes. Stable dependencies
exclude prereleases except in `newest` or a `latest` tag explicitly pointing to one.
Prerelease dependencies can move to newer prereleases or stable releases.
Updates never downgrade a dependency. Deprecated releases are excluded.

All four sections (`dependencies`, `devDependencies`, `peerDependencies`,
`optionalDependencies`) are checked by default. `--prod` selects dependencies and
optionalDependencies; `--dev` selects devDependencies. Combining them selects both.
Name filters accept comma-separated globs and `/regex/`; exclude wins over include.

`-r` scans nested projects/workspaces, ignoring `node_modules`, `.git`, and symlinked
directories. Simple aliases such as `npm:actual-name@^1.2.3` are supported.
Non-registry references, tags, wildcard versions, and compound ranges are
left alone. Supported ranges are a numeric version with an optional `^`, `~`, `>=`, `>`,
`<=`, `<`, or `=` prefix. Upper-bound-only ranges (`<`, `<=`) are never updated;
exclusive lower bounds (`>`) become `>=` so the selected release is included.
Writing changes only version string tokens, preserving
key order, whitespace, indentation, and trailing newlines (including their absence).

Registry precedence: `npm_config_registry`, project `.npmrc` `registry=`, home
`.npmrc` `registry=`, then `https://registry.npmjs.org`. Registry values support surrounding
quotes and `${VAR}` expansion; comment lines are ignored and invalid HTTP(S) URLs
fall through to the next source. Requests use npm's abbreviated
metadata with a limit of 16 concurrent requests and a 30-second timeout. Registry
authentication and scoped registry configuration are not implemented yet.

`--pin` writes the exact version selected by the mode instead of a range, including for
dependencies that are already up to date: `^1.2.3` becomes `1.9.0` (npm, Composer), `=1.9.0`
(Cargo), or `==1.9.0` (Python). Go requirements are already exact, and npm peer dependencies
keep their ranges. Docker images and GitHub Actions also get a digest or commit SHA.

`--install` requires `--write`. For npm it runs install at `--cwd` using the lockfile-detected
aube/pnpm/yarn/bun/npm, falling back to `packageManager`, then npm. Aube is detected
from `aube-lock.yaml` (preferred over other lockfiles), or `packageManager: "aube@..."`
when no supported lockfile exists, and runs `aube install`. Existing lockfiles from
other managers retain their detection even though aube can also read them. It does not run scripts
unless you explicitly request installation. Recursive mode still installs only once,
at the supplied root. Installer output goes to stderr in JSON mode.

## Cargo

Cargo support reads normal, dev, build, target-specific, and workspace dependency tables.
Both string requirements and tables with `version` are supported. Renamed dependencies
use their `package` name for registry lookup and display. Git dependencies, path-only
dependencies, inherited `workspace = true`, and alternate registries are skipped.
Path dependencies with a version still check the crates.io release requirement.
Recursive discovery ignores `target`, `node_modules`, `vendor`, and hidden directories
(except the explicitly supplied root), and does not follow directory symlinks.

Default mode follows Cargo's caret semantics for bare requirements, including the
stricter `0.x` compatibility rules. Bare versions stay bare. Cargo preserves
numeric precision when updating: `1` → `2`, `0.4` → `0.5`, `1.0` → `1.4` in minor mode,
and `^1.2` → `^2.5`. If the rendered requirement would not change, no update is reported.
Compound constraints and wildcard requirements are currently skipped.
TOML updates retain comments, formatting, and non-version fields and use atomic replacement.

Metadata comes from the crates.io sparse index with a phaze User-Agent; yanked releases
are excluded. `PHAZE_CARGO_INDEX` overrides its base URL for mirrors and isolated tests.
`latest` selects the highest non-yanked stable release. `newest` allows prereleases.
`--install` refreshes Cargo.lock with `cargo metadata --format-version 1`, retaining
compatible locked versions rather than broadly running `cargo update`. The lockfile
is refreshed once per changed Cargo workspace or independent project in recursive mode.
Workspace membership is resolved by `cargo locate-project --workspace`, respecting
member globs and exclusions instead of treating every ancestor workspace as the owner.
Cargo metadata's JSON is suppressed during normal human output. Registry access
and normal Cargo resolution can still fail for incompatible requirements or unavailable tools.

Exit codes: **0** success, **1** updates found with `--fail-on-outdated` (even when
written), **2** argument, manifest, registry, or install error. JSON stdout is an
array of updates, with ecosystem, dependency name/current/kind/manifest, next spec, and diff.
Human output uses major/minor/patch coloring on terminals and respects `NO_COLOR`.

## Composer

Composer checks `require` and `require-dev`; `--prod` and `--dev` select these
sections respectively. Platform requirements (PHP, extensions, libraries, and
Composer APIs) are skipped. Recursive discovery also ignores `vendor`.

Supported constraints are single `^`, `~`, `>=`, `>`, `=`, or exact versions with
one to three numeric components and an optional `v` prefix. Updates preserve the
operator and declared precision for `^`, `~`, and `>=`: `^7.4` becomes `^8.2`,
not `^8.2.1`. Bare and `=` exact pins write the full selected version, even when
the original declaration is partial. Exclusive `>` becomes `>=` and also writes
the full version so the selected release is included.
Composer semantics apply: `~1.2` allows releases below 2.0, `~1.2.3` below 1.3,
and `^0.3` below 0.4. Unlike npm's default-mode 0.x exception, Composer's default
mode always respects its range. Constraints already satisfied without changing
the version string are not reported as updates. Compounds, wildcards (including
`*` and `1.2.*`), stability flags (`@dev`, `@stable`), dev branches, and upper
bounds (`<`, `<=`) are left alone. Stable dependencies exclude prereleases except
in `newest`. Latest means the highest stable release on Packagist. Representable
Composer alpha/beta/RC/patch suffixes are normalized to semver prereleases;
unrepresentable versions (including four-part versions) are skipped.

Metadata comes from Packagist v2 at `https://repo.packagist.org`, with 16 concurrent
requests and a 30-second timeout. Set `PHAZE_PACKAGIST_URL` to override this URL.
Private/custom repositories in composer.json `repositories` are not supported yet.
`--install` runs `composer update <changed package names>` after writing, rather
than `composer install`, because the lockfile is stale. In recursive mode it runs
once in each changed manifest's directory, with only that manifest's changed
package names. No Composer command is run when no packages changed. Formatting,
permissions, and manifest symlinks are preserved when writing.

## Go

Go support reads direct `require` directives in `go.mod`, in both single-line and block form.
All Go requirements are production dependencies, so `--dev` selects none. Requirements marked
`// indirect`, modules named on the left of a `replace` directive (for all versions or the
required one), and non-canonical versions are skipped. Recursive discovery ignores `vendor`,
`testdata`, `node_modules`, and hidden or `_`-prefixed directories, and treats each nested
`go.mod` as its own module. `go.work` workspaces are not read.

Go requirements are minimum versions and a major version above v1 is part of the module path
(`/v2`, `gopkg.in/x.v2`), so updates never change a module path or rewrite imports. Default and
`minor` stay within the current major (like `go get -u`), `patch` within the current minor
(like `go get -u=patch`), and `major`/`latest` pick the highest stable version the module path
offers. Stable and pseudo-version requirements exclude prereleases except in `newest` or when
`latest` has only a prerelease; prerelease requirements may move to newer prereleases.
Pseudo-versions move to tagged releases. `+incompatible` requirements only move to other
`+incompatible` versions and vice versa. Versions listed in `exclude` directives and versions
retracted in the newest release's `go.mod` are skipped. Writing changes only the version token.

Metadata comes from the module proxy protocol (`/@v/list` and `/@v/<version>.mod`), with 16
concurrent requests and a 30-second timeout. `PHAZE_GOPROXY` or `GOPROXY` selects proxies,
defaulting to `https://proxy.golang.org`; `,` falls through on 404/410 and `|` on any error.
`direct` and `off` stop the lookup with an error, since phaze does not query version control.
Modules matching `GONOPROXY` (or `GOPRIVATE` when unset) are skipped rather than sent to a proxy.
Settings written with `go env -w` are not read. `--install` runs `go mod tidy` in each changed
module's directory, which refreshes `go.sum` and may also raise the `go` directive, add or
remove indirect requirements, and download a newer toolchain when a dependency requires one.

## Python

Python support reads PEP 621 project and optional dependencies, PEP 735
dependency groups, Poetry dependencies and dev groups, and `requirements*.txt`.
`--prod` includes optional dependencies and requirements files; `--dev` selects
dependency groups and Poetry dev dependencies. Recursive discovery skips hidden
directories, virtual environments, and common dependency/build directories.

Single PEP 440 pins (`==`), lower bounds (`>=`, `>`), compatible releases
(`~=`), and Poetry bare pins, caret, and tilde ranges can be updated. Default
mode stays within the declared range. Other modes can move its leading
constraint but must still satisfy any remaining comma-separated PEP 440
constraints. Upper-bound-only, wildcard, unversioned, alternate-source,
direct-reference, and hashed requirements are left alone. Requirements files
with a non-PyPI effective primary index or `--no-index` are skipped. Pip includes
and dependency line continuations are not expanded. A dependency declared in both PEP 621 and
Poetry's main table must share an update target. Separate PEP 621 declarations
keep independent targets within the unchanged Poetry constraint. Writes replace
only the version specifier, retaining extras, environment markers, comments, and
formatting, including UTF-8 and UTF-16 byte-order marks in requirements files.

Metadata comes from PyPI's project JSON API at `https://pypi.org`. Set
`PHAZE_PYPI_URL` to override the base URL. Releases with no non-yanked files
are skipped. `latest` uses PyPI's reported project version, while `newest`
uses PEP 440 ordering and can select prereleases. Other modes exclude
prereleases for stable dependencies. Checks do not evaluate interpreter or
platform compatibility. `--install` does not run a Python package manager or
refresh Python lockfiles.

## Docker Compose

Reads `docker-compose` and `compose` files with the extensions `.yaml`, `.yml`, `.yaml.j2`,
`.yml.j2`, and `.j2` that have a top-level `services` key, and checks each service's `image`.
Services with `build`, images containing Jinja (`{{ ... }}`) or Compose variables (`${...}`),
and images with a digest but no tag are left alone. Writing changes only the tag and digest,
so templates keep their expressions, blocks, and formatting. Templates must be valid
YAML once their Jinja is set aside. Recursive discovery skips hidden directories,
`node_modules`, `vendor`, and `target`.

Tags are versions with one to three numeric components, an optional `v`, and an optional
variant such as `-alpine`. Updates keep the precision, `v`, and variant: `1.25-alpine` becomes
`1.27-alpine`. Tags have no range operators, so the default mode stays within the current major,
like `minor`; `latest` and `newest` behave like `major`. Other tags, such as `latest` or
`bookworm`, only change with `--pin`.

`--pin` selects the most precise matching tag and adds its digest: `nginx:1.25` becomes
`nginx:1.27.3@sha256:...`, and `nginx:latest` becomes `nginx:latest@sha256:...`. Images that
already have a digest get a new one whenever their tag is updated. Multi-platform images use the
index digest.

Any registry supporting the Docker Registry HTTP API v2 works, with anonymous access only.
Images the registry refuses or cannot find are reported on stderr and skipped.
`PHAZE_DOCKER_REGISTRY` overrides the Docker Hub URL, `https://registry-1.docker.io`.

## GitHub Actions

Checks `uses` in `.github/workflows`, the root `action.yml`, and actions below
`.github/actions`, including reusable workflows; `-r` also finds nested projects and actions.
These count as `--dev` dependencies. Local (`./`) and `docker://` references, commit SHAs without
a version comment, and `uses` inside inline mappings are left alone.

Updates keep the tag's precision: `v4` becomes `v5` and `v4.1.0` becomes `v5.0.1`. The default
mode stays within the current major, like `minor`. `latest` selects the highest stable version.
Branches and other non-version refs only change with `--pin`.

`--pin` writes the commit SHA with the version in a comment, as in
`actions/checkout@<sha> # v4.3.1`; a branch is pinned to its current commit. References already
in that form are updated together with their comment, with or without `--pin`.

Tags are read over Git's HTTP protocol, so no API token is needed. Repositories that are private
or missing are reported on stderr and skipped. `PHAZE_GITHUB_URL` overrides `https://github.com`.

## Architecture

- `phaze-core`: dependency/release/update models, async `Ecosystem` contract, semver selection.
- `phaze-npm`: discovery, registry configuration/HTTP, package.json parsing and writing.
- `phaze-cargo`: TOML manifests, Cargo range semantics, and crates.io sparse metadata.
- `phaze-composer`: Composer constraints, Packagist metadata, composer.json discovery and writing.
- `phaze-go`: go.mod parsing and writing, Go version rules, and module proxy metadata.
- `phaze-python`: Python manifest discovery and writing, PEP 440 constraints, PyPI metadata.
- `phaze-docker`: Compose discovery, Jinja masking, image tag selection, and registry access.
- `phaze-actions`: workflow and action discovery, tag selection, and Git ref advertisements.
- `phaze-yaml`: locating YAML scalars and editing them without reformatting.
- `phaze-cli`: clap arguments, filtering, bounded checks, output, installation.

To add an ecosystem, create a `crates/phaze-<ecosystem>` crate depending on
`phaze-core`, implement `Ecosystem` (including `id`, `install_command`, discovery,
registry resolution, and writing), and add its adapter to the CLI's `ecosystems()` registry.
Override `update` and `pin` for ecosystem-specific constraints, or `check` when references are
tags and digests rather than semver requirements. Keep protocol rules out of core.
Library errors implement `Error`; the CLI adds application context with `anyhow`.
Workspace dependencies and lints are shared. Layout and idioms follow
[rust-anything](https://github.com/erkamyaman/rust-anything) and
[BeautifulRust](https://github.com/morganlinton/BeautifulRust).

## Development

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Tests use isolated mock registries, not public registry services. CI runs these checks
on Linux, macOS, and Windows. Licensed under MIT.
