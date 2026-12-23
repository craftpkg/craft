# Playground

A small workspace to try craft's workspace support by hand while [WORKSPACES.md](../WORKSPACES.md) lands.
Automated coverage lives in `apps/craft/tests/e2e/workspaces.rs`. This folder is for poking at the real binary.

```
playground/
├── package.json             workspaces: apps/*, packages/*
├── apps/web                 depends on @playground/ui (workspace:^) and ms
├── packages/ui              depends on @playground/utils (workspace:*)
├── packages/utils
└── examples/standalone      outside the globs, so it stays its own project
```

Build craft once, from the repository root:

```sh
cargo build -p craft
alias craft="$PWD/target/debug/craft"
```

## What works now (W0)

```sh
cd playground/packages/utils/src
craft run where          # runs @playground/utils' script in packages/utils; INIT_CWD is src/

cd ../../../examples/standalone
craft run where          # not matched by the globs: a standalone project

cd ../..
craft run where          # the root's own script
```

## Coming next

| Phase | Try |
|---|---|
| W1 | `craft install` at the root links `@playground/ui` into `apps/web/node_modules`, writes one `craft.lock`; `craft start` in `apps/web` prints the banner |
| W2 | `craft graph`, `craft run build -F web...` |
| W3–W4 | `craft run build --all` in dependency order, then again from cache |
| W5 | edit `packages/utils/src/index.js`, then `craft run build --affected` |

`workspace:` dependencies don't install yet, so `craft install` here fails until W1.
