# Command reference

```text
phaze [OPTIONS] [MODE]
```

Without `--write`, phaze only reports. For what each package manager supports, see
[Ecosystems](ecosystems.md).

## Modes

The mode sets how far a version may move.

| Mode | Selects |
| --- | --- |
| `default` | The newest version the declared range allows |
| `patch` | The newest version with the same major and minor |
| `minor` | The newest version with the same major |
| `major` | The newest stable version |
| `latest` | The version the registry calls latest |
| `newest` | The highest version, including prereleases |

`newest` goes by version number, not publish date.

These rules apply in every mode:

- A version never moves down.
- Stable dependencies skip prereleases. The exceptions are `newest`, and `latest` when the
  registry's latest version is itself a prerelease.
- Dependencies already on a prerelease can move to a newer prerelease or a stable version.
- Operators and precision are kept, so `^1.2` becomes `^2.5`. Prereleases are written in full, and so
  are exact versions in Composer and Python.
- `>` becomes `>=`, so that the selected version is included.
- Upper bounds on their own (`<`, `<=`) are never changed.

Some ecosystems treat the default mode or `latest` differently:

- npm lets `0.x` dependencies move to any newer `0.x` version in the default mode.
- Go, Docker Compose, and GitHub Actions have no ranges, so the default mode behaves like `minor`.
- Docker Compose treats `latest` and `newest` like `major`.

## Options

