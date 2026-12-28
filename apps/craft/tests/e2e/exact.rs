use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;
use serde_json::{Value, json};
use testkit::{MockRegistry, PackageFixture};

use crate::common::{Project, block_on};
use crate::random_trees::{assert_matches_lockfile, assert_production_matches_lockfile};

const ORIGINAL_MS: &str = "module.exports = 'original';\n";
const CHANGED_MS: &str = "module.exports = 'changed';\n";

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

#[test]
fn production_installs_keep_the_peers_that_dev_dependencies_provided() {
    // The range `ui` accepts react 17.0.2 with, or not.
    for range in [">=17", "^16.0.0"] {
        let registry = MockRegistry::start();
        publish_reacts(&registry);
        registry
            .publish(PackageFixture::new("ui", "1.0.0").peer_dependency("react", range))
            .publish(PackageFixture::new("other", "1.0.0").dependency("react", "^18.0.0"));
        let project = Project::new(
            &registry,
            json!({
                "dependencies": { "ui": "^1.0.0", "other": "^1.0.0" },
                "devDependencies": { "react": "^17.0.0" },
            }),
        );
        project.craft().arg("install").assert().success();
        assert_eq!(peer_of(&project, "ui", "react"), "17.0.2");
        remove_installed_files(&project);

        project
            .craft()
            .args(["install", "--frozen-lockfile", "--production"])
            .assert()
            .success()
            .stderr(contains("several versions").not());

        assert_eq!(peer_of(&project, "ui", "react"), "17.0.2", "{range}");
        assert_eq!(peer_of(&project, "other", "react"), "18.2.0", "{range}");
        assert_eq!(assert_production_matches_lockfile(&project), Ok(()));
    }
}

#[test]
fn a_frozen_production_install_corrects_the_peers_of_one_that_was_not() {
    let registry = MockRegistry::start();
    publish_reacts(&registry);
    registry
        .publish(PackageFixture::new("react", "16.0.0"))
        .publish(PackageFixture::new("ui", "1.0.0").peer_dependency("react", "^16.0.0"));
    let project = Project::new(
        &registry,
        json!({
            "dependencies": { "ui": "^1.0.0" },
            "devDependencies": { "react": "^17.0.0" },
        }),
    );
    project.craft().arg("install").assert().success();
    let plain = ["install", "--production"];
    let frozen = ["install", "--production", "--frozen-lockfile"];

    project.craft().args(plain).assert().success();
    assert_eq!(peer_of(&project, "ui", "react"), "16.0.0");
    assert_up_to_date(&project, &plain);

    project.craft().args(frozen).assert().success();
    assert_eq!(peer_of(&project, "ui", "react"), "17.0.2");
    assert_up_to_date(&project, &frozen);
    assert_up_to_date(&project, &plain);
}

/// Neither member's core is installed, so one is chosen for both. `craft install` wouldn't change
/// craft.lock, which is right.
#[test]
fn production_installs_warn_about_peers_that_dev_dependencies_kept_apart() {
    let registry = MockRegistry::start();
    publish_plugin(&registry);
    registry.publish(PackageFixture::new("core", "1.1.0"));
    let member = |name: &str, core: &str| {
        json!({
            "name": name,
            "dependencies": { "plugin": "^1.0.0" },
            "devDependencies": { "core": core },
        })
    };
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["packages/*"] }),
        &[
            ("packages/a", member("a", "1.0.0")),
            ("packages/b", member("b", "1.1.0")),
        ],
    );
    project.craft().arg("install").assert().success();

    for _ in 0..2 {
        project
            .craft()
            .args(["install", "--production", "--frozen-lockfile"])
            .assert()
            .success()
            .stderr(contains(
                "warning: craft.lock has several versions of peer core for plugin@1.0.0: \
                 1.0.0, 1.1.0; installing 1.1.0 for all, add core to `dependencies` to choose one\n",
            ));
    }
    assert_eq!(peer_in(&project, "packages/a", "plugin", "core"), "1.1.0");
}

#[test]
fn frozen_installs_keep_an_out_of_range_peer_left_by_a_remove() {
    let registry = MockRegistry::start();
    publish_reacts(&registry);
    registry.publish(PackageFixture::new("ui2", "1.0.0").peer_dependency("react", "^16.0.0"));
    let project = Project::new(
        &registry,
        json!({ "dependencies": { "ui2": "^1.0.0", "react": "^17.0.0" } }),
    );
    project.craft().arg("install").assert().success();
    project.craft().args(["remove", "react"]).assert().success();

    project
        .craft()
        .arg("ci")
        .assert()
        .success()
        .stderr(contains("wants peer react@^16.0.0 but gets 17.0.2"));

    assert_eq!(peer_of(&project, "ui2", "react"), "17.0.2");
    assert_eq!(assert_matches_lockfile(&project), Ok(()));
}

/// Such a version isn't in any registry range, so only its key leads to it.
#[test]
fn frozen_installs_keep_a_peer_that_came_from_elsewhere() {
    let registry = MockRegistry::start();
    publish_reacts(&registry);
    registry
        .publish(PackageFixture::new("preact", "10.0.0"))
        .publish(PackageFixture::new("ui", "1.0.0").peer_dependency("react", ">=17"))
        .publish(PackageFixture::new("other", "1.0.0").dependency("react", "^18.0.0"));
    let url = registry.tarball_url("react", "17.0.2");
    for (specifier, version) in [
        (url.as_str(), "17.0.2"),
        ("npm:preact@^10.0.0", "10.0.0"),
        ("file:./react", "17.5.0"),
    ] {
        let project = Project::new(
            &registry,
            json!({
                "dependencies": { "ui": "^1.0.0", "other": "^1.0.0" },
                "devDependencies": { "react": specifier },
            }),
        );
        project.write_file(
            "react/package.json",
            &json!({ "name": "react", "version": "17.5.0" }).to_string(),
        );
        project.craft().arg("install").assert().success();
        remove_installed_files(&project);

        project
            .craft()
            .args(["install", "--frozen-lockfile", "--production"])
            .assert()
            .success();

        assert_eq!(peer_of(&project, "ui", "react"), version, "{specifier}");
        assert_eq!(assert_production_matches_lockfile(&project), Ok(()));
    }
}

#[test]
fn frozen_installs_fail_when_a_recorded_peer_is_missing() {
    let registry = MockRegistry::start();
    publish_plugin(&registry);
    let project = Project::new(&registry, json!({ "dependencies": { "plugin": "^1.0.0" } }));
    project.craft().arg("install").assert().success();
    remove_locked_package(&project, "core@1.0.0");

    project
        .craft()
        .arg("ci")
        .assert()
        .failure()
        .stderr(contains("core@^1.0.0 is not in craft.lock"));
}

