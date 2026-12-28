use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use testkit::{MockRegistry, PackageFixture};

use crate::common::Project;

const SEEDS: u64 = 100;
const PACKAGE_COUNT: usize = 8;
const MEMBERS: [&str; 2] = ["packages/a", "packages/b"];
const PRODUCTION: [&str; 3] = ["install", "--production", "--frozen-lockfile"];
const CONFLICTING_PEERS: &str = "several versions of peer";

/// craft doesn't compare what it installed with craft.lock, so these trees stand in for that.
/// Even seeds are single projects.
#[test]
fn projects_install_exactly_what_is_locked() {
    check_seeds((0..SEEDS).step_by(2));
}

/// Odd seeds are workspaces.
#[test]
fn workspaces_install_exactly_what_is_locked() {
    check_seeds((1..SEEDS).step_by(2));
}

fn check_seeds(seeds: impl Iterator<Item = u64>) {
    let failures: Vec<String> = seeds
        .filter_map(|seed| {
            let error = check_seed(seed).err()?;
            Some(format!("seed {seed}: {error}"))
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn check_seed(seed: u64) -> Result<(), String> {
    let mut random = Random::new(seed);
    let registry = MockRegistry::start();
    publish_all(&registry, "1.0.0", &mut random);
    let is_workspace = seed % 2 == 1;
    let importers: &[&str] = if is_workspace { &MEMBERS } else { &["."] };
    let direct: Vec<Direct> = importers.iter().map(|_| random.direct()).collect();
    let project = create_project(&registry, importers, &direct);
    run(&project, ".", &["install"])?;

    publish_all(&registry, "1.1.0", &mut random);
    let changed = random.below(importers.len());
    let added = random.package_outside(&direct[changed].all());
    run(&project, importers[changed], &["add", &added])?;
    publish_all(&registry, "1.2.0", &mut random);

    let locked = project.read_file("craft.lock");
    for command in ["ci", "install"] {
        remove_node_modules(&project, importers);
        let stderr = run(&project, ".", &[command])?;

        // Only `craft remove` leaves several.
        if stderr.contains(CONFLICTING_PEERS) {
            return Err(format!("craft {command} warned: {stderr}"));
        }
        if project.read_file("craft.lock") != locked {
            return Err(format!("craft {command} changed craft.lock"));
        }
        assert_matches_lockfile(&project).map_err(|error| format!("craft {command}: {error}"))?;
    }

    remove_node_modules(&project, importers);
    let stderr = run(&project, ".", &PRODUCTION)?;
    // Dev dependencies can provide a peer in one place only, which leaves several without them.
    if stderr.contains(CONFLICTING_PEERS) {
        return Ok(());
    }
    assert_production_matches_lockfile(&project)
        .map_err(|error| format!("craft {}: {error}", PRODUCTION.join(" ")))
}

/// What an importer depends on itself.
struct Direct {
    dependencies: Vec<String>,
    dev_dependencies: Vec<String>,
}

impl Direct {
    fn all(&self) -> Vec<String> {
        [self.dependencies.as_slice(), &self.dev_dependencies].concat()
    }
}

fn create_project(registry: &MockRegistry, importers: &[&str], direct: &[Direct]) -> Project {
    let manifests: Vec<(&str, Value)> = importers
        .iter()
        .zip(direct)
        .map(|(dir, direct)| {
            let name = dir.rsplit('/').next().unwrap_or(dir).replace('.', "app");
            let manifest = json!({
                "name": name,
                "dependencies": specifiers(&direct.dependencies),
                "devDependencies": specifiers(&direct.dev_dependencies),
            });
            (*dir, manifest)
        })
        .collect();
    match manifests.as_slice() {
        [(".", manifest)] => Project::new(registry, manifest.clone()),
        members => Project::workspace(
            registry,
            json!({ "name": "repo", "workspaces": ["packages/*"] }),
            members,
        ),
    }
}

fn specifiers(packages: &[String]) -> Map<String, Value> {
    packages
        .iter()
        .map(|name| (name.clone(), json!("^1.0.0")))
        .collect()
}

/// Publishes every package at `version`. Each links only to later ones, so there are no cycles.
fn publish_all(registry: &MockRegistry, version: &str, random: &mut Random) {
    for index in 0..PACKAGE_COUNT {
        let mut package = PackageFixture::new(&package_name(index), version);
        let mut linked = BTreeSet::new();
        for _ in 0..random.below(4) {
            let later = PACKAGE_COUNT - index - 1;
            let target = index + 1 + random.below(later.max(1));
            let kind = random.below(5);
            let range = ["^1.0.0", "1.0.0", version][random.below(3)];
            let is_new_link = target < PACKAGE_COUNT && linked.insert(target);
            if !is_new_link {
                continue;
            }
            let target = package_name(target);
            package = match kind {
                0 => package.dependency(&target, range),
                1 => package.optional_dependency(&target, range),
                _ => package.peer_dependency(&target, range),
            };
        }
        registry.publish(package);
    }
}

fn run(project: &Project, dir: &str, args: &[&str]) -> Result<String, String> {
    let output = project
        .craft_in(dir)
        .args(args)
        .output()
        .expect("craft runs");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if output.status.success() {
        return Ok(stderr);
    }
    Err(format!("craft {} failed: {stderr}", args.join(" ")))
}

fn remove_node_modules(project: &Project, importers: &[&str]) {
    for dir in importers.iter().chain(&["."]) {
        let node_modules = project.path().join(dir).join("node_modules");
        if node_modules.exists() {
            std::fs::remove_dir_all(node_modules).expect("remove node_modules");
        }
    }
}

/// Follows every package in craft.lock on disk, from each importer down, and compares its name,
/// its version and which packages are linked beside it.
pub fn assert_matches_lockfile(project: &Project) -> Result<(), String> {
    let sections = ["dependencies", "devDependencies", "optionalDependencies"];
    assert_sections_match_lockfile(project, &sections)
}

/// [`assert_matches_lockfile`] for what is installed without `devDependencies`.
pub fn assert_production_matches_lockfile(project: &Project) -> Result<(), String> {
    assert_sections_match_lockfile(project, &["dependencies", "optionalDependencies"])
}

fn assert_sections_match_lockfile(project: &Project, sections: &[&str]) -> Result<(), String> {
    let lock: Value =
        serde_json::from_str(&project.read_file("craft.lock")).expect("craft.lock is valid JSON");
    let mut pending: Vec<(PathBuf, String)> = Vec::new();
    for (dir, importer) in lock["importers"].as_object().expect("importers") {
        let node_modules = project.path().join(dir).join("node_modules");
        let direct = links(importer, sections, |entry| &entry["version"]);
        for (name, key) in direct {
            pending.push((real_path(&node_modules.join(name))?, key));
        }
    }

    let mut visited = BTreeSet::new();
    while let Some((folder, key)) = pending.pop() {
        if !visited.insert((folder.clone(), key.clone())) {
            continue;
        }
        let locked = &lock["packages"][&key];
        let manifest = std::fs::read_to_string(folder.join("package.json"))
            .map_err(|error| format!("{key} at {}: {error}", folder.display()))?;
        let manifest: Value = serde_json::from_str(&manifest).expect("package.json is valid JSON");
        let is_locked_package =
            manifest["name"] == locked["name"] && manifest["version"] == locked["version"];
        if !is_locked_package {
            return Err(format!(
                "{key} is {}@{} at {}",
                manifest["name"],
                manifest["version"],
                folder.display()
            ));
        }

        let kinds = ["dependencies", "peerDependencies", "optionalDependencies"];
        let linked = links(locked, &kinds, |entry| entry);
        let siblings = siblings_of(&folder);
        if !siblings.iter().eq(linked.keys()) {
            return Err(format!("{key} is beside {siblings:?}, not {linked:?}"));
        }
        for (name, key) in linked {
            pending.push((real_path(&folder.with_file_name(name))?, key));
        }
    }
    Ok(())
}

/// Name → craft.lock key, for every dependency listed under `kinds`.
fn links(
    entry: &Value,
    kinds: &[&str],
    key_of: impl Fn(&Value) -> &Value,
) -> BTreeMap<String, String> {
    kinds
        .iter()
        .filter_map(|kind| entry[*kind].as_object())
        .flatten()
        .map(|(name, entry)| {
            let key = key_of(entry).as_str().expect("a craft.lock key");
            (name.clone(), key.to_string())
        })
        .collect()
}

/// The packages in the same `node_modules` as `folder`, apart from itself.
fn siblings_of(folder: &Path) -> BTreeSet<String> {
    let node_modules = folder.parent().expect("a package is in node_modules");
    std::fs::read_dir(node_modules)
        .expect("read node_modules")
        .flatten()
        .filter(|entry| entry.path() != folder)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| !name.starts_with('.'))
        .collect()
}

fn real_path(link: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(link).map_err(|error| format!("{}: {error}", link.display()))
}

fn package_name(index: usize) -> String {
    format!("p{index}")
}

/// A xorshift generator, so that a seed always gives the same tree.
struct Random(u64);

impl Random {
    fn new(seed: u64) -> Self {
        // Spread out, since xorshift needs a state that isn't zero and starts slowly from small ones.
        Self((seed + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        let limit = u64::try_from(limit).expect("a small limit");
        usize::try_from((self.0 >> 32) % limit).expect("below a small limit")
    }

    /// Two or three packages, and up to two for development.
    fn direct(&mut self) -> Direct {
        let mut packages = Vec::new();
        let count = 2 + self.below(2);
        for _ in 0..count + self.below(3) {
            packages.push(self.package_outside(&packages));
        }
        let dev_dependencies = packages.split_off(count);
        Direct {
            dependencies: packages,
            dev_dependencies,
        }
    }

    fn package_outside(&mut self, taken: &[String]) -> String {
        let free: Vec<String> = (0..PACKAGE_COUNT)
            .map(package_name)
            .filter(|name| !taken.contains(name))
            .collect();
        free[self.below(free.len())].clone()
    }
}
