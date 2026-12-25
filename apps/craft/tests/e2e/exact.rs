use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;
use serde_json::{Value, json};
use testkit::{MockRegistry, PackageFixture};

use crate::common::{Project, block_on};

#[test]
fn deeper_dependencies_stay_on_their_locked_version() {
    for args in [&["ci"][..], &["install", "--frozen-lockfile"], &["install"]] {
        let registry = MockRegistry::start();
        let project = drifting_project(&registry);
        let lockfile = project.read_file("craft.lock");
        std::fs::remove_dir_all(project.path().join("node_modules")).expect("remove node_modules");

        project.craft().args(args).assert().success();

        assert_eq!(ms_of(&project, "a"), "2.0.0");
        assert_eq!(ms_of(&project, "c"), "2.1.0");
        assert_eq!(project.read_file("craft.lock"), lockfile);
    }
}

#[test]
fn adding_a_newer_version_leaves_locked_packages_alone() {
    let registry = MockRegistry::start();
    let project = project_with_a(&registry);
    registry.publish(PackageFixture::new("ms", "2.1.0"));

    // The second time craft.lock has both versions to choose from.
    for _ in 0..2 {
        project.craft().args(["add", "ms@2.1.0"]).assert().success();

        assert_eq!(ms_of(&project, "a"), "2.0.0");
        assert_eq!(project.required_version("ms"), Ok("2.1.0".to_string()));
    }
}

#[test]
fn update_moves_deeper_dependencies_only_when_asked() {
    let registry = MockRegistry::start();
    let project = drifting_project(&registry);

    project.craft().args(["update", "a"]).assert().success();
    assert_eq!(ms_of(&project, "a"), "2.0.0");

    project.craft().arg("update").assert().success();
    assert_eq!(ms_of(&project, "a"), "2.1.0");
}

#[test]
fn a_changed_local_folder_gets_its_new_range() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.0.0"));
    let project = Project::new(
        &registry,
        json!({ "dependencies": { "lib": "file:./lib" } }),
    );
    write_lib(&project, "^2.0.0");
    project.craft().arg("install").assert().success();
    assert_eq!(ms_of(&project, "lib"), "2.0.0");
    registry.publish(PackageFixture::new("ms", "2.1.0"));

    write_lib(&project, "^2.1.0");
    project.craft().arg("install").assert().success();

    assert_eq!(ms_of(&project, "lib"), "2.1.0");
}

#[test]
fn an_unchanged_local_folder_keeps_its_locked_versions() {
    let registry = MockRegistry::start();
    let project = drifting_project(&registry);
    write_lib(&project, "2.0.0");
    project.craft().args(["add", "./lib"]).assert().success();
    // Still met by the recorded version, so only the record tells it from 2.1.0.
    write_lib(&project, "^2.0.0");

    for args in [&["ci"][..], &["install"]] {
        project.craft().args(args).assert().success();

        assert_eq!(ms_of(&project, "lib"), "2.0.0");
    }
}

#[test]
fn frozen_installs_fail_when_a_recorded_package_is_missing() {
    let registry = MockRegistry::start();
    let project = drifting_project(&registry);
    remove_locked_package(&project, "ms@2.0.0");

    project
        .craft()
        .arg("ci")
        .assert()
        .failure()
        .stderr(contains(
            "ms@^2.0.0 is not in craft.lock; run `craft install` to update it",
        ));

    project.craft().arg("install").assert().success();
    let lock = lockfile(&project);
    let ms_key = lock["packages"]["a@1.0.0"]["dependencies"]["ms"]
        .as_str()
        .expect("a records ms");
    assert!(lock["packages"][ms_key].is_object(), "{ms_key}");
}

#[test]
fn frozen_installs_do_not_skip_a_missing_package_as_optional() {
    for missing in ["native@1.0.0", "libs@1.0.0"] {
        let registry = MockRegistry::start();
        registry
            .publish(PackageFixture::new("libs", "1.0.0"))
            .publish(PackageFixture::new("native", "1.0.0").dependency("libs", "^1.0.0"))
            .publish(
                PackageFixture::new("wrapper", "1.0.0").optional_dependency("native", "1.0.0"),
            );
        let project = Project::new(
            &registry,
            json!({ "dependencies": { "wrapper": "^1.0.0" } }),
        );
        project.craft().arg("install").assert().success();
        remove_locked_package(&project, missing);

        project
            .craft()
            .arg("ci")
            .assert()
            .failure()
            .stderr(contains("is not in craft.lock"));
    }
}

