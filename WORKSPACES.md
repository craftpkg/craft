# Craft — Workspaces

The plan for monorepo support in craft: installing many packages from one lockfile, and running their tasks in
dependency order with caching and `--affected`. These are things other tools split between a package manager (pnpm,
Yarn, Bun) and a task runner (Nx, Turborepo, moon). Craft does both out of the box, with no plugins and no daemon,
and without a second config file to keep in sync.

Work through the phases top to bottom; each one unblocks the next. Tick a task's box when it is merged, and add a
`> Done:` note under its heading the way [REMAINING.md](./REMAINING.md) does. This plan replaces the "Workspaces" line
of REMAINING.md's Phase 7.

Legend: **P0** needed for a monorepo to install at all · **P1** what makes it worth switching · **P2** polish, scale

---

## Why built in

Today a JavaScript monorepo needs two tools that each build their own picture of the repository:

- **The package manager** (pnpm, Yarn, Bun, npm) discovers the packages, links `workspace:` dependencies and writes
  the lockfile. Its `-r` / `--filter` runs scripts in dependency order, but historically without caching. pnpm 12
  now adds `tasks` and a cache to `pnpm-workspace.yaml`, so the market is moving towards this design.
- **The task runner** (Nx, Turborepo) builds a project graph, hashes inputs, caches outputs and computes "affected".
  To do that it re-parses the package manager's lockfile, guesses which packages a lockfile change touches, and
  brings its own config, plugins, migrations and often a daemon.

Craft already owns the parts that the task runner has to approximate:

| Craft already has | What it buys a task runner |
|---|---|
| The lockfile it wrote itself (`crates/lockfile`) | An exact, per-package hash of resolved dependencies. A lockfile change only invalidates the packages whose dependency closure changed, with no "lockfile changed, everything is affected" fallback. |
| A strict, isolated `node_modules` (`node_modules/.craft`) | A package can only `import` what its `package.json` declares, so the package graph *is* the import graph. No source parsing or plugins are needed to find edges. |
| A content-addressed store with whole-tree `clonefile` / reflink import (`fsutil::import_dir`) | Restoring cached task outputs costs the same as an install from a warm store: copy-on-write clones, not tar extraction. |
| A Rust binary with tokio, semaphores and a reporter | Scheduling tasks needs no Node process, no daemon and no plugin host. |
| The `workspace:` spec already classified (`DependencySpec::Workspace`) | Only resolving and linking it is missing. |

The goal is to be **zero-config by default and declarative when needed**:

- With only a `workspaces` field, a monorepo installs, `craft run build --all` builds in dependency order, and
  `--filter` / `--affected` work.
- Caching turns on per task once you declare what the task produces.

## Design at a glance

```mermaid
flowchart TB
  cli(["craft run build --affected"])
  subgraph discover ["Discover · once per command"]
    direction LR
    root["Find workspace root<br/>walk up to package.json with workspaces"] --> globs["Expand globs<br/>read every package.json"] --> graph["Project graph<br/>edges = local dependencies"]
  end
  subgraph plan ["Plan"]
    direction LR
    select["Select projects<br/>--filter · --affected · cwd"] --> tasks["Task graph<br/>dependsOn: ^build, build"]
  end
  subgraph run ["Run · concurrently, in order"]
    direction LR
    hash["Hash inputs<br/>files · deps closure · env · script"] --> hit{{"cached?"}}
    hit -- yes --> restore["Clone outputs<br/>replay logs"]
    hit -- no --> exec["Run script<br/>save outputs"]
  end
  cli --> discover --> plan --> run
```

**Install layout.** One lockfile and one virtual store sit at the root, and each package has its own `node_modules`
with only its direct dependencies:

```
repo/
├── package.json            { "workspaces": ["apps/*", "packages/*"], "craft": { "tasks": { … } } }
├── craft.lock              importers: ".", "apps/web", "packages/ui"
├── node_modules/
│   ├── .craft/             the one virtual store, shared by every package
│   ├── .bin/               bins of the root's own dependencies
│   └── typescript → .craft/typescript@5.9.3/node_modules/typescript
├── apps/web/
│   ├── package.json        { "dependencies": { "@acme/ui": "workspace:^", "react": "^19.2.0" } }
│   └── node_modules/
│       ├── @acme/ui → ../../../packages/ui        a workspace link, edits show up live
│       └── react → ../../../node_modules/.craft/react@19.3.1/node_modules/react
└── packages/ui/
    ├── package.json
    └── node_modules/…
```

---

## Decisions

These are made here so the tasks below can be precise. Each lists what was rejected and why.

### D1 · Discovery uses the `workspaces` field of the root `package.json`

The array form (`"workspaces": ["apps/*", "packages/*"]`) and Yarn's object form (`{ "packages": [...] }`) are both
supported, and negated globs (`"!packages/legacy"`) are allowed. This is what npm, Yarn and Bun already read, so most
monorepos need no change.

- **Rejected: a `craft-workspace.yaml` / `craft.json`.** A second file to keep in sync is the Nx/pnpm pain point
  this design avoids.
- **Migration:** `pnpm-workspace.yaml`'s `packages:` list is read when no `workspaces` field exists (W7.1).

### D2 · Task config lives under a `"craft"` key in `package.json`

The root `package.json` holds the defaults, and a package's own `package.json` can override per task. There is no
`nx.json`, `turbo.json` or `project.json`.

```jsonc
// root package.json
{
  "workspaces": ["apps/*", "packages/*"],
  "craft": {
    "tasks": {
      "build":     { "dependsOn": ["^build"], "outputs": ["dist/**"] },
      "test":      { "dependsOn": ["build"], "outputs": [] },
      "lint":      { "outputs": [] },
      "typecheck": { "dependsOn": ["^build"], "outputs": [] },
      "dev":       { "persistent": true }
    }
  }
}
```

- A task is a `package.json` script. Config only adds ordering, inputs, outputs and env to a script that already
  exists; craft never invents commands. That keeps `npm run build` and `craft run build` meaning the same thing.
- A package's override replaces whole fields. `"..."` inside a list means "the inherited value" (Nx's spelling), so
  `"inputs": ["...", "!**/*.stories.tsx"]` extends rather than replaces.
- `craft tasks --explain build -p web` prints the effective config and where each field came from. This answers the
  "what config is actually in effect" problem Nx needs `nx show project` for.

### D3 · Only explicit `dependsOn` adds ordering, and `--all` / `--filter` runs are topological

A single-package `craft run build` with no config behaves exactly as today. When several packages are selected,
a task waits for the same task in its selected workspace dependencies, unless it is `persistent`. This matches
`pnpm -r run`, which users already expect. Explicit `dependsOn` adds edges on top.

- **Rejected: implicit `^task` for every task.** It would make `craft run dev -p web` start `dev` in every library.

### D4 · A task is cached only once it declares `outputs`

- `"outputs": []` caches a task with no files, such as lint or test, by replaying its logs.
- No `outputs` key means the task always runs.

This follows pnpm 12 and avoids silent wrong cache hits for tasks nobody has described. `"cache": false` turns caching
off explicitly.

### D5 · Default inputs are what craft can know precisely

With no `inputs`, a task's hash covers:

1. Every file under the package's directory that git tracks, plus untracked files that are not ignored, excluding
   nested workspace packages and `node_modules`. When there is no git repository, it uses every file not matched by
   `.gitignore`-style rules.
