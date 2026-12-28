# Workspaces

A workspace is one repository with several packages. craft installs all of them together, links them to each other, and keeps one `craft.lock` for the whole repository.

## Set up a workspace

List the folders that hold packages in the `workspaces` field of the root `package.json`:

```json
{
  "name": "acme",
  "private": true,
  "workspaces": ["apps/*", "packages/*"]
}
```

```text
acme/
├── package.json
├── craft.lock
├── apps/
│   └── web/package.json
└── packages/
    ├── ui/package.json
    └── utils/package.json
```

Every matching folder with a `package.json` is a package of the workspace, called a **member** below. A pattern starting with `!` leaves folders out: `"!packages/legacy"`. Yarn's form, `"workspaces": { "packages": [...] }`, works too. craft doesn't read `pnpm-workspace.yaml`.

Run `craft install` from any folder in the workspace. It always installs every member:

```text
$ craft install
apps/web
+ @acme/ui (workspace: packages/ui)
+ react 19.3.1
packages/ui
+ @acme/utils (workspace: packages/utils)
+ react 19.3.1 (dev)
1 package installed in 0.2s
```

Commit the root `craft.lock`. A `craft.lock` in a member's folder is an error, since only the root's is used. Delete it:

```text
error: packages/ui/craft.lock is inside the workspace at /work/acme; remove it
```

### What gets installed

Each member has its own `node_modules` with links to the dependencies in its own `package.json`. The packages themselves are in one place, `node_modules/.craft` at the root:

```text
acme/
├── node_modules/.craft/react@19.3.1/
├── apps/web/node_modules/
│   ├── @acme/ui -> ../../../../packages/ui
│   └── react -> ../../../node_modules/.craft/react@19.3.1/node_modules/react
└── packages/ui/node_modules/
    ├── @acme/utils -> ../../../utils
    └── react -> ../../../node_modules/.craft/react@19.3.1/node_modules/react
```

A member is linked, not copied, so your edits show up in the others at once.

## Depend on another member

Use `workspace:` in place of a version range:

```json
{
  "name": "web",
  "dependencies": {
    "@acme/ui": "workspace:^"
  }
}
```

| Specifier | Links the member when |
| --- | --- |
| `workspace:*`, `workspace:^`, `workspace:~` | always, even when it has no `version` |
| `workspace:^1.2.0` | its version satisfies the range; otherwise the install fails |
| `workspace:../ui` | it is in that folder |
| `workspace:@acme/ui@*` | always; use this to link it under another name: `"design": "workspace:@acme/ui@*"` |
| `^1.0.0` | its version satisfies the range; otherwise craft asks the registry |

A `workspace:` dependency never comes from the registry:

```text
error: could not install apps/web
  caused by: @acme/ui@workspace:^2.0.0 doesn't match packages/ui (1.0.0)
```

A dist-tag, such as `latest`, always means the registry. So do the dependencies of packages that come from the registry.