#[test]
fn refuses_a_tarball_that_changed_since_it_was_locked() {
    for (dependency, update) in [("ms", "craft update ms"), ("a", "craft update")] {
        for command in ["ci", "install"] {
            let registry = MockRegistry::start();
            let project = replaced_tarball(&registry, dependency);
            let lockfile = project.read_file("craft.lock");

            project.craft().arg(command).assert().failure().stderr(
                contains("\n  caused by: tarball integrity mismatch: expected sha512-").and(
                    contains(format!(
                        "\n  hint: the file has changed since craft.lock was written; \
                     if you expected that, run `{update}`\n"
                    )),
                ),
            );

            assert_eq!(project.read_file("craft.lock"), lockfile);
        }
    }
}

#[test]
fn a_changed_tarball_is_not_skipped_as_optional_or_as_a_peer() {
    let registry = MockRegistry::start();
    let url = registry.tarball_url("ms", "2.0.0");
    let ms = || PackageFixture::new("ms", "2.0.0");
    registry
        .publish(PackageFixture::new("optional", "1.0.0").optional_dependency("ms", &url))
        .publish(PackageFixture::new("peer", "1.0.0").peer_dependency("ms", &url));
    let manifests = [
        json!({ "optionalDependencies": { "ms": url } }),
        json!({ "dependencies": { "optional": "1.0.0" } }),
        json!({ "dependencies": { "peer": "1.0.0" } }),
    ];
    for manifest in manifests {
        registry.publish(ms());
        let project = Project::new(&registry, manifest.clone());
        project.craft().arg("install").assert().success();
        registry.publish(ms().file("index.js", CHANGED_MS));
        remove_installed_files(&project);

        for command in ["ci", "install"] {
            project
                .craft()
                .arg(command)
                .assert()
                .failure()
                .stderr(contains("tarball integrity mismatch"));
        }
    }
}

#[test]
fn update_accepts_a_changed_tarball() {
    // `a` depends on the same URL, which has one hash for both.
    for dependencies in [&["ms"][..], &["ms", "a"]] {
        let registry = MockRegistry::start();
        let project = project_with_tarball(&registry, dependencies);
        let old_lockfile = project.read_file("craft.lock");
        registry.publish(PackageFixture::new("ms", "2.0.0").file("index.js", CHANGED_MS));

        project.craft().args(["update", "ms"]).assert().success();

        assert_eq!(project.require("ms"), Ok(json!("changed")));
        assert_ne!(project.read_file("craft.lock"), old_lockfile);
        assert_eq!(tarball_entries(&project), 1, "the old entry is pruned");
        project.craft().arg("ci").assert().success();
        assert_eq!(project.require("ms"), Ok(json!("changed")));
    }
}

#[test]
fn update_accepts_a_changed_deeper_tarball() {
    let registry = MockRegistry::start();
    let project = project_with_tarball(&registry, &["a"]);
    registry.publish(PackageFixture::new("ms", "2.0.0").file("index.js", CHANGED_MS));

    project.craft().args(["update", "a"]).assert().success();
    assert_eq!(ms_contents_of_a(&project), "original");

    project.craft().arg("update").assert().success();
    assert_eq!(ms_contents_of_a(&project), "changed");
    project.craft().arg("ci").assert().success();
}

#[test]
fn adding_a_tarball_url_again_accepts_changed_contents() {
    let registry = MockRegistry::start();
    let project = project_with_tarball(&registry, &["ms"]);
    registry.publish(PackageFixture::new("ms", "2.0.0").file("index.js", CHANGED_MS));
    let url = registry.tarball_url("ms", "2.0.0");

    project.craft().args(["add", &url]).assert().success();

    assert_eq!(project.require("ms"), Ok(json!("changed")));
    project.craft().arg("ci").assert().success();
}

#[test]
fn offline_updates_use_the_earlier_download() {
    for flag in ["--offline", "--prefer-offline"] {
        let registry = MockRegistry::start();
        let project = project_with_tarball(&registry, &["ms"]);
        registry.publish(PackageFixture::new("ms", "2.0.0").file("index.js", CHANGED_MS));
        let lockfile = project.read_file("craft.lock");

        project
            .craft()
            .args(["update", "ms", flag])
            .assert()
            .success();

        assert_eq!(project.require("ms"), Ok(json!("original")));
        assert_eq!(project.read_file("craft.lock"), lockfile);
    }
}

#[test]
fn a_tarball_in_the_store_needs_no_server() {
    let registry = MockRegistry::start();
    let project = project_with_tarball(&registry, &["ms"]);
    registry.remove_tarball("ms", "2.0.0");

    project.craft().arg("ci").assert().success();

    assert_eq!(project.require("ms"), Ok(json!("original")));
}

#[test]
fn an_older_download_from_another_project_is_replaced() {
    let registry = MockRegistry::start();
    let old = project_with_tarball(&registry, &["ms"]);
    let new = old.sibling(old.package_json());
    registry.publish(PackageFixture::new("ms", "2.0.0").file("index.js", CHANGED_MS));

    new.craft().args(["update", "ms"]).assert().success();

    for (project, contents) in [(&old, "original"), (&new, "changed")] {
        project.craft().arg("ci").assert().success();
        assert_eq!(project.require("ms"), Ok(json!(contents)));
    }
}

#[test]
fn an_earlier_download_that_does_not_match_is_downloaded_again() {
    let registry = MockRegistry::start();
    let project = project_with_tarball(&registry, &["ms"]);
    let other = PackageFixture::new("ms", "2.0.0").file("index.js", CHANGED_MS);
    replace_downloads(&project, &other);

    project.craft().arg("ci").assert().success();

    assert_eq!(project.require("ms"), Ok(json!("original")));
}

#[test]
fn a_store_entry_under_a_shortened_hash_is_not_trusted() {
    let registry = MockRegistry::start();
    let project = project_with_tarball(&registry, &["ms"]);
    let is_tarball =
        |entry: &String| entry.starts_with("tarball-") && project.store_dir().join(entry).is_dir();
    let entry = project.store_entries().into_iter().find(is_tarball);
    let entry = project.store_dir().join(entry.expect("ms is in the store"));
    let name = entry.file_name().expect("entry name").to_string_lossy();
    let shortened = entry.with_file_name(&name[.."tarball-".len() + 12]);
    std::fs::remove_dir_all(&entry).expect("remove the store entry");
    std::fs::create_dir(&shortened).expect("create the shortened entry");
    let manifest = json!({ "name": "ms", "version": "2.0.0" }).to_string();
    std::fs::write(shortened.join("package.json"), manifest).expect("write package.json");
    std::fs::write(shortened.join("index.js"), CHANGED_MS).expect("write index.js");
    std::fs::remove_dir_all(project.path().join("node_modules")).expect("remove node_modules");

    project.craft().arg("ci").assert().success();

    assert_eq!(project.require("ms"), Ok(json!("original")));
}