2. **The package's resolved dependency closure from `craft.lock`**: every package key reachable from its importer,
   integrity included. Changing a dependency's version only invalidates the packages that actually depend on it.
3. The hashes of the tasks it `dependsOn`: their inputs and their outputs.
4. The script text and the arguments passed after `--`.
5. The Node version (`node --version`, run once per command), OS and architecture.
6. `.env`, `.env.local`, `.env.<mode>` and `.env.<mode>.local` files in the package and at the root. Turborepo users
   must list these by hand and often forget.
7. The values of env vars named in `env`, plus any variable with a well-known public prefix: `VITE_`, `NEXT_PUBLIC_`,
   `PUBLIC_`, `NUXT_PUBLIC_`, `EXPO_PUBLIC_`, `REACT_APP_`. Frameworks inline these into bundles.

Root files that every package's build reads (`tsconfig.base.json`, `.browserslistrc`, …) go in
`"craft": { "globalInputs": [...] }`.

### D6 · Env vars are passed through, and only declared ones are hashed

Tasks see the whole environment, like `craft run` today.

- **Rejected: Turborepo's strict mode, which hides undeclared variables.** It breaks tools that read `HOME`, `PATH`,
  `CI`, proxies and so on, and that breakage is its most-reported footgun.
- **Mitigation:** `craft run --explain-hash` lists every env var and file that went into a hash, so a missing
  declaration is easy to find.

### D7 · The project graph comes from `package.json` alone

An edge exists when a package's `dependencies`, `devDependencies`, `optionalDependencies` or `peerDependencies` name
another workspace package that resolves locally. Because craft's layout is strict, an undeclared import fails at
runtime, so these edges are complete.

The one exception is root-level dependencies, which Node finds by walking up. A phantom-dependency check (W6.2) closes
that gap.

- **Rejected: parsing JS/TS imports (as Nx does).** It is slow, plugin-dependent and redundant under a strict layout.
- `"craft": { "implicitDependencies": ["@acme/codegen"] }` covers rare non-package edges, such as a generated file.

### D8 · No daemon

Discovery means expanding a few globs and reading N `package.json` files, which takes milliseconds. File hashes are
cached by `(path, size, mtime, inode)` in `node_modules/.craft/hashes`, the way git's index works, so re-hashing an
unchanged repository costs a few `stat` calls.

- **Rejected: a daemon.** Nx's daemon is its most common source of stale-graph bugs, and it is disabled in CI anyway.

### D9 · The task cache lives in the craft home and restores by clone

- **Cache entries** live under `~/.craft/cache/tasks/<hash>/`, holding the output tree, a `meta.json` (duration,
  exit code, input summary) and `log`.
- **Sharing:** the cache is shared between clones and git worktrees of the same repository, just as the package
  store is shared between projects.
- **Restoring** uses `fsutil::import_dir`, which is `clonefile` on macOS and reflink → hardlink → copy elsewhere, so a
  hit costs about the same as a warm install.
- **Safety:** outputs are copied out of the project, never moved, so a later edit in `dist/` cannot corrupt the cache.

### D10 · `workspace:` and plain ranges

- **`workspace:` resolves only locally:**
  - `workspace:*` matches any version.
  - `workspace:^` and `workspace:~` match the local version.
  - `workspace:^1.2.0` must be satisfied by the local version, or the install fails with both versions in the
    message.
  - `workspace:../path` and alias forms (`workspace:@acme/ui@*`) are accepted.
- **A plain range on a workspace package's name links locally if the local version satisfies it, and uses the
  registry otherwise.** This matches npm, Yarn and Bun (pnpm defaults to the registry). Turning it off is
  `"craft": { "linkWorkspacePackages": false }`.
- **`craft add <workspace-package>`** saves `workspace:^`.
- **Publishing:** `craft pack` / `publish` rewrite `workspace:` and `catalog:` to real ranges (W7.3).

### D11 · Selection syntax follows pnpm's `--filter`

| Selector | Selects |
|---|---|
| `-F web` | the package named `web` |
| `-F "@acme/*"` | packages whose name matches the glob |
| `-F ./apps/*` | packages under a directory |
| `-F web...` | `web` and everything it depends on |
| `-F ...ui` | `ui` and everything that depends on it |
| `-F "web^..."` / `-F "...^ui"` | the same, without the package itself |
| `-F "[origin/main]"` | packages changed since a git ref |
| `-F "...[origin/main]"` | changed packages and their dependents |
| `-F "!legacy"` | excludes a package |
| `-F tag:frontend` | packages tagged in `"craft": { "tags": [...] }` |

- **Repeating** `-F` takes the union, and `!` selectors subtract.
- **Shorthands:** `-p <name>` for one package, `--all` (`-r`) for every package, and `--affected` for
  `...[<base>]`.
- **Rejected: inventing a syntax.** pnpm's is the most widely known, and Turborepo copied it.

### D12 · Lockfile v2 only when a repository has workspaces

- **Single-project lockfiles stay `lockfileVersion: 1`, byte for byte.**
- **Repositories with workspaces write `lockfileVersion: 2`:**
  - more than one importer, keyed by POSIX-style relative path;
  - a new `workspace` resolution for local links.
- An older craft rejects version 2 with its existing upgrade hint instead of misreading it.

---

## Progress tracker

| ID | Task | Pri | Status |
|---|---|---|---|
| **W0 — Groundwork** | | | |
| W0.1 | Workspace root discovery and `Context` split (root vs invocation dir) | P0 | [x] |
| W0.2 | `workspaces` field, glob expansion, the `Workspace` model | P0 | [x] |
| W0.3 | Project graph with cycle detection | P0 | [x] |
| W0.4 | e2e fixtures for workspaces | P0 | [x] |
| **W1 — Install** | | | |
| W1.1 | Multiple importers in `InstallPipe` and `ResolutionGraph` | P0 | [x] |
| W1.2 | Resolve `workspace:` and locally satisfied ranges | P0 | [x] |
| W1.3 | Link every importer's `node_modules` against one virtual store | P0 | [x] |
| W1.4 | Peers per importer | P0 | [x] |
| W1.5 | Lockfile v2: importers per package, `workspace` resolution | P0 | [x] |
| W1.6 | Frozen installs, `craft ci` and the up-to-date check across importers | P0 | [x] |
| W1.7 | Workspace packages' lifecycle scripts, topologically | P1 | [x] |
| W1.8 | Prune across importers, and removed workspace packages | P1 | [x] |
| **W2 — Commands in a workspace** | | | |
| W2.1 | `add` / `remove` / `update` target the current package, `-w` the root | P0 | [x] |
| W2.2 | `--filter`, `-p`, `--all` selectors | P1 | [ ] |
| W2.3 | `list` / `why` / `outdated` per importer | P1 | [ ] |
| W2.4 | `craft graph` | P1 | [ ] |
| **W3 — Task runner** | | | |
| W3.1 | Task config (`"craft".tasks`), merge and `craft tasks --explain` | P1 | [ ] |
| W3.2 | Task graph from `dependsOn` and selection | P1 | [ ] |
| W3.3 | Scheduler: concurrency, failure policy, `persistent` tasks | P1 | [ ] |
| W3.4 | Output: prefixed streaming, grouped in CI, run summary | P1 | [ ] |
| **W4 — Caching** | | | |
| W4.1 | Input hashing with a stat cache | P1 | [ ] |
| W4.2 | Local task cache: save, restore by clone, replay logs | P1 | [ ] |
| W4.3 | Cache management: size cap, `cache clean --tasks`, `--no-cache` | P2 | [ ] |
| W4.4 | `--explain-hash` and `--dry-run` | P2 | [ ] |
| **W5 — Affected** | | | |
| W5.1 | Changed files from git, mapped to packages | P1 | [ ] |
| W5.2 | Lockfile-aware affected: diff each importer's closure | P1 | [ ] |
| W5.3 | `--affected`, `--base` / `--head`, CI defaults | P1 | [ ] |
| **W6 — Correctness guards** | | | |
| W6.1 | Catalogs (`catalog:` protocol) | P1 | [ ] |
| W6.2 | Phantom-dependency check (imports of undeclared packages) | P2 | [ ] |
| W6.3 | Boundary rules on tags | P2 | [ ] |
| **W7 — Shipping a workspace** | | | |
| W7.1 | Read `pnpm-workspace.yaml` and migrate | P2 | [ ] |
| W7.2 | `craft deploy <pkg> <dir>`: a pruned, standalone install for Docker | P2 | [ ] |
| W7.3 | `craft pack` / `publish` rewrite `workspace:` and `catalog:` | P2 | [ ] |
| W7.4 | Remote task cache over HTTP | P2 | [ ] |
| W7.5 | Docs: guide page, CLI reference, anatomy | P1 | [ ] |

