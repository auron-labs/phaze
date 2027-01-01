# Development

## Set up

You need [mise](https://mise.jdx.dev), which installs the other tools at the versions this project
uses. From the repository root:

```sh
mise run setup   # fetch dependencies and install the Git hooks
mise run test    # confirm that everything works
```

## Tasks

| Command | What it does |
| --- | --- |
| `mise run run -- --help` | Run phaze from source with the arguments after `--` |
| `mise run test` | Run the tests |
| `mise run check` | Check formatting, lints, dependencies, workflows, and secrets |
| `mise run fix` | Fix what can be fixed automatically |
| `mise run build` | Build the release binary |
| `mise run install` | Install phaze from your checkout |

The tests use mock registries, so they don't contact the real ones. CI runs the checks on Linux. It
runs Clippy and the tests on Linux, macOS, and Windows.

## Commits and releases

Commit messages follow [Conventional Commits](https://www.conventionalcommits.org), and a Git hook
checks them. On each push to `main`, release-please updates a release pull request with the next
version and changelog. Merging that pull request builds and publishes the release.

## Architecture

Each ecosystem has its own crate, and `phaze-cli` runs them.

| Crate | Responsibility |
| --- | --- |
| `phaze-core` | Shared types, version selection, and the `Ecosystem` trait |
| `phaze-cli` | Arguments, filters, output, and running installs |
| `phaze-npm` | `package.json`, npm registries |
| `phaze-cargo` | `Cargo.toml`, Cargo's version rules, crates.io |
| `phaze-composer` | `composer.json`, Composer constraints, Packagist |
| `phaze-go` | `go.mod`, Go's version rules, module proxies |
| `phaze-python` | `pyproject.toml` and requirements files, PEP 440, PyPI |
| `phaze-docker` | Compose files and templates, image tags, Docker registries |
| `phaze-actions` | Workflows and actions, Git tags |
| `phaze-yaml` | Editing YAML values without reformatting the file |

Library crates return typed errors. The CLI adds context with `anyhow`. Dependency versions and lints
are shared through the workspace.

The layout follows [rust-anything](https://github.com/erkamyaman/rust-anything) and
[BeautifulRust](https://github.com/morganlinton/BeautifulRust).

### Add an ecosystem

1. Create `crates/phaze-<ecosystem>`, depending on `phaze-core`.
2. Implement the `Ecosystem` trait: `id`, `detect`, `resolve`, `apply`, and `install_command`.
3. Override `update` and `pin` if the ecosystem has its own version rules. If it uses tags and digests
   rather than version requirements, override `check` instead of `resolve`, `update`, and `pin`.
4. If the registry gives publish dates, override `require_published_before` to support `--min-age`.
5. Override `use_cache`, and wrap registry requests in `phaze_core::cached`. Key each entry on the
   ecosystem ID and full URL, and never cache tokens or error responses.
6. Add it to `ecosystems()` in `crates/phaze-cli/src/main.rs`.
7. Document it in [Ecosystems](ecosystems.md) and the [command reference](reference.md).

Keep registry and protocol rules out of `phaze-core`.