| Option | Effect |
| --- | --- |
| `-w`, `--write` | Write the updates to your files |
| `--install` | Run the package manager after writing. Requires `--write` |
| `--pin` | Select exact versions instead of ranges, and add digests or commit SHAs |
| `-r`, `--recursive` | Include nested projects |
| `--cwd <DIR>` | Check this directory instead of the current one |
| `--ecosystem <IDS>` | Check only these: `npm`, `cargo`, `composer`, `go`, `python`, `docker`, `actions` |
| `--include <PATTERNS>` | Check only packages whose name matches |
| `--exclude <PATTERNS>` | Skip packages whose name matches. Wins over `--include` |
| `--min-age <DAYS>` | Ignore releases published in the last `DAYS` days. See [`--min-age`](#--min-age) |
| `--cache-ttl <MINUTES>` | Reuse registry responses for this long. The default is 10. See [`--cache-ttl`](#--cache-ttl) |
| `--prod` | Check production and optional dependencies |
| `--dev` | Check development dependencies |
| `--json` | Print the updates as JSON |
| `--fail-on-outdated` | Exit with code 1 when there are updates, including ones just written |
| `-h`, `--help` | Print help |
| `-V`, `--version` | Print the version |

`--ecosystem`, `--include`, and `--exclude` take comma-separated lists.

### Name patterns

A pattern is a glob such as `react*`, or a regular expression between slashes such as
`/^react-native/`. Quote patterns so that your shell doesn't expand them. A comma always starts a
new pattern, so a pattern can't contain one.

### `--prod` and `--dev`

Without either option, phaze checks every dependency. With both, it checks both groups. npm peer
dependencies and Cargo build dependencies belong to neither group, so either option leaves them out.

| Ecosystem | `--prod` | `--dev` |
| --- | --- | --- |
| npm | `dependencies`, `optionalDependencies` | `devDependencies` |
| Cargo | `dependencies` | `dev-dependencies` |
| Composer | `require` | `require-dev` |
| Go | All requirements | None |
| Python | Project and optional dependencies, requirements files | Dependency groups, Poetry dev dependencies |
| Docker Compose | All images | None |
| GitHub Actions | None | All actions |

### `--min-age`

`--min-age 7` skips releases published in the last 7 days and selects the newest older one the mode
allows. This gives broken or malicious releases time to be found. Versions you already use never move
down.

With `latest`, if the version the registry calls latest is too new, phaze selects the highest stable
version below it.

| Ecosystem | Age is counted from |
| --- | --- |
| npm, Cargo, Composer | The publish date in the registry |
| Python | The upload of the release's first file that isn't yanked |
| Go | The date of the tagged commit, which can be older than the tag |
| Docker Compose, GitHub Actions | Not supported |

If phaze finds Docker Compose or GitHub Actions dependencies to check, it stops with exit code 2. Use
`--ecosystem` to choose the others.

Releases without a date are skipped. If a registry gives no dates at all for a package, phaze stops
with exit code 2.

### `--cache-ttl`

phaze keeps what registries return (version lists, Git refs, and image digests) on disk, and reuses
each entry for 10 minutes. `--cache-ttl <MINUTES>` changes how long. `--cache-ttl 0` fetches
everything again and updates the cache.

The mode and the other options still apply on every run, so `phaze` followed by `phaze major -w` uses
the same entries. Failed lookups, and private or missing images and actions, aren't cached.

Within that time phaze can miss a release published a few minutes ago, and `--pin` can write a digest
or commit SHA that has since changed. Use `--cache-ttl 0` when that matters.

The cache is in the first of these that applies:

1. `PHAZE_CACHE_DIR`. Setting it to an empty value turns the cache off
2. `$XDG_CACHE_HOME/phaze`
3. `%LOCALAPPDATA%\phaze\cache`, on Windows
4. `$HOME/.cache/phaze`

Relative paths in the last three are ignored. If none applies, phaze runs without a cache. It deletes
its entries after a day, or later when `--cache-ttl` is longer than that. You can delete the
directory at any time.

### `--pin`

`--pin` writes the exact version the mode selects, even when a dependency is already up to date.

| Ecosystem | Before | After |
| --- | --- | --- |
| npm, Composer | `^1.2.3` | `1.9.0` |
| Cargo | `1.2.3` | `=1.9.0` |
| Python | `>=1.2.3` | `==1.9.0` |
| Docker Compose | `nginx:1.25` | `nginx:1.27.3@sha256:…` |
| GitHub Actions | `actions/checkout@v4` | `actions/checkout@<sha> # v4.3.1` |

npm peer dependencies keep their ranges. Go requirements are already exact.

### `--install`

`--install` runs your package manager, which may run install scripts from your dependencies. For npm
it runs even when nothing changed.

| Ecosystem | Command | Where |
| --- | --- | --- |
| npm | `install` with the detected package manager | Once, in the checked directory |
| Cargo | `cargo metadata` | Each changed workspace or project |
| Composer | `composer update <changed packages>` | Each changed project |
| Go | `go mod tidy` | Each changed module |

It does nothing for Python, Docker Compose, or GitHub Actions.

## Output

phaze prints one table per ecosystem, followed by a total. On a terminal it also shows progress and
colors updates by size. Set `NO_COLOR` to turn color off.

Docker images and GitHub Actions that are private or missing are listed on stderr and skipped. Any
other failed lookup ends the run with exit code 2.

With `--json`, stdout holds only an array of updates. The array is empty when there are none.
Package manager output goes to stderr.

```json
[
  {
    "dependency": {
      "name": "zod",
      "current": "~3.22.0",
      "kind": "prod",
      "manifest": "/home/me/app/package.json"
    },
    "next": "~4.6.7",
    "diff": "major",
    "ecosystem": "npm"
  }
]
```

| Field | Value |
| --- | --- |
| `dependency.name` | Package, image, or action name |
| `dependency.current` | The version as written in the file |
| `dependency.kind` | `prod`, `dev`, `peer`, `optional`, or `build` |
| `dependency.manifest` | Absolute path of the file |
| `next` | The version that replaces `current` |
| `diff` | `major`, `minor`, `patch`, or `none` when only the notation changes |
| `ecosystem` | The ID used by `--ecosystem` |

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Success, whether or not there are updates |
| 1 | There are updates and `--fail-on-outdated` is set |
| 2 | Something failed: an argument, a file, a registry, or the package manager |

`--write` is all or nothing. phaze checks every ecosystem before it writes anything, and if a write
fails it restores the files it had already changed. This doesn't cover `--install`: if the package
manager fails, the updated files stay in place. Stopping phaze while it writes can leave some files
updated.

## Environment variables

| Variable | Purpose | Default |
| --- | --- | --- |
| `npm_config_registry` | npm registry. See [npm registries](ecosystems.md#npm) | `https://registry.npmjs.org` |
| `PHAZE_CARGO_INDEX` | Cargo sparse index | `https://index.crates.io` |
| `PHAZE_PACKAGIST_URL` | Packagist server | `https://repo.packagist.org` |
| `PHAZE_GOPROXY`, `GOPROXY` | Go module proxies. The first one set is used | `https://proxy.golang.org` |
| `GONOPROXY`, `GOPRIVATE` | Go modules to skip. The first one set is used | None |
| `PHAZE_PYPI_URL` | PyPI server | `https://pypi.org` |
| `PHAZE_DOCKER_REGISTRY` | Replacement for Docker Hub | `https://registry-1.docker.io` |
| `PHAZE_GITHUB_URL` | GitHub server | `https://github.com` |
| `PHAZE_CACHE_DIR` | Where to cache registry responses. Empty turns the cache off. See [`--cache-ttl`](#--cache-ttl) | A per-user cache directory |
| `PHAZE_SENTRY_DSN`, `SENTRY_DSN` | Where to report errors. The first one set is used | None |
| `NO_COLOR` | Turns off color when set | Not set |

Each ecosystem makes up to 16 requests at once, and each request times out after 30 seconds.

### Error reporting

When a Sentry DSN is set, phaze sends failed runs and crashes to that server. Reports include the
error message, which can contain local paths and registry URLs. Nothing is sent without a DSN.

`SENTRY_DSN` is a common name. If your shell exports one for the app you're working on, phaze's
errors go to that app's project. Set `PHAZE_SENTRY_DSN` to send them elsewhere.