---

## W0 — Groundwork

Nothing user-visible yet; every later task depends on these.

### W0.1 Workspace root discovery and `Context` split · P0 — ✔ done

> Done:
> - **Finding the project.** `package::locate` walks up from the invocation directory to the nearest `package.json`
>   (the project). The first ancestor with a `workspaces` field decides the root: it is the root when its globs match
>   the project, and the project is standalone otherwise. A broken ancestor manifest is ignored. Invalid globs are an
>   error naming the pattern.
> - **`Context`.** It now holds `invocation_dir`, `project` and `root` (a `contract::Location`) in place of `cwd`.
>   `node_modules_dir()` / `package_json_path()` became `project_node_modules()` / `project_package_json()`.
> - **Where commands run:**
>   - Scripts run in the project directory with `INIT_CWD` set to the invocation directory.
>   - Bins (`craft <bin>`, `exec`, `dlx`) run in the invocation directory.
>   - `init` writes to the invocation directory, even inside another project.
> - **`.npmrc`** was read in this order: user, then root, then project. W1 narrowed it: commands that install, and
>   `outdated`, read only the user's and the root's, and warn about a member's.
> - **Not done here:** the stray-lockfile refusal (step 5), which came with W1.1.


**Today:** `Context::from_env` sets `cwd = current_dir()` (`crates/contract/src/context.rs:43`), and everything
derives from it: `node_modules_dir()`, `package_json_path()`, `Lockfile::load(&context.cwd)`, and `.npmrc` through
`RegistryConfig::load(&cwd, …)`. Nothing walks up.

**Change:**

1. **Find the project.** Walk up from the current directory to the nearest `package.json`. This also fixes running
   `craft run` from `src/`.
2. **Find the workspace root.** Keep walking up. The first ancestor whose `package.json` has `workspaces`, and whose
   globs (W0.2) match the project's directory, is the workspace root. If none matches, the project is its own root,
   which is today's behaviour.
3. **Change `Context`:**
   - `root: PathBuf`: where `craft.lock`, `node_modules/.craft` and `.npmrc` live.
   - `project: PathBuf`: the package the command was run in.
   - `invocation_dir: PathBuf`: the real cwd, used for `INIT_CWD` and relative CLI paths.
   - Drop `cwd`, and give the helpers explicit names: `root_node_modules()`, `project_node_modules()`,
     `project_package_json()`.
4. **Read `.npmrc`** from the user and the root. A member's is ignored with a warning, since one lockfile needs one set
   of registries.
5. **Inside a workspace, refuse a stray lockfile.** A `craft.lock` in a package directory gets the error
   "`packages/ui/craft.lock` is inside the workspace at `<root>`; remove it", rather than being used silently.

**Done when:**
- every existing e2e test passes unchanged;
- `craft run <script>` works from a subdirectory of a plain project;
- `DlxActor`'s re-rooted `Context` (`crates/actor/src/dlx_actor.rs`) sets all three paths.

### W0.2 `workspaces` field, glob expansion, the `Workspace` model · P0 — ✔ done

> Done:
> - **Model.** `package::workspace::{Workspace, WorkspacePackage, WorkspacePatterns}`. `Workspace::discover(root)`
>   returns the root as `"."` plus every member keyed by its relative path, with `by_name`, `containing` (the deepest
>   package holding a path) and `dir_of`.
> - **The field.** `PackageJson::workspace_patterns()` reads both shapes loosely from the raw manifest, so a
>   published package with an odd `workspaces` value still parses.
> - **Matching.**
>   - Globs use `globset` with `literal_separator` on.
>   - Discovery walks with `std::fs` and descends only where a pattern's leading segments can still match; `**` and
>     `{…}` search to any depth.
>   - Hidden directories and `node_modules` are never members, which matches npm's glob defaults.
>   - Symlinked directories are followed once, by canonical path.
> - **Warnings.** Only a pattern that names one directory with no wildcards warns when its `package.json` is missing.
>   A wildcard pattern matching plain directories, such as `packages/**` over `src/`, is normal and stays silent.


1. **Read `workspaces` in `PackageJson`** (`crates/package/src/npm.rs`). It currently lands in `other`. Accept both
   the array and the `{ "packages": [...] }` form.
2. **Add a `workspace` module in `crates/package`:**
   ```rust
   pub struct Workspace {
       pub root: PathBuf,
       /// Keyed by POSIX relative path; "." is the root package.
       pub packages: BTreeMap<String, WorkspacePackage>,
   }
   pub struct WorkspacePackage {
       pub dir: String,            // "packages/ui"
       pub manifest: PackageJson,
   }
   ```
   with `Workspace::discover(root)`, `by_name(&str)` and `containing(path)`.
3. **Expand globs:**
   - Use **`globset`** for matching, which brings no runtime dependencies, and walk with `std::fs::read_dir`.
   - Only descend into directories a pattern can match; `apps/*` reads one level, `packages/**` recurses.
   - Never enter `node_modules` or `.git`.
   - **Rejected: a hand-rolled matcher.** `**` and negation edge cases are not worth owning.
4. **Validate:**
   - A matched directory needs a `package.json`; one without is skipped with a warning.
   - Two packages with the same `name` is an error naming both paths.
   - A package without `name` is allowed but cannot be depended on, and is shown by its path.
5. **Order:** the root package is always importer `"."`, and packages are sorted by path so output is deterministic.

**Done when:** unit tests cover:
- both forms of the field;
- negation;
- nested globs;
- duplicate names;
- missing manifests;
- symlinked directories (follow them, but never twice).

### W0.3 Project graph with cycle detection · P0 — ✔ done

