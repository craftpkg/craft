use predicates::str::contains;
use serde_json::json;
use testkit::{MockRegistry, PackageFixture};

use crate::common::Project;

#[test]
fn installs_file_dependencies() {
    let registry = MockRegistry::start();
    let project = Project::new(
        &registry,
        json!({ "dependencies": { "local-lib": "file:./libs/local-lib" } }),
    );
    write_local_lib(&project, "0.1.0");

    project.craft().arg("install").assert().success();

    assert_eq!(
        project.required_version("local-lib"),
        Ok("0.1.0".to_string())
    );
}

#[test]
fn installs_the_registry_dependencies_of_a_file_dependency() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = Project::new(
        &registry,
        json!({ "dependencies": { "local-lib": "file:libs/local-lib" } }),
    );
    project.write_file(
        "libs/local-lib/package.json",
        r#"{ "name": "local-lib", "version": "0.1.0", "dependencies": { "ms": "^2.0.0" } }"#,
    );
    project.write_file(
        "libs/local-lib/index.js",
        r#"module.exports = { version: require("ms").version };"#,
    );

    project.craft().arg("install").assert().success();

    assert_eq!(
        project.required_version("local-lib"),
        Ok("2.1.3".to_string())
    );
}

#[test]
fn copies_file_dependencies_again_on_every_install() {
    let registry = MockRegistry::start();
    let project = Project::new(
        &registry,
        json!({ "dependencies": { "local-lib": "file:./libs/local-lib" } }),
    );
    write_local_lib(&project, "0.1.0");
    project.craft().arg("install").assert().success();

    write_local_lib(&project, "0.2.0");
    project.craft().arg("install").assert().success();

    assert_eq!(
        project.required_version("local-lib"),
        Ok("0.2.0".to_string())
    );
}

#[test]
fn links_link_dependencies_in_place() {
    let registry = MockRegistry::start();
    let project = Project::new(
        &registry,
        json!({ "dependencies": { "local-lib": "link:./libs/local-lib" } }),
    );
    write_local_lib(&project, "0.1.0");

    project.craft().arg("install").assert().success();
    write_local_lib(&project, "0.2.0");

    assert_eq!(
        project.required_version("local-lib"),
        Ok("0.2.0".to_string())
    );
    let link = project.path().join("node_modules/local-lib");
    assert!(link.is_symlink());
    assert_eq!(
        link.canonicalize().expect("link resolves"),
        project
            .path()
            .join("libs/local-lib")
            .canonicalize()
            .expect("local-lib exists")
    );
}

#[test]
fn installs_file_tarball_dependencies() {
    let registry = MockRegistry::start();
    let project = Project::new(
        &registry,
        json!({ "dependencies": { "ms": "file:vendor/ms-2.1.3.tgz" } }),
    );
    let tarball = PackageFixture::new("ms", "2.1.3").tarball();
    std::fs::create_dir_all(project.path().join("vendor")).expect("create vendor");
    std::fs::write(project.path().join("vendor/ms-2.1.3.tgz"), tarball).expect("write tarball");

    project.craft().arg("install").assert().success();

    assert_eq!(project.required_version("ms"), Ok("2.1.3".to_string()));
}

#[test]
fn installs_tarball_url_dependencies() {
    let registry = MockRegistry::start();
    registry
        .publish(PackageFixture::new("ms", "2.1.3"))
        .publish(PackageFixture::new("debug", "4.4.0").dependency("ms", "^2.1.3"));
    let project = Project::new(
        &registry,
        json!({ "dependencies": { "debug": registry.tarball_url("debug", "4.4.0") } }),
    );

    project.craft().arg("install").assert().success();

    let debug = project.require("debug").expect("debug loads");
    assert_eq!(debug["version"], "4.4.0");
    assert_eq!(debug["dependencies"]["ms"], "2.1.3");
}

#[test]
fn adds_a_local_directory_under_its_package_name() {
    let registry = MockRegistry::start();
    let project = Project::new(&registry, json!({ "name": "app" }));
    write_local_lib(&project, "0.1.0");

    project
        .craft()
        .args(["add", "./libs/local-lib"])
        .assert()
        .success();

    assert_eq!(
        project.package_json()["dependencies"]["local-lib"],
        "file:libs/local-lib"
    );
    assert_eq!(
        project.required_version("local-lib"),
        Ok("0.1.0".to_string())
    );
}

