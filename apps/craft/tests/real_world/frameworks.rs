use predicates::prelude::*;
use predicates::str::contains;
use serde_json::json;

use crate::common::World;

const RENDER_WITH_STORE_AND_QUERIES: &str = r#"
const React = require('react');
const { renderToString } = require('react-dom/server');
const { Provider, useSelector } = require('react-redux');
const { configureStore, createSlice } = require('@reduxjs/toolkit');
const { QueryClient, QueryClientProvider, useQueryClient } = require('@tanstack/react-query');

const greeting = createSlice({ name: 'greeting', initialState: 'hello', reducers: {} });
const store = configureStore({ reducer: { greeting: greeting.reducer } });
function Greeting() {
  const text = useSelector((state) => state.greeting);
  const client = useQueryClient();
  return React.createElement('p', null, `${text} with ${client ? 'queries' : 'nothing'}`);
}
const html = renderToString(
  React.createElement(Provider, { store },
    React.createElement(QueryClientProvider, { client: new QueryClient() },
      React.createElement(Greeting))));
const reactSeenBy = (pkg) =>
  require.resolve('react', { paths: [require('path').dirname(require.resolve(pkg))] });
const copies = new Set(['react-dom', 'react-redux', '@tanstack/react-query'].map(reactSeenBy));
copies.add(require.resolve('react'));
console.log(html, copies.size);
"#;

#[test]
#[ignore = "needs registry.npmjs.org and GitHub; run with `make real-world`"]
fn react_renders_with_peer_dependent_libraries_sharing_one_react() {
    let world = World::new(&json!({
        "dependencies": {
            "react": "19.1.0",
            "react-dom": "19.1.0",
            "react-redux": "9.2.0",
            "@reduxjs/toolkit": "2.5.0",
            "@tanstack/react-query": "5.62.0",
        },
    }));

    world
        .craft()
        .arg("install")
        .assert()
        .success()
        .stderr(contains("wants peer").not());

    assert_eq!(
        world.node(RENDER_WITH_STORE_AND_QUERIES),
        "<p>hello with queries</p> 1\n"
    );
    assert!(
        world
            .virtual_store()
            .iter()
            .any(|entry| entry.starts_with("react-redux@9.2.0_"))
    );
}

#[test]
#[ignore = "needs registry.npmjs.org and GitHub; run with `make real-world`"]
fn warns_when_a_peer_range_is_not_met() {
    let world = World::new(&json!({
        "dependencies": { "react": "17.0.2", "react-redux": "9.2.0" },
    }));

    world
        .craft()
        .arg("install")
        .assert()
        .success()
        .stderr(contains("react-redux@9.2.0 wants peer react@").and(contains("but gets 17.0.2")));
}

#[test]
#[ignore = "needs registry.npmjs.org and GitHub; run with `make real-world`"]
fn a_scaffolded_vite_project_installs_and_builds() {
    let world = World::new(&json!({}));

    world
        .craft()
        .args([
            "dlx",
            "create-vite@6.5.0",
            "app",
            "--template",
            "vanilla-ts",
        ])
        .assert()
        .success()
        .stdout(contains("craft install"));
    world.craft_in("app").arg("install").assert().success();
    world
        .craft_in("app")
        .args(["run", "build"])
        .assert()
        .success();

    assert!(world.path().join("app/dist/index.html").exists());
    let assets = std::fs::read_dir(world.path().join("app/dist/assets"))
        .expect("vite writes assets")
        .count();
    assert!(assets > 0);
}

