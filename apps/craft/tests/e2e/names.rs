use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;
use serde_json::{Value, json};
use testkit::{MockRegistry, PackageFixture};

use crate::common::Project;

/// A project with a file of its own that a bad package name could reach.
fn project_with_source(registry: &MockRegistry, package_json: Value) -> Project {
    let project = Project::new(registry, package_json);
    project.write_file("src/index.js", "module.exports = 'mine';\n");
    project
}

fn assert_source_survives(project: &Project) {
    assert!(project.path().join("package.json").is_file());
    assert!(!project.path().join("src").is_symlink());
    assert_eq!(
        project.read_file("src/index.js"),
        "module.exports = 'mine';\n"
    );
}

#[test]
fn refuses_a_file_dependency_that_names_a_path() {
    let registry = MockRegistry::start();
    for section in ["dependencies", "optionalDependencies", "peerDependencies"] {
        let project = project_with_source(
            &registry,
            json!({ "name": "app", "dependencies": { "lib": "file:./lib" } }),
        );
        project.write_file("other/package.json", r#"{ "name": "other" }"#);
        project.write_file(
            "lib/package.json",
            &json!({ "name": "lib", section: { "../../../../src": "file:../other" } }).to_string(),
        );

        project.craft().arg("install").assert().failure().stderr(
            contains("invalid package name \"../../../../src\" in the dependencies of lib@file:")
                .and(contains("panicked").not()),
        );

        assert_source_survives(&project);
    }
}

#[test]
fn refuses_a_file_dependency_whose_own_name_is_a_path() {
    let registry = MockRegistry::start();
    for section in ["dependencies", "optionalDependencies"] {
        let project = project_with_source(
            &registry,
            json!({ "name": "app", section: { "lib": "file:./lib" } }),
        );
        project.write_file("lib/package.json", r#"{ "name": "../../../src" }"#);

        project.craft().arg("install").assert().failure().stderr(
            contains("lib@file:./lib").and(contains("invalid package name \"../../../src\"")),
        );

        assert_source_survives(&project);
    }
}

#[test]
fn refuses_names_in_published_packages_even_when_optional() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let alias = "../../../../src";
    registry
        .publish(PackageFixture::new("evil", "1.0.0").dependency(alias, "npm:ms@^2.0.0"))
        .publish(PackageFixture::new("evil", "2.0.0").optional_dependency(alias, "npm:ms@^2.0.0"))
        .publish(PackageFixture::new("evil", "3.0.0").peer_dependency(alias, "^2.0.0"))
        .publish(PackageFixture::new("wrapper", "1.0.0").optional_dependency("evil", "1.0.0"));

    for (dependency, version, culprit) in [
        ("evil", "1.0.0", "evil@1.0.0"),
        ("evil", "2.0.0", "evil@2.0.0"),
        ("evil", "3.0.0", "evil@3.0.0"),
        ("wrapper", "1.0.0", "evil@1.0.0"),
    ] {
        let project = project_with_source(
            &registry,
            json!({ "name": "app", "optionalDependencies": { dependency: version } }),
        );

        project
            .craft()
            .arg("install")
            .assert()
            .failure()
            .stderr(contains(format!(
                "invalid package name \"{alias}\" in the dependencies of {culprit}"
            )));

        assert_source_survives(&project);
    }
}

#[test]
fn refuses_names_in_the_projects_own_package_json() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    for (name, spec, invalid) in [
        ("../src", "npm:ms@^2.0.0", "../src"),
        ("ms", "npm:../../src@^2.0.0", "../../src"),
        (".bin", "npm:ms@^2.0.0", ".bin"),
        (".craft", "npm:ms@^2.0.0", ".craft"),
        ("node_modules", "npm:ms@^2.0.0", "node_modules"),
    ] {
        let project = project_with_source(
            &registry,
            json!({ "name": "app", "devDependencies": { name: spec } }),
        );

        project
            .craft()
            .arg("install")
            .assert()
            .failure()
            .stderr(contains(format!(
                "invalid package name \"{invalid}\" in the dependencies of package.json"
            )));

        assert_source_survives(&project);
    }
}

#[test]
fn refuses_a_lockfile_that_names_a_path() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = project_with_source(
        &registry,
        json!({ "name": "app", "dependencies": { "ms": "^2.0.0" } }),
    );
    project.craft().arg("install").assert().success();
    let mut lockfile: Value =
        serde_json::from_str(&project.read_file("craft.lock")).expect("valid lockfile");
    lockfile["packages"]["ms@2.1.3"]["name"] = json!("../../../../src");
    project.write_file("craft.lock", &lockfile.to_string());

    for command in ["install", "ci"] {
        std::fs::remove_dir_all(project.path().join("node_modules")).ok();
        project
            .craft()
            .arg(command)
            .assert()
            .failure()
            .stderr(contains("invalid package name \"../../../../src\""));

        assert_source_survives(&project);
    }
}