> Done:
> - **Graph.** `package::ProjectGraph` builds `dependencies(dir)` (edges labelled with their `DependencySection`),
>   `dependents(dir)`, `levels()` (cycle members share a level) and `cycles()`, using Tarjan's algorithm with no
>   graph crate.
> - **Edges.** An edge exists for:
>   - `workspace:` specs;
>   - ranges the local version satisfies, through the new `VersionRequirement::matches` (a dist-tag never matches);
>   - `file:` / `link:` paths pointing at a member's directory.
>
>   A package depending on itself adds no edge.
> - **Waiting for W3.1 config parsing:** `implicitDependencies` and the `linkWorkspacePackages: false` switch.
> - **Cycle warnings on install** came with W1.


1. **Build `ProjectGraph { nodes: Vec<ProjectId>, deps, dependents }`** from W0.2. An edge exists per D7, and each edge
   is labelled with its kind (prod, dev, optional or peer) so `--filter-prod` and production installs can ignore dev
   edges.
2. **Compute topological levels** for scheduling and output.
3. **Detect cycles with Tarjan's algorithm:**
   - When **installing**, a cycle is allowed but gets a warning listing it, since npm allows them.
   - When **running tasks** with `^` dependencies across a cycle, it is an error showing the cycle path, e.g.
     `a → b → a (build depends on ^build)`.
4. **Use no graph crate.** Workspaces have tens to thousands of nodes, and the algorithms are about 100 lines.
   `petgraph` is not worth the dependency.

### W0.4 e2e fixtures for workspaces · P0 — ✔ done

> Done:
> - **Fixtures.** `Project::workspace(&registry, root, &[(dir, manifest)])`, `craft_in(dir)` and `require_from(dir,
>   module)` in `apps/craft/tests/e2e/common.rs`.
> - **`apps/craft/tests/e2e/workspaces.rs`:** 8 passing scenarios:
>   - subdirectory runs;
>   - member scripts;
>   - bin working directory;
>   - install from a subdirectory;
>   - `init` inside a project;
>   - root `.npmrc` for members;
>   - projects outside the globs;
>   - invalid patterns.
> - **Known-bug tests for W1,** each confirmed failing today:
>   - two tests ignored as `fixed by W1.1`;
>   - two tests ignored as `fixed by W1.2`.
>
>   All four pass since W1.
> - **Playground.** `playground/` is a three-package workspace for trying the real binary by hand.
> - **Deferred to W1.3, done there:** the real-world Vite + `workspace:^` test.


1. **Add `Project::workspace(&registry, root_json, &[("packages/ui", json!({...})), ...])`** to
   `apps/craft/tests/e2e/common.rs`, plus `craft_in("packages/ui")` to run from a package directory.
2. **Create `apps/craft/tests/e2e/workspaces.rs`.** Every later task adds its scenarios here first as
   `#[ignore = "fixed by W1.x: …"]` tests, following the known-bug convention in REMAINING.md.
3. **Add a real-world test** (`apps/craft/tests/real_world/`): a Vite app that depends on a React UI library through
   `workspace:^`, then `craft run build --all`.

---

## W1 — Install

After this phase a monorepo installs, runs and locks with craft.

### W1.1 Multiple importers in `InstallPipe` and `ResolutionGraph` · P0 — ✔ done

> Done: `ResolutionGraph` holds importers keyed by relative path over one pool of nodes, and a single project is a
> workspace with only `"."`. Requests are deduplicated by name, spec, base directory and lock treatment. A direct
> dependency with an unchanged specifier is pinned to the version its importer entry locked, and a new one reuses the
> version another member locked for the same specifier. A `craft.lock` in a member's folder is an error.

**Today:**
- `InstallPipe::new(context, packages)` takes one flat list (`crates/pipeline/src/pipes/install_pipe.rs:35`).
- `ResolutionGraph { roots: Vec<Edge>, nodes }` has one root set (`crates/resolver/src/graph.rs:75`).

**Change:**

1. **Key the roots by importer.** `ResolutionGraph { importers: BTreeMap<ImporterId, Vec<Edge>>, nodes }`, where
   `ImporterId` is the POSIX relative path. `roots()` stays as `importers["."]` for the single-project callers.
2. **Give `InstallPipe::new` a `Vec<ImporterRequest { id, dir, packages }>`.** Every importer's roots resolve
   concurrently through the same resolver, so the existing dedupe (request slots, the packument `OnceCell`,
   `claimed_nodes`) is shared for free. A version used by ten packages is fetched and resolved once.
3. **Resolve relative paths per importer.** `file:` / `link:` from a package's manifest resolve from that package's
   directory through `InstallPackage::base_dir`, which exists today.
4. **Collect per importer.** `manifest_packages()` (`crates/actor/src/install_actor.rs:121`) runs once per importer.
   Production installs drop dev dependencies for every importer.

**Done when:** a repository with two packages that share `react` resolves it once (measured with the mock
registry's `requested_paths`), and the graph has three importers.

### W1.2 Resolve `workspace:` and locally satisfied ranges · P0 — ✔ done

> Done: `EdgeTarget::Importer` links to a member. `Workspace::local_target` is the one rule for "does this link
> locally", shared by the resolver, the lockfile check and `ProjectGraph`. A nested workspace is skipped with a warning.
> `linkWorkspacePackages: false` waits for W3.1.

**Today:** `DependencySpec::Workspace` is rejected at `crates/resolver/src/resolver.rs:106`.

**Change:**

1. **Model workspace packages as edges, not nodes.** A new `Edge` target, `Importer(ImporterId)`, points at another
   importer: it is never fetched, never imported into the store, and its dependencies are already resolved as that
   importer's roots. This is the key difference from `link:`, which today gets no dependency resolution, and from
   `file:`, which is copied on every install.
2. **Look up workspace packages before any other source.** Pass `Workspace` into the resolver. Per D10:
   - `workspace:` never falls through to the registry;
   - a plain range uses the local package when its version satisfies it.
3. **Error messages:**
   - `@acme/ui@workspace:^2.0.0 doesn't match packages/ui (1.4.0)`
   - `@acme/missing@workspace:* is not a package in this workspace`
4. **Transitive registry packages never resolve to workspace packages,** even when names collide. That only happens
   with a published copy, and the registry is right.
5. **Delete the "not supported yet" test** (`resolver.rs:180-194`) and replace it with cases for each spec form.

### W1.3 Link every importer's `node_modules` against one virtual store · P0 — ✔ done

> Done: one virtual store at the root, relative links to members, and a `node_modules` and `.bin` per member. Bins of
> members are linked before they are built and made executable after the member's scripts ran. The real-world test
> `a_vite_app_builds_with_a_workspace_library` builds a Vite app with a React library.
> **Known limits:** a bin built outside an install needs its own executable bit, and a `bin` added to a member's
> `package.json` isn't linked while `craft install` finds nothing else to do.

**Today:** `LinkerPipe` is bound to one `node_modules` (`crates/pipeline/src/pipes/linker_pipe.rs`): one
`VirtualStore`, root links, root bins, one prune root set.

**Change:**

1. **Import into one virtual store.** Packages go into `<root>/node_modules/.craft` exactly as today. A version
   shared by many packages is cloned from the global store once.
2. **Link each importer.** For each importer, link `<dir>/node_modules/<name>` for its direct dependencies and write
   its `<dir>/node_modules/.bin`. The importer links run concurrently, under the existing `LINK_CONCURRENCY`.
3. **Workspace edges:**
   - The link is `<dir>/node_modules/@acme/ui → <relative path to packages/ui>`.
   - It is relative, so the repository can be moved.
   - It points at the package itself, so edits show up without reinstalling.
   - Bins of workspace dependencies are linked too. A bin whose target doesn't exist yet (`dist/cli.js` before a
     build) is linked anyway; the link resolves once the build runs. This already works because `fsutil::link_bin`
     doesn't require the target.
