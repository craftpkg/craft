use predicates::prelude::{Predicate, PredicateBooleanExt, predicate};
use predicates::str::contains;
use serde_json::{Value, json};
use testkit::{MockRegistry, PackageFixture};

use crate::common::{Project, append_script, block_on, create_file_script, print_script};

/// Prints the name in the script's working directory's package.json, then `INIT_CWD` relative
/// to it.
const WHERE_SCRIPT: &str = "node -e \"const p = require('path'); console.log(require(p.resolve('package.json')).name, p.relative(process.cwd(), process.env.INIT_CWD).split(p.sep).join('/') || '.')\"";

fn acme_workspace(registry: &MockRegistry) -> Project {
    Project::workspace(
        registry,
        json!({
            "name": "acme",
            "private": true,
            "workspaces": ["apps/*", "packages/*"],
            "scripts": { "where": WHERE_SCRIPT },
        }),
        &[
            (
                "packages/ui",
                json!({ "name": "@acme/ui", "version": "1.0.0", "scripts": { "where": WHERE_SCRIPT } }),
            ),
            (
                "apps/web",
                json!({ "name": "web", "version": "1.0.0", "dependencies": { "@acme/ui": "workspace:^" } }),
            ),
        ],
    )
}

fn create_dir(project: &Project, dir: &str) {
    std::fs::create_dir_all(project.path().join(dir)).expect("create directory");
}

#[test]
fn runs_scripts_from_a_subdirectory_in_the_project_directory() {
    let registry = MockRegistry::start();
    let project = Project::new(
        &registry,
        json!({ "name": "app", "scripts": { "where": WHERE_SCRIPT } }),
    );
    create_dir(&project, "src/components");

    project
        .craft_in("src/components")
        .args(["run", "where"])
        .assert()
        .success()
        .stdout(contains("app src/components\n"));
}

#[test]
fn runs_a_member_script_in_the_member_directory() {
    let registry = MockRegistry::start();
    let project = acme_workspace(&registry);
    create_dir(&project, "packages/ui/src");

    project
        .craft_in("packages/ui/src")
        .args(["run", "where"])
        .assert()
        .success()
        .stdout(contains("@acme/ui src\n"));
    project
        .craft()
        .args(["run", "where"])
        .assert()
        .success()
        .stdout(contains("acme .\n"));
}

#[test]
fn runs_bins_in_the_directory_craft_started_in() {
    let registry = MockRegistry::start();
    registry.publish(
        PackageFixture::new("whereami", "1.0.0").bin("whereami", "cli.js").file(
            "cli.js",
            "#!/usr/bin/env node\nconsole.log('in', require('path').basename(process.cwd()));\n",
        ),
    );
    let project = Project::new(
        &registry,
        json!({ "dependencies": { "whereami": "1.0.0" } }),
    );
    project.craft().arg("install").assert().success();
    create_dir(&project, "src/deep");

    project
        .craft_in("src/deep")
        .arg("whereami")
        .assert()
        .success()
        .stdout(contains("in deep\n"));
    project
        .craft_in("src")
        .args(["exec", "whereami"])
        .assert()
        .success()
        .stdout(contains("in src\n"));
}

#[test]
fn installs_the_project_from_a_subdirectory() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = Project::new(&registry, json!({ "dependencies": { "ms": "^2.1.0" } }));
    create_dir(&project, "src");

    project.craft_in("src").arg("install").assert().success();

    assert!(project.path().join("craft.lock").is_file());
    assert!(project.path().join("node_modules/ms").exists());
    assert!(!project.path().join("src/node_modules").exists());
    assert!(!project.path().join("src/craft.lock").exists());
}

#[test]
fn init_creates_a_package_json_where_it_runs_even_inside_a_project() {
    let registry = MockRegistry::start();
    let project = acme_workspace(&registry);
    let root_manifest = project.read_file("package.json");
    create_dir(&project, "packages/new-lib");

    project
        .craft_in("packages/new-lib")
        .arg("init")
        .assert()
        .success();

    let created: Value = serde_json::from_str(&project.read_file("packages/new-lib/package.json"))
        .expect("package.json is valid JSON");
    assert_eq!(created["name"], "new-lib");
    assert_eq!(project.read_file("package.json"), root_manifest);
}

#[test]
fn members_use_the_registry_settings_of_the_workspace_root() {
    let public = MockRegistry::start();
    let company = MockRegistry::start();
    company.publish(PackageFixture::new("@corp/theme", "1.0.0"));
    let project = Project::workspace(
        &public,
        json!({ "name": "repo", "workspaces": ["packages/*"] }),
        &[(
            "packages/ui",
            json!({ "name": "ui", "dependencies": { "@corp/theme": "^1.0.0" } }),
        )],
    );
    project.write_file(".npmrc", &format!("@corp:registry={}\n", company.url()));

    project
        .craft_in("packages/ui")
        .arg("install")
        .assert()
        .success();

    assert!(
        company
            .requested_paths()
            .contains(&"/@corp/theme".to_string())
    );
    assert!(public.requested_paths().is_empty());
}

#[test]
fn a_project_outside_the_workspace_globs_stays_standalone() {
    let registry = MockRegistry::start();
    let project = acme_workspace(&registry);
    project.write_file(
        "examples/demo/package.json",
        &json!({ "name": "demo", "scripts": { "where": WHERE_SCRIPT } }).to_string(),
    );

    project
        .craft_in("examples/demo")
        .args(["run", "where"])
        .assert()
        .success()
        .stdout(contains("demo .\n"));
}

#[test]
fn reports_invalid_workspaces_patterns() {
    let registry = MockRegistry::start();
    let project = Project::workspace(
        &registry,
        json!({ "workspaces": ["../shared/*"] }),
        &[("packages/ui", json!({ "name": "ui" }))],
    );

    project
        .craft_in("packages/ui")
        .args(["run", "build"])
        .assert()
        .failure()
        .stderr(contains(
            "error: invalid workspaces pattern \"../shared/*\": patterns must stay inside the workspace",
        ));
}