#[test]
fn adds_a_tarball_url_verbatim() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = Project::new(&registry, json!({ "name": "app" }));
    let url = registry.tarball_url("ms", "2.1.3");

    project.craft().args(["add", &url]).assert().success();

    assert_eq!(project.package_json()["dependencies"]["ms"], url.as_str());
    assert_eq!(project.required_version("ms"), Ok("2.1.3".to_string()));
}

#[test]
fn installs_git_dependencies_by_tag_range_and_branch() {
    let registry = MockRegistry::start();
    let project = Project::new(&registry, json!({}));
    let url = git_repository(&project);
    project.write_file(
        "package.json",
        &json!({
            "dependencies": {
                "tagged": format!("git+{url}#v1.0.0"),
                "ranged": format!("git+{url}#semver:^1.0.0"),
                "head": format!("git+{url}"),
            }
        })
        .to_string(),
    );

    project.craft().arg("install").assert().success();

    assert_eq!(project.required_version("tagged"), Ok("1.0.0".to_string()));
    assert_eq!(project.required_version("ranged"), Ok("1.1.0".to_string()));
    assert_eq!(
        project.required_version("head"),
        Ok("2.0.0-dev".to_string())
    );
}

#[test]
fn installs_the_registry_dependencies_of_a_git_dependency() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.1.3"));
    let project = Project::new(&registry, json!({}));
    let repository = project.path().join("repos/with-deps");
    project.write_file(
        "repos/with-deps/package.json",
        r#"{ "name": "with-deps", "version": "1.0.0", "dependencies": { "ms": "^2.0.0" } }"#,
    );
    project.write_file(
        "repos/with-deps/index.js",
        r#"module.exports = { version: require("ms").version };"#,
    );
    git(
        &repository,
        &["init", "--quiet", "--initial-branch", "main"],
    );
    commit_all(&repository, "initial");
    project.write_file(
        "package.json",
        &json!({ "dependencies": { "with-deps": format!("git+file://{}", repository.display()) } })
            .to_string(),
    );

    project.craft().arg("install").assert().success();

    assert_eq!(
        project.required_version("with-deps"),
        Ok("2.1.3".to_string())
    );
}

#[test]
fn adds_a_git_dependency_under_its_package_name() {
    let registry = MockRegistry::start();
    let project = Project::new(&registry, json!({ "name": "app" }));
    let spec = format!("git+{}#v1.0.0", git_repository(&project));

    project.craft().args(["add", &spec]).assert().success();

    assert_eq!(
        project.package_json()["dependencies"]["git-lib"],
        spec.as_str()
    );
    assert_eq!(project.required_version("git-lib"), Ok("1.0.0".to_string()));
}

#[test]
fn reports_a_git_ref_that_does_not_exist() {
    let registry = MockRegistry::start();
    let project = Project::new(&registry, json!({}));
    let url = git_repository(&project);
    project.write_file(
        "package.json",
        &json!({ "dependencies": { "git-lib": format!("git+{url}#no-such-branch") } }).to_string(),
    );

    project
        .craft()
        .arg("install")
        .assert()
        .failure()
        .stderr(predicates::str::contains(format!(
            "no commit in {url} matches no-such-branch"
        )));
}

#[test]
fn keeps_a_git_dependency_on_its_locked_commit() {
    let registry = MockRegistry::start();
    let project = Project::new(&registry, json!({}));
    let url = git_repository(&project);
    project.write_file(
        "package.json",
        &json!({ "dependencies": { "git-lib": format!("git+{url}#main") } }).to_string(),
    );
    project.craft().arg("install").assert().success();

    let repository = project.path().join("repos/git-lib");
    project.write_file(
        "repos/git-lib/package.json",
        r#"{ "name": "git-lib", "version": "3.0.0" }"#,
    );
    commit_all(&repository, "3.0.0");
    std::fs::remove_dir_all(project.path().join("node_modules")).expect("remove node_modules");
    project.craft().arg("install").assert().success();

    assert_eq!(
        project.required_version("git-lib"),
        Ok("2.0.0-dev".to_string())
    );
}

#[test]
fn keeps_git_dependencies_from_one_repository_on_their_own_commits() {
    let registry = MockRegistry::start();
    let project = Project::new(&registry, json!({}));
    let url = git_repository(&project);
    project.write_file(
        "package.json",
        &json!({
            "dependencies": {
                "tagged": format!("git+{url}#v1.0.0"),
                "head": format!("git+{url}"),
            }
        })
        .to_string(),
    );
    project.craft().arg("install").assert().success();

    for args in [&["install"][..], &["install", "--frozen-lockfile"]] {
        std::fs::remove_dir_all(project.path().join("node_modules")).expect("remove node_modules");
        project.craft().args(args).assert().success();

        assert_eq!(project.required_version("tagged"), Ok("1.0.0".to_string()));
        assert_eq!(
            project.required_version("head"),
            Ok("2.0.0-dev".to_string())
        );
    }
}