4. **Keep the hoist directory at the root.** `.craft/node_modules` stays at the root virtual store, so Node's upward
   lookup from inside the store still finds hoisted packages.

**Done when:**
- `require('@acme/ui')` from `apps/web` loads the local source;
- `require('react')` from `packages/ui` and from `apps/web` return the same instance when both lock the same version;
- each package's `.bin` holds only its own dependencies' bins.

### W1.4 Peers per importer · P0 — ✔ done

> Done: a peer resolves from the dependent's parent, then the importer, then its own range. With more than one importer,
> an instance id also covers the peers that packages below it take from the importer. A member can provide a peer. Peers
> that nest without end are an error naming the packages.

**Today:** `resolve_peers` (`crates/pipeline/src/pipes/peers.rs:19`) uses one root `Scope` built from
`graph.roots`.

**Change:** give each importer its own root scope, so a peer of `apps/web`'s dependency falls back to `apps/web`'s
dependencies, not the root's. A package that needs a peer from the project gets one instance id per distinct peer set
(`ui@1.0.0_react@19.3.1`). In a workspace the id also has to cover the peers that packages below it take from the
importer. Otherwise two members with different React versions would share one instance, and one gets the wrong React.

A workspace package's own peers resolve from its own `devDependencies`, the pnpm default. Making the consumer's copy
win needs an injected, copied workspace package. That is a later option (`dependenciesMeta.<name>.injected`), not
part of this plan's P0.

### W1.5 Lockfile v2: importers per package, `workspace` resolution · P0 — ✔ done

> Done: version 2 is written only with more than one importer; version 1 files are unchanged. A normal install upgrades
> version 1, a frozen one rejects it.

**Today:** `lockfile_from_graph` (`crates/pipeline/src/pipes/lock.rs:10`) writes only `importers["."]`.

**Change:**

1. **Write one importer per workspace package,** keyed by POSIX relative path, with the same
   `{ specifier, version }` entries.
2. **Point workspace edges at the importer,** e.g. `"version": "workspace:packages/ui"`. These are not package keys,
   so `prune_unreachable` (`crates/lockfile/src/lockfile.rs:182`, which already walks every importer) learns to skip
   them.
3. **Bump `LOCKFILE_VERSION` to 2,** and write version 2 only when there is more than one importer (D12). Single
   projects keep their byte-for-byte identical v1 file, which is checked by the existing lockfile snapshot tests.
4. **Add `Lockfile::importer(id)`.** The root-only helpers take an importer id: `root()`, `remove_dependency`
   (`:171`), and `locked_section` in `crates/actor/src/lock_state.rs:131`.

```jsonc
{
  "lockfileVersion": 2,
  "importers": {
    ".":           { "devDependencies": { "typescript": { "specifier": "^5.9.3", "version": "typescript@5.9.3" } } },
    "apps/web":    { "dependencies": {
                       "@acme/ui": { "specifier": "workspace:^", "version": "workspace:packages/ui" },
                       "react":    { "specifier": "^19.2.0",     "version": "react@19.3.1" } } },
    "packages/ui": { "devDependencies": { "react": { "specifier": "^19", "version": "react@19.3.1" } } }
  },
  "packages": { "react@19.3.1": { … } }
}
```

### W1.6 Frozen installs, `craft ci` and the up-to-date check across importers · P0 — ✔ done

> Done: differences carry the member's path, and added, removed and re-versioned members count. `craft ci` checks
> `craft.lock` before it deletes any `node_modules`. "Already up to date" takes 8.3 ms on a generated workspace of 50
> members (median of 10 runs, release build, Apple M5 Max); the target was 20 ms.
> **Known limit:** a deeper dependency can get another locked version than the one recorded, also in `craft ci`, until
> 5.11 in REMAINING.md installs from the lockfile's graph.

1. **Compare every importer.** `lock_differences` (`crates/actor/src/lock_state.rs:93`) compares every importer
   against its manifest, and reports each difference prefixed with the package path:
   `apps/web: react (^19.2.0 in package.json, ^18.0.0 in craft.lock)`.
2. **Handle added and removed packages in frozen mode.** A workspace package added since the lockfile was written is
   an `OutOfDate` difference (`packages/new is not in craft.lock`), and so is one that was removed.
3. **Widen the up-to-date state.** `is_up_to_date` (`:67`) uses a state file that includes the importer list.
   Workspace links don't break the fast path, since they are symlinks to live directories and never need re-copying.
4. **`craft ci`** removes every importer's `node_modules`, not just the root's.

**Done when:** `craft install` in an installed, unchanged 50-package workspace prints `Already up to date` in under
20 ms.

### W1.7 Workspace packages' lifecycle scripts, topologically · P1 — ✔ done

> Done: members run by level of the project graph without the root, up to 8 at a time, and the root runs last. Only the
> root's `trustedDependencies` count, and `craft trust` writes there.
> **Known limits:** an order that exists only through the root is lost; `craft add` in an install script leaves
> `craft.lock` stale; a `file:` dependency on a member is copied before the member's scripts run.

**Today:** `run_project_scripts` (`crates/pipeline/src/pipes/lifecycle.rs:263`) runs the root's `preinstall`,
`install`, `postinstall` and `prepare`, in that order.

**Change:** after dependencies' scripts, run each workspace package's lifecycle scripts in topological order of the
project graph. Packages on the same level run concurrently, under `SCRIPT_CONCURRENCY`, with captured output that is
shown on failure. This matches npm and pnpm, which run `prepare` in workspace packages, and it matters because
`prepare` often builds the package its dependents import.

`--ignore-scripts` skips them as it does today.

### W1.8 Prune across importers, and removed workspace packages · P1 — ✔ done

> Done: each member's `node_modules` is pruned against its own dependencies and the virtual store against all of them.
> Sources of members and of `file:` / `link:` dependencies are protected from deletion, also behind symlinks.

1. **Prune per importer.** `prune_to_graph` (`crates/pipeline/src/pipes/prune.rs:21`) prunes each importer's
   `node_modules` against that importer's roots. The virtual store is pruned against the union of every importer's
   reachable entries.
2. **Clean up a removed workspace package.** When a directory leaves the workspace, its links in other importers are
   removed, and its own `node_modules` is left alone, since the directory may not even exist any more.

---

## W2 — Commands in a workspace

### W2.1 `add` / `remove` / `update` target the current package, `-w` the root · P0 — ✔ done

> Done: `add`, `remove` and `update` act on the current package, or on the root with `-w`. A member is saved as
> `workspace:^`, and a registry copy that would link locally as `npm:<name>@<range>`. `remove` makes no requests and warns
> when a remaining package loses a required peer. `-F` moved to W2.2.