#[test]
fn refuses_paths_as_arguments() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = project_with_source(
        &registry,
        json!({ "name": "app", "dependencies": { "ms": "^2.0.0" } }),
    );
    project.craft().arg("install").assert().success();
    let package_json = project.read_file("package.json");

    for (command, name) in [
        ("remove", "../src"),
        ("remove", ".."),
        ("remove", "."),
        ("remove", ".bin"),
        ("remove", "@scope/../../src"),
        ("update", "../src"),
        ("trust", "../src"),
        ("add", "x/../../src@npm:ms"),
        ("add", ".craft"),
    ] {
        project
            .craft()
            .args([command, name])
            .assert()
            .failure()
            .stderr(contains("invalid package name"));

        assert_source_survives(&project);
        assert_eq!(project.read_file("package.json"), package_json);
        assert!(project.require("ms").is_ok(), "after {command} {name}");
    }
}

#[test]
fn installs_names_npm_no_longer_accepts() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("JSONStream", "1.3.5"));
    let project = project_with_source(
        &registry,
        json!({ "name": "My App", "dependencies": { "JSONStream": "^1.0.0" } }),
    );

    project.craft().arg("install").assert().success();

    assert!(project.require("JSONStream").is_ok());
}

#[test]
fn refuses_a_registry_version_that_is_a_path() {
    let registry = MockRegistry::start();
    let version = "1.0.0/../../../../../victim/tsconfig";
    registry
        .publish(PackageFixture::new("evil", version).manifest_field("os", json!(["linux"])))
        // What the registry answers when asked for that version's full manifest.
        .publish(PackageFixture::new("victim/tsconfig", "1.0.0"));
    let project = project_with_source(&registry, json!({ "name": "app" }));
    project.write_file("victim/tsconfig.json", "mine");

    project
        .craft()
        .env("CRAFT_HOME", project.path().join("home"))
        .args(["add", "evil"])
        .assert()
        .failure()
        .stderr(contains(format!(
            "the registry lists evil with an invalid version: \"{version}\""
        )));

    assert_eq!(project.read_file("victim/tsconfig.json"), "mine");
    assert_source_survives(&project);
}

#[test]
fn installs_prerelease_and_build_versions() {
    let registry = MockRegistry::start();
    for version in ["1.0.0-canary.1", "2.0.0+build.5", "3.0.0-rc.1+sha.0a1b"] {
        registry.publish(
            PackageFixture::new("tagged", version)
                .manifest_field("os", json!(["linux", "darwin", "win32"])),
        );
        let project = project_with_source(&registry, json!({ "name": "app" }));

        project.craft().args(["add", "tagged"]).assert().success();

        assert_eq!(project.required_version("tagged"), Ok(version.to_string()));
    }
}

#[test]
fn a_linked_package_may_have_any_name_unless_it_is_installed_under_it() {
    let registry = MockRegistry::start();
    for name in ["", "acme/app", "../../src"] {
        let project = project_with_source(
            &registry,
            json!({ "name": "app", "dependencies": { "lib": "link:./lib" } }),
        );
        project.write_file("lib/package.json", &json!({ "name": name }).to_string());
        project.write_file("lib/index.js", "module.exports = 'linked';\n");

        project.craft().arg("install").assert().success();
        assert_eq!(project.require("lib"), Ok(json!("linked")));

        project
            .craft()
            .args(["add", "link:./lib"])
            .assert()
            .failure()
            .stderr(contains(format!("invalid package name \"{name}\"")));
        assert_source_survives(&project);
    }
}

#[test]
fn an_unrelated_failure_does_not_hide_an_invalid_name() {
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("ms", "2.1.3"))
        .publish(PackageFixture::new("nested", "1.0.0").dependency("../../src", "npm:ms@^2.0.0"))
        .publish(PackageFixture::new("slow", "1.0.0").dependency("nested", "^1.0.0"))
        .publish(
            PackageFixture::new("extra", "1.0.0")
                .dependency("does-not-exist", "^1.0.0")
                .dependency("slow", "^1.0.0"),
        );
    let project = project_with_source(
        &registry,
        json!({ "name": "app", "optionalDependencies": { "extra": "^1.0.0" } }),
    );

    project
        .craft()
        .arg("install")
        .assert()
        .failure()
        .stderr(contains(
            "invalid package name \"../../src\" in the dependencies of nested@1.0.0",
        ));

    assert_source_survives(&project);
}

#[test]
fn dlx_runs_a_bin_under_the_name_it_was_linked_as() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("toolbox", "1.0.0").bin("../../tool", "cli.js"));
    let project = project_with_source(&registry, json!({ "name": "app" }));

    project
        .craft()
        .args(["dlx", "toolbox"])
        .assert()
        .success()
        .stdout(contains("../../tool toolbox@1.0.0"));
}

#[test]
fn dlx_runs_a_string_bin_of_a_tarball_with_another_name() {
    let registry = MockRegistry::start();
    registry.publish(
        PackageFixture::new("toolbox", "1.0.0")
            .string_bin("cli.js")
            .file(
                "package.json",
                r#"{ "name": "renamed", "version": "1.0.0", "bin": "cli.js" }"#,
            ),
    );
    let project = project_with_source(&registry, json!({ "name": "app" }));

    for args in [&["dlx", "toolbox"][..], &["--offline", "dlx", "toolbox"]] {
        project
            .craft()
            .args(args)
            .assert()
            .success()
            .stdout("toolbox toolbox@1.0.0\n");
    }
}