#[test]
fn different_hashes_for_one_tarball_url_are_refused() {
    for (dependency, update) in [("ms", "craft update ms"), ("a", "craft update")] {
        let registry = MockRegistry::start();
        let project = project_with_tarball(&registry, &[dependency]);
        registry.publish(PackageFixture::new("ms", "2.0.0").file("index.js", CHANGED_MS));
        let changed = Project::new(&registry, project.package_json());
        changed.craft().arg("install").assert().success();
        let url = registry.tarball_url("ms", "2.0.0");
        let ms_key = format!("ms@{url}");
        let mut lock = lockfile(&project);
        lock["packages"][format!("aaa@{url}")] = lockfile(&changed)["packages"][&ms_key].clone();
        project.write_file("craft.lock", &lock.to_string());
        remove_installed_files(&project);

        for command in ["ci", "install"] {
            project.craft().arg(command).assert().failure().stderr(
                contains(format!(
                    "\n  caused by: craft.lock has different hashes for {url}\n"
                ))
                .and(contains(format!("run `{update}`\n"))),
            );
        }

        let update: Vec<&str> = update.split(' ').skip(1).collect();
        project.craft().args(update).assert().success();
        project.craft().arg("ci").assert().success();
    }
}

#[test]
fn a_tarball_hash_that_cannot_be_read_is_refused() {
    let registry = MockRegistry::start();
    let url = registry.tarball_url("ms", "2.0.0");
    registry.publish(PackageFixture::new("ms", "2.0.0"));
    for section in ["dependencies", "optionalDependencies"] {
        let project = Project::new(&registry, json!({ section: { "ms": url } }));
        project.craft().arg("install").assert().success();
        let mut lock = lockfile(&project);
        lock["packages"][format!("ms@{url}")]["resolution"]["integrity"] = json!("md5-abc");
        project.write_file("craft.lock", &lock.to_string());

        for command in ["ci", "install"] {
            project.craft().arg(command).assert().failure().stderr(
                contains("unsupported or malformed integrity: md5-abc")
                    .and(contains("run `craft update ms`\n")),
            );
        }

        project.craft().args(["update", "ms"]).assert().success();
        project.craft().arg("ci").assert().success();
    }
}

#[test]
fn a_locked_url_added_by_hand_is_compared() {
    let registry = MockRegistry::start();
    let project = replaced_tarball(&registry, "a");
    let url = registry.tarball_url("ms", "2.0.0");
    let manifest = json!({ "dependencies": { "a": "^1.0.0", "ms": url } });
    project.write_file("package.json", &manifest.to_string());

    project
        .craft()
        .arg("install")
        .assert()
        .failure()
        .stderr(contains("tarball integrity mismatch"));

    project.craft().arg("update").assert().success();
    assert_eq!(project.require("ms"), Ok(json!("changed")));
    assert_eq!(ms_contents_of_a(&project), "changed");
}

#[test]
fn a_changed_tarball_of_a_member_names_where_to_update() {
    let registry = MockRegistry::start();
    let url = registry.tarball_url("ms", "2.0.0");
    registry.publish(PackageFixture::new("a", "1.0.0").dependency("ms", &url));
    for (dependencies, update) in [
        (json!({ "ms": url }), "craft update ms"),
        (json!({ "a": "^1.0.0" }), "craft update"),
    ] {
        registry.publish(PackageFixture::new("ms", "2.0.0").file("index.js", ORIGINAL_MS));
        let project = Project::workspace(
            &registry,
            json!({ "name": "repo", "workspaces": ["packages/*"] }),
            &[(
                "packages/x",
                json!({ "name": "x", "dependencies": dependencies }),
            )],
        );
        project.craft().arg("install").assert().success();
        registry.publish(PackageFixture::new("ms", "2.0.0").file("index.js", CHANGED_MS));
        remove_installed_files(&project);

        project
            .craft()
            .arg("ci")
            .assert()
            .failure()
            .stderr(contains(format!("run `{update}` in packages/x\n")));

        let update: Vec<&str> = update.split(' ').skip(1).collect();
        project
            .craft_in("packages/x")
            .args(update)
            .assert()
            .success();
        project.craft().arg("ci").assert().success();
    }
}

#[test]
fn the_hints_lead_out_of_changed_tarballs_in_two_members() {
    let registry = MockRegistry::start();
    publish_tarballs(&registry, "original");
    let project = workspace_with(
        &registry,
        json!({ "ms": registry.tarball_url("ms", "2.0.0") }),
        json!({ "foo": registry.tarball_url("foo", "1.0.0") }),
    );
    publish_tarballs(&registry, "changed");
    remove_installed_files(&project);

    let followed = follow_hints(&project, "ci");

    assert_eq!(
        followed,
        ["update ms in packages/x", "update in packages/x"]
    );
    project.craft().arg("ci").assert().success();
    for (dir, name) in [("packages/x", "ms"), ("packages/y", "foo")] {
        assert_eq!(project.require_from(dir, name), Ok(json!("changed")));
    }
}

#[test]
fn the_hints_lead_out_after_an_update_that_kept_a_stored_tarball() {
    let registry = MockRegistry::start();
    publish_tarballs(&registry, "original");
    let project = workspace_with(
        &registry,
        json!({ "ms": registry.tarball_url("ms", "2.0.0") }),
        json!({ "foo": registry.tarball_url("foo", "1.0.0") }),
    );
    publish_tarballs(&registry, "changed");

    assert!(follow_hints(&project, "ci").is_empty());
    project
        .craft_in("packages/x")
        .arg("update")
        .assert()
        .success();
    assert!(follow_hints(&project, "ci").is_empty());
    for (dir, name, contents) in [
        ("packages/x", "ms", "changed"),
        ("packages/y", "foo", "original"),
    ] {
        assert_eq!(project.require_from(dir, name), Ok(json!(contents)));
    }

    // As on another machine, without the old file.
    remove_installed_files(&project);
    assert_eq!(follow_hints(&project, "ci"), ["update foo in packages/y"]);
    project.craft().arg("ci").assert().success();
}