1. **Pick the target package:**
   - `craft add zod` inside `packages/ui` edits `packages/ui/package.json`.
   - At the workspace root it edits the root `package.json`, but with a warning. pnpm's equivalent is an error
     without `-w`, because root dependencies are usually a mistake. Craft warns instead, and `-w` /
     `--workspace-root` silences the warning.
2. **Save workspace packages as `workspace:^`.** `craft add @acme/ui` saves `"@acme/ui": "workspace:^"` when it names
   a workspace package; this is `saved_spec` in `crates/actor/src/add_package_actor.rs:144`.
3. **Work across the whole workspace:**
   - All three commands resolve the whole workspace, so the lockfile stays consistent, but they only rewrite the
     targeted `package.json`.
4. **Remove without touching the network.** `craft remove` keeps today's network-free path, scoped to an importer:
   `Lockfile::remove_dependency(importer, name)`.

### W2.2 `--filter`, `-p`, `--all` selectors · P1

1. **Implement D11's grammar in `crates/package/src/workspace/selector.rs`** as a parser plus an evaluator over
   `ProjectGraph`.
2. **The flags are global** (`crates/cli/src/cli.rs:9-32`): `-F/--filter`, `-p/--project`, `--all` / `-r`, and
   `--filter-prod` (which ignores dev edges when expanding `...`).
3. **Fail clearly when nothing matches:** `no packages match -F "@acme/nope"`. Add `--allow-empty` for scripts that
   expect it.
4. **`[ref]` selectors** wait for W5.1. Until then they fail with a pointer to the task.
5. **`add`, `remove` and `update` accept `-F`** and target every selected package:
   `craft add -D vitest -F "./packages/*"`.

### W2.3 `list` / `why` / `outdated` per importer · P1

> Started: inside a member, all three read the root's `craft.lock` and answer for that member. A link to another member
> shows as `@acme/ui (workspace: packages/ui)` and isn't expanded. Views across packages are still to do.

- `craft list` lists the current package's dependencies. `--all` groups every importer under its path, and
  `--depth` works as today.
- `craft why react` answers across the workspace, showing which importers reach a package and through what.
- `craft outdated` reports per importer, merging rows where many importers use the same version.
- `craft update -F …` follows W2.2.

### W2.4 `craft graph` · P1

`craft graph` prints the project graph as an indented tree. Options:
- `--json`, for tools;
- `--mermaid`, to paste into docs or a PR;
- `--dot`, for Graphviz;
- `-F` selection and `--affected` highlighting work too.

There is no web UI; `--mermaid` gives a picture without a server.

---

## W3 — Task runner

### W3.1 Task config, merge and `craft tasks --explain` · P1

1. **Parse `"craft"` in `PackageJson`:**
   ```rust
   pub struct CraftConfig {
       pub tasks: BTreeMap<String, TaskConfig>,
       pub global_inputs: Vec<String>,
       pub tags: Vec<String>,
       pub implicit_dependencies: Vec<String>,
   }
   pub struct TaskConfig {
       pub depends_on: Option<Vec<String>>,  // "^build", "build", "@acme/codegen#gen"
       pub inputs: Option<Vec<String>>,      // globs, "!glob", "...", "$root/…"
       pub outputs: Option<Vec<String>>,     // globs relative to the package
       pub env: Option<Vec<String>>,         // names or "PREFIX_*"
       pub persistent: bool,
       pub cache: Option<bool>,
   }
   ```
2. **Merge:**
   - Root `tasks` are the defaults, and a package's `tasks` override whole fields.
   - `"..."` splices in the inherited list.
   - A configured task that a package has no script for is skipped silently: not every package has `test`.
3. **Explain.** `craft tasks` lists every task and the packages that define it. `craft tasks --explain build -p web`
   prints the merged config with the source of every field.
4. **Validate,** rejecting the config with the bad field highlighted for:
   - unknown keys;
   - `dependsOn` naming a task no package defines;
   - outputs outside the package directory.

### W3.2 Task graph from `dependsOn` and selection · P1

1. **Nodes are `(package, task)`.** A node exists only when the package has the script.
2. **Edges come from `dependsOn`:**
   - `^build`: `build` in every workspace dependency (by `ProjectGraph` edges), transitively through packages that
     lack the script, so a types-only package between two builds doesn't break the chain.
   - `build`: the same package's `build`.
   - `pkg#task`: a specific package's task.
3. **Implicit topological edges apply for `--all` / `-F` runs** (D3).
4. **Expand the selection.** It picks the entry tasks; their `dependsOn` closure is added even when outside the
   selection. That is the point: `craft run test -p web` builds `ui` first. `--only` skips the closure (Nx's
   `--exclude-task-dependencies`).