/// A repository whose remote is a real one, so `git ls-remote` without a URL has work to do.
#[cfg(unix)]
fn project_in_a_repository(registry: &MockRegistry) -> (Project, String) {
    let project = Project::new(registry, json!({}));
    let url = git_repository(&project);
    git(project.path(), &["init", "--quiet"]);
    git(project.path(), &["remote", "add", "origin", &url]);
    (project, url)
}

#[cfg(unix)]
#[test]
fn refuses_git_dependencies_that_would_run_a_command() {
    let registry = MockRegistry::start();
    let (project, url) = project_in_a_repository(&registry);
    let marker = project.path().join("marker");
    let touch = format!("touch {}", marker.display());

    for spec in [
        format!("git+--upload-pack={touch};://"),
        format!("git+--upload-pack={touch};://github.com/a/b"),
        format!("git+ext::{touch} ://x"),
        "git+fd::17/x://y".to_string(),
        format!("git+ssh://-oProxyCommand={touch}/x"),
        format!("git+ssh://git@-oProxyCommand={touch}/x"),
        format!("git+{url}#--upload-pack={touch}"),
    ] {
        for (package_json, lib) in [
            (
                json!({ "dependencies": { "x": &spec } }),
                json!({ "name": "lib" }),
            ),
            (
                json!({ "dependencies": { "lib": "file:./lib" } }),
                json!({ "name": "lib", "dependencies": { "x": &spec } }),
            ),
        ] {
            project.write_file("package.json", &package_json.to_string());
            project.write_file("lib/package.json", &lib.to_string());

            project
                .craft()
                .env("GIT_ALLOW_PROTOCOL", "ext:fd:file:ssh")
                .arg("install")
                .assert()
                .failure()
                .stderr(predicates::str::contains("invalid git dependency"));

            assert!(!marker.exists(), "{spec}");
        }
    }
}

#[cfg(unix)]
#[test]
fn refuses_a_locked_commit_that_is_not_one() {
    let registry = MockRegistry::start();
    let (project, url) = project_in_a_repository(&registry);
    let marker = project.path().join("marker");
    project.write_file(
        "package.json",
        &json!({ "dependencies": { "git-lib": format!("git+{url}#v1.0.0") } }).to_string(),
    );
    project.craft().arg("install").assert().success();
    let mut lockfile: serde_json::Value =
        serde_json::from_str(&project.read_file("craft.lock")).expect("valid lockfile");
    let packages = lockfile["packages"].as_object_mut().expect("packages");
    for package in packages.values_mut() {
        package["resolution"]["commit"] =
            json!(format!("--upload-pack=touch {};", marker.display()));
    }
    project.write_file("craft.lock", &lockfile.to_string());

    for command in ["install", "ci"] {
        project
            .craft()
            .arg(command)
            .assert()
            .failure()
            .stderr(predicates::str::contains("is not a commit"));

        assert!(!marker.exists());
    }
}

/// Git sets these variables for the hooks it runs, so an install started from one inherits them.
#[test]
fn leaves_the_repository_of_a_surrounding_git_hook_alone() {
    let registry = MockRegistry::start();
    let project = Project::new(&registry, json!({}));
    let url = git_repository(&project);
    project.write_file(
        "package.json",
        &json!({ "dependencies": { "git-lib": format!("git+{url}#v1.0.0") } }).to_string(),
    );
    let repository = project.path().join("hooked");
    project.write_file("hooked/notes.txt", "mine");
    git(
        &repository,
        &["init", "--quiet", "--initial-branch", "main"],
    );
    commit_all(&repository, "initial");
    let git_dir = repository.join(".git");
    let state = || {
        let read = |file: &str| std::fs::read(git_dir.join(file)).expect("read git file");
        (read("HEAD"), read("index"), file_names(&repository))
    };
    let state_before = state();

    project
        .craft()
        .env("GIT_DIR", &git_dir)
        .env("GIT_WORK_TREE", &repository)
        .env("GIT_INDEX_FILE", git_dir.join("index"))
        .arg("install")
        .assert()
        .success();

    assert_eq!(state(), state_before);
    assert_eq!(project.read_file("hooked/notes.txt"), "mine");
    assert_eq!(project.required_version("git-lib"), Ok("1.0.0".to_string()));
}

