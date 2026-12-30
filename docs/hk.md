# Run phaze with hk

[hk](https://hk.jdx.dev) can run phaze as a step that fails when dependencies are out of date. You
need hk and phaze installed, with `phaze` on your `PATH`.

## Add a dependency check

Add a `deps` hook to `hk.pkl`, with one step for each ecosystem you want to check:

```pkl
amends "package://github.com/jdx/hk/releases/download/v2.12.0/hk@2.12.0#/Config.pkl"

local deps = new Mapping<String, Step> {
  ["phaze_npm"] {
    glob = "**/package.json"
    workspace_indicator = "package.json"
    dir = "{{workspace}}"
    check = "phaze --ecosystem npm --min-age 7 --fail-on-outdated"
  }
  ["phaze_cargo"] {
    glob = "**/Cargo.toml"
    workspace_indicator = "Cargo.toml"
    dir = "{{workspace}}"
    check = "phaze minor --ecosystem cargo --min-age 7 --fail-on-outdated"
  }
  ["phaze_python"] {
    glob = List("**/pyproject.toml", "**/requirements*.txt")
    check = "phaze -r --ecosystem python --min-age 7 --fail-on-outdated"
  }
}

hooks {
  ["deps"] {
    steps = deps
  }
}
```

Then check every project in the repository:

```sh
hk run deps --all
```

A step fails and lists the updates when something is outdated. It also fails when phaze can't reach a
registry.

`workspace_indicator` and `dir` run phaze once in each directory that has a manifest. Python has more
than one manifest name, so its step runs once from the repository root with `-r` instead.

## Adapt a step

Each step is an ordinary phaze command, so any [option](reference.md#options) works:

| To | Change |
| --- | --- |
| Fail on major updates too | `phaze major …` |
| Fail only when a patch release is missing | `phaze patch …` |
| Ignore a package | Add `--exclude typescript` |
| Ignore development dependencies | Add `--prod` |
| Wait longer before a new release counts | Raise `--min-age` |

Composer and Go steps look like the npm one, with `composer.json` or `go.mod` as the manifest.

Docker Compose and GitHub Actions don't support `--min-age`. Their steps fail as soon as a new version
is out. For actions, hk's `pinact_update` step follows the minimum age in `.pinact.yaml`.

## Choose when it runs

A new upstream release can make these steps fail when nothing in your repository changed. Keep them
out of the hooks that must pass for every commit or pull request, and run `hk run deps --all` by hand
or on a schedule.

To check manifests as you commit them, also add the steps to `pre-commit`. hk then runs a step only
when a matching file is staged:

```pkl
hooks {
  ["pre-commit"] {
    steps = deps
  }
}
```

Leave out a `fix` command that runs `phaze -w`. It would commit the new versions without refreshing
your lockfile. [Update the project](../README.md#update-a-project) yourself when the check fails.