#[test]
fn the_hint_leads_out_of_a_changed_tarball_that_another_member_locked() {
    for has_old_files in [false, true] {
        let registry = MockRegistry::start();
        let url = registry.tarball_url("ms", "2.0.0");
        publish_tarballs(&registry, "original");
        registry
            .publish(PackageFixture::new("a", "1.0.0").dependency("ms", &url))
            .publish(PackageFixture::new("b", "1.0.0").dependency("ms", &url));
        let project = workspace_with(&registry, json!({}), json!({ "a": "^1.0.0" }));
        publish_tarballs(&registry, "changed");
        if !has_old_files {
            remove_installed_files(&project);
        }
        let x = json!({ "name": "x", "dependencies": { "b": "^1.0.0" } });
        project.write_file("packages/x/package.json", &x.to_string());

        let followed = follow_hints(&project, "install");

        let expected: &[&str] = if has_old_files {
            &[]
        } else {
            &["update in packages/x"]
        };
        assert_eq!(followed, expected);
        project.craft().arg("ci").assert().success();
    }
}

#[test]
fn updating_a_member_uses_the_stored_tarballs_of_others() {
    for section in ["optionalDependencies", "dependencies"] {
        let registry = MockRegistry::start();
        let url = registry.tarball_url("gone", "1.0.0");
        registry.publish(PackageFixture::new("gone", "1.0.0"));
        let project = Project::workspace(
            &registry,
            json!({ "name": "repo", "workspaces": ["packages/*"] }),
            &[
                ("packages/x", json!({ "name": "x" })),
                (
                    "packages/y",
                    json!({ "name": "y", section: { "gone": url } }),
                ),
            ],
        );
        project.craft().arg("install").assert().success();
        let lockfile = project.read_file("craft.lock");
        registry.remove_tarball("gone", "1.0.0");

        project
            .craft_in("packages/x")
            .arg("update")
            .assert()
            .success()
            .stderr(contains("skipping").not());

        assert_eq!(project.read_file("craft.lock"), lockfile);
        project.craft().arg("ci").assert().success();
    }
}

#[test]
fn updating_a_member_does_not_download_the_stored_tarballs_of_others() {
    let registry = MockRegistry::start();
    let foo = registry.tarball_url("foo", "1.0.0");
    publish_tarballs(&registry, "original");
    let project = workspace_with(&registry, json!({}), json!({ "foo": foo }));
    let lockfile = project.read_file("craft.lock");
    publish_tarballs(&registry, "changed");
    let requests = registry.requested_paths().len();

    project
        .craft_in("packages/x")
        .arg("update")
        .assert()
        .success()
        .stdout(contains("new contents").not());

    assert_eq!(project.read_file("craft.lock"), lockfile);
    let is_foo = |path: &String| foo.ends_with(path.as_str());
    assert!(!registry.requested_paths()[requests..].iter().any(is_foo));
}

#[test]
fn updating_a_member_replaces_the_locked_tarballs_of_others_only_offline() {
    for (flag, contents) in [("--prefer-offline", "original"), ("--offline", "changed")] {
        let registry = MockRegistry::start();
        publish_tarballs(&registry, "original");
        let project = workspace_with(
            &registry,
            json!({}),
            json!({ "foo": registry.tarball_url("foo", "1.0.0") }),
        );
        let other = PackageFixture::new("foo", "1.0.0").file("index.js", CHANGED_MS);
        replace_downloads(&project, &other);

        project
            .craft_in("packages/x")
            .args(["update", flag])
            .assert()
            .success();

        assert_eq!(
            project.require_from("packages/y", "foo"),
            Ok(json!(contents))
        );
    }
}

#[test]
fn removing_a_package_reports_no_new_contents() {
    let registry = MockRegistry::start();
    let project = project_with_tarball(&registry, &["ms", "a"]);
    registry.publish(PackageFixture::new("z", "1.0.0"));
    project.craft().args(["add", "z"]).assert().success();
    let url = registry.tarball_url("ms", "2.0.0");
    let mut lock = lockfile(&project);
    let mut other = lock["packages"][format!("ms@{url}")].clone();
    other["resolution"]["integrity"] = json!("sha512-b3RoZXI=");
    lock["packages"][format!("aaa@{url}")] = other;
    project.write_file("craft.lock", &lock.to_string());

    project
        .craft()
        .args(["remove", "z"])
        .assert()
        .success()
        .stdout(contains("- z 1.0.0").and(contains("new contents").not()));
}

#[test]
fn updating_one_changed_tarball_does_not_accept_another() {
    let registry = MockRegistry::start();
    publish_tarballs(&registry, "original");
    let (ms, foo) = (
        registry.tarball_url("ms", "2.0.0"),
        registry.tarball_url("foo", "1.0.0"),
    );
    let project = Project::new(
        &registry,
        json!({ "dependencies": { "ms": ms, "foo": foo } }),
    );
    project.craft().arg("install").assert().success();
    let lockfile = project.read_file("craft.lock");
    publish_tarballs(&registry, "changed");
    remove_installed_files(&project);

    project
        .craft()
        .args(["update", "ms"])
        .assert()
        .failure()
        .stderr(
            contains(format!("failed to install foo@{foo}"))
                .and(contains("if you expected that, run `craft update`\n")),
        );
    assert_eq!(project.read_file("craft.lock"), lockfile);

    project
        .craft()
        .arg("update")
        .assert()
        .success()
        .stdout(contains(format!(
            "new contents: foo ({foo})\nnew contents: ms ({ms})\n"
        )));
    project.craft().arg("ci").assert().success();
}

#[test]
fn updating_a_member_accepts_only_the_contents_of_other_members_tarballs() {
    let registry = MockRegistry::start();
    let foo = registry.tarball_url("foo", "1.0.0");
    publish_tarballs(&registry, "original");
    registry.publish(PackageFixture::new("lib", "1.0.0"));
    let project = workspace_with(
        &registry,
        json!({ "lib": "^1.0.0" }),
        json!({ "lib": "^1.0.0", "foo": foo }),
    );
    publish_tarballs(&registry, "changed");
    registry.publish(PackageFixture::new("lib", "1.1.0"));
    remove_installed_files(&project);

    project
        .craft_in("packages/x")
        .arg("update")
        .assert()
        .success()
        .stdout(contains(format!("new contents: foo ({foo})\n")));

    let lib_of =
        |dir: &str| project.require_from(dir, "lib").expect("lib loads")["version"].clone();
    assert_eq!(lib_of("packages/x"), "1.1.0");
    assert_eq!(lib_of("packages/y"), "1.0.0");
    assert_eq!(
        project.require_from("packages/y", "foo"),
        Ok(json!("changed"))
    );
    project
        .craft_in("packages/x")
        .arg("update")
        .assert()
        .success()
        .stdout(contains("new contents").not());
}