#[test]
#[ignore = "needs registry.npmjs.org and GitHub; run with `make real-world`"]
fn a_vite_app_builds_with_a_workspace_library() {
    let world = World::new(&json!({
        "name": "acme",
        "private": true,
        "workspaces": ["apps/*", "packages/*"],
    }));
    write_react_library(&world);
    write_vite_app(&world);

    world
        .craft_in("apps/web")
        .arg("install")
        .assert()
        .success()
        .stderr(contains("wants peer").not());
    for member in ["packages/ui", "apps/web"] {
        world
            .craft_in(member)
            .args(["run", "build"])
            .assert()
            .success();
    }

    assert!(world.path().join("apps/web/dist/index.html").exists());
    let bundle = world.node(
        "const fs = require('fs'); const dir = 'apps/web/dist/assets/';
         console.log(fs.readdirSync(dir).map((file) => fs.readFileSync(dir + file, 'utf8')).join(''));",
    );
    assert!(bundle.contains("pressed from the library"));
    let react_copies = world.node(
        "const resolve = (dir) => require.resolve('react', { paths: [dir] });
         console.log(new Set(['./apps/web', './packages/ui'].map(resolve)).size);",
    );
    assert_eq!(react_copies, "1\n");
    assert_eq!(
        world.lockfile()["importers"]["apps/web"]["dependencies"]["@acme/ui"],
        json!({ "specifier": "workspace:^", "version": "workspace:packages/ui" })
    );
    world.craft().arg("ci").assert().success();
}

#[test]
#[ignore = "needs registry.npmjs.org and GitHub; run with `make real-world`"]
fn typescript_type_checks_through_its_bins() {
    let world = World::new(&json!({ "name": "typed" }));
    world
        .craft()
        .args(["add", "-D", "typescript@5.6.3", "@types/node@22.10.0"])
        .assert()
        .success();
    world.write(
        "index.ts",
        "import { join } from 'node:path';\nexport const where: string = join('a', 'b');\n",
    );

    world
        .craft()
        .args(["tsc", "--version"])
        .assert()
        .success()
        .stdout("Version 5.6.3\n");
    world
        .craft()
        .args(["exec", "tsc", "--noEmit", "--types", "node", "index.ts"])
        .assert()
        .success();

    world.write("broken.ts", "export const count: number = 'one';\n");
    world
        .craft()
        .args(["exec", "tsc", "--noEmit", "broken.ts"])
        .assert()
        .code(2)
        .stdout(contains("TS2322"));
}

fn write_react_library(world: &World) {
    world.write(
        "packages/ui/package.json",
        &json!({
            "name": "@acme/ui",
            "version": "1.0.0",
            "type": "module",
            "main": "dist/index.js",
            "types": "dist/index.d.ts",
            "scripts": { "build": "tsc" },
            "peerDependencies": { "react": "^19.0.0" },
            "devDependencies": {
                "@types/react": "19.1.0",
                "react": "19.1.0",
                "typescript": "5.6.3",
            },
        })
        .to_string(),
    );
    world.write(
        "packages/ui/tsconfig.json",
        &json!({
            "compilerOptions": {
                "declaration": true,
                "jsx": "react-jsx",
                "module": "esnext",
                "moduleResolution": "bundler",
                "outDir": "dist",
                "strict": true,
                "target": "es2022",
            },
            "include": ["src"],
        })
        .to_string(),
    );
    world.write(
        "packages/ui/src/index.tsx",
        "import { useState } from 'react';
export function Button() {
  const [pressed, setPressed] = useState(false);
  return <button onClick={() => setPressed(true)}>{pressed ? 'pressed from the library' : 'press'}</button>;
}
",
    );
}

fn write_vite_app(world: &World) {
    world.write(
        "apps/web/package.json",
        &json!({
            "name": "web",
            "private": true,
            "type": "module",
            "scripts": { "build": "vite build" },
            "dependencies": {
                "@acme/ui": "workspace:^",
                "react": "19.1.0",
                "react-dom": "19.1.0",
            },
            "devDependencies": { "@vitejs/plugin-react": "4.5.2", "vite": "6.3.5" },
        })
        .to_string(),
    );
    world.write(
        "apps/web/vite.config.js",
        "import react from '@vitejs/plugin-react';\nexport default { plugins: [react()] };\n",
    );
    world.write(
        "apps/web/index.html",
        "<div id=\"root\"></div><script type=\"module\" src=\"/src/main.jsx\"></script>\n",
    );
    world.write(
        "apps/web/src/main.jsx",
        "import { createRoot } from 'react-dom/client';
import { Button } from '@acme/ui';
createRoot(document.getElementById('root')).render(<Button />);
",
    );
}