#[test]
fn a_lockfile_from_another_platform_still_installs() {
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("libs", "1.0.0"))
        .publish(
            PackageFixture::new("native", "1.0.0")
                .manifest_field("os", json!(["linux"]))
                .manifest_field("cpu", json!(["x64"]))
                .optional_dependency("libs", "^1.0.0"),
        )
        .publish(
            PackageFixture::new("wrapper", "1.0.0")
                .optional_dependency("native", "1.0.0")
                .optional_dependency("libs", "^1.0.0"),
        );
    let project = Project::new(
        &registry,
        json!({ "dependencies": { "wrapper": "^1.0.0" } }),
    );
    project
        .craft()
        .arg("install")
        .env("CRAFT_OS", "darwin")
        .assert()
        .success();

    project
        .craft()
        .arg("ci")
        .env("CRAFT_OS", "linux")
        .env("CRAFT_CPU", "x64")
        .assert()
        .success()
        .stderr(contains("skipping").not());

    let wrapper = real_path(&project, "wrapper");
    let native = std::fs::canonicalize(wrapper.with_file_name("native")).expect("native is linked");
    assert!(native.with_file_name("libs").join("package.json").is_file());
}

#[test]
fn an_install_marked_current_by_an_older_craft_is_laid_out_again() {
    let registry = MockRegistry::start();
    let project = drifting_project(&registry);
    let newer_ms = real_path(&project, "c").with_file_name("ms");
    let newer_ms = std::fs::canonicalize(newer_ms).expect("ms of c");
    let ms_link = real_path(&project, "a").with_file_name("ms");
    block_on(fsutil::force_symlink_dir(&newer_ms, &ms_link)).expect("repoint ms");
    assert_eq!(ms_of(&project, "a"), "2.1.0");
    let state = project.read_file("node_modules/.craft/state");
    project.write_file(
        "node_modules/.craft/state",
        &state.replace("layout: 2\n", ""),
    );

    project.craft().arg("install").assert().success();

    assert_eq!(ms_of(&project, "a"), "2.0.0");
    project
        .craft()
        .arg("install")
        .assert()
        .success()
        .stdout("Already up to date\n");
}

/// `a` with `ms` 2.0.0, the only one published.
fn project_with_a(registry: &MockRegistry) -> Project {
    registry
        .publish(PackageFixture::new("ms", "2.0.0"))
        .publish(PackageFixture::new("a", "1.0.0").dependency("ms", "^2.0.0"));
    let project = Project::new(registry, json!({ "dependencies": { "a": "^1.0.0" } }));
    project.craft().arg("install").assert().success();
    project
}

/// `a` locked with `ms` 2.0.0, beside `c` with `ms` 2.1.0, which `a` accepts too.
fn drifting_project(registry: &MockRegistry) -> Project {
    let project = project_with_a(registry);
    registry
        .publish(PackageFixture::new("ms", "2.1.0"))
        .publish(PackageFixture::new("c", "1.0.0").dependency("ms", "2.1.0"));
    project.craft().args(["add", "c"]).assert().success();
    project
}

/// The version of `ms` that `package`, a dependency of the project, loads.
fn ms_of(project: &Project, package: &str) -> String {
    let manifest = real_path(project, package)
        .with_file_name("ms")
        .join("package.json");
    let content = std::fs::read_to_string(manifest).expect("read package.json of ms");
    let manifest: Value = serde_json::from_str(&content).expect("package.json is valid JSON");
    manifest["version"].as_str().expect("version").to_string()
}

fn real_path(project: &Project, package: &str) -> std::path::PathBuf {
    std::fs::canonicalize(project.path().join("node_modules").join(package))
        .unwrap_or_else(|error| panic!("{package} is not installed: {error}"))
}

fn write_lib(project: &Project, ms_range: &str) {
    let manifest = json!({
        "name": "lib",
        "version": "1.0.0",
        "dependencies": { "ms": ms_range },
    });
    project.write_file("lib/package.json", &manifest.to_string());
}

fn lockfile(project: &Project) -> Value {
    serde_json::from_str(&project.read_file("craft.lock")).expect("craft.lock is valid JSON")
}

fn remove_locked_package(project: &Project, key: &str) {
    let mut lock = lockfile(project);
    let removed = lock["packages"]
        .as_object_mut()
        .expect("packages")
        .remove(key);
    assert!(removed.is_some(), "{key} is not locked");
    project.write_file("craft.lock", &lock.to_string());
}
