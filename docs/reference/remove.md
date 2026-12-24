# craft remove

Remove packages from `package.json` and `node_modules`.

```text
craft remove [OPTIONS] <PACKAGES>...
```

Aliases: `craft rm`, `craft uninstall`, `craft un`.

## Options

| Option | Does |
| --- | --- |
| `-w`, `--workspace-root` | Remove from the workspace root's `package.json` instead of the current package's |

Plus the [global options](./cli#global-options).

## Behaviour

- Removes each package from `dependencies`, `devDependencies`, `optionalDependencies` and `peerDependencies`, and drops a section left empty.
- Removes the package's link and its bins from `node_modules`, then every package nothing else needs any more. Shared dependencies stay.
- Edits `craft.lock` directly, without contacting the registry.
- A package that isn't a dependency produces a warning, and nothing changes:
  ```text
  warning: lodash is not a dependency of this project
  ```

- In a [workspace](/guide/workspaces#remove-dependencies), packages that other members use stay installed.
- When a package that stays needs a removed one as a peer, craft warns. Run `craft install` before you commit:
  ```text
  warning: react-dom needs peer react, which you removed; run `craft install` to update craft.lock
  ```

## Example

```text
$ craft remove express
- express 5.3.0
```