#[test]
fn adding_another_package_refuses_a_changed_tarball() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("other", "1.0.0"));
    let project = replaced_tarball(&registry, "ms");
    let files = || ["package.json", "craft.lock"].map(|file| project.read_file(file));
    let before = files();

    project
        .craft()
        .args(["add", "other"])
        .assert()
        .failure()
        .stderr(contains("tarball integrity mismatch"));

    assert_eq!(files(), before);
}

#[test]
fn a_locked_tarball_without_a_hash_gets_one() {
    let registry = MockRegistry::start();
    for project in [
        project_with_tarball(&registry, &["ms"]),
        project_with_local_tarball(&registry),
    ] {
        let locked = project.read_file("craft.lock");
        let mut lock = lockfile(&project);
        let packages = lock["packages"].as_object_mut().expect("packages");
        for package in packages.values_mut() {
            let resolution = package["resolution"].as_object_mut().expect("resolution");
            assert!(resolution.remove("integrity").is_some());
        }
        let without_hash = lock.to_string();
        project.write_file("craft.lock", &without_hash);
        remove_installed_files(&project);

        for args in [
            &["install", "--production"][..],
            &["ci"],
            &["install", "--frozen-lockfile"],
        ] {
            project.craft().args(args).assert().success();
            assert_eq!(project.read_file("craft.lock"), without_hash);
        }
        project.craft().arg("install").assert().success();

        assert_eq!(project.read_file("craft.lock"), locked);
        assert_up_to_date(&project, &["install"]);
    }
}

#[test]
fn installs_that_keep_the_lockfile_do_without_the_hash_of_a_tarball_url() {
    let registry = MockRegistry::start();
    let project = project_with_tarball(&registry, &["ms"]);
    let key = format!("ms@{}", registry.tarball_url("ms", "2.0.0"));
    set_locked_hash(&project, &key, Value::Null);

    for args in [
        &["install", "--frozen-lockfile"],
        &["install", "--production"],
    ] {
        project.craft().args(args).assert().success();
        assert_up_to_date(&project, args);
    }
}

#[test]
fn install_picks_up_a_rebuilt_local_tarball() {
    let registry = MockRegistry::start();
    let spec = "file:./vendor/ms.tgz";
    let project = Project::new(
        &registry,
        json!({ "dependencies": { "ms": spec, "alias": spec } }),
    );
    write_local_tarball(&project, ORIGINAL_MS);
    project.craft().arg("install").assert().success();
    assert_up_to_date(&project, &["install"]);

    for (index, contents) in [(CHANGED_MS, "changed"), (ORIGINAL_MS, "original")] {
        let lockfile = project.read_file("craft.lock");
        write_local_tarball(&project, index);

        project
            .craft()
            .arg("install")
            .assert()
            .success()
            .stdout(contains("new contents: ms (vendor/ms.tgz)\n"));

        for name in ["ms", "alias"] {
            assert_eq!(project.require(name), Ok(json!(contents)));
        }
        assert_ne!(project.read_file("craft.lock"), lockfile);
        assert_up_to_date(&project, &["install"]);
        assert_up_to_date(&project, &["install", "--frozen-lockfile"]);
    }
}

#[test]
fn frozen_installs_refuse_a_rebuilt_local_tarball() {
    let registry = MockRegistry::start();
    let spec = "file:./vendor/ms.tgz";
    for manifest in [
        json!({ "dependencies": { "ms": spec } }),
        json!({ "optionalDependencies": { "ms": spec } }),
        json!({ "dependencies": { "lib": "file:./lib" } }),
        json!({ "optionalDependencies": { "lib": "file:./lib" } }),
    ] {
        let project = Project::new(&registry, manifest);
        let lib = json!({
            "name": "lib",
            "version": "1.0.0",
            "optionalDependencies": { "ms": "file:../vendor/ms.tgz" },
        });
        project.write_file("lib/package.json", &lib.to_string());
        write_local_tarball(&project, ORIGINAL_MS);
        project.craft().arg("install").assert().success();
        project.craft().arg("ci").assert().success();
        let lockfile = project.read_file("craft.lock");
        write_local_tarball(&project, CHANGED_MS);

        for args in [&["install", "--frozen-lockfile"][..], &["ci"]] {
            project.craft().args(args).assert().failure().stderr(
                contains("tarball integrity mismatch: expected sha512-").and(contains(
                    "\n  hint: the file has changed since craft.lock was written; \
                     if you expected that, run `craft install`\n",
                )),
            );
            assert_eq!(project.read_file("craft.lock"), lockfile);
        }

        project.craft().arg("install").assert().success();
        project.craft().arg("ci").assert().success();
    }
}

#[test]
fn adding_and_updating_accept_a_rebuilt_local_tarball() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("other", "1.0.0"));
    for args in [&["add", "other"][..], &["update"], &["update", "ms"]] {
        let project = project_with_local_tarball(&registry);
        write_local_tarball(&project, CHANGED_MS);

        project.craft().args(args).assert().success();

        assert_eq!(project.require("ms"), Ok(json!("changed")));
        project.craft().arg("ci").assert().success();
    }
}

#[test]
fn removing_a_package_ignores_a_rebuilt_local_tarball() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("other", "1.0.0"));
    let project = project_with_local_tarball(&registry);
    project.craft().args(["add", "other"]).assert().success();
    write_local_tarball(&project, CHANGED_MS);

    project.craft().args(["remove", "other"]).assert().success();

    assert_eq!(project.require("ms"), Ok(json!("original")));
    project.craft().arg("install").assert().success();
    assert_eq!(project.require("ms"), Ok(json!("changed")));
}

#[test]
fn a_rebuilt_local_tarball_of_a_member_is_accepted_from_anywhere() {
    let registry = MockRegistry::start();
    let project = Project::workspace(
        &registry,
        json!({ "name": "repo", "workspaces": ["packages/*"] }),
        &[
            (
                "packages/x",
                json!({ "name": "x", "dependencies": { "ms": "file:../../vendor/ms.tgz" } }),
            ),
            ("packages/y", json!({ "name": "y" })),
        ],
    );
    write_local_tarball(&project, ORIGINAL_MS);
    project.craft().arg("install").assert().success();
    write_local_tarball(&project, CHANGED_MS);

    project
        .craft()
        .arg("ci")
        .assert()
        .failure()
        .stderr(contains("if you expected that, run `craft install`\n"));

    project
        .craft_in("packages/y")
        .arg("install")
        .assert()
        .success();
    assert_eq!(
        project.require_from("packages/x", "ms"),
        Ok(json!("changed"))
    );
    project.craft().arg("ci").assert().success();
}

