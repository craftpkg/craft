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

## What works now (W0, W1 and W2.1)

```sh
cd playground
craft install            # links the packages, writes one craft.lock here
craft install            # Already up to date

cd apps/web
craft start              # prints the banner, using @playground/ui and @playground/utils
craft list               # @playground/ui (workspace: packages/ui) and ms
craft add zod            # changes apps/web/package.json only
craft remove zod
```

Edit `packages/utils/src/index.js` and run `craft start` again: the change shows without an install.

```sh
cd ../../packages/utils/src
craft run where          # runs @playground/utils' script in packages/utils; INIT_CWD is src/

cd ../../../examples/standalone
craft run where          # not matched by the globs: a standalone project

cd ../..
craft run where          # the root's own script
```

## Coming next

| Phase | Try |
|---|---|
| W2.2–W2.4 | `craft graph`, `craft run build -F web...` |
| W3–W4 | `craft run build --all` in dependency order, then again from cache |
| W5 | edit `packages/utils/src/index.js`, then `craft run build --affected` |