#[test]
fn warns_when_workspaces_is_a_string() {
    let registry = MockRegistry::start();
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": "packages/*" }),
        &[("packages/ui", json!({ "name": "ui" }))],
    );

    project
        .craft()
        .arg("install")
        .assert()
        .success()
        .stderr(contains(
            "warning: ignoring \"workspaces\" in package.json: it must be an array of patterns, like [\"packages/*\"]",
        ));
}

#[test]
fn explains_a_workspace_dependency_outside_the_workspace() {
    let registry = MockRegistry::start();
    let project = Project::workspace(
        &registry,
        json!({
            "name": "repo",
            "workspaces": ["packages/*"],
            "dependencies": { "lib": "file:vendor/lib" },
        }),
        &[
            ("packages/ui", json!({ "name": "ui" })),
            (
                "vendor/lib",
                json!({ "name": "lib", "dependencies": { "ui": "workspace:*" } }),
            ),
        ],
    );

    project
        .craft()
        .arg("install")
        .assert()
        .failure()
        .stderr(contains(
            "ui@workspace:* can't be installed: workspace: only works in the packages of the workspace",
        ));
}

#[test]
fn installs_every_package_from_the_root_into_one_lockfile() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["packages/*"] }),
        &[
            (
                "packages/a",
                json!({ "name": "a", "dependencies": { "ms": "^2.1.0" } }),
            ),
            (
                "packages/b",
                json!({ "name": "b", "dependencies": { "ms": "^2.0.0" } }),
            ),
        ],
    );

    project.craft().arg("install").assert().success();

    assert_eq!(
        project
            .require_from("packages/a", "ms/package.json")
            .map(|ms| ms["version"].clone()),
        Ok(json!("2.1.3"))
    );
    assert!(project.path().join("packages/b/node_modules/ms").exists());
    let lockfile: Value =
        serde_json::from_str(&project.read_file("craft.lock")).expect("valid lockfile");
    assert!(lockfile["importers"]["packages/a"].is_object());
    assert!(lockfile["importers"]["packages/b"].is_object());
    let ms_requests = registry
        .requested_paths()
        .iter()
        .filter(|path| path.as_str() == "/ms")
        .count();
    assert_eq!(ms_requests, 1);
}

#[test]
fn installs_the_whole_workspace_from_a_member_directory() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["packages/*"] }),
        &[(
            "packages/a",
            json!({ "name": "a", "dependencies": { "ms": "^2.1.0" } }),
        )],
    );

    project
        .craft_in("packages/a")
        .arg("install")
        .assert()
        .success();

    assert!(project.path().join("craft.lock").is_file());
    assert!(!project.path().join("packages/a/craft.lock").exists());
    assert!(project.path().join("node_modules/.craft").is_dir());
    assert!(
        !project
            .path()
            .join("packages/a/node_modules/.craft")
            .exists()
    );
}

#[test]
fn links_workspace_dependencies_in_place() {
    let registry = MockRegistry::start();
    let project = acme_workspace(&registry);
    project.write_file(
        "packages/ui/index.js",
        "module.exports = { version: 'local' };\n",
    );

    project.craft().arg("install").assert().success();

    let link = project.path().join("apps/web/node_modules/@acme/ui");
    assert!(link.is_symlink());
    assert_eq!(
        project.require_from("apps/web", "@acme/ui"),
        Ok(json!({ "version": "local" }))
    );
    project.write_file(
        "packages/ui/index.js",
        "module.exports = { version: 'edited' };\n",
    );
    assert_eq!(
        project.require_from("apps/web", "@acme/ui"),
        Ok(json!({ "version": "edited" }))
    );
}

#[test]
fn rejects_a_workspace_range_the_local_version_misses() {
    let registry = MockRegistry::start();
    let project = Project::workspace(
        &registry,
        json!({ "workspaces": ["packages/*"] }),
        &[
            (
                "packages/ui",
                json!({ "name": "@acme/ui", "version": "1.4.0" }),
            ),
            (
                "packages/app",
                json!({ "name": "app", "dependencies": { "@acme/ui": "workspace:^2.0.0" } }),
            ),
        ],
    );

    project.craft().arg("install").assert().failure().stderr(
        contains("@acme/ui@workspace:^2.0.0 doesn't match packages/ui (1.4.0)")
            .and(contains("panicked").not()),
    );
}

#[test]
fn installs_the_same_from_the_root_a_member_and_a_plain_folder() {
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("ms", "2.1.3"))
        .publish(PackageFixture::new("debug", "4.4.0").dependency("ms", "^2.1.3"));
    let lockfiles = [".", "packages/a", "apps"].map(|start| {
        let project = Project::workspace(
            &registry,
            json!({ "name": "repo", "workspaces": ["apps/*", "packages/*"] }),
            &[
                (
                    "packages/a",
                    json!({ "name": "a", "version": "1.0.0", "dependencies": { "ms": "^2.1.0" } }),
                ),
                (
                    "packages/b",
                    json!({ "name": "b", "dependencies": { "a": "workspace:*", "debug": "^4.0.0" } }),
                ),
                ("packages/empty", json!({ "name": "empty" })),
            ],
        );
        create_dir(&project, "apps");

        project.craft_in(start).arg("install").assert().success();

        assert!(project.path().join("packages/a/node_modules/ms").exists());
        assert_eq!(
            project.require_from("packages/b", "debug").map(|debug| debug["version"].clone()),
            Ok(json!("4.4.0"))
        );
        assert!(!project.path().join("packages/empty/node_modules").exists());
        project.read_file("craft.lock")
    });

    assert_eq!(lockfiles[0], lockfiles[1]);
    assert_eq!(lockfiles[0], lockfiles[2]);
    let lockfile: Value = serde_json::from_str(&lockfiles[0]).expect("valid lockfile");
    assert_eq!(lockfile["lockfileVersion"], 2);
    let importers = lockfile["importers"].as_object().expect("importers");
    assert_eq!(
        importers.keys().collect::<Vec<_>>(),
        [".", "packages/a", "packages/b", "packages/empty"]
    );
    assert_eq!(
        lockfile["importers"]["packages/b"]["dependencies"]["a"],
        json!({ "specifier": "workspace:*", "version": "workspace:packages/a" })
    );
}

#[test]
fn runs_the_root_scripts_when_installing_from_a_member() {
    let registry = MockRegistry::start();
    let project = Project::workspace(
        &registry,
        json!({
            "name": "repo",
            "workspaces": ["packages/*"],
            "scripts": { "prepare": create_file_script("prepared") },
        }),
        &[("packages/a", json!({ "name": "a" }))],
    );

    project
        .craft_in("packages/a")
        .arg("install")
        .assert()
        .success();

    assert!(project.path().join("prepared").exists());
}

fn publish_react_through_undeclared_peers(registry: &MockRegistry) {
    registry
        .publish(PackageFixture::new("react", "18.3.1"))
        .publish(PackageFixture::new("react", "19.2.0"))
        .publish(
            PackageFixture::new("a", "1.0.0")
                .dependency("b", "^1.0.0")
                .file("index.js", "module.exports = require('b');\n"),
        )
        .publish(
            PackageFixture::new("b", "1.0.0")
                .peer_dependency("react", ">=18")
                .file(
                    "index.js",
                    "module.exports = require('react/package.json').version;\n",
                ),
        );
}

#[test]
fn members_get_their_own_peer_versions() {
    let registry = MockRegistry::start();
    publish_react_through_undeclared_peers(&registry);
    let member = |name: &str, react: &str| json!({ "name": name, "dependencies": { "a": "^1.0.0", "react": react } });
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["apps/*"] }),
        &[
            ("apps/web", member("web", "^18.0.0")),
            ("apps/admin", member("admin", "^19.0.0")),
        ],
    );

    project.craft().arg("install").assert().success();

    assert_eq!(project.require_from("apps/web", "a"), Ok(json!("18.3.1")));
    assert_eq!(project.require_from("apps/admin", "a"), Ok(json!("19.2.0")));
}

#[test]
fn reinstalling_keeps_a_lockfile_with_peers_from_importers_and_members() {
    let registry = MockRegistry::start();
    publish_react_through_undeclared_peers(&registry);
    registry.publish(PackageFixture::new("plugin", "1.0.0").peer_dependency("@acme/ui", "^1.0.0"));
    let member = |name: &str, react: &str| {
        json!({
            "name": name,
            "dependencies": {
                "a": "^1.0.0",
                "react": react,
                "plugin": "^1.0.0",
                "@acme/ui": "workspace:^",
            },
        })
    };
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["apps/*", "packages/*"] }),
        &[
            (
                "packages/ui",
                json!({ "name": "@acme/ui", "version": "1.0.0" }),
            ),
            ("apps/web", member("web", "^18.0.0")),
            ("apps/admin", member("admin", "^19.0.0")),
        ],
    );
    project.write_file(
        "packages/ui/index.js",
        "module.exports = { version: 'local' };\n",
    );
    project.craft().arg("install").assert().success();
    let locked = project.read_file("craft.lock");
    for key in [
        "a@1.0.0_react@18.3.1",
        "a@1.0.0_react@19.2.0",
        "plugin@1.0.0_@acme/ui@workspace:packages/ui",
    ] {
        assert!(locked.contains(&format!("\"{key}\": {{")), "{key}");
    }

    for dir in [".", "apps/web", "apps/admin"] {
        remove_dir(&project, &format!("{dir}/node_modules"));
    }
    project.craft().arg("install").assert().success();

    assert_eq!(project.read_file("craft.lock"), locked);
    assert_eq!(project.require_from("apps/web", "a"), Ok(json!("18.3.1")));
    assert_eq!(
        project
            .require_from("apps/admin", "plugin")
            .map(|plugin| plugin["dependencies"]["@acme/ui"].clone()),
        Ok(json!("local"))
    );
}

/// The packages in the virtual store, by the name of their folder.
fn store_entries(project: &Project) -> Vec<String> {
    let entries = std::fs::read_dir(project.path().join("node_modules/.craft"))
        .expect("virtual store exists")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned());
    let mut packages: Vec<String> = entries.filter(|name| name.contains('@')).collect();
    packages.sort();
    packages
}

fn locked_keys(project: &Project) -> Vec<String> {
    let lockfile = json_file(project, "craft.lock");
    let packages = lockfile["packages"].as_object().expect("locked packages");
    let mut keys: Vec<String> = packages.keys().cloned().collect();
    keys.sort();
    keys
}

#[test]
fn a_peers_unused_newest_version_never_changes_the_lockfile() {
    // `helper` gets `core` 1 from the member. The newest `core`, which only a first install
    // looks at, needs a `parser` that `core` 1 doesn't.
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("ms", "1.0.0"))
        .publish(PackageFixture::new("parser", "1.0.0"))
        .publish(PackageFixture::new("core", "1.0.0"))
        .publish(PackageFixture::new("core", "2.0.0").dependency("traverse", "^1.0.0"))
        .publish(PackageFixture::new("traverse", "1.0.0").peer_dependency("parser", "*"))
        .publish(PackageFixture::new("helper", "1.0.0").peer_dependency("core", "*"))
        .publish(
            PackageFixture::new("polyfill", "1.0.0")
                .dependency("helper", "^1.0.0")
                .peer_dependency("core", "*"),
        )
        .publish(PackageFixture::new("preset", "1.0.0").dependency("polyfill", "^1.0.0"));
    let dependencies = json!({ "core": "^1.0.0", "parser": "^1.0.0", "preset": "^1.0.0" });
    let project = Project::workspace(
        &registry,
        repo_json(json!({})),
        &[
            ("packages/a", manifest_with("a", dependencies)),
            ("packages/b", manifest_with("b", json!({}))),
        ],
    );
    project.craft().arg("install").assert().success();
    let first = project.read_file("craft.lock");
    let first_keys = locked_keys(&project);
    assert_eq!(
        first_keys,
        [
            "core@1.0.0",
            "helper@1.0.0_core@1.0.0",
            "parser@1.0.0",
            "polyfill@1.0.0_core@1.0.0",
            "preset@1.0.0_core@1.0.0",
        ]
    );

    for dir in [".", "packages/a", "packages/b"] {
        remove_dir(&project, &format!("{dir}/node_modules"));
    }
    project.craft().arg("install").assert().success();
    assert_eq!(project.read_file("craft.lock"), first);

    project.craft().arg("ci").assert().success();
    assert_eq!(project.read_file("craft.lock"), first);
    assert_eq!(store_entries(&project), first_keys);

    project
        .craft_in("packages/b")
        .args(["add", "ms"])
        .assert()
        .success();
    let mut keys_with_ms = first_keys;
    keys_with_ms.insert(2, "ms@1.0.0".to_string());
    assert_eq!(locked_keys(&project), keys_with_ms);
}

#[test]
fn reuses_the_version_another_member_locked() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("react", "19.1.0"));
    let with_react = |name: &str| json!({ "name": name, "dependencies": { "react": "^19.0.0" } });
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["packages/*"] }),
        &[
            ("packages/a", with_react("a")),
            ("packages/b", json!({ "name": "b" })),
        ],
    );
    project.craft().arg("install").assert().success();
    let locked = project.read_file("craft.lock");
    registry.publish(PackageFixture::new("react", "19.2.0"));
    project.write_file("packages/b/package.json", &with_react("b").to_string());

    for _ in 0..5 {
        project.write_file("craft.lock", &locked);
        for dir in [".", "packages/a", "packages/b"] {
            remove_dir(&project, &format!("{dir}/node_modules"));
        }

        project.craft().arg("install").assert().success();

        for member in ["packages/a", "packages/b"] {
            assert_eq!(
                project
                    .require_from(member, "react")
                    .map(|react| react["version"].clone()),
                Ok(json!("19.1.0"))
            );
        }
    }
}

#[test]
fn installs_after_only_a_member_changed() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["packages/*"] }),
        &[("packages/a", json!({ "name": "a" }))],
    );
    project.craft().arg("install").assert().success();
    project
        .craft()
        .arg("install")
        .assert()
        .success()
        .stdout(contains("Already up to date"));

    project.write_file(
        "packages/a/package.json",
        &json!({ "name": "a", "dependencies": { "ms": "^2.0.0" } }).to_string(),
    );
    project.write_file(
        "packages/b/package.json",
        &json!({ "name": "b" }).to_string(),
    );
    project
        .craft()
        .arg("install")
        .assert()
        .success()
        .stdout(contains("packages/a\n+ ms 2.1.3\n").and(contains("packages/b").not()));

    assert!(project.path().join("packages/a/node_modules/ms").exists());
    let lockfile: Value =
        serde_json::from_str(&project.read_file("craft.lock")).expect("valid lockfile");
    assert_eq!(lockfile["importers"]["packages/b"], json!({}));
}

#[test]
fn reports_changes_under_each_members_path() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = acme_workspace(&registry);
    project.write_file(
        "package.json",
        &json!({
            "name": "acme",
            "workspaces": ["apps/*", "packages/*"],
            "devDependencies": { "ms": "^2.0.0" },
        })
        .to_string(),
    );

    project.craft().arg("install").assert().success().stdout(
        contains("+ ms 2.1.3 (dev)\napps/web\n+ @acme/ui (workspace: packages/ui)\n")
            .and(contains("packages/ui\n").not()),
    );
}

#[test]
fn links_an_unbuilt_member_bin_and_keeps_it() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["apps/*", "packages/*"] }),
        &[
            (
                "packages/ui",
                json!({ "name": "@acme/ui", "version": "1.0.0", "bin": { "ui": "dist/cli.js" } }),
            ),
            (
                "apps/web",
                json!({ "name": "web", "dependencies": { "@acme/ui": "workspace:^" } }),
            ),
        ],
    );
    project.craft().arg("install").assert().success();
    project.write_file(
        "package.json",
        &json!({
            "name": "repo",
            "workspaces": ["apps/*", "packages/*"],
            "dependencies": { "ms": "^2.0.0" },
        })
        .to_string(),
    );
    project
        .craft()
        .arg("install")
        .assert()
        .success()
        .stdout(contains("Already up to date").not());

    write_executable(&project, "packages/ui/dist/cli.js", "ui runs");

    project
        .craft_in("apps/web")
        .arg("ui")
        .assert()
        .success()
        .stdout(contains("ui runs\n"));
}

#[test]
fn removes_the_link_and_bin_of_a_member_no_longer_used() {
    let registry = MockRegistry::start();
    let web = |dependencies: Value| json!({ "name": "web", "dependencies": dependencies });
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["apps/*", "packages/*"] }),
        &[
            (
                "packages/ui",
                json!({ "name": "@acme/ui", "version": "1.0.0", "bin": "cli.js" }),
            ),
            ("apps/web", web(json!({ "@acme/ui": "workspace:^" }))),
        ],
    );
    write_executable(&project, "packages/ui/cli.js", "ui runs");
    project.craft().arg("install").assert().success();
    assert!(!missing(&project, "apps/web/node_modules/@acme/ui"));

    project.write_file("apps/web/package.json", &web(json!({})).to_string());
    project.craft().arg("install").assert().success();

    assert!(missing(&project, "apps/web/node_modules/@acme"));
    let bins = block_on(fsutil::bin_names(
        &project.path().join("apps/web/node_modules/.bin"),
    ))
    .expect("bins are readable");
    assert!(bins.is_empty(), "{bins:?}");
    assert!(project.path().join("packages/ui/cli.js").exists());
}

/// Windows links directories with junctions, which are always absolute.
#[cfg(unix)]
#[test]
fn keeps_working_after_the_repository_moves() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["apps/*", "packages/*"] }),
        &[
            (
                "packages/ui",
                json!({ "name": "@acme/ui", "version": "1.0.0" }),
            ),
            (
                "apps/web",
                json!({
                    "name": "web",
                    "dependencies": { "@acme/ui": "workspace:^", "ms": "^2.0.0" },
                }),
            ),
        ],
    );
    project.write_file("packages/ui/index.js", "module.exports = 'local';\n");
    project.craft().arg("install").assert().success();

    let elsewhere = tempfile::tempdir().expect("tempdir");
    let moved = elsewhere.path().join("moved");
    std::fs::rename(project.path(), &moved).expect("move the repository");

    let web = moved.join("apps/web");
    let web = web.to_str().expect("UTF-8 path");
    assert_eq!(project.require_from(web, "@acme/ui"), Ok(json!("local")));
    assert_eq!(
        project
            .require_from(web, "ms")
            .map(|ms| ms["version"].clone()),
        Ok(json!("2.1.3"))
    );
}

#[cfg(unix)]
#[test]
fn replaces_an_npm_layout() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = acme_workspace(&registry);
    project.write_file(
        "packages/ui/package.json",
        &json!({ "name": "@acme/ui", "version": "1.0.0", "dependencies": { "ms": "^2.0.0" } })
            .to_string(),
    );
    create_dir(&project, "node_modules/@acme");
    std::os::unix::fs::symlink(
        "../../packages/ui",
        project.path().join("node_modules/@acme/ui"),
    )
    .expect("link as npm does");
    project.write_file(
        "packages/ui/node_modules/ms/package.json",
        &json!({ "name": "ms", "version": "1.0.0" }).to_string(),
    );

    project.craft().arg("install").assert().success();

    assert_eq!(
        project
            .require_from("packages/ui", "ms/package.json")
            .map(|ms| ms["version"].clone()),
        Ok(json!("2.1.3"))
    );
    assert!(missing(&project, "node_modules/@acme/ui"));
    assert!(project.path().join("packages/ui/package.json").exists());
}

#[test]
fn installs_members_in_folders_with_spaces() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["apps/*", "packages/*"] }),
        &[
            (
                "packages/my ui",
                json!({
                    "name": "@acme/ui",
                    "version": "1.0.0",
                    "bin": "cli.js",
                    "dependencies": { "ms": "^2.0.0" },
                }),
            ),
            (
                "apps/web",
                json!({ "name": "web", "dependencies": { "@acme/ui": "^1.0.0" } }),
            ),
        ],
    );
    project.write_file(
        "packages/my ui/index.js",
        "module.exports = require('ms');\n",
    );
    write_executable(&project, "packages/my ui/cli.js", "ui runs");

    project
        .craft_in("packages/my ui")
        .arg("install")
        .assert()
        .success();

    assert_eq!(
        project
            .require_from("apps/web", "@acme/ui")
            .map(|ms| ms["version"].clone()),
        Ok(json!("2.1.3"))
    );
    project
        .craft_in("apps/web")
        .arg("ui")
        .assert()
        .success()
        .stdout(contains("ui runs\n"));
    let lockfile: Value =
        serde_json::from_str(&project.read_file("craft.lock")).expect("valid lockfile");
    assert_eq!(
        lockfile["importers"]["apps/web"]["dependencies"]["@acme/ui"]["version"],
        "workspace:packages/my ui"
    );
    assert!(lockfile["importers"]["packages/my ui"].is_object());
}

#[test]
fn removes_a_members_own_virtual_store() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = Project::new(
        &registry,
        json!({ "name": "repo", "workspaces": ["packages/*"] }),
    );
    for name in ["a", "b"] {
        let dir = format!("packages/{name}");
        project.write_file(
            &format!("{dir}/package.json"),
            &json!({ "name": name, "dependencies": { "ms": "^2.0.0" } }).to_string(),
        );
        project.write_file(&format!("{dir}/node_modules/.craft/state"), "old");
        project.write_file(&format!("{dir}/node_modules/.cache/tool"), "kept");
    }

    project.craft().arg("install").assert().success();

    for dir in ["packages/a", "packages/b"] {
        assert!(missing(&project, &format!("{dir}/node_modules/.craft")));
        assert!(!missing(
            &project,
            &format!("{dir}/node_modules/.cache/tool")
        ));
        assert!(project.require_from(dir, "ms").is_ok());
    }
}

#[test]
fn installs_a_nested_workspace_on_its_own() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = Project::workspace(
        &registry,
        json!({ "name": "outer", "workspaces": ["packages/**"] }),
        &[
            ("packages/a", json!({ "name": "a" })),
            (
                "packages/inner",
                json!({ "name": "inner", "workspaces": ["libs/*"] }),
            ),
            (
                "packages/inner/libs/x",
                json!({ "name": "x", "dependencies": { "ms": "^2.0.0" } }),
            ),
        ],
    );

    project
        .craft()
        .arg("install")
        .assert()
        .success()
        .stderr(contains("packages/inner is its own workspace"));
    let outer = project.read_file("craft.lock");
    assert!(outer.contains("packages/a"));
    assert!(!outer.contains("packages/inner"));
    assert!(missing(&project, "packages/inner/craft.lock"));

    project
        .craft_in("packages/inner")
        .arg("install")
        .assert()
        .success();
    assert!(
        project
            .read_file("packages/inner/craft.lock")
            .contains("libs/x")
    );
    assert!(project.require_from("packages/inner/libs/x", "ms").is_ok());
    assert_eq!(project.read_file("craft.lock"), outer);
}

#[test]
fn warns_about_member_cycles() {
    let registry = MockRegistry::start();
    let depends_on =
        |name: &str, other: &str| json!({ "name": name, "dependencies": { other: "workspace:*" } });
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["packages/*"] }),
        &[
            ("packages/a", depends_on("a", "b")),
            ("packages/b", depends_on("b", "a")),
        ],
    );

    project
        .craft()
        .arg("install")
        .assert()
        .success()
        .stderr(contains("packages/a → packages/b → packages/a"));
}

#[test]
fn skips_an_optional_dependency_on_a_missing_member() {
    let registry = MockRegistry::start();
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["packages/*"] }),
        &[(
            "packages/a",
            json!({ "name": "a", "optionalDependencies": { "gone": "workspace:*" } }),
        )],
    );

    project
        .craft()
        .arg("install")
        .assert()
        .success()
        .stderr(contains(
            "skipping optional dependency gone@workspace:* of packages/a: gone@workspace:* is not a package in this workspace",
        ));
}

#[test]
fn resolves_relative_paths_from_the_member_that_lists_them() {
    let registry = MockRegistry::start();
    let with_lib = |name: &str| {
        json!({
            "name": name,
            "dependencies": { "copied": "file:./libs/copied", "linked": "link:./libs/linked" },
        })
    };
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["packages/*"] }),
        &[("packages/a", with_lib("a")), ("packages/b", with_lib("b"))],
    );
    for member in ["a", "b"] {
        for lib in ["copied", "linked"] {
            let dir = format!("packages/{member}/libs/{lib}");
            project.write_file(
                &format!("{dir}/package.json"),
                &json!({ "name": lib, "version": "1.0.0" }).to_string(),
            );
            project.write_file(
                &format!("{dir}/index.js"),
                &format!("module.exports = '{member} {lib}';\n"),
            );
        }
    }

    project
        .craft_in("packages/a")
        .arg("install")
        .assert()
        .success();

    for member in ["a", "b"] {
        for lib in ["copied", "linked"] {
            assert_eq!(
                project.require_from(&format!("packages/{member}"), lib),
                Ok(json!(format!("{member} {lib}")))
            );
        }
    }
    let lockfile = project.read_file("craft.lock");
    assert!(lockfile.contains("copied@file:packages/b/libs/copied"));
}

/// `ui`, which needs `ms`, and the web app that depends on it.
#[cfg(unix)]
fn ui_and_web(registry: &MockRegistry, root_dependencies: Value) -> Project {
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = Project::workspace(
        registry,
        json!({
            "name": "repo",
            "workspaces": ["apps/*", "packages/*"],
            "dependencies": root_dependencies,
        }),
        &[
            (
                "packages/ui",
                json!({ "name": "@acme/ui", "version": "1.0.0", "dependencies": { "ms": "^2.0.0" } }),
            ),
            (
                "apps/web",
                json!({
                    "name": "web",
                    "version": "1.0.0",
                    "dependencies": { "@acme/ui": "workspace:*", "ms": "^2.0.0" },
                }),
            ),
        ],
    );
    project.write_file(
        "packages/ui/index.js",
        "module.exports = 'ui with ms ' + require('ms').version;\n",
    );
    project
}

#[cfg(unix)]
fn symlink(project: &Project, target: &str, link: &str) {
    let link = project.path().join(link);
    std::fs::create_dir_all(link.parent().expect("link has a parent")).expect("create parent");
    std::os::unix::fs::symlink(target, link).expect("create symlink");
}

#[cfg(unix)]
fn assert_loads_ui(project: &Project, dir: &str) {
    assert_eq!(
        project.require_from(dir, "@acme/ui"),
        Ok(json!("ui with ms 2.1.3")),
        "from {dir}"
    );
}

#[cfg(unix)]
#[test]
fn a_symlinked_scope_folder_never_costs_a_member_its_files() {
    let registry = MockRegistry::start();
    for (dir, target, root_dependencies) in [
        ("apps/web", "../../../packages", json!({})),
        (".", "../packages", json!({ "@acme/ui": "workspace:*" })),
    ] {
        let project = ui_and_web(&registry, root_dependencies);
        let scope = format!("{dir}/node_modules/@acme");
        symlink(&project, target, &scope);

        project.craft().arg("install").assert().success();

        assert!(project.path().join("packages/ui/index.js").is_file());
        assert!(!project.path().join(&scope).is_symlink());
        assert_loads_ui(&project, dir);
        assert_loads_ui(&project, "apps/web");
    }
}

#[cfg(unix)]
#[test]
fn a_symlinked_scope_folder_never_costs_a_linked_package_its_files() {
    let registry = MockRegistry::start();
    let project = Project::new(
        &registry,
        json!({ "name": "app", "dependencies": { "@acme/ui": "link:./packages/ui" } }),
    );
    project.write_file("packages/ui/package.json", r#"{ "name": "@acme/ui" }"#);
    project.write_file("packages/ui/index.js", "module.exports = 'kept';\n");
    symlink(&project, "../packages", "node_modules/@acme");

    project.craft().arg("install").assert().success();

    assert!(project.path().join("packages/ui/index.js").is_file());
    assert_eq!(project.require("@acme/ui"), Ok(json!("kept")));
}

#[cfg(unix)]
#[test]
fn a_symlinked_bin_folder_keeps_its_files() {
    let registry = MockRegistry::start();
    let ui_bin = |dependencies: Value| {
        Project::workspace(
            &registry,
            json!({ "name": "repo", "workspaces": ["apps/*", "packages/*"] }),
            &[
                (
                    "packages/ui",
                    json!({ "name": "ui", "version": "1.0.0", "bin": { "tool": "cli.js" } }),
                ),
                (
                    "apps/web",
                    json!({ "name": "web", "dependencies": dependencies }),
                ),
            ],
        )
    };
    for dependencies in [json!({ "ui": "workspace:*" }), json!({})] {
        let project = ui_bin(dependencies);
        project.write_file("packages/ui/cli.js", "#!/usr/bin/env node\n");
        project.write_file("tools/tool", "mine");
        symlink(&project, "../../../tools", "apps/web/node_modules/.bin");

        project.craft().arg("install").assert().success();

        assert_eq!(project.read_file("tools/tool"), "mine");
        assert!(!project.path().join("tools/tool").is_symlink());
    }
}

#[cfg(unix)]
#[test]
fn refuses_to_replace_a_member_through_a_symlinked_root_node_modules() {
    let registry = MockRegistry::start();
    let project = Project::workspace(
        &registry,
        json!({
            "name": "repo",
            "workspaces": ["packages/*"],
            "dependencies": { "ui": "workspace:*" },
        }),
        &[("packages/ui", json!({ "name": "ui", "version": "1.0.0" }))],
    );
    project.write_file("packages/ui/index.js", "module.exports = 'kept';\n");
    symlink(&project, "packages", "node_modules");

    project
        .craft()
        .arg("install")
        .assert()
        .failure()
        .stderr(contains("refusing to delete").and(contains("packages/ui")));

    assert!(project.path().join("packages/ui/index.js").is_file());
}

#[cfg(unix)]
#[test]
fn remove_replaces_a_symlinked_scope_instead_of_following_it() {
    let registry = MockRegistry::start();
    let member = Project::workspace(
        &registry,
        json!({
            "name": "repo",
            "workspaces": ["packages/*"],
            "dependencies": { "@acme/button": "workspace:*" },
        }),
        &[(
            "packages/Button",
            json!({ "name": "@acme/button", "version": "1.0.0" }),
        )],
    );
    let linked = Project::new(
        &registry,
        json!({ "name": "app", "dependencies": { "@acme/button": "link:./packages/Button" } }),
    );
    linked.write_file(
        "packages/Button/package.json",
        r#"{ "name": "@acme/button" }"#,
    );
    for project in [member, linked] {
        project.write_file("packages/Button/index.js", "module.exports = 'kept';\n");
        symlink(&project, "../packages", "node_modules/@acme");

        project
            .craft()
            .args(["remove", "@acme/button"])
            .assert()
            .success();

        assert!(project.path().join("packages/Button/index.js").is_file());
        assert!(!project.path().join("node_modules/@acme").is_symlink());
        assert!(!project.read_file("package.json").contains("@acme/button"));
    }
}

#[cfg(unix)]
#[test]
fn remove_never_deletes_a_link_target_in_the_home_directory() {
    let registry = MockRegistry::start();
    let project = Project::new(
        &registry,
        json!({ "name": "app", "dependencies": { "ui": "link:~/libs/ui" } }),
    );
    // Tests run craft with its own home as `HOME`.
    let libs = project.craft_home().join("libs");
    std::fs::create_dir_all(libs.join("ui")).expect("create the library");
    std::fs::write(libs.join("ui/index.js"), "").expect("write the library");
    symlink(&project, libs.to_str().expect("UTF-8 path"), "node_modules");

    project
        .craft()
        .args(["remove", "ui"])
        .assert()
        .failure()
        .stderr(contains("refusing to delete"));

    assert!(libs.join("ui/index.js").is_file());
}

#[test]
fn remove_stops_when_a_member_cannot_be_read() {
    let registry = MockRegistry::start();
    let project = acme_workspace(&registry);
    project.craft().arg("install").assert().success();
    project.write_file("packages/ui/package.json", "{ broken");

    project
        .craft()
        .args(["remove", "left"])
        .assert()
        .failure()
        .stderr(names_file("packages/ui/package.json"));
}

#[test]
fn a_member_listing_an_invalid_name_is_named() {
    let registry = MockRegistry::start();
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["packages/*"] }),
        &[(
            "packages/a",
            json!({ "name": "a", "optionalDependencies": { "../../a": "workspace:*" } }),
        )],
    );

    project
        .craft()
        .arg("install")
        .assert()
        .failure()
        .stderr(contains(
            "invalid package name \"../../a\" in the dependencies of packages/a/package.json",
        ));

    assert!(project.path().join("packages/a/package.json").is_file());
}

#[cfg(unix)]
#[test]
fn ci_explains_a_source_inside_node_modules() {
    let registry = MockRegistry::start();
    let project = Project::new(
        &registry,
        json!({ "name": "app", "dependencies": { "lib": "file:./node_modules/vendored" } }),
    );
    project.write_file("node_modules/vendored/package.json", r#"{ "name": "lib" }"#);
    lock_vendored_lib(&project, &["."], ".");

    project.craft().arg("ci").assert().failure().stderr(
        contains("refusing to delete")
            .and(contains("move a file: or link: source out of node_modules")),
    );

    assert!(
        project
            .path()
            .join("node_modules/vendored/package.json")
            .is_file()
    );
}

#[cfg(unix)]
#[test]
fn a_symlinked_virtual_store_keeps_the_files_it_points_at() {
    let registry = MockRegistry::start();
    let project = ui_and_web(&registry, json!({ "ms": "^2.0.0" }));
    project.write_file("notes/draft/text.md", "mine");
    project.write_file("notes/state", "mine too");
    symlink(&project, "../notes", "node_modules/.craft");

    project.craft().arg("install").assert().success();

    assert_eq!(project.read_file("notes/draft/text.md"), "mine");
    assert_eq!(project.read_file("notes/state"), "mine too");
    assert_loads_ui(&project, "apps/web");
}

#[cfg(unix)]
#[test]
fn a_member_sharing_the_roots_node_modules_gets_its_own() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("left", "1.0.0"));
    let project = ui_and_web(&registry, json!({ "left": "^1.0.0" }));
    project.write_file("packages/bare/package.json", r#"{ "name": "bare" }"#);
    create_dir(&project, "node_modules");
    for member in ["apps/web", "packages/bare"] {
        symlink(
            &project,
            "../../node_modules",
            &format!("{member}/node_modules"),
        );
    }

    for attempt in 1..=2 {
        project.craft().arg("install").assert().success();

        assert!(project.require("left").is_ok(), "install {attempt}");
        assert_loads_ui(&project, "apps/web");
        assert!(!project.path().join("apps/web/node_modules").is_symlink());
        std::fs::remove_file(project.path().join("node_modules/.craft/state"))
            .expect("make the next install do its work again");
    }
}

#[cfg(unix)]
#[test]
fn a_root_sharing_a_members_node_modules_gets_its_own() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("left", "1.0.0"));
    let project = ui_and_web(&registry, json!({ "left": "^1.0.0" }));
    create_dir(&project, "apps/web/node_modules");
    symlink(&project, "apps/web/node_modules", "node_modules");

    project.craft().arg("install").assert().success();

    assert!(project.require("left").is_ok());
    assert_loads_ui(&project, "apps/web");
}

#[cfg(unix)]
#[test]
fn links_members_that_are_symlinks_in_both_directions() {
    let registry = MockRegistry::start();
    let outside = tempfile::tempdir().expect("tempdir");
    let outside_dir = outside.path().join("deep/er/place");
    for real_parent in [None, Some(outside_dir)] {
        for symlinked in ["apps/web", "packages/ui"] {
            let project = ui_and_web(&registry, json!({}));
            project.write_file(
                "packages/top/package.json",
                r#"{ "name": "top", "dependencies": { "web": "workspace:*" } }"#,
            );
            project.write_file(
                "apps/web/index.js",
                "module.exports = require('@acme/ui');\n",
            );
            let real = real_parent
                .clone()
                .unwrap_or_else(|| project.path().join("vendor/deep"))
                .join(symlinked);
            std::fs::create_dir_all(real.parent().expect("parent")).expect("create parent");
            std::fs::rename(project.path().join(symlinked), &real).expect("move the member");
            symlink(&project, real.to_str().expect("UTF-8 path"), symlinked);

            for _ in 0..2 {
                project.craft().arg("install").assert().success();

                assert_loads_ui(&project, "apps/web");
                assert_eq!(
                    project.require_from("packages/top", "web"),
                    Ok(json!("ui with ms 2.1.3")),
                    "{symlinked} in {}",
                    real.display()
                );
                std::fs::remove_file(project.path().join("node_modules/.craft/state"))
                    .expect("make the next install do its work again");
            }
        }
    }
}

#[test]
fn drops_an_unbuilt_bin_the_member_no_longer_declares() {
    let registry = MockRegistry::start();
    let ui = |bin: &str| json!({ "name": "ui", "version": "1.0.0", "bin": { bin: "dist/cli.js" } });
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["apps/*", "packages/*"] }),
        &[
            ("packages/ui", ui("old")),
            (
                "apps/web",
                json!({ "name": "web", "dependencies": { "ui": "workspace:*" } }),
            ),
        ],
    );
    project.craft().arg("install").assert().success();
    project.write_file("packages/ui/package.json", &ui("new").to_string());

    project.craft().arg("install").assert().success();

    assert_eq!(bins_of_web(&project), ["new"]);
}

#[test]
fn installs_again_when_a_linked_members_bins_change() {
    let registry = MockRegistry::start();
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["apps/*", "packages/*"] }),
        &[
            ("packages/ui", json!({ "name": "ui" })),
            (
                "apps/web",
                json!({ "name": "web", "dependencies": { "ui": "workspace:../../packages/ui" } }),
            ),
        ],
    );
    for file in ["cli.js", "scripts/lint", "tools/deploy"] {
        write_executable(&project, &format!("packages/ui/{file}"), "ran");
    }
    let is_up_to_date = contains("Already up to date");
    let install = || project.craft().arg("install").assert().success();
    install();

    for (manifest, bins) in [
        (json!({ "name": "ui", "bin": { "old": "cli.js" } }), "old"),
        (json!({ "name": "ui", "bin": { "new": "cli.js" } }), "new"),
        (json!({ "name": "ui", "bin": "cli.js" }), "ui"),
        (json!({ "name": "kit", "bin": "cli.js" }), "kit"),
        (
            json!({ "name": "kit", "directories": { "bin": "scripts" } }),
            "lint",
        ),
        (
            json!({ "name": "kit", "directories": { "bin": "tools" } }),
            "deploy",
        ),
    ] {
        project.write_file("packages/ui/package.json", &manifest.to_string());

        install().stdout(is_up_to_date.clone().not());

        assert_eq!(bins_of_web(&project), [bins], "{manifest}");
        install().stdout(is_up_to_date.clone());
    }
}

#[test]
fn a_bin_of_a_member_nothing_links_to_needs_no_install() {
    let registry = MockRegistry::start();
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["apps/*"] }),
        &[("apps/web", json!({ "name": "web" }))],
    );
    project.craft().arg("install").assert().success();
    project.write_file(
        "apps/web/package.json",
        &json!({ "name": "web", "bin": "cli.js" }).to_string(),
    );

    project
        .craft()
        .arg("install")
        .assert()
        .success()
        .stdout(contains("Already up to date"));
}

#[cfg(unix)]
#[test]
fn says_how_to_run_a_bin_that_is_not_executable() {
    let registry = MockRegistry::start();
    for (dir, quote) in [("packages/ui", ""), ("packages/my ui", "'")] {
        let project = Project::workspace(
            &registry,
            json!({ "name": "repo", "workspaces": ["apps/*", "packages/*"] }),
            &[
                (dir, json!({ "name": "ui", "bin": "dist/cli.js" })),
                (
                    "apps/web",
                    json!({ "name": "web", "dependencies": { "ui": "workspace:*" } }),
                ),
            ],
        );
        project.craft().arg("install").assert().success();
        project.write_file(&format!("{dir}/dist/cli.js"), "#!/usr/bin/env node\n");
        let file = project.path().join(dir).join("dist/cli.js");
        set_mode(&file, 0o644);
        let file = file.canonicalize().expect("the bin was built");

        for args in [&["ui"][..], &["exec", "ui"]] {
            project
                .craft_in("apps/web")
                .args(args)
                .assert()
                .failure()
                .stderr(format!(
                    "error: ui isn't executable; run \"chmod +x {quote}{}{quote}\" or let the package's build set it\n",
                    file.display()
                ));
        }
    }
}

/// The names in `apps/web/node_modules/.bin`.
fn bins_of_web(project: &Project) -> Vec<String> {
    let bin_dir = project.path().join("apps/web/node_modules/.bin");
    block_on(fsutil::bin_names(&bin_dir)).expect("bins are readable")
}

fn manifest_with(name: &str, dependencies: Value) -> Value {
    json!({ "name": name, "dependencies": dependencies })
}

fn repo_json(dependencies: Value) -> Value {
    json!({
        "name": "repo",
        "workspaces": ["apps/*", "packages/*"],
        "dependencies": dependencies,
    })
}

#[test]
fn frozen_installs_name_the_member_that_changed() {
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("react", "18.3.1"))
        .publish(PackageFixture::new("ms", "2.1.3"));
    let project = Project::workspace(
        &registry,
        repo_json(json!({ "ms": "^2.0.0" })),
        &[
            (
                "apps/web",
                manifest_with("web", json!({ "react": "^18.0.0" })),
            ),
            ("packages/a", manifest_with("a", json!({ "ms": "^2.0.0" }))),
        ],
    );
    project.craft().arg("install").assert().success();
    let changed = [
        ("package.json", repo_json(json!({ "ms": "^2.1.0" }))),
        (
            "apps/web/package.json",
            manifest_with("web", json!({ "react": "^19.2.0" })),
        ),
        ("packages/a/package.json", manifest_with("a", json!({}))),
    ];
    for (path, manifest) in changed {
        project.write_file(path, &manifest.to_string());
    }

    project
        .craft_in("packages/a")
        .args(["install", "--frozen-lockfile"])
        .assert()
        .failure()
        .stderr(contains(
            "craft.lock is out of date with package.json: ms (^2.1.0 in package.json, ^2.0.0 in craft.lock), apps/web: react (^19.2.0 in package.json, ^18.0.0 in craft.lock), packages/a: ms (not in package.json); run",
        ));
}

#[test]
fn frozen_installs_notice_added_and_removed_members() {
    let registry = MockRegistry::start();
    let project = Project::workspace(
        &registry,
        repo_json(json!({})),
        &[("packages/old", json!({ "name": "old" }))],
    );
    project.craft().arg("install").assert().success();
    remove_dir(&project, "packages/old");
    project.write_file(
        "packages/new/package.json",
        &manifest_with("new", json!({ "ms": "^2.0.0" })).to_string(),
    );

    project.craft().arg("ci").assert().failure().stderr(contains(
        "package.json: packages/new is not in craft.lock, packages/old is not in the workspace; run",
    ));
}

#[test]
fn frozen_installs_notice_a_member_version_change() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("@acme/ui", "1.5.0"));
    let ui = |version: &str| json!({ "name": "@acme/ui", "version": version }).to_string();
    let project = Project::workspace(
        &registry,
        repo_json(json!({})),
        &[
            (
                "apps/docs",
                manifest_with("docs", json!({ "@acme/ui": "workspace:^1.0.0" })),
            ),
            (
                "apps/web",
                manifest_with("web", json!({ "@acme/ui": "^1.0.0" })),
            ),
        ],
    );
    project.write_file("packages/ui/package.json", &ui("1.0.0"));
    project.craft().arg("install").assert().success();
    assert!(registry.requested_paths().is_empty());

    project.write_file("packages/ui/package.json", &ui("2.0.0"));
    project.craft().arg("ci").assert().failure().stderr(
        contains("apps/docs: @acme/ui@workspace:^1.0.0 doesn't match packages/ui (2.0.0), ").and(
            contains(
                "apps/web: @acme/ui (^1.0.0 now means the registry's, packages/ui in craft.lock)",
            ),
        ),
    );

    remove_dir(&project, "apps/docs");
    project
        .craft()
        .arg("install")
        .assert()
        .success()
        .stdout(contains("Already up to date").not());
    assert_eq!(
        project
            .require_from("apps/web", "@acme/ui")
            .map(|ui| ui["version"].clone()),
        Ok(json!("1.5.0"))
    );
    project.craft().arg("ci").assert().success();

    project.write_file("packages/ui/package.json", &ui("1.0.0"));
    project
        .craft()
        .arg("ci")
        .assert()
        .failure()
        .stderr(contains(
            "apps/web: @acme/ui (^1.0.0 now means packages/ui, the registry's in craft.lock)",
        ));
}

#[test]
fn upgrades_a_v1_lockfile_but_rejects_it_when_frozen() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = Project::new(
        &registry,
        json!({ "name": "repo", "dependencies": { "ms": "^2.0.0" } }),
    );
    project.craft().arg("install").assert().success();
    let version_1 = project.read_file("craft.lock");
    assert!(version_1.contains("\"lockfileVersion\": 1"));
    registry.publish(PackageFixture::new("ms", "2.2.0"));
    project.write_file(
        "package.json",
        &repo_json(json!({ "ms": "^2.0.0" })).to_string(),
    );
    project.write_file("packages/a/package.json", r#"{ "name": "a" }"#);

    project
        .craft()
        .arg("ci")
        .assert()
        .failure()
        .stderr(contains("packages/a is not in craft.lock"));
    assert_eq!(project.read_file("craft.lock"), version_1);

    project.craft().arg("install").assert().success();
    let upgraded: Value =
        serde_json::from_str(&project.read_file("craft.lock")).expect("valid lockfile");
    assert_eq!(upgraded["lockfileVersion"], 2);
    assert_eq!(project.required_version("ms"), Ok("2.1.3".to_string()));
    project.craft().arg("ci").assert().success();
}

#[test]
fn reinstalls_a_members_deleted_node_modules() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = Project::workspace(
        &registry,
        repo_json(json!({})),
        &[
            ("packages/a", manifest_with("a", json!({ "ms": "^2.0.0" }))),
            ("packages/empty", json!({ "name": "empty" })),
        ],
    );
    let is_up_to_date = contains("Already up to date");
    project.craft().arg("install").assert().success();
    remove_dir(&project, "packages/a/node_modules");

    project
        .craft()
        .arg("install")
        .assert()
        .success()
        .stdout(is_up_to_date.clone().not());

    assert!(project.require_from("packages/a", "ms").is_ok());
    project
        .craft()
        .arg("install")
        .assert()
        .success()
        .stdout(is_up_to_date);
}

#[test]
fn a_member_with_only_a_package_for_another_platform_is_up_to_date() {
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("elsewhere", "1.0.0").manifest_field("os", json!(["plan9"])));
    let project = Project::workspace(
        &registry,
        repo_json(json!({})),
        &[(
            "packages/a",
            json!({ "name": "a", "optionalDependencies": { "elsewhere": "^1.0.0" } }),
        )],
    );
    project.craft().arg("install").assert().success();

    project
        .craft()
        .arg("install")
        .assert()
        .success()
        .stdout(contains("Already up to date"));
}

#[test]
fn ci_replaces_every_members_node_modules() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = Project::workspace(
        &registry,
        repo_json(json!({})),
        &[
            ("packages/a", manifest_with("a", json!({ "ms": "^2.0.0" }))),
            ("packages/empty", json!({ "name": "empty" })),
        ],
    );
    project.craft().arg("install").assert().success();
    for dir in [".", "packages/a", "packages/empty"] {
        project.write_file(&format!("{dir}/node_modules/.cache/stray"), "");
    }

    project.craft_in("packages/a").arg("ci").assert().success();

    for dir in [".", "packages/a", "packages/empty"] {
        assert!(missing(&project, &format!("{dir}/node_modules/.cache")));
    }
    assert!(project.require_from("packages/a", "ms").is_ok());
}

#[cfg(unix)]
#[test]
fn ci_removes_only_the_link_of_a_symlinked_member_node_modules() {
    let registry = MockRegistry::start();
    let project = ui_and_web(&registry, json!({}));
    project.write_file("packages/bare/package.json", r#"{ "name": "bare" }"#);
    project.craft().arg("install").assert().success();
    remove_dir(&project, "apps/web/node_modules");
    project.write_file("shared/notes.md", "mine");
    symlink(&project, "../../shared", "apps/web/node_modules");
    symlink(&project, "../ui", "packages/bare/node_modules");

    project.craft().arg("ci").assert().success();

    assert_eq!(project.read_file("shared/notes.md"), "mine");
    assert!(missing(&project, "packages/bare/node_modules"));
    assert!(project.path().join("packages/ui/index.js").is_file());
    assert_loads_ui(&project, "apps/web");
}

#[test]
fn ci_deletes_nothing_when_one_folder_holds_a_source() {
    let registry = MockRegistry::start();
    let project = Project::workspace(
        &registry,
        repo_json(json!({})),
        &[
            ("packages/a", json!({ "name": "a" })),
            (
                "packages/b",
                manifest_with("b", json!({ "lib": "file:./node_modules/vendored" })),
            ),
        ],
    );
    project.write_file(
        "packages/b/node_modules/vendored/package.json",
        r#"{ "name": "lib" }"#,
    );
    let importers = [".", "packages/a", "packages/b"];
    lock_vendored_lib(&project, &importers, "packages/b");
    for dir in importers {
        project.write_file(&format!("{dir}/node_modules/.cache/tool"), "kept");
    }

    project
        .craft()
        .arg("ci")
        .assert()
        .failure()
        .stderr(contains("refusing to delete"));

    for dir in importers {
        assert!(!missing(
            &project,
            &format!("{dir}/node_modules/.cache/tool")
        ));
    }
    assert!(!missing(
        &project,
        "packages/b/node_modules/vendored/package.json"
    ));
}

/// Writes a craft.lock for `importers`, where `dependent` has `lib` from its own `node_modules`.
fn lock_vendored_lib(project: &Project, importers: &[&str], dependent: &str) {
    let path = match dependent {
        "." => "node_modules/vendored".to_string(),
        dir => format!("{dir}/node_modules/vendored"),
    };
    let key = format!("lib@file:{path}");
    let mut locked: Value = importers.iter().map(|id| (*id, json!({}))).collect();
    locked[dependent] = json!({
        "dependencies": { "lib": { "specifier": "file:./node_modules/vendored", "version": key } },
    });
    let lockfile = json!({
        "lockfileVersion": if importers.len() == 1 { 1 } else { 2 },
        "importers": locked,
        "packages": {
            key: {
                "name": "lib",
                "version": "0.0.0",
                "resolution": { "type": "directory", "path": path },
            },
        },
    });
    project.write_file("craft.lock", &lockfile.to_string());
}

#[test]
fn ci_deletes_nothing_when_the_lockfile_is_unusable() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = Project::workspace(
        &registry,
        repo_json(json!({})),
        &[("packages/a", manifest_with("a", json!({ "ms": "^2.0.0" })))],
    );
    project.craft().arg("install").assert().success();
    let ci_fails_with = |message: &str| {
        project
            .craft()
            .arg("ci")
            .assert()
            .failure()
            .stderr(contains(message));
        assert!(project.require_from("packages/a", "ms").is_ok());
        assert!(!missing(&project, "node_modules/.craft/state"));
    };

    project.write_file("packages/a/craft.lock", "stray");
    ci_fails_with("packages/a/craft.lock is inside the workspace");
    std::fs::remove_file(project.path().join("packages/a/craft.lock")).expect("remove stray");

    project.write_file(
        "packages/a/package.json",
        &manifest_with("a", json!({ "ms": "^2.1.0" })).to_string(),
    );
    ci_fails_with("craft.lock is out of date");

    std::fs::remove_file(project.path().join("craft.lock")).expect("remove craft.lock");
    ci_fails_with("craft.lock is missing");
}

#[test]
fn frozen_installs_notice_a_locked_version_without_its_package() {
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("ms", "1.0.0"))
        .publish(PackageFixture::new("ms", "1.1.0"));
    let with_ms = |name: &str| manifest_with(name, json!({ "ms": "^1.0.0" }));
    let project = Project::workspace(
        &registry,
        repo_json(json!({})),
        &[("packages/a", with_ms("a")), ("packages/b", with_ms("b"))],
    );
    project.craft().arg("install").assert().success();
    let locked = project.read_file("craft.lock");
    let mut merged: Value = serde_json::from_str(&locked).expect("valid lockfile");
    merged["importers"]["packages/a"]["dependencies"]["ms"]["version"] = json!("ms@1.0.0");
    project.write_file("craft.lock", &merged.to_string());

    project
        .craft()
        .arg("ci")
        .assert()
        .failure()
        .stderr(contains(
            "package.json: packages/a: ms (ms@1.0.0 has no entry in craft.lock's packages); run",
        ));

    project.craft().arg("install").assert().success();
    assert_eq!(project.read_file("craft.lock"), locked);
    project.craft().arg("ci").assert().success();
}

#[test]
fn production_keeps_dev_dependencies_that_are_peers() {
    let registry = MockRegistry::start();
    for name in ["react", "vitest", "ms"] {
        registry.publish(PackageFixture::new(name, "1.0.0"));
    }
    let ui = |peers: Value| {
        json!({
            "name": "ui",
            "peerDependencies": peers,
            "devDependencies": { "react": "^1.0.0", "vitest": "^1.0.0" },
        })
    };
    let project = Project::workspace(
        &registry,
        json!({
            "name": "repo",
            "workspaces": ["packages/*"],
            "peerDependencies": { "ms": "^1.0.0" },
            "devDependencies": { "ms": "^1.0.0" },
        }),
        &[("packages/ui", ui(json!({ "react": "^1.0.0" })))],
    );
    project.craft().arg("install").assert().success();
    let locked = project.read_file("craft.lock");
    let install = || {
        project
            .craft()
            .args(["install", "--production"])
            .assert()
            .success()
    };

    install();

    let loads = |dir: &str, name: &str| project.require_from(dir, name).is_ok();
    assert!(loads("packages/ui", "react"));
    assert!(!loads("packages/ui", "vitest"));
    assert!(!loads(".", "ms"));
    install().stdout(contains("Already up to date"));

    let both = ui(json!({ "react": "^1.0.0", "vitest": "^1.0.0" }));
    project.write_file("packages/ui/package.json", &both.to_string());
    install();
    assert!(loads("packages/ui", "vitest"));
    assert_eq!(project.read_file("craft.lock"), locked);
}

/// `packages/ui` needs `@corp/theme` from `company`, which its own `.npmrc` looks for elsewhere.
fn workspace_with_a_member_npmrc(company: &MockRegistry, elsewhere: &MockRegistry) -> Project {
    company.publish(PackageFixture::new("@corp/theme", "1.0.0"));
    let project = Project::workspace(
        elsewhere,
        repo_json(json!({})),
        &[
            (
                "packages/ui",
                manifest_with("ui", json!({ "@corp/theme": "^1.0.0" })),
            ),
            ("packages/a", json!({ "name": "a" })),
        ],
    );
    project.write_file(".npmrc", &format!("@corp:registry={}\n", company.url()));
    project.write_file(
        "packages/ui/.npmrc",
        &format!(
            "@corp:registry={}\n//localhost/:_authToken=s3cret\n",
            elsewhere.url()
        ),
    );
    project
}

#[test]
fn ignores_a_members_npmrc_with_a_warning() {
    let company = MockRegistry::start();
    let elsewhere = MockRegistry::start();
    let lockfiles = [".", "packages/ui"].map(|start| {
        let project = workspace_with_a_member_npmrc(&company, &elsewhere);

        project
            .craft_in(start)
            .arg("install")
            .assert()
            .success()
            .stderr(contains("packages/ui/.npmrc"));

        project.read_file("craft.lock")
    });

    assert_eq!(lockfiles[0], lockfiles[1]);
    assert!(lockfiles[0].contains("@corp/theme@1.0.0"));
    assert!(elsewhere.requested_paths().is_empty());
}

#[test]
fn warns_once_about_a_members_npmrc_when_registries_matter() {
    let company = MockRegistry::start();
    let elsewhere = MockRegistry::start();
    let project = workspace_with_a_member_npmrc(&company, &elsewhere);
    let commands: [(&[&str], usize); 7] = [
        (&["install"], 1),
        (&["install"], 1),
        (&["ci"], 1),
        (&["update"], 1),
        (&["add", "@corp/theme"], 1),
        (&["outdated"], 1),
        (&["list"], 0),
    ];

    for (args, warnings) in commands {
        let output = project.craft().args(args).assert().success();
        let stderr = String::from_utf8_lossy(&output.get_output().stderr).into_owned();

        let count = stderr.matches("packages/ui/.npmrc").count();
        assert_eq!(count, warnings, "{args:?}: {stderr}");
        assert!(!stderr.contains("s3cret"), "{args:?}: {stderr}");
    }
}

#[test]
fn refuses_a_stray_member_lockfile() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = acme_workspace(&registry);
    project.write_file("packages/ui/craft.lock", "stray");
    project.write_file("node_modules/.cache/tool", "kept");
    let manifests = ["package.json", "packages/ui/package.json"];
    let before = manifests.map(|path| project.read_file(path));

    for args in [
        &["install"][..],
        &["ci"],
        &["update"],
        &["add", "ms"],
        &["remove", "@acme/ui"],
        &["trust", "ms"],
        &["outdated"],
        &["list"],
        &["why", "ms"],
    ] {
        for start in [".", "packages/ui"] {
            project
                .craft_in(start)
                .args(args)
                .assert()
                .failure()
                .stderr(
                    contains("packages/ui/craft.lock is inside the workspace at ")
                        .and(contains("; remove it")),
                );
        }
    }

    assert_eq!(project.read_file("packages/ui/craft.lock"), "stray");
    assert_eq!(project.read_file("node_modules/.cache/tool"), "kept");
    assert_eq!(manifests.map(|path| project.read_file(path)), before);
    assert!(missing(&project, "craft.lock"));
}

#[test]
fn lockfiles_of_folders_that_are_not_members_are_not_stray() {
    let registry = MockRegistry::start();
    let project = acme_workspace(&registry);
    project.write_file(
        "packages/inner/package.json",
        &json!({ "name": "inner", "workspaces": ["libs/*"] }).to_string(),
    );
    for path in [
        "packages/inner/craft.lock",
        "packages/ui/fixtures/craft.lock",
        "packages/not-a-package/craft.lock",
    ] {
        project.write_file(path, "someone else's");
    }

    project.craft().arg("install").assert().success();
}

#[test]
fn dlx_ignores_the_workspace_it_is_started_in() {
    let registry = MockRegistry::start();
    registry.publish(
        PackageFixture::new("hello", "1.0.0")
            .bin("hello", "cli.js")
            .file("cli.js", "#!/usr/bin/env node\nconsole.log('hello');\n"),
    );
    let project = acme_workspace(&registry);
    project.write_file("packages/ui/craft.lock", "stray");
    project.write_file("packages/ui/.npmrc", "fetch-retries=0\n");

    project
        .craft_in("packages/ui")
        .args(["dlx", "hello"])
        .assert()
        .success()
        .stdout(contains("hello\n"))
        .stderr(contains("packages/ui").not());
}

fn json_file(project: &Project, path: &str) -> Value {
    serde_json::from_str(&project.read_file(path)).expect("valid JSON")
}

/// What craft.lock records for one of an importer's `dependencies`.
fn locked(project: &Project, importer: &str, name: &str) -> Value {
    json_file(project, "craft.lock")["importers"][importer]["dependencies"][name]["version"].clone()
}

/// `packages/ui` is `@acme/ui` 1.0.0, and nothing depends on it yet.
fn unlinked_workspace(registry: &MockRegistry) -> Project {
    Project::workspace(
        registry,
        repo_json(json!({})),
        &[
            ("apps/web", json!({ "name": "web" })),
            (
                "packages/ui",
                json!({ "name": "@acme/ui", "version": "1.0.0" }),
            ),
        ],
    )
}

#[test]
fn adds_to_the_current_member() {
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("ms", "2.1.3"))
        .publish(PackageFixture::new("zod", "3.0.0"));
    let project = unlinked_workspace(&registry);
    project.write_file(
        "apps/web/package.json",
        &manifest_with("web", json!({ "zod": "^3.0.0" })).to_string(),
    );
    let others = ["package.json", "apps/web/package.json"];
    let before = others.map(|path| project.read_file(path));

    project
        .craft_in("packages/ui")
        .args(["add", "ms"])
        .assert()
        .success()
        .stderr(contains("-w").not());

    assert_eq!(
        json_file(&project, "packages/ui/package.json"),
        json!({ "name": "@acme/ui", "version": "1.0.0", "dependencies": { "ms": "^2.1.3" } })
    );
    assert_eq!(others.map(|path| project.read_file(path)), before);
    assert_eq!(locked(&project, "packages/ui", "ms"), "ms@2.1.3");
    assert_eq!(locked(&project, "apps/web", "zod"), "zod@3.0.0");
    assert!(missing(&project, "packages/ui/craft.lock"));
    assert!(project.require_from("packages/ui", "ms").is_ok());
    assert!(project.require_from("apps/web", "zod").is_ok());
    project
        .craft()
        .arg("install")
        .assert()
        .success()
        .stdout(contains("Already up to date"));
}

#[test]
fn adds_a_member_as_workspace_caret() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("@acme/ui", "9.0.0"));
    let project = unlinked_workspace(&registry);
    let link = "workspace:packages/ui";
    let cases = [
        ("@acme/ui", "workspace:^", link),
        ("@acme/ui@^1.0.0", "^1.0.0", link),
        ("@acme/ui@workspace:*", "workspace:*", link),
        ("@acme/ui@latest", "^9.0.0", "@acme/ui@9.0.0"),
    ];

    for (literal, saved, version) in cases {
        project
            .craft_in("apps/web")
            .args(["add", literal])
            .assert()
            .success();

        let manifest = json_file(&project, "apps/web/package.json");
        assert_eq!(manifest["dependencies"]["@acme/ui"], saved, "{literal}");
        assert_eq!(locked(&project, "apps/web", "@acme/ui"), version);
        project.craft().arg("ci").assert().success();
    }
    assert_eq!(
        project
            .require_from("apps/web", "@acme/ui")
            .map(|ui| ui["version"].clone()),
        Ok(json!("9.0.0"))
    );
}

#[test]
fn a_registry_copy_of_a_member_stays_one() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("@acme/ui", "1.0.0"));
    let project = unlinked_workspace(&registry);
    let saved = || json_file(&project, "apps/web/package.json")["dependencies"]["@acme/ui"].clone();

    project
        .craft_in("apps/web")
        .args(["add", "@acme/ui@latest"])
        .assert()
        .success();

    assert_eq!(saved(), "npm:@acme/ui@^1.0.0");
    project.craft().arg("ci").assert().success();
    assert_eq!(locked(&project, "apps/web", "@acme/ui"), "@acme/ui@1.0.0");

    registry.publish(PackageFixture::new("@acme/ui", "2.0.0"));
    project.write_file(
        "packages/ui/package.json",
        &json!({ "name": "@acme/ui", "version": "2.0.0" }).to_string(),
    );
    project.write_file(
        "apps/web/package.json",
        &manifest_with("web", json!({ "@acme/ui": "~1.0.0" })).to_string(),
    );
    project
        .craft_in("apps/web")
        .args(["update", "--latest"])
        .assert()
        .success();

    assert_eq!(saved(), "npm:@acme/ui@~2.0.0");
    project.craft().arg("ci").assert().success();
    assert_eq!(locked(&project, "apps/web", "@acme/ui"), "@acme/ui@2.0.0");
}

#[test]
fn saves_a_member_in_the_sections_the_flags_name() {
    let registry = MockRegistry::start();
    let link = json!({ "@acme/ui": "workspace:^" });
    let cases = [
        ("-D", json!({ "name": "web", "devDependencies": link })),
        ("-O", json!({ "name": "web", "optionalDependencies": link })),
        ("-E", json!({ "name": "web", "dependencies": link })),
        (
            "-P",
            json!({ "name": "web", "devDependencies": link, "peerDependencies": link }),
        ),
    ];

    for (flag, manifest) in cases {
        let project = unlinked_workspace(&registry);

        project
            .craft_in("apps/web")
            .args(["add", flag, "@acme/ui"])
            .assert()
            .success();

        assert_eq!(json_file(&project, "apps/web/package.json"), manifest);
        project.craft().arg("ci").assert().success();
    }
}

#[test]
fn refuses_to_add_a_package_to_itself() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("@acme/ui", "1.0.0"));
    let project = unlinked_workspace(&registry);
    let manifest = project.read_file("packages/ui/package.json");

    for literal in [
        "@acme/ui",
        "@acme/ui@workspace:*",
        "@acme/ui@^1.0.0",
        "@acme/ui@latest",
        "me@workspace:@acme/ui@*",
    ] {
        for flag in ["-D", "-O"] {
            project
                .craft_in("packages/ui")
                .args(["add", flag, literal])
                .assert()
                .failure()
                .stderr(contains(format!("error: {literal} is the package itself")));
        }
    }

    assert_eq!(project.read_file("packages/ui/package.json"), manifest);
    assert!(missing(&project, "craft.lock"));
    assert!(missing(&project, "node_modules"));
}

#[test]
fn adding_at_the_root_warns_without_w() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = unlinked_workspace(&registry);
    let single = Project::new(&registry, json!({ "name": "app" }));
    let warning = "adding to the workspace root";

    for start in [".", "apps"] {
        project
            .craft_in(start)
            .args(["add", "ms"])
            .assert()
            .success()
            .stderr(contains(warning).and(contains("-w")));
    }
    project
        .craft()
        .args(["add", "-w", "ms"])
        .assert()
        .success()
        .stderr(contains(warning).not());
    for args in [&["add", "ms"][..], &["add", "-w", "ms"]] {
        single
            .craft()
            .args(args)
            .assert()
            .success()
            .stderr(contains(warning).not());
    }

    assert_eq!(single.package_json()["dependencies"]["ms"], "^2.1.3");
}

#[test]
fn w_targets_the_root_from_a_member() {
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("ms", "2.0.0"))
        .publish(PackageFixture::new("zod", "3.0.0"));
    let project = unlinked_workspace(&registry);
    project.write_file(
        "packages/ui/package.json",
        &manifest_with("@acme/ui", json!({ "ms": "^2.0.0" })).to_string(),
    );
    let member = project.read_file("packages/ui/package.json");
    let craft = |args: &[&str]| {
        project
            .craft_in("packages/ui")
            .args(args)
            .assert()
            .success()
            .stderr(contains("adding to the workspace root").not());
        assert_eq!(project.read_file("packages/ui/package.json"), member);
    };

    craft(&["add", "-w", "ms"]);
    craft(&["install", "--workspace-root", "zod"]);
    assert_eq!(
        project.package_json()["dependencies"],
        json!({ "ms": "^2.0.0", "zod": "^3.0.0" })
    );

    registry.publish(PackageFixture::new("ms", "2.1.0"));
    craft(&["update", "-w", "ms"]);
    assert_eq!(locked(&project, ".", "ms"), "ms@2.1.0");
    assert_eq!(locked(&project, "packages/ui", "ms"), "ms@2.0.0");

    craft(&["remove", "-w", "zod"]);
    assert_eq!(
        project.package_json()["dependencies"],
        json!({ "ms": "^2.0.0" })
    );
}

#[test]
fn a_failed_add_changes_nothing() {
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("ms", "2.1.3"))
        .publish(
            PackageFixture::new("broken", "1.0.0")
                .manifest_field("scripts", json!({ "postinstall": "exit 7" })),
        );
    let mut root = repo_json(json!({ "ms": "^2.0.0" }));
    root["trustedDependencies"] = json!(["broken"]);
    let project = Project::workspace(
        &registry,
        root,
        &[
            ("apps/web", manifest_with("web", json!({ "ms": "^2.0.0" }))),
            ("packages/ui", json!({ "name": "@acme/ui" })),
        ],
    );
    project.craft().arg("install").assert().success();
    let files = [
        "craft.lock",
        "package.json",
        "apps/web/package.json",
        "packages/ui/package.json",
    ];
    let before = files.map(|path| project.read_file(path));

    for literal in [
        "does-not-exist",
        "broken",
        "@acme/missing@workspace:*",
        "@acme/ui@workspace:^2.0.0",
    ] {
        project
            .craft_in("apps/web")
            .args(["add", "ms", literal])
            .assert()
            .failure();

        assert_eq!(
            files.map(|path| project.read_file(path)),
            before,
            "{literal}"
        );
    }
}

#[cfg(unix)]
#[test]
fn an_unwritable_lockfile_leaves_the_members_package_json_alone() {
    use std::os::unix::fs::PermissionsExt;
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("ms", "1.0.0"))
        .publish(PackageFixture::new("ms", "2.0.0"));
    let project = unlinked_workspace(&registry);
    let manifest = manifest_with("web", json!({ "ms": "^1.0.0" })).to_string();
    project.write_file("apps/web/package.json", &manifest);
    project.craft().arg("install").assert().success();
    let lockfile = project.read_file("craft.lock");
    let set_root_mode = |mode| {
        std::fs::set_permissions(project.path(), std::fs::Permissions::from_mode(mode))
            .expect("set permissions");
    };

    for args in [&["add", "ms"][..], &["update", "--latest"]] {
        set_root_mode(0o555);
        let result = project.craft_in("apps/web").args(args).assert();
        set_root_mode(0o755);

        result.failure().stderr(contains("craft.lock"));
        assert_eq!(project.read_file("apps/web/package.json"), manifest);
        assert_eq!(project.read_file("craft.lock"), lockfile);
    }
}

#[test]
fn adds_a_folder_relative_to_the_member() {
    let registry = MockRegistry::start();
    let project = unlinked_workspace(&registry);
    project.write_file(
        "apps/web/libs/x/package.json",
        &json!({ "name": "x", "version": "1.0.0" }).to_string(),
    );

    project
        .craft_in("apps/web")
        .args(["add", "./libs/x"])
        .assert()
        .success();

    let manifest = json_file(&project, "apps/web/package.json");
    assert_eq!(manifest["dependencies"], json!({ "x": "file:libs/x" }));
    assert!(
        project
            .require_from("apps/web", "x/package.json")
            .is_ok_and(|x| x["name"] == "x")
    );
    project.craft().arg("ci").assert().success();
}

#[test]
fn w_reads_a_relative_location_from_where_it_was_typed() {
    let registry = MockRegistry::start();
    let project = unlinked_workspace(&registry);
    for (dir, name) in [
        ("packages/ui/libs/x", "x"),
        ("packages/ui/libs/y", "y"),
        ("libs/x", "the-roots-x"),
        ("tools", "tools"),
    ] {
        write_lib(&project, dir, name);
    }

    project
        .craft_in("packages/ui")
        .args([
            "add",
            "-w",
            "./libs/x",
            "link:./libs/y",
            "z@file:libs/x",
            "../../tools",
            "site@workspace:../../apps/web",
        ])
        .assert()
        .success();

    assert_eq!(
        project.package_json()["dependencies"],
        json!({
            "site": "workspace:./apps/web",
            "tools": "file:tools",
            "x": "file:packages/ui/libs/x",
            "y": "link:packages/ui/libs/y",
            "z": "file:packages/ui/libs/x",
        })
    );
    assert!(project.require("x/package.json").is_ok());
    project.craft().arg("ci").assert().success();

    let single = Project::new(&registry, json!({ "name": "app" }));
    for project in [&project, &single] {
        write_lib(project, "libs/both", "in-root");
        write_lib(project, "scripts/libs/both", "in-scripts");
        project
            .craft_in("scripts")
            .args(["add", "-w", "./libs/both"])
            .assert()
            .success();
    }
    assert_eq!(
        project.package_json()["dependencies"]["in-scripts"],
        "file:scripts/libs/both"
    );
    assert_eq!(
        single.package_json()["dependencies"],
        json!({ "in-root": "file:libs/both" })
    );
}

#[test]
fn a_relative_location_falls_back_to_where_it_was_typed() {
    let registry = MockRegistry::start();
    let workspace = unlinked_workspace(&registry);
    let single = Project::new(&registry, json!({ "name": "app" }));

    for (project, dir) in [(&workspace, "apps/web/"), (&single, "")] {
        write_lib(project, &format!("{dir}libs/both"), "in-project");
        write_lib(project, &format!("{dir}src/libs/both"), "in-src");
        write_lib(project, &format!("{dir}src/libs/x"), "x");

        project
            .craft_in(&format!("{dir}src"))
            .args(["add", "./libs/both", "./libs/x"])
            .assert()
            .success();

        assert_eq!(
            json_file(project, &format!("{dir}package.json"))["dependencies"],
            json!({ "in-project": "file:libs/both", "x": "file:src/libs/x" })
        );
    }
}

#[test]
fn refuses_to_add_a_packages_own_folder() {
    let registry = MockRegistry::start();
    let project = unlinked_workspace(&registry);
    create_dir(&project, "packages/ui/src");
    let files = ["package.json", "packages/ui/package.json"];
    let before = files.map(|path| project.read_file(path));

    for (dir, args) in [
        ("packages/ui", &["../ui"][..]),
        ("packages/ui", &["file:."]),
        ("packages/ui", &["link:../../packages/ui"]),
        ("packages/ui", &["me@file:../ui"]),
        ("packages/ui/src", &["../../ui"]),
        ("packages/ui", &["-w", "../.."]),
        (".", &["file:."]),
    ] {
        let literal = args.last().expect("a literal");
        project
            .craft_in(dir)
            .arg("add")
            .args(args)
            .assert()
            .failure()
            .stderr(contains(format!("error: {literal} is the package itself")));
    }

    assert_eq!(files.map(|path| project.read_file(path)), before);
    assert!(missing(&project, "node_modules"));
}

#[test]
fn updates_only_the_current_members_direct_dependencies() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.0.0"));
    let with_ms = |name: &str| manifest_with(name, json!({ "ms": "^2.0.0" }));
    let project = Project::workspace(
        &registry,
        repo_json(json!({})),
        &[("packages/a", with_ms("a")), ("packages/b", with_ms("b"))],
    );
    project.craft().arg("install").assert().success();
    registry.publish(PackageFixture::new("ms", "2.1.0"));
    let assert_versions = || {
        for (member, version) in [("packages/a", "2.1.0"), ("packages/b", "2.0.0")] {
            assert_eq!(
                project
                    .require_from(member, "ms")
                    .map(|ms| ms["version"].clone()),
                Ok(json!(version))
            );
        }
    };

    project
        .craft_in("packages/a")
        .arg("update")
        .assert()
        .success()
        .stdout(contains("packages/a\n~ ms 2.0.0 → 2.1.0\n").and(contains("packages/b").not()));
    assert_versions();

    for member in ["packages/a", "packages/b"] {
        remove_dir(&project, &format!("{member}/node_modules"));
    }
    project.craft().arg("install").assert().success();
    assert_versions();
    assert!(missing(&project, "packages/a/craft.lock"));
}

#[test]
fn a_bare_update_is_repeatable() {
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("x", "1.0.0").dependency("y", "^1.0.0"))
        .publish(PackageFixture::new("y", "1.0.0"));
    let with_x = |name: &str| manifest_with(name, json!({ "x": "^1.0.0" }));
    let copy = || {
        Project::workspace(
            &registry,
            repo_json(json!({})),
            &[("packages/a", with_x("a")), ("packages/b", with_x("b"))],
        )
    };
    let original = copy();
    original.craft().arg("install").assert().success();
    let before = original.read_file("craft.lock");
    registry.publish(PackageFixture::new("y", "1.1.0"));

    let updated: Vec<String> = (0..5)
        .map(|_| {
            let project = copy();
            project.write_file("craft.lock", &before);
            project
                .craft_in("packages/a")
                .arg("update")
                .assert()
                .success();
            project.read_file("craft.lock")
        })
        .collect();

    assert!(updated.iter().all(|lockfile| lockfile == &updated[0]));
    assert!(updated[0].contains("y@1.1.0"));
    assert!(!updated[0].contains("y@1.0.0"));
}

#[test]
fn update_latest_leaves_local_links_alone() {
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("@acme/ui", "9.0.0"))
        .publish(PackageFixture::new("@acme/icons", "9.0.0"))
        .publish(PackageFixture::new("ms", "2.1.3"));
    let project = unlinked_workspace(&registry);
    project.write_file(
        "packages/icons/package.json",
        &json!({ "name": "@acme/icons", "version": "1.0.0" }).to_string(),
    );
    let dependencies = json!({ "@acme/icons": "workspace:^", "@acme/ui": "^1.0.0" });
    project.write_file(
        "apps/web/package.json",
        &manifest_with("web", dependencies).to_string(),
    );
    project.craft().arg("install").assert().success();
    let files = ["apps/web/package.json", "craft.lock"];
    let before = files.map(|path| project.read_file(path));
    let commands: [&[&str]; 5] = [
        &["update"],
        &["update", "--latest"],
        &["update", "@acme/ui"],
        &["update", "@acme/icons"],
        &["update", "--latest", "@acme/ui", "@acme/icons"],
    ];

    for args in commands {
        let output = project.craft_in("apps/web").args(args).assert().success();
        let stdout = String::from_utf8_lossy(&output.get_output().stdout).into_owned();

        for name in ["ui", "icons"] {
            let note = format!("@acme/{name} is a workspace package (packages/{name})");
            let is_named = args.contains(&format!("@acme/{name}").as_str());
            assert_eq!(stdout.contains(&note), is_named, "{args:?}: {stdout}");
        }
        assert_eq!(
            files.map(|path| project.read_file(path)),
            before,
            "{args:?}"
        );
    }
}

fn assert_up_to_date(project: &Project) {
    project
        .craft()
        .arg("install")
        .assert()
        .success()
        .stdout(contains("Already up to date"));
}

/// `a` needs `ms` and `left`, `b` needs `ms`, and the root needs `ms` and `right`.
fn workspace_sharing_ms(registry: &MockRegistry) -> Project {
    for name in ["ms", "left", "right"] {
        registry.publish(PackageFixture::new(name, "1.0.0"));
    }
    let project = Project::workspace(
        registry,
        repo_json(json!({ "ms": "^1.0.0", "right": "^1.0.0" })),
        &[
            (
                "packages/a",
                manifest_with("a", json!({ "ms": "^1.0.0", "left": "^1.0.0" })),
            ),
            ("packages/b", manifest_with("b", json!({ "ms": "^1.0.0" }))),
        ],
    );
    project.craft().arg("install").assert().success();
    project
}

#[test]
fn removing_from_one_member_keeps_what_others_use() {
    let registry = MockRegistry::start();
    let project = workspace_sharing_ms(&registry);
    let others = ["package.json", "packages/b/package.json"];
    let before = others.map(|path| project.read_file(path));

    project
        .craft_in("packages/a")
        .args(["remove", "ms", "left"])
        .assert()
        .success()
        .stdout(contains("packages/a\n- left 1.0.0\n- ms 1.0.0\n"));

    assert_eq!(
        json_file(&project, "packages/a/package.json"),
        json!({ "name": "a" })
    );
    assert_eq!(others.map(|path| project.read_file(path)), before);
    assert!(missing(&project, "packages/a/node_modules/ms"));
    assert!(missing(&project, "node_modules/.craft/left@1.0.0"));
    assert!(project.require_from("packages/b", "ms").is_ok());
    assert!(locked(&project, "packages/a", "ms").is_null());
    assert_eq!(locked(&project, "packages/b", "ms"), "ms@1.0.0");
    assert!(!project.read_file("craft.lock").contains("left@1.0.0"));
    assert!(missing(&project, "packages/a/craft.lock"));
    assert_up_to_date(&project);
}

#[test]
fn removing_from_the_root_keeps_what_members_use() {
    let registry = MockRegistry::start();
    let project = workspace_sharing_ms(&registry);

    project
        .craft()
        .args(["remove", "ms", "right"])
        .assert()
        .success();

    assert!(missing(&project, "node_modules/ms"));
    assert!(missing(&project, "node_modules/.craft/right@1.0.0"));
    for (member, name) in [
        ("packages/a", "ms"),
        ("packages/a", "left"),
        ("packages/b", "ms"),
    ] {
        assert!(
            project.require_from(member, name).is_ok(),
            "{member} {name}"
        );
    }
    assert_up_to_date(&project);
}

/// The names in `node_modules/.craft/node_modules`.
fn hoisted(project: &Project) -> Vec<String> {
    let dir = project.path().join("node_modules/.craft/node_modules");
    let entries = std::fs::read_dir(dir).expect("hoisted packages").flatten();
    let mut names: Vec<String> = entries
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_package_only_members_use_is_not_hoisted_any_more() {
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("ms", "1.0.0"))
        .publish(PackageFixture::new("left", "1.0.0"))
        .publish(PackageFixture::new("zod", "1.0.0"))
        .publish(PackageFixture::new("debug", "1.0.0").dependency("ms", "^1.0.0"))
        .publish(PackageFixture::new("log", "1.0.0").dependency("left", "^1.0.0"));
    let root = json!({ "zod": "^1.0.0", "debug": "^1.0.0" });
    let member = json!({ "zod": "^1.0.0", "ms": "^1.0.0", "left": "^1.0.0", "log": "^1.0.0" });
    let without = |dependencies: &Value, name: &str| {
        let mut dependencies = dependencies.clone();
        dependencies
            .as_object_mut()
            .expect("an object")
            .remove(name);
        dependencies
    };
    type Step<'a> = (&'a str, &'a str, &'a [&'a str]);
    let steps: [Step; 3] = [
        (".", "zod", &["debug", "left", "ms"]),
        (".", "debug", &["left", "zod"]),
        ("packages/a", "log", &["debug", "ms", "zod"]),
    ];

    for (dir, removed, expected) in steps {
        for by_hand in [false, true] {
            let project = Project::workspace(
                &registry,
                repo_json(root.clone()),
                &[("packages/a", manifest_with("a", member.clone()))],
            );
            project.craft().arg("install").assert().success();
            assert_eq!(hoisted(&project), ["debug", "left", "ms", "zod"]);

            if by_hand {
                let manifest = match dir {
                    "." => repo_json(without(&root, removed)),
                    _ => manifest_with("a", without(&member, removed)),
                };
                project.write_file(&format!("{dir}/package.json"), &manifest.to_string());
                project.craft().arg("install").assert().success();
            } else {
                let mut remove = project.craft_in(dir);
                remove.args(["remove", removed]).assert().success();
            }

            assert_eq!(hoisted(&project), expected, "{removed}, {by_hand}");
            project.craft().arg("ci").assert().success();
            assert_eq!(hoisted(&project), expected, "{removed} after ci");
        }
    }
}

#[test]
fn remove_makes_no_requests() {
    let registry = MockRegistry::start();
    let project = workspace_sharing_ms(&registry);
    let requests = registry.requested_paths();

    project
        .craft_in("packages/a")
        .args(["remove", "ms"])
        .assert()
        .success();

    assert_eq!(registry.requested_paths(), requests);
    assert_up_to_date(&project);
}

#[test]
fn removes_a_workspace_link() {
    let registry = MockRegistry::start();
    let project = Project::workspace(
        &registry,
        repo_json(json!({})),
        &[
            (
                "packages/ui",
                json!({ "name": "@acme/ui", "version": "1.0.0", "bin": { "ui": "cli.js" } }),
            ),
            (
                "apps/web",
                manifest_with("web", json!({ "@acme/ui": "workspace:^" })),
            ),
        ],
    );
    write_executable(&project, "packages/ui/cli.js", "ui");
    project.craft().arg("install").assert().success();
    assert!(!missing(&project, "apps/web/node_modules/.bin/ui"));
    let files = ["packages/ui/package.json", "packages/ui/cli.js"];
    let before = files.map(|path| project.read_file(path));

    project
        .craft_in("apps/web")
        .args(["remove", "@acme/ui"])
        .assert()
        .success()
        .stdout(contains("- @acme/ui (workspace: packages/ui)"));

    assert!(missing(&project, "apps/web/node_modules/@acme"));
    assert!(missing(&project, "apps/web/node_modules/.bin/ui"));
    assert_eq!(files.map(|path| project.read_file(path)), before);
    assert!(locked(&project, "apps/web", "@acme/ui").is_null());
    assert_up_to_date(&project);
}

#[test]
fn remove_does_not_hide_that_an_install_is_needed() {
    let registry = MockRegistry::start();
    type Change = fn(&Project);
    let changes: [Change; 3] = [
        |project| remove_dir(project, "packages/b/node_modules"),
        |project| {
            let manifest = manifest_with("b", json!({ "ms": "^1.0.0", "right": "^1.0.0" }));
            project.write_file("packages/b/package.json", &manifest.to_string());
        },
        |project| {
            std::fs::remove_file(project.path().join("node_modules/.craft/state"))
                .expect("forget what is installed");
        },
    ];

    for change in changes {
        let project = workspace_sharing_ms(&registry);
        change(&project);

        project
            .craft_in("packages/a")
            .args(["remove", "left"])
            .assert()
            .success();

        project
            .craft()
            .arg("install")
            .assert()
            .success()
            .stdout(contains("Already up to date").not());
        assert!(project.require_from("packages/b", "ms").is_ok());
        assert_up_to_date(&project);
    }
}

#[test]
fn install_restores_what_a_removed_package_was_hiding() {
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("a-tool", "1.0.0").bin("tool", "cli.js"))
        .publish(PackageFixture::new("b-tool", "1.0.0").bin("tool", "cli.js"))
        .publish(PackageFixture::new("ms", "1.0.0"))
        .publish(PackageFixture::new("ms", "2.0.0"))
        .publish(PackageFixture::new("debug", "1.0.0").dependency("ms", "^2.0.0"));
    for (dependencies, removed, restored) in [
        (
            json!({ "a-tool": "^1.0.0", "b-tool": "^1.0.0" }),
            "a-tool",
            "node_modules/.bin/tool",
        ),
        (
            json!({ "ms": "^1.0.0", "debug": "^1.0.0" }),
            "ms",
            "node_modules/.craft/node_modules/ms",
        ),
    ] {
        let project = Project::new(&registry, manifest_with("app", dependencies));
        project.craft().arg("install").assert().success();
        project.craft().args(["remove", removed]).assert().success();

        project.craft().arg("install").assert().success();

        assert!(!missing(&project, restored), "{restored}");
        assert_up_to_date(&project);
    }
}

#[cfg(unix)]
#[test]
fn install_restores_a_scope_that_remove_made_real() {
    let registry = MockRegistry::start();
    let project = unlinked_workspace(&registry);
    project.write_file(
        "packages/icons/package.json",
        &json!({ "name": "@acme/icons", "version": "1.0.0" }).to_string(),
    );
    let links = json!({ "@acme/icons": "workspace:*", "@acme/ui": "workspace:*" });
    project.write_file(
        "apps/web/package.json",
        &manifest_with("web", links).to_string(),
    );
    project.craft().arg("install").assert().success();
    remove_dir(&project, "apps/web/node_modules/@acme");
    symlink(&project, "../../../packages", "apps/web/node_modules/@acme");

    project
        .craft_in("apps/web")
        .args(["remove", "@acme/ui"])
        .assert()
        .success();

    assert!(!missing(&project, "packages/ui/package.json"));
    project.craft().arg("install").assert().success();
    assert!(
        project
            .require_from("apps/web", "@acme/icons/package.json")
            .is_ok()
    );
}

#[cfg(unix)]
#[test]
fn removing_from_a_member_sharing_the_roots_node_modules_leaves_the_roots() {
    let registry = MockRegistry::start();
    let project = workspace_sharing_ms(&registry);
    remove_dir(&project, "packages/a/node_modules");
    symlink(&project, "../../node_modules", "packages/a/node_modules");

    project
        .craft_in("packages/a")
        .args(["remove", "ms"])
        .assert()
        .success();

    assert!(project.require("ms").is_ok());
    project.craft().arg("install").assert().success();
    assert!(project.require_from("packages/a", "left").is_ok());
}

#[cfg(unix)]
#[test]
fn remove_never_reaches_through_a_members_symlinked_node_modules() {
    let registry = MockRegistry::start();
    let outside = tempfile::tempdir().expect("tempdir");
    let mine = outside.path().join("ms/mine.txt");
    std::fs::create_dir_all(outside.path().join("ms")).expect("create folder");
    let empty_scope = outside.path().join("@empty");
    std::fs::create_dir_all(&empty_scope).expect("create folder");
    std::fs::write(&mine, "mine").expect("write file");
    let dangling = outside.path().join("dangling");
    std::os::unix::fs::symlink("/nonexistent", &dangling).expect("create symlink");
    for (linked, target) in [("packages/a", "packages/a"), ("packages/b", "packages/a")] {
        let project = workspace_sharing_ms(&registry);
        let node_modules = format!("{linked}/node_modules");
        remove_dir(&project, &node_modules);
        let outside = outside.path().to_str().expect("UTF-8 path");
        symlink(&project, outside, &node_modules);

        project
            .craft_in(target)
            .args(["remove", "ms"])
            .assert()
            .success();

        assert!(mine.is_file(), "{linked}");
        assert!(dangling.is_symlink(), "{linked}");
        assert!(empty_scope.is_dir(), "{linked}");
        project
            .craft()
            .arg("install")
            .assert()
            .success()
            .stdout(contains("Already up to date").not());
        assert!(project.require_from("packages/a", "left").is_ok());
        assert!(project.require_from("packages/b", "ms").is_ok());
        assert!(mine.is_file(), "{linked}");
    }
}

/// The version of `react` that `uik` loads, reached from `dir` through `path`, each installed
/// beside the package before it.
fn react_of_uik(project: &Project, dir: &str, path: &[&str]) -> Value {
    let mut modules = project.path().join(dir).join("node_modules");
    for name in path {
        let package = std::fs::canonicalize(modules.join(name)).expect("package is installed");
        modules = package.parent().expect("package is in a folder").into();
    }
    let manifest = std::fs::read_to_string(modules.join("react/package.json")).expect("react");
    serde_json::from_str::<Value>(&manifest).expect("valid JSON")["version"].clone()
}

#[test]
fn install_after_removing_a_peer_matches_ci() {
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("react", "18.0.0"))
        .publish(PackageFixture::new("react", "19.0.0"))
        .publish(PackageFixture::new("uik", "1.0.0").peer_dependency("react", ">=18"))
        .publish(PackageFixture::new("other", "1.0.0").dependency("uik", "^1.0.0"));
    let newer = || manifest_with("b", json!({ "react": "^19.0.0" }));
    let direct = json!({ "react": "^18.0.0", "uik": "^1.0.0" });
    let deeper = json!({ "react": "^18.0.0", "other": "^1.0.0" });
    for (dir, root, member, path) in [
        (".", direct, json!({ "name": "a" }), &["uik"][..]),
        (
            "packages/a",
            json!({}),
            manifest_with("a", deeper),
            &["other", "uik"],
        ),
    ] {
        let project = Project::workspace(
            &registry,
            repo_json(root),
            &[("packages/a", member), ("packages/b", newer())],
        );
        project.craft().arg("install").assert().success();
        assert_eq!(react_of_uik(&project, dir, path), "18.0.0");
        project
            .craft_in(dir)
            .args(["remove", "react"])
            .assert()
            .success();
        let after_remove = project.read_file("craft.lock");

        project.craft().arg("install").assert().success();

        let installed = react_of_uik(&project, dir, path);
        let after_install = project.read_file("craft.lock");
        for lockfile in [after_install, after_remove] {
            project.write_file("craft.lock", &lockfile);
            project.craft().arg("ci").assert().success();
            assert_eq!(react_of_uik(&project, dir, path), installed, "{dir}");
        }
    }
}

const LOST_PEER: &str =
    "warning: uik needs peer react, which you removed; run `craft install` to update craft.lock\n";

#[test]
fn removing_the_provider_of_a_required_peer_warns() {
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("react", "18.0.0"))
        .publish(PackageFixture::new("react", "19.0.0"))
        .publish(PackageFixture::new("fork", "18.0.0"))
        .publish(PackageFixture::new("uik", "1.0.0").peer_dependency("react", "^19.0.0"))
        .publish(PackageFixture::new("other", "1.0.0").dependency("uik", "^1.0.0"));
    for provider in ["npm:fork@^18.0.0", "^18.0.0"] {
        let dependencies = json!({ "react": provider, "uik": "^1.0.0", "other": "^1.0.0" });
        for (dir, root, member) in [
            (".", dependencies.clone(), json!({})),
            ("packages/a", json!({}), dependencies.clone()),
        ] {
            let project = Project::workspace(
                &registry,
                repo_json(root),
                &[("packages/a", manifest_with("a", member))],
            );
            project.craft().arg("install").assert().success();

            project
                .craft_in(dir)
                .args(["remove", "react"])
                .assert()
                .success()
                .stderr(LOST_PEER);

            project.craft().arg("install").assert().success();
            let lockfile = project.read_file("craft.lock");
            assert_eq!(react_of_uik(&project, dir, &["uik"]), "19.0.0");
            project.craft().arg("ci").assert().success().stderr("");
            for path in [&["uik"][..], &["other", "uik"]] {
                assert_eq!(react_of_uik(&project, dir, path), "19.0.0", "{dir}");
            }
            assert_eq!(project.read_file("craft.lock"), lockfile);
            assert_up_to_date(&project);
        }
    }
}

#[test]
fn removing_an_optional_or_unused_peer_does_not_warn() {
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("react", "18.0.0"))
        .publish(PackageFixture::new("ms", "1.0.0"))
        .publish(
            PackageFixture::new("uik", "1.0.0")
                .peer_dependency("react", "^18.0.0")
                .manifest_field(
                    "peerDependenciesMeta",
                    json!({ "react": { "optional": true } }),
                ),
        )
        .publish(PackageFixture::new("other", "1.0.0").dependency("uik", "^1.0.0"))
        .publish(PackageFixture::new("needy", "1.0.0").peer_dependency("react", "^18.0.0"));
    let all = json!({ "react": "^18.0.0", "ms": "^1.0.0", "other": "^1.0.0", "needy": "^1.0.0" });
    for (dir, root, member) in [
        (".", all.clone(), json!({})),
        ("packages/a", json!({}), all.clone()),
    ] {
        for removed in [&["ms"][..], &["react", "needy"]] {
            let project = Project::workspace(
                &registry,
                repo_json(root.clone()),
                &[("packages/a", manifest_with("a", member.clone()))],
            );
            project.craft().arg("install").assert().success();

            project
                .craft_in(dir)
                .arg("remove")
                .args(removed)
                .assert()
                .success()
                .stderr("");
        }
    }
}

#[test]
fn install_hoists_again_after_removing_a_root_dependency() {
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("ms", "1.0.0"))
        .publish(PackageFixture::new("ms", "2.0.0"))
        .publish(PackageFixture::new("x1", "1.0.0").dependency("ms", "^1.0.0"))
        .publish(PackageFixture::new("x2", "1.0.0").dependency("ms", "^2.0.0"));
    let dependencies = json!({ "ms": "^1.0.0", "x1": "^1.0.0", "x2": "^1.0.0" });
    let project = Project::new(&registry, manifest_with("app", dependencies));
    project.craft().arg("install").assert().success();
    project.craft().args(["remove", "ms"]).assert().success();

    project.craft().arg("install").assert().success();

    let hoisted = json_file(&project, "node_modules/.craft/node_modules/ms/package.json");
    assert_eq!(hoisted["version"], "2.0.0");
    assert_up_to_date(&project);
}

#[test]
fn remove_deletes_nothing_when_a_file_cannot_be_read() {
    let registry = MockRegistry::start();
    for broken in [
        "packages/a/package.json",
        "packages/b/package.json",
        "craft.lock",
    ] {
        let project = workspace_sharing_ms(&registry);
        project.write_file(broken, "{ broken");

        project
            .craft_in("packages/a")
            .args(["remove", "ms"])
            .assert()
            .failure()
            .stderr(names_file(broken));

        assert!(!missing(&project, "packages/a/node_modules/ms"), "{broken}");
    }

    registry.publish(PackageFixture::new("ms", "1.0.0"));
    let single = Project::new(&registry, manifest_with("app", json!({ "ms": "^1.0.0" })));
    single.craft().arg("install").assert().success();
    single.write_file("package.json", "{ broken");
    single.craft().args(["remove", "ms"]).assert().failure();
    assert!(!missing(&single, "node_modules/ms"));
}

/// `packages/ui`, whose manifest gets `fields` too, needs `native`, which has an install script
/// that writes [`BUILT`].
fn workspace_with_native(registry: &MockRegistry, fields: Value) -> Project {
    registry.publish(PackageFixture::new("native", "1.0.0").manifest_field(
        "scripts",
        json!({ "postinstall": create_file_script("built") }),
    ));
    let mut ui = manifest_with("ui", json!({ "native": "^1.0.0" }));
    for (key, value) in fields.as_object().expect("fields are an object") {
        ui[key] = value.clone();
    }
    Project::workspace(
        registry,
        repo_json(json!({})),
        &[("packages/ui", ui), ("packages/a", json!({ "name": "a" }))],
    )
}

const BUILT: &str = "packages/ui/node_modules/native/built";

#[test]
fn trust_writes_to_the_root() {
    let registry = MockRegistry::start();
    let project = workspace_with_native(&registry, json!({}));
    project
        .craft_in("packages/ui")
        .arg("install")
        .assert()
        .success()
        .stderr(contains(
            "\"trustedDependencies\" in the workspace root's package.json",
        ));
    let member = project.read_file("packages/ui/package.json");
    assert!(missing(&project, BUILT));

    project
        .craft_in("packages/ui")
        .args(["trust", "native"])
        .assert()
        .success()
        .stdout(contains("Trusted native").and(contains("Ran install scripts of native@1.0.0")));

    assert_eq!(
        project.package_json()["trustedDependencies"],
        json!(["native"])
    );
    assert_eq!(project.read_file("packages/ui/package.json"), member);
    assert!(!missing(&project, BUILT));
}

#[test]
fn trust_changes_nothing_when_a_member_cannot_be_read() {
    let registry = MockRegistry::start();
    let project = workspace_with_native(&registry, json!({}));
    let root = project.read_file("package.json");
    project.write_file("packages/a/package.json", "{ broken");

    project
        .craft_in("packages/ui")
        .args(["trust", "native"])
        .assert()
        .failure()
        .stderr(names_file("packages/a/package.json"));

    assert_eq!(project.read_file("package.json"), root);
}

#[test]
fn a_members_trusted_dependencies_are_ignored() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "1.0.0"));
    let project = workspace_with_native(&registry, json!({ "trustedDependencies": ["native"] }));
    let commands: [(&[&str], usize); 9] = [
        (&["install"], 1),
        (&["ci"], 1),
        (&["add", "ms"], 1),
        (&["update"], 1),
        (&["trust", "ms"], 1),
        (&["remove", "ms"], 0),
        (&["outdated"], 0),
        (&["list"], 0),
        (&["why", "native"], 0),
    ];

    for (args, warnings) in commands {
        let output = project
            .craft_in("packages/ui")
            .args(args)
            .assert()
            .success();
        let stderr = String::from_utf8_lossy(&output.get_output().stderr).into_owned();

        let count = stderr
            .matches("ignoring trustedDependencies in packages/ui/package.json")
            .count();
        assert_eq!(count, warnings, "{args:?}: {stderr}");
        assert!(missing(&project, BUILT), "{args:?}");
    }
}

/// `apps/web` links `@acme/ui`, also as `kit`, and needs `debug`, which needs `ms`. `packages/ui`
/// needs `ms` and `zod`.
fn workspace_to_inspect(registry: &MockRegistry) -> Project {
    registry
        .publish(PackageFixture::new("ms", "2.0.0"))
        .publish(PackageFixture::new("zod", "3.0.0"))
        .publish(PackageFixture::new("debug", "4.0.0").dependency("ms", "^2.0.0"));
    let web = json!({
        "@acme/ui": "workspace:^",
        "debug": "^4.0.0",
        "kit": "workspace:@acme/ui@*",
    });
    let mut ui = manifest_with("@acme/ui", json!({ "ms": "^2.0.0", "zod": "^3.0.0" }));
    ui["version"] = json!("1.0.0");
    let project = Project::workspace(
        registry,
        repo_json(json!({ "ms": "^2.0.0" })),
        &[("apps/web", manifest_with("web", web)), ("packages/ui", ui)],
    );
    project.craft().arg("install").assert().success();
    project
}

#[test]
fn list_and_why_answer_for_the_current_member() {
    let registry = MockRegistry::start();
    let project = workspace_to_inspect(&registry);
    let web_list = "dependencies:\n@acme/ui (workspace: packages/ui)\ndebug 4.0.0\n└── ms 2.0.0\nkit (workspace: packages/ui)\n";
    let cases: [(&str, &[&str], &str); 9] = [
        ("apps/web", &["list", "--depth", "1"], web_list),
        (
            "packages/ui",
            &["list"],
            "dependencies:\nms 2.0.0\nzod 3.0.0\n",
        ),
        (".", &["list"], "dependencies:\nms 2.0.0\n"),
        ("apps", &["list"], "dependencies:\nms 2.0.0\n"),
        (
            "apps/web",
            &["why", "ms"],
            "ms 2.0.0\n  dependencies: debug 4.0.0 → ms 2.0.0\n",
        ),
        (
            "packages/ui",
            &["why", "ms"],
            "ms 2.0.0\n  dependencies: ms 2.0.0\n",
        ),
        ("apps/web", &["why", "zod"], "zod is not installed\n"),
        (
            "apps/web",
            &["why", "@acme/ui"],
            "@acme/ui (workspace: packages/ui)\n  dependencies: @acme/ui (workspace: packages/ui)\n  dependencies: kit (workspace: packages/ui)\n",
        ),
        (".", &["why", "@acme/ui"], "@acme/ui is not installed\n"),
    ];

    for (dir, args, stdout) in cases {
        project
            .craft_in(dir)
            .args(args)
            .assert()
            .success()
            .stdout(stdout)
            .stderr("");
    }
}

#[test]
fn questions_about_a_member_that_is_not_locked_ask_for_an_install() {
    let registry = MockRegistry::start();
    let project = workspace_to_inspect(&registry);
    project.write_file(
        "packages/new/package.json",
        &manifest_with("new", json!({ "ms": "^2.0.0" })).to_string(),
    );

    for args in [&["list"][..], &["why", "ms"], &["outdated"]] {
        project
            .craft_in("packages/new")
            .args(args)
            .assert()
            .failure()
            .stderr("error: packages/new is not in craft.lock; run `craft install` to update it\n");
    }
}

#[test]
fn list_and_why_print_no_install_warnings() {
    let registry = MockRegistry::start();
    let link = |name: &str, to: &str| manifest_with(name, json!({ to: "workspace:*" }));
    let project = Project::workspace(
        &registry,
        repo_json(json!({})),
        &[
            ("packages/a", link("a", "b")),
            ("packages/b", link("b", "a")),
        ],
    );
    project
        .craft()
        .arg("install")
        .assert()
        .success()
        .stderr(contains("in a cycle"));

    for args in [&["list"][..], &["why", "b"], &["outdated"]] {
        project
            .craft_in("packages/a")
            .args(args)
            .assert()
            .success()
            .stderr("");
    }
}

#[test]
fn list_and_why_need_only_the_lockfile_of_a_single_project() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.0.0"));
    let project = Project::new(&registry, manifest_with("app", json!({ "ms": "^2.0.0" })));
    project.craft().arg("install").assert().success();
    let assert_answers = || {
        for (args, stdout) in [
            (&["list"][..], "dependencies:\nms 2.0.0\n"),
            (&["why", "ms"], "ms 2.0.0\n  dependencies: ms 2.0.0\n"),
        ] {
            project
                .craft()
                .args(args)
                .assert()
                .success()
                .stdout(stdout)
                .stderr("");
        }
    };

    project.write_file("package.json", "{ broken");
    assert_answers();
    std::fs::remove_file(project.path().join("package.json")).expect("remove package.json");
    assert_answers();
}

#[test]
fn outdated_reads_the_root_lockfile_and_skips_local_links() {
    let registry = MockRegistry::start();
    let project = workspace_to_inspect(&registry);
    registry
        .publish(PackageFixture::new("@acme/ui", "9.0.0"))
        .publish(PackageFixture::new("debug", "4.1.0"))
        .publish(PackageFixture::new("zod", "4.0.0"));
    let mut web = json_file(&project, "apps/web/package.json");
    web["dependencies"]["@acme/ui"] = json!("^1.0.0");
    project.write_file("apps/web/package.json", &web.to_string());
    project.craft().arg("install").assert().success();
    assert_eq!(
        locked(&project, "apps/web", "@acme/ui"),
        "workspace:packages/ui"
    );

    for (dir, row) in [
        ("apps/web", "debug    4.0.0    4.1.0   4.1.0   dependencies"),
        (
            "packages/ui",
            "zod      3.0.0    3.0.0   4.0.0   dependencies",
        ),
    ] {
        project
            .craft_in(dir)
            .arg("outdated")
            .assert()
            .success()
            .stdout(format!("Package  Current  Wanted  Latest  Type\n{row}\n"))
            .stderr("");
    }
}

/// `web` needs `ui`, which needs `utils`. Each package, the root included, has the scripts that
/// `scripts` returns for its name.
fn workspace_with_scripts(registry: &MockRegistry, scripts: impl Fn(&str) -> Value) -> Project {
    let manifest = |name: &str, dependencies: Value| {
        json!({
            "name": name,
            "version": "1.0.0",
            "dependencies": dependencies,
            "scripts": scripts(name),
        })
    };
    let mut root = repo_json(json!({}));
    root["scripts"] = scripts("repo");
    Project::workspace(
        registry,
        root,
        &[
            ("apps/web", manifest("web", json!({ "ui": "workspace:*" }))),
            (
                "packages/ui",
                manifest("ui", json!({ "utils": "workspace:*" })),
            ),
            ("packages/utils", manifest("utils", json!({}))),
        ],
    )
}

/// Appends `name` to `ran.txt` at the root of [`workspace_with_scripts`].
fn log_script(name: &str) -> String {
    let file = if name == "repo" {
        "ran.txt"
    } else {
        "../../ran.txt"
    };
    append_script(file, name)
}

#[test]
fn prepares_members_before_their_dependents_and_the_root_last() {
    let registry = MockRegistry::start();
    for start in [".", "apps/web"] {
        let project =
            workspace_with_scripts(&registry, |name| json!({ "prepare": log_script(name) }));

        project.craft_in(start).arg("install").assert().success();
        assert_eq!(project.read_file("ran.txt"), "utils\nui\nweb\nrepo\n");

        project
            .craft_in(start)
            .arg("install")
            .assert()
            .success()
            .stdout(contains("Already up to date"));
        project.craft_in(start).arg("ci").assert().success();
        assert_eq!(
            project.read_file("ran.txt"),
            "utils\nui\nweb\nrepo\n".repeat(2)
        );
    }
}

#[test]
fn member_scripts_run_in_order_in_their_own_folder() {
    let registry = MockRegistry::start();
    let project = Project::workspace(
        &registry,
        repo_json(json!({})),
        &[(
            "packages/ui",
            json!({
                "name": "@acme/ui",
                "version": "1.2.0",
                "scripts": {
                    "prepare": "node log.js",
                    "postinstall": "node log.js",
                    "install": "node log.js",
                    "preinstall": "node log.js",
                    "build": "node log.js",
                },
            }),
        )],
    );
    create_dir(&project, "apps");
    project.write_file("packages/ui/binding.gyp", "{}");
    project.write_file(
        "packages/ui/log.js",
        r#"const { basename, dirname } = require('path');
const env = process.env;
require('fs').appendFileSync('log.txt', [
    env.npm_lifecycle_event,
    env.npm_package_name,
    env.npm_package_version,
    basename(dirname(env.npm_package_json)),
    basename(env.INIT_CWD),
    basename(process.cwd()),
].join(' ') + '\n');
"#,
    );

    project.craft_in("apps").arg("install").assert().success();

    let expected: String = ["preinstall", "install", "postinstall", "prepare"]
        .map(|event| format!("{event} @acme/ui 1.2.0 ui apps ui\n"))
        .concat();
    assert_eq!(project.read_file("packages/ui/log.txt"), expected);
}

#[test]
fn a_failing_member_script_fails_the_install() {
    let registry = MockRegistry::start();
    let with_prepare = |name: &str, prepare: &str| json!({ "name": name, "scripts": { "prepare": prepare, "preinstall": print_script("early") } });
    let slowly = |then: &str| format!("node -e \"setTimeout(() => {{ {then} }}, 400)\"");
    let mut web = with_prepare("web", &create_file_script("ran.txt"));
    web["dependencies"] = json!({ "a": "workspace:*" });
    let mut root = repo_json(json!({}));
    root["scripts"] = json!({ "prepare": create_file_script("ran.txt") });
    let project = Project::workspace(
        &registry,
        root,
        &[
            (
                "packages/a",
                with_prepare("a", &slowly("console.log('a broke'); process.exit(7)")),
            ),
            ("packages/b", with_prepare("b", "echo b broke&& exit 3")),
            (
                "packages/c",
                with_prepare("c", &slowly("require('fs').writeFileSync('ran.txt', '')")),
            ),
            ("apps/web", web),
        ],
    );

    for _ in 0..2 {
        project
            .craft()
            .arg("install")
            .assert()
            .failure()
            .stderr(contains(
                "prepare script of packages/a failed with exit code 7:\na broke",
            ))
            .stderr(contains("b broke").not().and(contains("early").not()));
    }

    assert!(!missing(&project, "packages/c/ran.txt"));
    for path in [
        "apps/web/ran.txt",
        "ran.txt",
        "craft.lock",
        "node_modules/.craft/state",
    ] {
        assert!(missing(&project, path), "{path}");
    }
}

#[test]
fn a_failing_member_script_keeps_the_old_lockfile() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = unlinked_workspace(&registry);
    project.craft().arg("install").assert().success();
    let lockfile = project.read_file("craft.lock");
    project.write_file(
        "packages/ui/package.json",
        &json!({
            "name": "@acme/ui",
            "dependencies": { "ms": "^2.0.0" },
            "scripts": { "postinstall": "exit 1" },
        })
        .to_string(),
    );

    project
        .craft()
        .arg("install")
        .assert()
        .failure()
        .stderr(contains("postinstall script of packages/ui failed"));

    assert_eq!(project.read_file("craft.lock"), lockfile);
    assert!(missing(&project, "node_modules/.craft/state"));
}

#[test]
fn ignore_scripts_skips_member_scripts() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = workspace_with_scripts(&registry, |name| json!({ "prepare": log_script(name) }));

    for args in [
        &["install", "--ignore-scripts"][..],
        &["ci", "--ignore-scripts"],
        &["add", "ms"],
        &["update"],
        &["remove", "ms"],
    ] {
        project
            .craft_in("packages/ui")
            .args(args)
            .assert()
            .success();
        assert!(missing(&project, "ran.txt"), "{args:?}");
    }
}

#[test]
fn shows_member_script_output_only_with_debug() {
    let registry = MockRegistry::start();
    let scripts = |_: &str| json!({ "prepare": print_script("compiling") });
    let quiet = workspace_with_scripts(&registry, scripts);
    let debug = workspace_with_scripts(&registry, scripts);
    let shown = |args: &[&str], project: &Project| {
        let output = project.craft().args(args).assert().success();
        let output = output.get_output();
        let count = |stream: &[u8]| {
            String::from_utf8_lossy(stream)
                .matches("compiling\n")
                .count()
        };
        (count(&output.stdout), count(&output.stderr))
    };

    assert_eq!(shown(&["install"], &quiet), (1, 0));
    assert_eq!(shown(&["--debug", "install"], &debug), (1, 3));
}

#[test]
fn members_in_a_cycle_run_their_scripts() {
    let registry = MockRegistry::start();
    let project = workspace_with_scripts(&registry, |name| json!({ "prepare": log_script(name) }));
    let mut utils = json_file(&project, "packages/utils/package.json");
    utils["dependencies"] = json!({ "ui": "workspace:*" });
    project.write_file("packages/utils/package.json", &utils.to_string());

    project.craft().arg("install").assert().success();

    let ran = project.read_file("ran.txt");
    let mut names: Vec<&str> = ran.lines().collect();
    names[..2].sort();
    assert_eq!(names, ["ui", "utils", "web", "repo"]);
}

#[test]
fn a_cycle_through_the_root_keeps_the_order_of_its_members() {
    let registry = MockRegistry::start();
    let member = |name: &str, dependency: &str| {
        json!({
            "name": name,
            "dependencies": { dependency: "workspace:*" },
            "scripts": { "prepare": log_script(name) },
        })
    };
    let mut root = repo_json(json!({ "a": "workspace:*" }));
    root["scripts"] = json!({ "prepare": log_script("repo") });
    let project = Project::workspace(
        &registry,
        root,
        &[
            ("packages/a", member("a", "z")),
            ("packages/z", member("z", "repo")),
        ],
    );

    project
        .craft()
        .arg("install")
        .assert()
        .success()
        .stderr(contains("depend on each other in a cycle"));

    assert_eq!(project.read_file("ran.txt"), "z\na\nrepo\n");
}

#[test]
fn a_failed_script_that_installed_leaves_an_install_to_do() {
    let registry = MockRegistry::start();
    let single = Project::new(
        &registry,
        json!({ "name": "app", "scripts": { "prepare": "node nested.js" } }),
    );
    let workspace = Project::workspace(
        &registry,
        repo_json(json!({})),
        &[(
            "packages/ui",
            json!({ "name": "ui", "scripts": { "prepare": "node nested.js" } }),
        )],
    );
    let nested = format!(
        "if (process.env.NESTED) process.exit(0);
const {{ status }} = require('child_process').spawnSync({}, ['install'], {{
    env: {{ ...process.env, NESTED: '1' }},
}});
require('fs').writeFileSync('nested-status', String(status));
process.exit(3);
",
        json!(env!("CARGO_BIN_EXE_craft"))
    );

    for (project, dir) in [(&single, ""), (&workspace, "packages/ui/")] {
        project.write_file(&format!("{dir}nested.js"), &nested);

        for _ in 0..2 {
            project.craft().arg("install").assert().failure();
            assert_eq!(project.read_file(&format!("{dir}nested-status")), "0");
            assert!(missing(project, "node_modules/.craft/state"));
        }
    }
}

#[test]
fn scripts_never_see_the_name_of_another_package() {
    let registry = MockRegistry::start();
    let show = r#"node -e "const e = process.env; require('fs').writeFileSync('env.txt', [e.npm_package_name, e.npm_package_version].join())""#;
    let project = Project::workspace(
        &registry,
        json!({ "workspaces": ["packages/*"], "scripts": { "prepare": show } }),
        &[("packages/ui", json!({ "scripts": { "prepare": show } }))],
    );

    project
        .craft()
        .arg("install")
        .env("npm_package_name", "outer")
        .env("npm_package_version", "9.9.9")
        .assert()
        .success();

    assert_eq!(project.read_file("env.txt"), ",");
    assert_eq!(project.read_file("packages/ui/env.txt"), ",");
}

#[cfg(unix)]
#[test]
fn building_a_bin_never_changes_files_outside_its_package() {
    let registry = MockRegistry::start();
    let outside = tempfile::tempdir().expect("tempdir");
    let file = |name: &str| outside.path().join(name);
    std::fs::create_dir_all(file("dir")).expect("create directory");
    for name in ["linked.js", "dir/f"] {
        std::fs::write(file(name), "").expect("write file");
        set_mode(&file(name), 0o644);
    }
    let project = workspace_with_scripts(&registry, |name| match name {
        "ui" => json!({ "prepare": "node build.js" }),
        _ => json!({}),
    });
    let mut ui = json_file(&project, "packages/ui/package.json");
    ui["bin"] = json!({ "linked": "cli.js", "in-dir": "dist/f", "inside": "inside.js" });
    project.write_file("packages/ui/package.json", &ui.to_string());
    project.write_file(
        "packages/ui/build.js",
        &format!(
            "const fs = require('fs');
fs.symlinkSync({}, 'cli.js');
fs.symlinkSync({}, 'dist');
fs.writeFileSync('real.js', '');
fs.symlinkSync('real.js', 'inside.js');
",
            json!(file("linked.js")),
            json!(file("dir")),
        ),
    );

    let output = project.craft().arg("install").assert().success();

    let stderr = String::from_utf8_lossy(&output.get_output().stderr).into_owned();
    for (bin, target) in [("linked", "linked.js"), ("in-dir", "dir/f")] {
        let warning = format!("warning: bin {bin} of ui points outside the package (");
        let lines: Vec<&str> = stderr
            .lines()
            .filter(|line| line.starts_with(&warning))
            .collect();
        assert_eq!(lines.len(), 1, "{stderr}");
        assert!(lines[0].ends_with(&format!(
            "{target}) and isn't executable; craft leaves it as it is"
        )));
    }
    assert_eq!(stderr.lines().count(), 2, "{stderr}");
    assert_eq!(mode_of(&file("linked.js")), 0o644);
    assert_eq!(mode_of(&file("dir/f")), 0o644);
    let inside = project.path().join("packages/ui/real.js");
    assert_eq!(mode_of(&inside) & 0o111, 0o111);
    assert!(!missing(&project, "apps/web/node_modules/.bin/linked"));
}

#[cfg(unix)]
#[test]
fn a_bin_built_at_the_workspace_root_runs_in_the_members_dependents() {
    let registry = MockRegistry::start();
    let project = workspace_with_scripts(&registry, |name| match name {
        "ui" => json!({ "prepare": "cp source.js dist/cli.js" }),
        "web" => json!({ "prepare": "ui > built-with.txt" }),
        _ => json!({}),
    });
    let mut ui = json_file(&project, "packages/ui/package.json");
    ui["bin"] = json!("dist/cli.js");
    project.write_file("packages/ui/package.json", &ui.to_string());
    project.write_file(
        "packages/ui/source.js",
        "#!/usr/bin/env node\nconsole.log('ui ran');\n",
    );
    create_dir(&project, "dist/ui");
    symlink(&project, "../../dist/ui", "packages/ui/dist");

    project.craft().arg("install").assert().success().stderr("");

    assert_eq!(project.read_file("apps/web/built-with.txt"), "ui ran\n");
}

#[cfg(unix)]
#[test]
fn a_members_bin_in_an_installed_package_is_left_alone() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3").file("tool.js", ""));
    let project = workspace_with_scripts(&registry, |_| json!({}));
    let mut ui = json_file(&project, "packages/ui/package.json");
    ui["bin"] = json!("cli.js");
    ui["dependencies"]["ms"] = json!("^2.0.0");
    project.write_file("packages/ui/package.json", &ui.to_string());
    symlink(&project, "node_modules/ms/tool.js", "packages/ui/cli.js");

    for (args, warnings) in [(&["install"][..], 1), (&["ci"], 1), (&["install"], 0)] {
        let output = project.craft().args(args).assert().success();
        let stderr = String::from_utf8_lossy(&output.get_output().stderr).into_owned();

        let count = stderr
            .matches("warning: bin ui of ui points outside the package (../../node_modules/")
            .count();
        assert_eq!(count, warnings, "{args:?}: {stderr}");
        let tool = project.path().join("packages/ui/cli.js");
        assert_eq!(mode_of(&tool) & 0o111, 0, "{args:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_bin_built_by_a_symlinked_member_runs_in_its_dependents() {
    let registry = MockRegistry::start();
    let project = Project::workspace(
        &registry,
        repo_json(json!({})),
        &[
            (
                "vendor/ui",
                json!({
                    "name": "ui",
                    "bin": "cli.js",
                    "scripts": { "prepare": "cp source.js cli.js" },
                }),
            ),
            (
                "apps/web",
                json!({
                    "name": "web",
                    "dependencies": { "ui": "workspace:*" },
                    "scripts": { "prepare": "ui > built-with.txt" },
                }),
            ),
        ],
    );
    symlink(&project, "../vendor/ui", "packages/ui");
    project.write_file(
        "vendor/ui/source.js",
        "#!/usr/bin/env node\nconsole.log('ui ran');\n",
    );

    project.craft().arg("install").assert().success();

    assert_eq!(project.read_file("apps/web/built-with.txt"), "ui ran\n");
}

#[test]
fn a_bin_built_by_a_member_runs_in_its_dependents() {
    let registry = MockRegistry::start();
    let project = workspace_with_scripts(&registry, |name| match name {
        "ui" => json!({ "prepare": "node build.js" }),
        "web" => json!({ "prepare": "ui > built-with.txt" }),
        "repo" => json!({ "prepare": "tool" }),
        _ => json!({}),
    });
    let mut root = project.package_json();
    root["dependencies"] = json!({ "tool": "workspace:*" });
    project.write_file("package.json", &root.to_string());
    project.write_file(
        "packages/tool/package.json",
        &json!({
            "name": "tool",
            "bin": "dist/cli.js",
            "scripts": { "prepare": "node ../ui/build.js" },
        })
        .to_string(),
    );
    let mut ui = json_file(&project, "packages/ui/package.json");
    ui["bin"] = json!("dist/cli.js");
    project.write_file("packages/ui/package.json", &ui.to_string());
    project.write_file(
        "packages/ui/build.js",
        r##"const fs = require('fs');
fs.mkdirSync('dist');
fs.writeFileSync('dist/cli.js', "#!/usr/bin/env node\nconsole.log('ui ran');\n");
"##,
    );

    project.craft().arg("install").assert().success();

    assert_eq!(project.read_file("apps/web/built-with.txt"), "ui ran\n");
}

/// Writes a script that prints `text`, marked executable as build tools do for bins.
fn write_executable(project: &Project, path: &str, text: &str) {
    project.write_file(
        path,
        &format!("#!/usr/bin/env node\nconsole.log('{text}');\n"),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(project.path().join(path), permissions).expect("make executable");
    }
}

#[cfg(unix)]
fn set_mode(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("set permissions");
}

#[cfg(unix)]
fn mode_of(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    let metadata = std::fs::metadata(path).expect("file metadata");
    metadata.permissions().mode() & 0o777
}

fn write_lib(project: &Project, dir: &str, name: &str) {
    let manifest = json!({ "name": name, "version": "1.0.0" });
    project.write_file(&format!("{dir}/package.json"), &manifest.to_string());
}

fn remove_dir(project: &Project, dir: &str) {
    let path = project.path().join(dir);
    if path.exists() {
        std::fs::remove_dir_all(path).expect("remove directory");
    }
}

fn missing(project: &Project, relative_path: &str) -> bool {
    std::fs::symlink_metadata(project.path().join(relative_path)).is_err()
}

/// Whether output names the file at `path`, whichever separators the platform prints.
fn names_file(path: &str) -> impl Predicate<[u8]> {
    let path = path.to_string();
    predicate::function(move |output: &[u8]| {
        String::from_utf8_lossy(output)
            .replace('\\', "/")
            .contains(&path)
    })
}