#[test]
fn only_frozen_installs_refuse_broken_hashes_of_a_local_tarball() {
    let key = "ms@file:vendor/ms.tgz";
    for (has_other_entry, message) in [
        (true, "craft.lock has different hashes for vendor/ms.tgz\n"),
        (false, "unsupported or malformed integrity: md5-abc\n"),
    ] {
        let registry = MockRegistry::start();
        let project = project_with_local_tarball(&registry);
        let locked = project.read_file("craft.lock");
        if has_other_entry {
            let mut lock = lockfile(&project);
            lock["packages"]["aaa@file:vendor/ms.tgz"] = lock["packages"][key].clone();
            project.write_file("craft.lock", &lock.to_string());
        }
        set_locked_hash(&project, key, json!("md5-abc"));

        for args in [&["install", "--frozen-lockfile"][..], &["ci"]] {
            project
                .craft()
                .args(args)
                .assert()
                .failure()
                .stderr(contains(message).and(contains(
                    "  hint: to accept the file as it is, run `craft install`\n",
                )));
        }

        project.craft().arg("install").assert().success();
        assert_eq!(project.read_file("craft.lock"), locked);
        project.craft().arg("ci").assert().success();
    }
}

#[test]
fn a_missing_local_tarball_is_not_up_to_date() {
    let registry = MockRegistry::start();
    let project = project_with_local_tarball(&registry);
    std::fs::remove_file(project.path().join("vendor/ms.tgz")).expect("remove the tarball");

    for args in [&["install"][..], &["install", "--frozen-lockfile"]] {
        project.craft().args(args).assert().failure().stderr(
            contains("failed to install ms@file:./vendor/ms.tgz")
                .and(contains("ms.tgz does not exist\n")),
        );
    }
}

#[test]
fn a_deeper_local_tarball_missing_from_the_lockfile_fails_a_frozen_install() {
    let registry = MockRegistry::start();
    let project = Project::new(
        &registry,
        json!({ "dependencies": { "lib": "file:./lib" } }),
    );
    project.write_file(
        "lib/package.json",
        r#"{ "name": "lib", "version": "1.0.0" }"#,
    );
    project.craft().arg("install").assert().success();
    write_local_tarball(&project, ORIGINAL_MS);
    let lib = json!({
        "name": "lib",
        "version": "1.0.0",
        "dependencies": { "ms": "file:../vendor/ms.tgz" },
    });
    project.write_file("lib/package.json", &lib.to_string());

    project
        .craft()
        .arg("ci")
        .assert()
        .failure()
        .stderr(contains(
            "ms@file:../vendor/ms.tgz is not in craft.lock; run `craft install`",
        ));

    project.craft().arg("install").assert().success();
    project.craft().arg("ci").assert().success();
}

#[test]
fn a_local_tarball_in_another_home_directory_is_compared() {
    let registry = MockRegistry::start();
    let project = Project::new(
        &registry,
        json!({ "dependencies": { "ms": "file:~/ms.tgz" } }),
    );
    let homes = tempfile::tempdir().expect("home directories");
    for (home, index) in [
        ("one", ORIGINAL_MS),
        ("same", ORIGINAL_MS),
        ("other", CHANGED_MS),
    ] {
        let tarball = PackageFixture::new("ms", "2.0.0").file("index.js", index);
        std::fs::create_dir(homes.path().join(home)).expect("create a home directory");
        std::fs::write(homes.path().join(home).join("ms.tgz"), tarball.tarball())
            .expect("write ms.tgz");
    }
    let craft_at = |home: &str, command: &str| {
        let mut craft = project.craft();
        craft.env("HOME", homes.path().join(home)).arg(command);
        craft.assert()
    };

    craft_at("one", "install").success();
    craft_at("same", "ci").success();
    craft_at("other", "ci")
        .failure()
        .stderr(contains("tarball integrity mismatch"));
}

#[test]
fn a_local_folder_in_another_home_directory_keeps_its_locked_dependencies() {
    for command in ["ci", "install"] {
        let registry = MockRegistry::start();
        registry.publish(PackageFixture::new("ms", "2.0.0"));
        let homes = tempfile::tempdir().expect("home directories");
        for home in ["one", "two"] {
            let home = homes.path().join(home);
            let manifest = json!({
                "name": "lib",
                "version": "1.0.0",
                "dependencies": { "ms": "^2.0.0", "foo": "file:../foo.tgz" },
            });
            std::fs::create_dir_all(home.join("lib")).expect("create lib");
            std::fs::write(home.join("lib/package.json"), manifest.to_string())
                .expect("write package.json of lib");
            let foo = PackageFixture::new("foo", "1.0.0").tarball();
            std::fs::write(home.join("foo.tgz"), foo).expect("write foo.tgz");
        }
        let project = Project::new(
            &registry,
            json!({ "dependencies": { "lib": "file:~/lib" } }),
        );
        let craft_at = |home: &str, args: &[&str]| {
            let mut craft = project.craft();
            craft.env("HOME", homes.path().join(home)).args(args);
            craft.assert().success();
        };
        craft_at("one", &["install"]);
        registry.publish(PackageFixture::new("ms", "2.1.0"));
        craft_at("one", &["add", "ms@2.1.0"]);

        craft_at("two", &[command]);

        assert_eq!(ms_of(&project, "lib"), "2.0.0", "craft {command}");
        assert_eq!(peer_of(&project, "lib", "foo"), "1.0.0");

        // `x` isn't in craft.lock, so it doesn't say which locked package its `lib` is.
        let x = json!({ "name": "x", "dependencies": { "lib": "file:~/lib" } });
        project.write_file("x/package.json", &x.to_string());
        let mut manifest = project.package_json();
        manifest["dependencies"]["x"] = json!("file:./x");
        manifest["dependencies"]["a"] = json!("file:./x");
        project.write_file("package.json", &manifest.to_string());
        craft_at("two", &["install"]);
        assert_eq!(ms_of(&project, "lib"), "2.0.0", "craft {command}");
    }
}

