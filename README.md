# phaze

phaze finds outdated dependencies in a project and updates their versions for you. One command covers
npm, Cargo, Composer, Go, Python, Docker Compose, and GitHub Actions, so it suits repositories that
mix several of them.

```console
$ phaze
npm · 3 update(s)
Package    │ Current │ Update
───────────┼─────────┼────────
express    │ ^4.17.0 │ ^4.22.3
typescript │ ^5.0.0  │ ^5.9.3
zod        │ ~3.22.0 │ ~3.22.5

docker · 1 update(s)
Package │ Current     │ Update
────────┼─────────────┼────────────
nginx   │ 1.25-alpine │ 1.31-alpine

actions: up to date

4 update(s) available; 5 dependencies checked.
Run again with -w to write updates.
```

Your files stay untouched until you add `-w`. Even then, phaze changes only the version text, so
comments and formatting survive. You don't need Node, PHP, or any other language runtime to check for
updates.

phaze is inspired by [taze](https://github.com/antfu-collective/taze).

## Install

The repository is private, so you need a GitHub account with access to it.

Until the first [release](https://github.com/auron-labs/phaze/releases) is published, build phaze
from source. You need Rust 1.91 or newer and an SSH key on your GitHub account:

```sh
cargo install --locked --git ssh://git@github.com/auron-labs/phaze phaze-cli
```

Releases include binaries for Linux and macOS (x86_64 and arm64) and Windows (x86_64). To install one
with [`bin`](https://github.com/aaronflorey/bin), sign in with `gh auth login` or set
`GITHUB_AUTH_TOKEN`, then run:

```sh
bin install github.com/auron-labs/phaze
```

## Update a project

1. Go to your project and see what's outdated:

   ```sh
   phaze
   ```

2. Write the updates, then review them:

   ```sh
   phaze -w
   git diff
   ```

3. Run your package manager's install command to update the lockfile, and then run your tests.

For npm, Cargo, Composer, and Go, `phaze -w --install` writes the updates and refreshes the lockfile
in one step. This runs your package manager, so you need it installed.

## Choose how far to update

By default, phaze stays within the ranges you declared. Add a mode to go further, or to be more
careful:

| Command | Updates to |
| --- | --- |
| `phaze` | The newest version your declared range allows |
| `phaze patch` | The newest release with the same major and minor version |
| `phaze minor` | The newest release with the same major version |
| `phaze major` | The newest stable release, including breaking changes |
| `phaze latest` | The version the registry calls latest |
| `phaze newest` | The highest version, including prereleases |

Go modules, Docker images, and GitHub Actions don't have ranges, so phaze stays within the current
major version. For npm, `0.x` dependencies can move to any newer `0.x` version, which may include
breaking changes.

## Common tasks

| To | Run |
| --- | --- |
| Include nested projects, such as a monorepo's packages | `phaze -r` |
| Check only some ecosystems | `phaze --ecosystem npm,docker` |
| Check only some packages | `phaze --include 'react*,@types/*'` |
| Skip a package | `phaze --exclude typescript` |
| Ignore releases from the last 7 days | `phaze --min-age 7 --ecosystem npm` |
| Check again without reusing [cached](docs/reference.md#--cache-ttl) results | `phaze --cache-ttl 0` |
| Check only development dependencies | `phaze --dev` |
| Write exact versions, image digests, and commit SHAs | `phaze --pin -w` |
| Fail a CI job when something is outdated | `phaze --fail-on-outdated` |
| Get the results as JSON | `phaze --json` |

You can combine these with each other and with a mode, as in `phaze major -r --dev`.

## What it checks

| Ecosystem | Files |
| --- | --- |
| [npm](docs/ecosystems.md#npm) | `package.json` |
| [Cargo](docs/ecosystems.md#cargo) | `Cargo.toml` |
| [Composer](docs/ecosystems.md#composer) | `composer.json` |
| [Go](docs/ecosystems.md#go) | `go.mod` |
| [Python](docs/ecosystems.md#python) | `pyproject.toml`, `requirements*.txt` |
| [Docker Compose](docs/ecosystems.md#docker-compose) | Compose files, including Jinja templates |
| [GitHub Actions](docs/ecosystems.md#github-actions) | Workflows and `action.yml` files |

## If something looks wrong

### A dependency is missing from the results

It may already be up to date, or use a version format that phaze leaves alone, such as `>=1 <3` in
npm. [Ecosystems](docs/ecosystems.md) lists these formats. If it belongs to a nested project, add
`-r`.

### An exact version never changes

By default, `1.2.3` allows only `1.2.3` in npm, Composer, and Python. Use a mode such as
`phaze minor`.

### The run fails on a private package

phaze can't sign in to registries yet, so skip those packages with `--exclude '@your-scope/*'`. A
failed lookup leaves your files unchanged, even with `-w`.

### An image or action is skipped

It's private, or it doesn't exist. phaze reads both without signing in, and carries on with the
rest.

## Learn more

- [Command reference](docs/reference.md): every option, exit code, and environment variable
- [Ecosystems](docs/ecosystems.md): what phaze updates and leaves alone in each one
- [Run phaze with hk](docs/hk.md): check for outdated dependencies from hk
- [Development](docs/development.md): build, test, and extend phaze

phaze is available under the [MIT License](LICENSE).
