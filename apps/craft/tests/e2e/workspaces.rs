use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;
use serde_json::{Value, json};
use testkit::{MockRegistry, PackageFixture};

use crate::common::{Project, block_on, create_file_script};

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
        .stderr(contains("packages/ui/package.json"));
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
    symlink(&project, "../notes", "node_modules/.craft");

    project.craft().arg("install").assert().success();

    assert_eq!(project.read_file("notes/draft/text.md"), "mine");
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
    std::fs::remove_file(project.path().join("node_modules/.craft/state"))
        .expect("make the next install do its work again");

    project.craft().arg("install").assert().success();

    let bins = block_on(fsutil::bin_names(
        &project.path().join("apps/web/node_modules/.bin"),
    ));
    assert_eq!(bins.expect("bins are readable"), ["new"]);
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

fn remove_dir(project: &Project, dir: &str) {
    let path = project.path().join(dir);
    if path.exists() {
        std::fs::remove_dir_all(path).expect("remove directory");
    }
}

fn missing(project: &Project, relative_path: &str) -> bool {
    std::fs::symlink_metadata(project.path().join(relative_path)).is_err()
}