#[test]
fn packages_inside_a_tarball_keep_their_locked_dependencies_on_another_machine() {
    let foo = PackageFixture::new("foo", "1.0.0").tarball();
    let inner = json!({
        "name": "inner",
        "version": "1.0.0",
        "dependencies": { "ms": "^2.0.0", "foo": "file:../foo.tgz" },
    });
    let bundle = |name: &str| {
        PackageFixture::new(name, "1.0.0")
            .dependency("foo", "file:./foo.tgz")
            .dependency("inner", "file:./inner")
            .file("foo.tgz", &foo)
            .file("inner/package.json", &inner.to_string())
    };
    let machines = tempfile::tempdir().expect("machines");
    let homes = ["one", "deeper/two"].map(|home| machines.path().join(home));
    for home in &homes {
        std::fs::create_dir_all(home).expect("create a home directory");
        std::fs::write(home.join("local.tgz"), bundle("local").tarball()).expect("write local.tgz");
    }
    for name in ["local", "remote"] {
        let registry = MockRegistry::start();
        registry
            .publish(PackageFixture::new("ms", "2.0.0"))
            .publish(bundle("remote"));
        let spec = match name {
            "local" => "file:~/local.tgz".to_string(),
            _ => registry.tarball_url("remote", "1.0.0"),
        };
        let project = Project::new(&registry, json!({ "dependencies": { name: spec } }));
        let craft_at = |home: &std::path::Path, args: &[&str]| {
            let mut craft = project.craft();
            craft
                .env("HOME", home)
                .env("CRAFT_HOME", home.join(".craft"))
                .args(args);
            craft.assert().success();
        };
        craft_at(&homes[0], &["install"]);
        registry.publish(PackageFixture::new("ms", "2.1.0"));
        craft_at(&homes[0], &["add", "ms@2.1.0"]);

        craft_at(&homes[1], &["ci"]);

        let inner = real_path(&project, name).with_file_name("inner");
        let inner = std::fs::canonicalize(inner).expect("inner is installed");
        let ms = std::fs::read_to_string(inner.with_file_name("ms").join("package.json"));
        let ms: Value = serde_json::from_str(&ms.expect("read package.json of ms")).expect("JSON");
        assert_eq!(ms["version"], "2.0.0", "{name}");
    }
}

#[test]
fn a_skipped_local_tarball_is_installed_once_it_is_back() {
    let registry = MockRegistry::start();
    let project = Project::new(
        &registry,
        json!({ "optionalDependencies": { "ms": "file:./vendor/ms.tgz" } }),
    );
    write_local_tarball(&project, ORIGINAL_MS);
    project.craft().arg("install").assert().success();
    let tarball = project.path().join("vendor/ms.tgz");
    let install_frozen = || {
        let mut craft = project.craft();
        craft.args(["install", "--frozen-lockfile"]).assert()
    };

    for args in [&["install"][..], &["install", "--frozen-lockfile"]] {
        std::fs::remove_file(&tarball).expect("remove the tarball");
        install_frozen()
            .success()
            .stderr(contains("skipping optional dependency ms").and(contains("does not exist")));
        assert!(project.require("ms").is_err());
        write_local_tarball(&project, ORIGINAL_MS);

        project.craft().args(args).assert().success();

        assert_eq!(project.require("ms"), Ok(json!("original")));
    }
}

#[test]
fn frozen_installs_refuse_a_directory_in_place_of_a_local_tarball() {
    let registry = MockRegistry::start();
    for section in ["dependencies", "optionalDependencies"] {
        let project = Project::new(
            &registry,
            json!({ section: { "ms": "file:./vendor/ms.tgz" } }),
        );
        write_local_tarball(&project, ORIGINAL_MS);
        project.craft().arg("install").assert().success();
        let lockfile = project.read_file("craft.lock");
        std::fs::remove_file(project.path().join("vendor/ms.tgz")).expect("remove the tarball");
        project.write_file(
            "vendor/ms.tgz/package.json",
            r#"{ "name": "ms", "version": "2.0.0" }"#,
        );
        project.write_file("vendor/ms.tgz/index.js", CHANGED_MS);

        for args in [&["install", "--frozen-lockfile"][..], &["ci"]] {
            project.craft().args(args).assert().failure().stderr(
                contains("vendor/ms.tgz is locked as a tarball but is a directory\n")
                    .and(contains("run `craft install`\n")),
            );
            assert_eq!(project.read_file("craft.lock"), lockfile);
        }

        project.craft().arg("install").assert().success();
        assert_eq!(project.require("ms"), Ok(json!("changed")));
        project.craft().arg("ci").assert().success();
        assert_eq!(project.require("ms"), Ok(json!("changed")));
    }
}

#[test]
fn a_production_install_does_not_mistake_a_rebuilt_tarball_for_the_locked_one() {
    let registry = MockRegistry::start();
    let project = project_with_local_tarball(&registry);
    let lockfile = project.read_file("craft.lock");

    for (index, contents) in [(CHANGED_MS, "changed"), (ORIGINAL_MS, "original")] {
        write_local_tarball(&project, index);
        project
            .craft()
            .args(["install", "--production"])
            .assert()
            .success();

        assert_eq!(project.require("ms"), Ok(json!(contents)));
        assert_eq!(project.read_file("craft.lock"), lockfile);
    }
}

#[test]
fn downloads_a_tarball_url_once_per_install() {
    let registry = MockRegistry::start();
    registry.publish(PackageFixture::new("ms", "2.0.0"));
    let url = registry.tarball_url("ms", "2.0.0");
    let project = Project::new(
        &registry,
        json!({ "dependencies": { "x": "file:./x", "y": "file:./y" } }),
    );
    for name in ["x", "y"] {
        let manifest = json!({ "name": name, "version": "1.0.0", "dependencies": { "ms": url } });
        project.write_file(&format!("{name}/package.json"), &manifest.to_string());
    }
    let downloads = || {
        let paths = registry.requested_paths();
        paths.iter().filter(|path| url.ends_with(*path)).count()
    };

    project.craft().arg("install").assert().success();
    assert_eq!(downloads(), 1);

    remove_installed_files(&project);
    project.craft().arg("ci").assert().success();
    assert_eq!(downloads(), 2);

    registry.publish(PackageFixture::new("ms", "2.0.0").file("index.js", CHANGED_MS));
    remove_installed_files(&project);
    project.craft().arg("ci").assert().failure();
    assert_eq!(downloads(), 3);
}