fn file_names(dir: &std::path::Path) -> Vec<std::ffi::OsString> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .expect("read directory")
        .map(|entry| entry.expect("read entry").file_name())
        .collect();
    names.sort();
    names
}

/// A repository with `v1.0.0` (lightweight tag), `v1.1.0` (annotated tag) and an untagged
/// `2.0.0-dev` commit on `main`, returned as a `file://` URL.
fn git_repository(project: &Project) -> String {
    let repository = project.path().join("repos/git-lib");
    std::fs::create_dir_all(&repository).expect("create repository");
    git(
        &repository,
        &["init", "--quiet", "--initial-branch", "main"],
    );

    for (version, tag) in [
        ("1.0.0", Some(false)),
        ("1.1.0", Some(true)),
        ("2.0.0-dev", None),
    ] {
        project.write_file(
            "repos/git-lib/package.json",
            &format!(r#"{{ "name": "git-lib", "version": "{version}" }}"#),
        );
        project.write_file(
            "repos/git-lib/index.js",
            &format!(r#"module.exports = {{ version: "{version}" }};"#),
        );
        commit_all(&repository, version);
        match tag {
            Some(true) => git(
                &repository,
                &["tag", "-a", &format!("v{version}"), "-m", version],
            ),
            Some(false) => git(&repository, &["tag", &format!("v{version}")]),
            None => {}
        }
    }
    file_url(&repository)
}

/// `file:///C:/…` on Windows, where `file://C:\…` is not a URL git understands.
fn file_url(path: &std::path::Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    let separator = if path.starts_with('/') { "" } else { "/" };
    format!("file://{separator}{path}")
}

fn commit_all(repository: &std::path::Path, message: &str) {
    git(repository, &["add", "--all"]);
    git(repository, &["commit", "--quiet", "--message", message]);
}

/// Set by git for the hooks it runs, where they would point these commands at the outer repository.
const REPOSITORY_VARIABLES: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
];

fn git(repository: &std::path::Path, args: &[&str]) {
    let mut command = std::process::Command::new("git");
    for variable in REPOSITORY_VARIABLES {
        command.env_remove(variable);
    }
    let status = command
        .args([
            "-c",
            "user.name=craft",
            "-c",
            "user.email=craft@example.com",
        ])
        .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
        .args(args)
        .current_dir(repository)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .expect("git is required to run the e2e tests");
    assert!(status.success(), "git {args:?} failed");
}

#[cfg(unix)]
#[test]
fn a_bin_linked_to_a_file_outside_its_package_leaves_that_file_alone() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let registry = MockRegistry::start();
    let project = Project::new(&registry, json!({ "name": "app" }));
    let git_url = git_repository(&project);
    let outside = tempfile::tempdir().expect("tempdir");
    let target = outside.path().join("target.js");
    std::fs::write(&target, "").expect("write file");
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644))
        .expect("set permissions");
    write_local_lib(&project, "1.0.0");
    let repository = std::path::PathBuf::from(git_url.trim_start_matches("file://"));
    for (dir, name) in [
        (project.path().join("libs/local-lib"), "local-lib"),
        (repository.clone(), "git-lib"),
    ] {
        let manifest = json!({ "name": name, "version": "3.0.0", "bin": "cli.js" });
        std::fs::write(dir.join("package.json"), manifest.to_string()).expect("package.json");
        symlink(&target, dir.join("cli.js")).expect("create symlink");
    }
    commit_all(&repository, "a bin outside");

    project
        .craft()
        .args(["add", "./libs/local-lib", &format!("git+{git_url}")])
        .assert()
        .success()
        .stderr(contains(
            "warning: bin local-lib of local-lib points outside the package (",
        ))
        .stderr(contains(
            "warning: bin git-lib of git-lib points outside the package (",
        ));

    for name in ["local-lib", "git-lib"] {
        let link = project.path().join("node_modules/.bin").join(name);
        assert!(link.is_symlink(), "{name}");
        assert_eq!(link.canonicalize().ok(), target.canonicalize().ok());
    }
    let mode = std::fs::metadata(&target)
        .expect("metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o644);
}

fn write_local_lib(project: &Project, version: &str) {
    project.write_file(
        "libs/local-lib/package.json",
        &format!(r#"{{ "name": "local-lib", "version": "{version}" }}"#),
    );
    project.write_file(
        "libs/local-lib/index.js",
        &format!(r#"module.exports = {{ name: "local-lib", version: "{version}" }};"#),
    );
}
