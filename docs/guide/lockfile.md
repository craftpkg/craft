# Lockfile

craft writes `craft.lock` next to `package.json`, or at the root of a [workspace](./workspaces), after every install, `add`, `update` and `remove`. Commit it: with a lockfile, every machine installs the same versions from the same sources, without asking the registry which versions exist.

## Format

`craft.lock` is JSON with sorted keys and a trailing newline, so diffs are small and the file is identical on every platform.

```json
{
  "lockfileVersion": 1,
  "importers": {
    ".": {
      "dependencies": {
        "express": { "specifier": "^5.3.0", "version": "express@5.3.0" }
      },
      "devDependencies": {
        "typescript": { "specifier": "^7.0.2", "version": "typescript@7.0.2" }
      }
    }
  },
  "packages": {
    "express@5.3.0": {
      "name": "express",
      "version": "5.3.0",
      "resolution": {
        "type": "registry",
        "tarball": "https://registry.npmjs.org/express/-/express-5.3.0.tgz",
        "integrity": "sha512-…"
      },
      "dependencies": {
        "body-parser": "body-parser@2.4.0",
        "debug": "debug@4.4.3"
      }
    }
  }
}
```

- **`importers["."]`** lists the project's own `dependencies`, `devDependencies` and `optionalDependencies`, each with the specifier from `package.json` and the package it resolved to.
- **`packages`** has one entry per package instance, keyed like the virtual store: `name@version`, with the resolved peers appended for packages that have them (`react-redux@9.2.0_react@19.1.0`).
- Each package lists its `dependencies`, `peerDependencies` and `optionalDependencies` as package keys, and its `os`, `cpu` and `libc` constraints when it has any.

In a workspace, `lockfileVersion` is `2` and `importers` has one entry per package, named after its folder. A link to another member has no entry in `packages`:

```json
{
  "lockfileVersion": 2,
  "importers": {
    ".": {},
    "apps/web": {
      "dependencies": {
        "@acme/ui": { "specifier": "workspace:^", "version": "workspace:packages/ui" },
        "react": { "specifier": "^19.2.0", "version": "react@19.3.1" }
      }
    },
    "packages/ui": {}
  }
}
```

### Resolutions

| `type` | Fields | Used for |
| --- | --- | --- |
| `registry` | `tarball`, `integrity` | packages from a registry |
| `tarball` | `url`, `integrity` | `https://…/pkg.tgz` dependencies |
| `localTarball` | `path`, `integrity` | `file:` paths to `.tgz` files |
| `directory` | `path` | `file:` paths to directories |
| `link` | `path` | `link:` dependencies |
| `git` | `url`, `commit` | git dependencies, pinned to the commit |

Local paths are relative to the folder of `craft.lock` and always use `/`.

Packages for other platforms, such as the Linux build of a native module when you're on a Mac, are locked too, so one lockfile installs everywhere. See [Platform packages](./platforms).

## How installs use it

- **Locked versions win.** A direct dependency whose specifier hasn't changed keeps exactly its locked version, even when newer matching versions exist. Git dependencies stay on their locked commit.
- **Deeper dependencies** stay on exactly the version recorded for the package that needs them. So `craft add` can leave two versions side by side: after `craft add ms`, a package that was locked to an older `ms` keeps the older one. `craft update` brings them together when the ranges allow it.
- **Peers that nobody provides** stay on their recorded version too. In a [production install](./ci#install) that includes the peers only your `devDependencies` provide.
- **Tarballs must match their hash.** When the file behind a tarball URL has changed since it was locked, the install stops. See [Tarball URLs](./dependency-sources#tarball-urls).
- **Changed specifiers re-resolve.** Edit a range in `package.json` and only that dependency resolves afresh; its own dependencies still prefer what's locked.
- **`craft add` resolves the packages you name afresh**, so `craft add react` gets the latest even if an older `react` is locked.
- **`craft update`** re-resolves within the specifiers, ignoring the locked versions of what it updates, and accepts changed tarballs. See [`craft update`](/reference/update).
- **`craft remove`** edits the lockfile directly, dropping the dependency and every package only it needed, without contacting the registry.

## Frozen installs

```sh
craft install --frozen-lockfile
```

A frozen install uses only the lockfile. It fails before any download when:

- `craft.lock` is missing:
  ```text
  error: craft.lock is missing; run `craft install` to create it
  ```
- it disagrees with `package.json`, listing every difference:
  ```text
  error: craft.lock is out of date with package.json: debug (^4.4.0 in package.json, ^4.0.0 in craft.lock), ms (not in craft.lock); run `craft install` to update it
  ```

It also fails when it reaches a package that `craft.lock` refers to but doesn't contain, which can happen when a merge conflict was resolved by hand:

```text
error: failed to install ms@^2.1.3 (required by debug@4.4.3)
  caused by: ms@^2.1.3 is not in craft.lock; run `craft install` to update it
```

And it fails when a tarball, from a URL or a `file:` path, [doesn't match its hash](./troubleshooting#tarball-integrity-mismatch).

A frozen install never rewrites the lockfile. Installs are frozen by default when the `CI` environment variable is set (to anything but `0` or `false`). [`craft ci`](/reference/ci) makes the same check, then removes `node_modules` and installs.

In a workspace, each difference starts with the member's folder, and a member that was added or removed is a difference too:

```text
error: craft.lock is out of date with package.json: packages/new is not in craft.lock, packages/utils: ms (not in craft.lock); run `craft install` to update it
```

After a `craft remove`, `craft.lock` can hold several versions of a peer that nobody provides any more. A frozen install then picks one and warns. Run `craft install` and commit the result:

```text
warning: craft.lock has several versions of peer core for plugin@1.0.0: 1.0.0, 1.1.0; installing 1.1.0 for all, run `craft install` to update it
```

A [production install](./ci#install) can print this warning for a correct `craft.lock` too, and then says what to do instead.

## Versions

`lockfileVersion` is `1` for a single project and `2` for a workspace. When a project becomes a workspace, `craft install` upgrades its lockfile; a frozen install fails until then.

A lockfile written by a newer craft is rejected instead of misread:

```text
caused by: craft.lock has lockfileVersion 3, but this craft reads up to 2; upgrade craft
```

craft can't import `package-lock.json`, `yarn.lock` or `pnpm-lock.yaml` yet. The first `craft install` in a project resolves from `package.json` and writes `craft.lock`.
