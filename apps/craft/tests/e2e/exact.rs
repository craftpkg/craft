use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;
use serde_json::{Value, json};
use testkit::{MockRegistry, PackageFixture};

use crate::common::{Project, block_on};
use crate::random_trees::assert_matches_lockfile;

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

#[test]
fn a_peer_nobody_provides_stays_on_its_locked_version() {
    let registry = MockRegistry::start();
    publish_plugin(&registry);
    let project = Project::new(&registry, json!({ "dependencies": { "plugin": "^1.0.0" } }));
    project.craft().arg("install").assert().success();
    registry
        .publish(PackageFixture::new("core", "1.1.0"))
        .publish(PackageFixture::new("other", "1.0.0").dependency("core", "1.1.0"));

    project.craft().args(["add", "other"]).assert().success();
    assert_eq!(peer_of(&project, "plugin", "core"), "1.0.0");
    project
        .craft()
        .arg("ci")
        .assert()
        .success()
        .stderr(contains("several versions").not());

    assert_eq!(peer_of(&project, "plugin", "core"), "1.0.0");
    assert_eq!(peer_of(&project, "other", "core"), "1.1.0");
}

#[test]
fn members_keep_their_own_version_of_a_peer() {
    let registry = MockRegistry::start();
    publish_plugin(&registry);
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["packages/*"] }),
        &[
            (
                "packages/a",
                json!({ "name": "a", "dependencies": { "plugin": "^1.0.0" } }),
            ),
            ("packages/b", json!({ "name": "b" })),
        ],
    );
    project.craft().arg("install").assert().success();
    registry.publish(PackageFixture::new("core", "1.1.0"));
    project
        .craft_in("packages/b")
        .args(["add", "plugin", "core@1.1.0"])
        .assert()
        .success();

    project.craft().arg("ci").assert().success();

    assert_eq!(peer_in(&project, "packages/a", "plugin", "core"), "1.0.0");
    assert_eq!(peer_in(&project, "packages/b", "plugin", "core"), "1.1.0");
}

#[test]
fn frozen_installs_warn_about_several_versions_of_a_peer() {
    // The version b provided, whether a also has `other` with core 1.1.0, and what `craft ci` picks.
    for (removed, has_other, chosen) in [
        ("1.1.0", false, "1.1.0"),
        ("2.0.0", false, "1.0.0"),
        ("2.0.0", true, "1.0.0"),
    ] {
        let registry = MockRegistry::start();
        let project = project_with_two_unprovided_peers(&registry, removed, has_other);

        project.craft().arg("ci").assert().success().stderr(
            contains(format!(
                "warning: craft.lock has several versions of peer core for plugin@1.0.0: \
                 1.0.0, {removed}; installing {chosen} for all, run `craft install` to update it\n"
            ))
            .count(1),
        );
        for member in ["packages/a", "packages/b"] {
            assert_eq!(peer_in(&project, member, "plugin", "core"), chosen);
        }

        assert_install_settles_the_lockfile(&project);
    }
}

#[test]
fn an_install_settles_the_peers_left_by_a_remove() {
    let registry = MockRegistry::start();
    let project = project_with_two_unprovided_peers(&registry, "1.1.0", false);

    assert_install_settles_the_lockfile(&project);
}

/// `craft install` leaves one version of the peer, which `craft ci` then installs silently.
fn assert_install_settles_the_lockfile(project: &Project) {
    for command in ["install", "ci"] {
        project
            .craft()
            .arg(command)
            .assert()
            .success()
            .stderr(contains("several versions").not());

        assert_eq!(assert_matches_lockfile(project), Ok(()), "craft {command}");
    }
}

/// Two members with `plugin`: `a` was locked with core 1.0.0, and `b` with `removed`, which it
/// provided itself until `craft remove`.
fn project_with_two_unprovided_peers(
    registry: &MockRegistry,
    removed: &str,
    has_other: bool,
) -> Project {
    publish_plugin(registry);
    let project = Project::workspace(
        registry,
        json!({ "name": "repo", "workspaces": ["packages/*"] }),
        &[
            (
                "packages/a",
                json!({ "name": "a", "dependencies": { "plugin": "^1.0.0" } }),
            ),
            ("packages/b", json!({ "name": "b" })),
        ],
    );
    let craft_in = |dir: &str, args: &[&str]| {
        project.craft_in(dir).args(args).assert().success();
    };
    craft_in(".", &["install"]);
    registry
        .publish(PackageFixture::new("core", "1.1.0"))
        .publish(PackageFixture::new("core", "2.0.0"))
        .publish(PackageFixture::new("other", "1.0.0").dependency("core", "1.1.0"));
    if has_other {
        craft_in("packages/a", &["add", "other"]);
    }
    craft_in("packages/b", &["add", "plugin", &format!("core@{removed}")]);
    craft_in("packages/b", &["remove", "core"]);
    project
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

/// `plugin`, whose peer `core` has only 1.0.0 published.
fn publish_plugin(registry: &MockRegistry) {
    registry
        .publish(PackageFixture::new("core", "1.0.0"))
        .publish(PackageFixture::new("plugin", "1.0.0").peer_dependency("core", "^1.0.0"));
}

/// The version of `ms` that `package`, a dependency of the project, loads.
fn ms_of(project: &Project, package: &str) -> String {
    peer_of(project, package, "ms")
}

/// The version of `peer` that `package`, a dependency of the project, loads.
fn peer_of(project: &Project, package: &str, peer: &str) -> String {
    peer_in(project, ".", package, peer)
}

/// [`peer_of`] for a dependency of the member in `dir`.
fn peer_in(project: &Project, dir: &str, package: &str, peer: &str) -> String {
    let manifest = real_path_in(project, dir, package)
        .with_file_name(peer)
        .join("package.json");
    let content = std::fs::read_to_string(manifest)
        .unwrap_or_else(|error| panic!("read package.json of {peer}: {error}"));
    let manifest: Value = serde_json::from_str(&content).expect("package.json is valid JSON");
    manifest["version"].as_str().expect("version").to_string()
}

fn real_path(project: &Project, package: &str) -> std::path::PathBuf {
    real_path_in(project, ".", package)
}

fn real_path_in(project: &Project, dir: &str, package: &str) -> std::path::PathBuf {
    let link = project.path().join(dir).join("node_modules").join(package);
    std::fs::canonicalize(link)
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
