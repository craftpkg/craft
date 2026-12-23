use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;
use serde_json::{Value, json};
use testkit::{MockRegistry, PackageFixture};

use crate::common::Project;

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
#[ignore = "fixed by W1.1: installs only the root importer"]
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
#[ignore = "fixed by W1.1: a member installs as its own project"]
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
#[ignore = "fixed by W1.2: workspace: dependencies are rejected"]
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
#[ignore = "fixed by W1.2: workspace: dependencies are rejected"]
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