`file:` and `link:` [keep their usual meaning](./dependency-sources#local-packages), even when they point at a member. `file:` makes a copy, and that copy is taken before the member's own scripts run. If a script builds the member, the copy holds the files from before the build. A copy also can't use `workspace:` for its own dependencies, which only works in the packages of the workspace, so a `file:` package that does fails to install. Use `workspace:` instead of `file:`.

If members depend on each other in a circle, craft installs them and warns:

```text
warning: workspace packages depend on each other in a cycle: packages/ui → packages/utils → packages/ui
```

## Add dependencies

`craft add` changes the `package.json` of the package you are in:

```sh
cd packages/ui
craft add ms             # to packages/ui
craft add @acme/utils    # a member: saved as "workspace:^"
craft add -w -D prettier # to the root package.json
```

`-w` (`--workspace-root`) targets the root from anywhere in the workspace. At the root, `craft add` works without `-w` but warns, because a dependency added there is often meant for one member:

```text
warning: adding to the workspace root; run this in a package's directory to add it there, or pass -w to add to the root without this warning
```

To get the published copy of a member, name a tag: `craft add @acme/ui@latest`. If the range craft would save also fits the member in your repository, craft saves it as `npm:@acme/ui@^1.2.0`. A plain range would link the member on the next install.

A package can't be added to itself.

Run one `craft add` at a time. Two at once in different members both change their `package.json`, but only one of the changes ends up in `craft.lock`, so the next frozen install fails. `craft install` repairs it.

## Update dependencies

`craft update` updates the package you are in, and `craft update -w` updates the root. The direct dependencies of other members stay at their locked versions, so two members can end up with different versions of one package. Links to members are left alone.

Members on the same version of a package share its dependencies, so an update in one member can move those for the others too.

When a [tarball URL](./dependency-sources#tarball-urls) has a new file, the error names the member to update it in:

```text
error: could not install packages/ui
  caused by: failed to install foo@https://example.com/foo.tgz
  caused by: tarball integrity mismatch: expected sha512-…, got sha512-…
  hint: the file has changed since craft.lock was written; if you expected that, run `craft update foo` in packages/ui
```

## Remove dependencies

`craft remove` changes the package you are in, or the root with `-w`. Packages that other members still use stay installed.

If a package that stays needs the one you removed as a peer, craft tells you:

```text
$ craft remove react
apps/web
- react 19.3.1
warning: react-dom needs peer react, which you removed; run `craft install` to update craft.lock
```

Run `craft install` before you commit. Without it, `craft ci` can install from that lockfile without the peer.

## List and inspect

`craft list`, `craft why` and `craft outdated` answer for the package you are in. Another member is shown by its folder, without its dependencies:

```text
$ craft list
dependencies:
@acme/ui (workspace: packages/ui)
react 19.3.1
```

## One `.npmrc`

A workspace has one lockfile, so it uses one set of registries: your own `~/.npmrc` and the `.npmrc` at the root. craft ignores a member's `.npmrc` when it installs, and warns:

```text
warning: ignoring packages/ui/.npmrc: a workspace uses the .npmrc at its root
```

## Trust at the root

Only `trustedDependencies` in the root `package.json` counts. [`craft trust`](/reference/trust) writes there from any folder. A member with its own list gets a warning:

```text
warning: ignoring trustedDependencies in packages/ui/package.json: a workspace uses those in the package.json at its root
```

## Scripts

`craft install` and `craft ci` run the `preinstall`, `install`, `postinstall` and `prepare` scripts of every member:

1. Scripts of trusted dependencies run first.
2. Members run next, each one after the members it depends on. Unrelated members run at the same time. Their output is shown when a script fails, or with `--debug`.
3. The root runs last, with its output visible.

So a library can build itself in `prepare`, and the apps that use it find it built. When a script fails, the install fails:

```text
error: prepare script of packages/ui failed with exit code 7:
```

`craft add`, `craft update` and `craft remove` don't run these scripts.

`craft run build` runs the script of the package you are in only.

A few things to know:

- **Declare what you need.** The order comes from direct dependencies between members. An order that exists only through the root (`web` depends on the root, and the root on `ui`) doesn't count.
- **Don't run `craft add` in an install script.** The install that is running writes `craft.lock` when it finishes, without the added package. The next frozen install then fails.
- **Don't run `craft install` in `prepare`** without a condition. That install runs `prepare` again, and it never ends.

### Bins that are built

A member's bin is linked even before its file exists. If the member builds it in `prepare`, craft makes it executable. If you build it later with `craft run build`, and the build doesn't set the executable bit, running it fails with `<bin> isn't executable`. Run `craft ci`, or have the build run `chmod +x`.

After you change a member's `bin`, `craft install` updates the links in the packages that depend on it. It doesn't notice a file you add to a `directories.bin` folder; run `craft ci` for that.

## Production and peers

`craft install --production` leaves out the `devDependencies` of every package. There is one exception: a member keeps a dev dependency that it also lists in its `peerDependencies`.

A member's `peerDependencies` aren't installed for it. List the package in `devDependencies` too, so the member can load it from its own folder:

```json
{
  "name": "@acme/ui",
  "peerDependencies": { "react": "^19.0.0" },
  "devDependencies": { "react": "^19.2.0" }
}
```

A linked member uses its own copy of the peer, not the app's. Keep both on the same version, or the app loads two Reacts.

Packages from the registry get their peers from the member that installs them. Two members can use different versions of React side by side.

## Continuous integration

`craft ci` and `craft install --frozen-lockfile` cover the whole workspace, from any folder. They fail when any member doesn't match `craft.lock`, or when a member was added or removed:

```text
error: craft.lock is out of date with package.json: packages/new is not in craft.lock, packages/utils: ms (not in craft.lock); run `craft install` to update it
```

`craft ci` checks this first. Then it deletes the `node_modules` of the root and of every member, and installs. See [Continuous integration](./ci).

## Folders craft skips

**A workspace inside the workspace.** A matching folder with its own `workspaces` field is a separate project. Install it on its own:

```text
warning: packages/nest is its own workspace; it and everything below it is skipped
```

**A member that is a symlink.** The workspace installs it like any other. But if you `cd` into the symlink and run craft there, craft sees the real folder, treats it as a separate project, and writes a `craft.lock` in it. Run craft from the root instead, and delete that file.

## Not yet

- Choosing packages with a filter, such as `--filter web`.
- Running a script in every package (`--all`), in dependency order and with caching.
- Reading `pnpm-workspace.yaml`.
- Turning off links for plain version ranges.