5. **Run several tasks:** `craft run build lint test --all` runs several tasks in one graph. Arguments after `--` go
   to the entry tasks only.
   - This changes `craft run`'s parsing: today the trailing arguments after the script are passed to it.
   - With a selector flag present, the remaining words are task names. Without one, today's `craft run <script>
     [args…]` is unchanged, so no single-project usage breaks.

### W3.3 Scheduler: concurrency, failure policy, `persistent` tasks · P1

1. **Schedule ready tasks.** A ready queue runs on tokio. A task starts when its dependencies have succeeded or been
   restored from cache.
2. **Concurrency:**
   - `--concurrency <n|n%>` defaults to the number of cores.
   - `"craft": { "concurrency": … }` sets it in config.
   - `persistent` tasks don't count against it.
3. **Spawn through `crates/process`** with `script_env(package_dir, invocation_dir, …)`, so `PATH`, `npm_package_*`,
   `INIT_CWD` and pre/post scripts behave as in a single-package `craft run`.
4. **Failure policy:**
   - By default, nothing new is scheduled after a failure, running tasks finish, and the exit code is the first
     failure's.
   - `--continue` keeps running everything that doesn't depend on the failed task.
5. **`persistent` tasks** (dev servers, watchers) never finish:
   - Their dependents start when they start, not when they exit.
   - They can't be cached.
   - Ctrl-C stops the whole group, and the existing Ctrl-C handling in `Process::run` (`crates/process/src/process.rs:79`)
     extends to a process group per task.
   - Readiness checks (port, log match) are a later addition.
6. **Windows:** spawning goes through the existing `cmd /d /s /c` path. Ctrl-C delivery uses job objects, not process
   groups.

### W3.4 Output: prefixed streaming, grouped in CI, run summary · P1

1. **Add a piped runner to `crates/process`** that reads a child's stdout and stderr line by line. Today `run()`
   inherits stdio and `run_captured()` buffers it all.
2. **Output modes:**
   - `--output stream` (the interactive default): every line is prefixed with a coloured `web:build │`.
   - `--output grouped` (the CI default, from `Context::ci`): a task's whole log is printed as one block when it
     finishes, in the GitHub Actions `::group::` format when `GITHUB_ACTIONS` is set.
   - `--output quiet`: only failures are printed.
3. **Keep tools in colour.** Child processes still see a terminal as far as they can (`FORCE_COLOR=1` when craft's own
   output is a TTY), so tools keep their colours through the pipe.
4. **Single-package runs** (one task, no selector) keep inherited stdio, so interactive tools still work there.
5. **Summary:** `8 tasks · 5 cached · 3 ran · 0 failed · 4.2 s (saved 31.0 s)`. Failures are listed last, with their
   log paths.
6. **Progress:** the `Reporter` (`crates/progress`) gains a multi-line status built on indicatif's `MultiProgress`,
   which is already a dependency. It shows running tasks and elapsed time in interactive mode.

---

## W4 — Caching

### W4.1 Input hashing with a stat cache · P1

1. **Add `blake3`** for file and task hashes. It is several times faster than the `sha2` already used for integrity
   on many small files, and hashing is on the hot path of every cached run.
2. **Walk inputs.** With no `inputs`, list files with `git ls-files -co --exclude-standard -- <package dir>`, run once
   per command for the whole repository. Without git, walk with the `ignore` crate, which honours `.gitignore`. Custom
   `inputs` globs match against that same list.
3. **Cache file hashes.** `node_modules/.craft/hashes` is a binary map of `path → (size, mtime_ns, inode, blake3)`. A
   file whose stat is unchanged isn't re-read, and files modified within the last two seconds are always re-read,
   to avoid git's "racy timestamp" problem.
4. **Dependency closure hash (D5.2):** a hash of the sorted package keys and integrities reachable from the importer
   in `craft.lock`, computed once per importer per command.
5. **Task hash:** blake3 over a canonical, versioned encoding of every D5 component. The format version is part of
   the hash, so changing the hash recipe invalidates old entries rather than producing false hits.

**Done when:** hashing an unchanged 1,000-package, 200k-file repository takes under 300 ms warm.

### W4.2 Local task cache: save, restore by clone, replay logs · P1

1. **Save after a successful run:**
   - Copy every file matching `outputs` into `~/.craft/cache/tasks/<hash>/out/`, preserving relative paths and
     modes.
   - Write `log` (the combined output, with ANSI codes kept) and `meta.json`.
   - Write the entry into a staging directory and rename it into place, as tarball extraction does.
   - Failed runs are never cached.
2. **Restore on a hit:**
   - Remove the existing `outputs` matches.
   - Import `out/` with `fsutil::import_dir` (clone, reflink or hardlink, then copy).
   - Replay `log` through the same output mode.
   - Mark the task `cached` in the summary.
3. **Skip restores that would change nothing.** If the outputs on disk already match the last hash restored or
   produced for that task (recorded in `node_modules/.craft/tasks/<pkg>/<task>`), skip the restore entirely.
4. **Mark artifact links.** A cached task whose outputs include a workspace package's `dist/` works with W1.3's live
   links unchanged: the files are restored where the link already points.

### W4.3 Cache management · P2

- **Size cap.** Least-recently-used eviction keeps the cache under a cap, default 10 GB, set with
  `"craft": { "cacheMaxSize": "20GB" }` or `CRAFT_TASK_CACHE_MAX`. Eviction runs after a run, and never deletes an
  entry restored in the same run.
- **Commands:**
  - `craft cache clean --tasks` empties the task cache.
  - `craft cache clean` keeps today's meaning and leaves task outputs alone.
- **Flags:**
  - `--no-cache` runs everything and still saves.
  - `--cache=read` restores but never saves, for untrusted PR builds.

### W4.4 `--explain-hash` and `--dry-run` · P2

- `--dry-run` prints the task graph with each task's hash and `hit` / `miss`, without running anything. `--json`
  gives the same as data.
- `craft run build -p web --explain-hash` lists every input (files, closure, env names and hashed values, dependency
  task hashes) and, when the previous run is recorded, **what changed since it**. This is the answer to "why didn't
  this hit the cache?", which no current tool answers well.

---

## W5 — Affected

### W5.1 Changed files from git, mapped to packages · P1

1. **List changed files:**
   - `git diff --name-only <base>...<head>`;
   - plus, when `head` is the working tree, `git diff --name-only HEAD` and untracked files from
     `git ls-files -o --exclude-standard`.
   - craft shells out to `git`, as it already does for git dependencies; no libgit2.
2. **Map each file to its package by the longest directory prefix.** Files outside every package belong to the root:
   - A root file matched by `globalInputs`, or one of the root `package.json`, `.npmrc` and `craft.lock`, can
     affect everything. `craft.lock` is refined by W5.2.
   - Any other root file affects only the root package, if it has tasks.

### W5.2 Lockfile-aware affected: diff each importer's closure · P1

1. **Read both versions of the lockfile:** `git show <base>:craft.lock` and the lockfile at `head`.
2. **Compute each importer's resolved closure (W4.1.4) in both,** and mark only the importers whose closure changed.
3. **Example:** bumping `react` in `apps/web` affects `apps/web`, plus anything that depends on it, not the 40
   libraries that never touch React.

This is the case where Nx and Turborepo, which reverse-engineer another tool's lockfile, either over-select or need
opt-in heuristics. Craft reads its own format.

### W5.3 `--affected`, `--base` / `--head`, CI defaults · P1

1. **Selection:** `--affected` selects the changed packages and their dependents, and composes with `-F` (the
   intersection).
2. **Base:**
   - `--base`, or `CRAFT_BASE`.
   - Otherwise the merge base of `HEAD` and `origin/HEAD`, falling back to `origin/main`, then `main`.
   - On GitHub Actions pull requests, `GITHUB_BASE_REF` is used.
   - A shallow clone without the base commit fails with a hint to fetch with `fetch-depth: 0`, instead of silently
     selecting everything.
3. **Head:** `--head` defaults to the working tree.
4. **Inspection:** `craft graph --affected` and `craft run --affected --dry-run` show what would run and why each
   package was selected (`changed: src/button.tsx`, `depends on packages/ui`, `lockfile: react 19.2.0 → 19.3.1`).

---

## W6 — Correctness guards

### W6.1 Catalogs · P1

One version for a dependency across many packages, declared once.

1. **Declare catalogs at the root** with Bun's and pnpm's shape, so existing catalogs carry over:
   ```jsonc
   { "catalog": { "react": "^19.2.0" }, "catalogs": { "legacy": { "react": "^18.3.1" } } }
   ```
   Both top-level and `workspaces.catalog` are accepted.
2. **Reference them.** `"react": "catalog:"` uses the default catalog, and `"catalog:legacy"` a named one.
3. **New spec.** `DependencySpec::Catalog { name, catalog }` in `crates/package/src/dependency_spec.rs` is
   substituted before resolution. The lockfile records the specifier as written, so editing the catalog marks every
   user out of date.
4. **Strict mode.** `"craft": { "catalogMode": "strict" }` makes `craft add` and frozen installs reject a plain range
   for a name that has a catalog entry.

### W6.2 Phantom-dependency check · P2

`craft check deps` scans each package's sources for `import` / `require` specifiers and reports any package name that
isn't declared in that package's `package.json`. It uses a fast lexer pass, not a full parser.

**Why it matters:**
- A strict layout already makes most undeclared imports fail.
- The remaining hole is root-level `devDependencies` that Node finds by walking up. This check makes D7's "the package
  graph is the import graph" claim hold completely.

**Output:** `apps/web/src/main.ts: imports "lodash", which apps/web doesn't depend on (found through the root)`.
`--fix` adds the dependency with the root's version.

### W6.3 Boundary rules on tags · P2

```jsonc
"craft": {
  "boundaries": [
    { "from": "tag:app",  "allow": ["tag:lib", "tag:ui"] },
    { "from": "tag:lib",  "deny":  ["tag:app"] },
    { "from": "tag:node", "deny":  ["tag:browser"] }
  ]
}
```

