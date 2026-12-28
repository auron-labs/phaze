# Ecosystems

What phaze reads, updates, and leaves alone in each ecosystem:

- [npm](#npm)
- [Cargo](#cargo)
- [Composer](#composer)
- [Go](#go)
- [Python](#python)
- [Docker Compose](#docker-compose)
- [GitHub Actions](#github-actions)

For modes and options, see the [command reference](reference.md).

In every ecosystem, phaze changes only the version text. Comments, key order, and formatting stay as
they were. The results list only dependencies whose text would change.

`-r` also checks nested projects, without following symlinked directories.

## npm

| | |
| --- | --- |
| Files | `package.json` |
| `latest` means | The registry's `latest` tag |
| `-r` skips | `node_modules`, `.git` |

phaze updates a version with an optional `^`, `~`, `>=`, `>`, or `=`. It also updates simple aliases
such as `npm:actual-name@^1.2.3`. Deprecated releases are never selected.

In the default mode, a `0.x` dependency can move to any newer `0.x` version. An exact version stays
put, so choose a mode such as `minor` to move it.

phaze leaves these alone:

- tags and wildcards, such as `latest` or `1.x`
- compound ranges, such as `>=1 <3` or `^1 || ^2`
- upper bounds, such as `<2`
- Git, file, workspace, and other references outside the registry

### npm registry

phaze uses the first valid registry it finds:

1. The `npm_config_registry` environment variable
2. `registry=` in the project's `.npmrc`
3. `registry=` in the `.npmrc` in your home directory
4. `https://registry.npmjs.org`

Values can use quotes and `${VAR}`. An invalid URL is ignored, and phaze tries the next source.
Registries that need a login, and registries set for a single scope, aren't supported yet.

### npm `--install`

phaze picks the package manager from the lockfile in the checked directory: aube, pnpm, Yarn, Bun, or
npm. If there are several lockfiles, that order decides. Without a lockfile, it uses `packageManager`
from `package.json`, and then npm.

With `-r`, it still installs only once, in the checked directory.

## Cargo

| | |
| --- | --- |
| Files | `Cargo.toml` |
| `latest` means | The highest stable release that isn't yanked |
| `-r` skips | `target`, `node_modules`, `vendor`, hidden directories |

phaze reads normal, dev, build, target-specific, and workspace dependencies. Versions can be plain
strings or tables with a `version`. Renamed dependencies are looked up and listed by their `package`
name. Yanked releases are never selected.

The default mode follows Cargo's own rules, including the stricter ones for `0.x`. Versions keep
their precision: `1` becomes `2`, and `0.4` becomes `0.5`.

phaze leaves these alone:

- Git dependencies, and path dependencies without a version
- dependencies inherited with `workspace = true`, which are updated in the workspace's own table
- dependencies from other registries
- compound and wildcard requirements

### Cargo `--install`

phaze runs `cargo metadata` to refresh `Cargo.lock`. Locked versions that are still compatible stay
the same, unlike with `cargo update`. With `-r`, it runs once for each changed workspace or
standalone project.

## Composer

| | |
| --- | --- |
| Files | `composer.json` |
| `latest` means | The highest stable release on Packagist |
| `-r` skips | `vendor`, `node_modules`, `.git` |

phaze updates a version with an optional `^`, `~`, `>=`, `>`, or `=`. The version can have one to
three numbers and a leading `v`.

The default mode follows Composer's rules: `~1.2` stays below 2.0, `~1.2.3` stays below 1.3, and
`^0.3` stays below 0.4. Ranges keep their precision, so `^7.4` becomes `^8.2`. Exact versions and `>`
are written in full.

phaze leaves these alone:

- PHP, extensions, and other platform requirements
- compound constraints and wildcards, such as `1.2.*`
- stability flags, such as `@dev`, and development branches
- upper bounds, such as `<2`
- versions with four numbers

Custom repositories in `composer.json` aren't supported yet.

### Composer `--install`

phaze runs `composer update` with only the packages that changed. With `-r`, it runs in the directory
of each changed `composer.json`.

## Go

| | |
| --- | --- |
| Files | `go.mod` |
| `latest` means | The highest stable version of the same module path |
| `-r` skips | `vendor`, `testdata`, `node_modules`, directories starting with `.` or `_` |

phaze updates direct requirements. The default mode and `minor` stay within the current major version,
like `go get -u`. `patch` stays within the current minor version, like `go get -u=patch`.

In Go, major versions above 1 are part of the module path, as in `example.com/module/v2`. phaze never
changes a module path or your imports, so moving from `v2` to `v3` is up to you.

Pseudo-versions move to tagged releases. `+incompatible` versions only move to other `+incompatible`
versions. Excluded and retracted versions are never selected.

phaze leaves these alone:

- requirements marked `// indirect`
- modules replaced by a `replace` directive
- versions that aren't written in full, such as `v1.2`
- modules matching `GONOPROXY`, or `GOPRIVATE` when that isn't set
- `go.work` files

### Go module proxies

phaze gets versions from the proxies in `PHAZE_GOPROXY` or `GOPROXY`, or from
`https://proxy.golang.org`. It moves on to the next proxy as Go does: after `,` only when a module
isn't found, and after `|` on any error.

phaze doesn't query version control, so a lookup that reaches `direct` or `off` fails. Settings saved
with `go env -w` aren't read, so set these variables in your environment.

### Go `--install`

phaze runs `go mod tidy` in each changed module. That can also raise the `go` directive, change
indirect requirements, or download a newer Go toolchain.

## Python

| | |
| --- | --- |
| Files | `pyproject.toml`, `requirements*.txt` |
| `latest` means | The version PyPI shows for the project |
| `-r` skips | Virtual environments, `node_modules`, `vendor`, `target`, `__pycache__`, hidden directories |

In `pyproject.toml`, phaze reads project dependencies, optional dependencies, dependency groups, and
Poetry dependencies.

It updates `==`, `>=`, `>`, and `~=`, along with Poetry's bare, `^`, and `~` versions. When a
dependency has several constraints, phaze moves the first one and still respects the rest. For
example, `flask>=2,<3` never moves to 3.0, even with `major`.

A dependency listed for both the project and Poetry is updated to the same version in both places.
Yanked releases are never selected.

phaze leaves these alone:

- requirements without a version, with a wildcard, or with only an upper bound
- URL and path requirements, and dependencies from another source
- requirements with hashes
- requirements files that use `--no-index` or a main index other than PyPI
- files included with `-r`, unless their own name matches `requirements*.txt`
- requirements continued over several lines

phaze doesn't check whether a release supports your Python version or platform. `--install` does
nothing for Python, so refresh your lockfile yourself.

## Docker Compose

| | |
| --- | --- |
| Files | `docker-compose` and `compose` files ending in `.yaml`, `.yml`, `.yaml.j2`, `.yml.j2`, or `.j2` |
| `latest` means | The same as `major` |
| `-r` skips | `node_modules`, `vendor`, `target`, hidden directories |

phaze updates the `image` of each service. A tag needs one to three numbers, and can have a leading
`v` and a variant such as `-alpine`. All of these are kept, so `1.25-alpine` becomes `1.27-alpine`.

An image that already has a digest gets a new one when its tag is updated. Other tags, such as
`latest` or `bookworm`, change only with `--pin`, which adds a digest. For a multi-platform image,
that is the digest of the image index, so it covers every platform.

phaze leaves these alone:

- services with `build`
- images that contain Jinja (`{{ … }}`) or Compose variables (`${…}`)
- images with a digest but no tag

Jinja templates keep their expressions and blocks. The rest of the template must be valid YAML.

### Docker registries

Any registry with the Docker Registry HTTP API v2 works, without a login. Images that are private or
missing are listed on stderr and skipped.

## GitHub Actions

| | |
| --- | --- |
| Files | Workflows in `.github/workflows`, the root `action.yml`, and actions in `.github/actions` |
| `latest` means | The highest stable version |
| `-r` skips | `node_modules`, `vendor`, `target`, hidden directories except `.github` |

phaze updates `uses` references, including reusable workflows. Tags keep their precision: `v4` becomes
`v5`, and `v4.1.0` becomes `v5.0.1`. The default mode stays within the current major version, so
`v4` only moves to `v5` with `major`.

`--pin` replaces a tag with its commit SHA and puts the version in a comment, as in
`actions/checkout@<sha> # v4.3.1`. After that, phaze updates the SHA and the comment together, with
or without `--pin`. A branch is pinned to its current commit.

phaze leaves these alone:

- local actions (`./`) and `docker://` references
- commit SHAs without a version comment
- branches and other tags that aren't versions, unless you use `--pin`
- `uses` inside inline mappings

You don't need a GitHub token. Actions in private or missing repositories are listed on stderr and
skipped.