#[test]
fn a_deeper_tarball_missing_from_the_lockfile_fails_a_frozen_install() {
    let registry = MockRegistry::start();
    let project = project_with_tarball(&registry, &["a"]);
    let url = registry.tarball_url("ms", "2.0.0");
    remove_locked_package(&project, &format!("ms@{url}"));

    project
        .craft()
        .arg("ci")
        .assert()
        .failure()
        .stderr(contains(format!("ms@{url} is not in craft.lock")));

    // Neither does it when `a` doesn't record it.
    let mut lock = lockfile(&project);
    lock["packages"]["a@1.0.0"]["dependencies"] = json!({});
    project.write_file("craft.lock", &lock.to_string());
    project
        .craft()
        .arg("ci")
        .assert()
        .failure()
        .stderr(contains(format!("ms@{url} is not in craft.lock")));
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

/// `dependencies` out of `ms`, as a tarball URL, and `a`, which depends on the same URL; installed.
fn project_with_tarball(registry: &MockRegistry, dependencies: &[&str]) -> Project {
    let url = registry.tarball_url("ms", "2.0.0");
    registry
        .publish(PackageFixture::new("ms", "2.0.0").file("index.js", ORIGINAL_MS))
        .publish(PackageFixture::new("a", "1.0.0").dependency("ms", &url));
    let mut manifest = json!({ "dependencies": {} });
    for name in dependencies {
        let is_tarball = *name == "ms";
        manifest["dependencies"][name] = json!(if is_tarball { &url } else { "^1.0.0" });
    }
    let project = Project::new(registry, manifest);
    project.craft().arg("install").assert().success();
    project
}

/// An installed project with `ms` from `vendor/ms.tgz`.
fn project_with_local_tarball(registry: &MockRegistry) -> Project {
    let project = Project::new(
        registry,
        json!({ "dependencies": { "ms": "file:./vendor/ms.tgz" } }),
    );
    write_local_tarball(&project, ORIGINAL_MS);
    project.craft().arg("install").assert().success();
    project
}

/// Builds `vendor/ms.tgz` with this `index.js`.
fn write_local_tarball(project: &Project, index: &str) {
    let tarball = PackageFixture::new("ms", "2.0.0").file("index.js", index);
    let vendor = project.path().join("vendor");
    std::fs::create_dir_all(&vendor).expect("create vendor");
    std::fs::write(vendor.join("ms.tgz"), tarball.tarball()).expect("write ms.tgz");
}

fn assert_up_to_date(project: &Project, args: &[&str]) {
    project
        .craft()
        .args(args)
        .assert()
        .success()
        .stdout(contains("Already up to date"));
}

/// A project locked with `dependency`, whose tarball of `ms` was replaced on the server since and
/// is in no cache.
fn replaced_tarball(registry: &MockRegistry, dependency: &str) -> Project {
    let project = project_with_tarball(registry, &[dependency]);
    registry.publish(PackageFixture::new("ms", "2.0.0").file("index.js", CHANGED_MS));
    remove_installed_files(&project);
    project
}

fn remove_installed_files(project: &Project) {
    std::fs::remove_dir_all(project.store_dir()).expect("remove the store");
    std::fs::remove_dir_all(project.path().join("node_modules")).expect("remove node_modules");
}

/// Empties the store except for the kept downloads, which become the tarball of `other`.
fn replace_downloads(project: &Project, other: &PackageFixture) {
    for entry in project.store_entries() {
        let path = project.store_dir().join(&entry);
        if path.is_dir() {
            std::fs::remove_dir_all(&path).expect("remove store entry");
        } else {
            std::fs::write(&path, other.tarball()).expect("replace the download");
        }
    }
}

/// Publishes `ms` and `foo`, both exporting `contents`.
fn publish_tarballs(registry: &MockRegistry, contents: &str) {
    let index = format!("module.exports = '{contents}';\n");
    registry
        .publish(PackageFixture::new("ms", "2.0.0").file("index.js", &index))
        .publish(PackageFixture::new("foo", "1.0.0").file("index.js", &index));
}

/// An installed workspace of `packages/x` and `packages/y` with these dependencies.
fn workspace_with(registry: &MockRegistry, x: Value, y: Value) -> Project {
    let project = Project::workspace(
        registry,
        json!({ "name": "repo", "workspaces": ["packages/*"] }),
        &[
            ("packages/x", json!({ "name": "x", "dependencies": x })),
            ("packages/y", json!({ "name": "y", "dependencies": y })),
        ],
    );
    project.craft().arg("install").assert().success();
    project
}

/// Runs `command`, which fails, then what each hint suggests until that succeeds. A hint without a
/// directory is followed where the last command ran. Returns what was suggested.
fn follow_hints(project: &Project, command: &str) -> Vec<String> {
    let mut dir = ".".to_string();
    let mut args = command.to_string();
    let mut followed = Vec::new();
    for _ in 0..5 {
        let output = project
            .craft_in(&dir)
            .args(args.split(' '))
            .output()
            .expect("run craft");
        if output.status.success() {
            return followed;
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let (_, hint) = stderr
            .split_once("run `craft ")
            .unwrap_or_else(|| panic!("no hint in: {stderr}"));
        let (suggested, rest) = hint.split_once('`').expect("a closing backtick");
        if let Some(member) = rest.trim().strip_prefix("in ") {
            dir = member.to_string();
        }
        args = suggested.to_string();
        followed.push(format!("{args} in {dir}"));
    }
    panic!("the hints never end: {followed:?}");
}

/// How many tarball URL packages `node_modules/.craft` holds.
fn tarball_entries(project: &Project) -> usize {
    std::fs::read_dir(project.path().join("node_modules/.craft"))
        .expect("read the virtual store")
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().contains("@tarball+"))
        .count()
}

/// What the `ms` that `a` loads exports.
fn ms_contents_of_a(project: &Project) -> String {
    let index = real_path(project, "a")
        .with_file_name("ms")
        .join("index.js");
    let index = std::fs::read_to_string(index).expect("read index.js of ms");
    let is_original = index == ORIGINAL_MS;
    if is_original { "original" } else { "changed" }.to_string()
}

/// `plugin`, whose peer `core` has only 1.0.0 published.
fn publish_plugin(registry: &MockRegistry) {
    registry
        .publish(PackageFixture::new("core", "1.0.0"))
        .publish(PackageFixture::new("plugin", "1.0.0").peer_dependency("core", "^1.0.0"));
}

fn publish_reacts(registry: &MockRegistry) {
    for version in ["17.0.2", "18.2.0"] {
        registry.publish(PackageFixture::new("react", version));
    }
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

/// `null` for an entry without a hash.
fn set_locked_hash(project: &Project, key: &str, hash: Value) {
    let mut lock = lockfile(project);
    lock["packages"][key]["resolution"]["integrity"] = hash;
    project.write_file("craft.lock", &lock.to_string());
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