`craft check boundaries` validates `ProjectGraph` edges against these rules. Because edges come from `package.json`,
the check is instant and needs no lint plugin. It runs as part of `craft check`. In Nx the equivalent is an ESLint
rule, and the language-agnostic version is a paid feature.

---

## W7 — Shipping a workspace

### W7.1 Read `pnpm-workspace.yaml` and migrate · P2

- **Read `pnpm-workspace.yaml`** (`packages`, `catalog`, `catalogs`) when the root has no `workspaces` field. This
  needs a YAML dependency, scoped to this one file.
- **`craft migrate`** writes those values into `package.json` and points at the docs page on `workspace:` semantics.
- **Lockfile import** (`pnpm-lock.yaml` importers into `craft.lock`) is shared with REMAINING.md's Phase 7 lockfile
  import task.

### W7.2 `craft deploy <pkg> <dir>` · P2

Builds a standalone copy of one package for a Docker image or a serverless bundle:

1. Copy the package's files, honouring `files` in its `package.json`.
2. Copy its workspace dependencies as real directories, not links.
3. Write a pruned `craft.lock` with only its closure.
4. Run a production install there, which is a fast warm-store clone.

`craft deploy --manifests-only <dir>` writes only the `package.json` files and the pruned lockfile. That lets a
Dockerfile cache the install layer before copying sources, as `turbo prune --docker` does.

### W7.3 `craft pack` / `publish` rewrite `workspace:` and `catalog:` · P2

When a package is packed, `workspace:*` becomes `1.4.0`, `workspace:^` becomes `^1.4.0`, `workspace:~` becomes
`~1.4.0`, explicit ranges are kept, and `catalog:` becomes the catalog's range. The rewrite applies to the packed copy
only, never the source. This lands with REMAINING.md's `craft publish` / `pack` task.

Versioning and changelogs (`nx release`, changesets) are out of scope for this plan.

### W7.4 Remote task cache over HTTP · P2

1. **Protocol.** Implement the client side of the open, documented self-hosted cache protocol that Nx publishes:
   - `GET /v1/cache/{hash}` and `PUT /v1/cache/{hash}`, with a tar body and a `Bearer` token;
   - 404 is a miss, and 409 means another writer won.

   Existing self-hosted servers and S3-backed implementations then work unchanged.
2. **Configuration:** `CRAFT_REMOTE_CACHE_URL` and `CRAFT_REMOTE_CACHE_TOKEN`, or `"craft": { "remoteCache": { "url": … } }`.
   The token is env-only and never read from config.
3. **Reads and writes:**
   - Reads check local first, then remote.
   - Writes go to both, and uploads run in the background, after the task's dependents have started.
   - `--cache=remote:read` suits PR builds from forks.
4. **Signing.** Entries can be signed with an HMAC over the hash and body (`CRAFT_REMOTE_CACHE_SIGNING_KEY`), and an
   entry with a bad signature is a miss and a warning. A shared cache is otherwise a way to poison builds.

### W7.5 Docs · P1

> Started: the guide page covers installing, and the introduction, migration, sources and lockfile pages and the CLI
> reference describe W1 and W2.1. Tasks, caching, `--affected`, catalogs and the developer pages are still to do.

**Guide:**
- Add `docs/guide/workspaces.md` under Concepts, covering:
  - setup;
  - `workspace:` and plain ranges;
  - the layout;
  - tasks;
  - caching (and what makes a hit);
  - `--affected` in CI, with a GitHub Actions example;
  - catalogs;
  - migrating from pnpm, Yarn, Nx and Turborepo.
- Update `docs/guide/introduction.md`: the comparison table's "Workspaces" row (line 25) and the "Not supported yet"
  line (33).
- Update `docs/guide/migrating.md:42` and `docs/guide/dependency-sources.md:110`. The latter already misquotes the
  current error.
- Update `docs/guide/lockfile.md` for v2 and importers.

**Reference:**
- `docs/reference/cli.md`: the global flags `-F`, `-p`, `--all`, `-w`, `--affected`, `--concurrency` and `--output`.
- New pages for `graph`, `tasks`, `check` and `deploy`.
- Workspace notes on `add`, `remove`, `update`, `list`, `why`, `outdated`, `run` and `ci`.

**Developers:**
- `docs/developers/anatomy.md`: a "Workspaces and tasks" section with the importer-aware install and the scheduler.
- `docs/developers/architecture.md`: the new `workspace` and `tasks` modules.

---

## Where the code goes

| Area | Crate | New or changed |
|---|---|---|
| Root discovery, `Context.root/project/invocation_dir` | `contract` | changed `context.rs`, `npmrc.rs` |
| `Workspace`, globs, `ProjectGraph`, selectors, `CraftConfig` | `package` | new `workspace/` module |
| Importer-aware resolution, `workspace:` / `catalog:` | `resolver` | changed `resolver.rs`, `graph.rs` |
| Importers in pipes, per-importer link / prune / peers | `pipeline` | changed `install_pipe.rs`, `linker_pipe.rs`, `peers.rs`, `prune.rs`, `lock.rs`, `lifecycle.rs` |
| Lockfile v2 | `lockfile` | changed `lockfile.rs` |
| Task graph, scheduler, hashing, cache, affected | **`tasks`** (new crate) | depends on `package`, `lockfile`, `process`, `fsutil`, `progress` |
| Piped, prefixed child output | `process` | new piped runner |
| Multi-task progress | `progress` | `MultiProgress` status |
| Commands and flags | `cli`, `manager`, `actor` | `RunTasksActor`, `GraphActor`, `TasksActor`, `CheckActor`, `DeployActor`; selector flags |

The task runner gets its own crate because it is the first part of craft that doesn't install packages, and because
keeping it out of `pipeline` means the install path stays exactly as fast as today.

**New dependencies:**
- `globset`: workspace globs and `inputs` / `outputs` matching.
- `blake3`: task and file hashes.
- `ignore`: walking inputs without git.
- A YAML parser, only for W7.1.

## Non-goals

- **Generators / scaffolding** (`nx g`). They are a separate product; `craft init` in a new directory under a
  workspace glob is enough to add a package.
- **Inferred tasks from tool configs** (Nx plugins reading `vite.config.ts`). Tasks are scripts, and inputs and outputs
  are declared. The cost of plugins and migration churn is what this design avoids.
- **Distributed task execution** (Nx Agents). The remote cache covers most of the CI win.
- **Non-JavaScript projects.** A package is a directory with a `package.json`. Its scripts can call anything, but there
  is no Cargo or Go project discovery.
- **Versioning and changelogs** (`nx release`, changesets).

## Settled questions

Questions left open by the first draft, now decided:

1. **`craft run build` at a workspace root whose root has no `build` script** fails with a hint:
   `no "build" script in the root; did you mean craft run build --all?`. This keeps D3's single-package meaning.
2. **Adding a root dependency without `-w`** prints a warning, not pnpm's error (W2.1).
3. **Default task concurrency** is the number of cores (W3.3).
4. **Injected workspace packages** (W1.4) wait until someone needs them; they are not part of W1.
5. **A pnpm-compatible `pnpm-workspace.yaml` `tasks:` section** is read during migration (W7.1), once pnpm's format
   settles.
