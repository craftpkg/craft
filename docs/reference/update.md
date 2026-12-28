# craft update

Update dependencies within their specifiers, or to their latest versions with `--latest`.

```text
craft update [OPTIONS] [PACKAGES]...
```

Aliases: `craft up`, `craft upgrade`.

## Arguments and options

| | Does |
| --- | --- |
| `[PACKAGES]...` | The dependencies to update; all of them when none are given |
| `-L`, `--latest` | Move to the latest versions and rewrite the specifiers in `package.json` |
| `-w`, `--workspace-root` | Update the workspace root's dependencies instead of the current package's |

Plus the [global options](./cli#global-options).

## Within the specifiers

Without `--latest`, `package.json` doesn't change. craft moves dependencies to the newest versions their ranges allow, ignoring their locked versions:

- **`craft update`** moves all your dependencies, and their own dependencies too.
- **`craft update express`** moves `express`. Its own dependencies stay on their locked versions unless `express` itself moves. Then each gets the highest version in `craft.lock` that fits, or the newest one when none does. If `craft.lock` already has the new version of `express`, you get the dependencies recorded for it. Your other dependencies keep what's locked.

```text
$ craft update
~ express 4.21.2 → 4.22.3
~ typescript 5.6.3 → 5.9.3
69 packages installed in 0.9s
```

In a [workspace](/guide/workspaces#update-dependencies), only the package you are in is updated. Dependencies on other members are skipped:

```text
@acme/ui is a workspace package (packages/ui), so there is nothing to update
```

## Tarball URLs

An update downloads the [tarball URLs](/guide/dependency-sources#tarball-urls) it updates again. When a file has changed, craft accepts it, records its new hash in `craft.lock` and tells you:

```text
$ craft update foo
new contents: foo (https://example.com/foo.tgz)
1 package installed in 0.2s
```

- **`craft update <name>`** accepts a new file only for what you name. If craft comes across another changed tarball, the update fails.
- **`craft update`** accepts changed files everywhere, also for dependencies of dependencies. In a workspace that includes the other members' tarballs, but those keep the locked file as long as your machine still has a copy of it.

With `--offline`, craft uses the file it downloaded earlier.

## To the latest versions

With `--latest`, each dependency moves to the version its `latest` dist-tag points to, and its specifier is rewritten in the same style:

| Before | After |
| --- | --- |
| `"ms": "2.0.0"` | `"ms": "2.1.3"` |
| `"react": "~18.3.0"` | `"react": "~19.2.0"` |
| `"express": "^4.21.2"` | `"express": "^5.3.0"` |
| `"react-18": "npm:react@^18.0.0"` | `"react-18": "npm:react@^19.2.0"` |

```text
$ craft update --latest ms
~ ms 2.0.0 → 2.1.3
69 packages installed in 0.0s
```

Exact versions stay exact and `~` ranges stay `~`; any other range becomes a caret range. `--latest` only rewrites registry dependencies. Git dependencies are re-resolved by any update, so one on a branch or a `semver:` range moves to its newest commit or tag, while one pinned to a tag or commit stays put.

Naming a package that isn't a dependency is an error:

```text
error: lodash is not a dependency of this project
```

See [`craft outdated`](./outdated) to see what an update would change first.
