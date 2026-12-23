//! Which remaining packages lose a peer when a dependency is removed.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use lockfile::{LockedPackage, Lockfile};
use package::PackageJson;

use crate::removal::{direct_entries, removed_names};

/// Each `(package, peer)` where a package the target still leads to took a required peer from a
/// removed dependency. `node_modules` is the target's, from before the removal: its packages tell
/// which peers are optional, which craft.lock doesn't. One that can't be read counts as requiring
/// them.
pub(crate) async fn lost_required_peers(
    before: &Lockfile,
    after: &Lockfile,
    target: &str,
    node_modules: &Path,
) -> BTreeSet<(String, String)> {
    let removed: BTreeSet<&str> = removed_names(before, after, target)
        .into_iter()
        .map(String::as_str)
        .collect();
    let mut lost_peers = BTreeSet::new();
    if removed.is_empty() {
        return lost_peers;
    }

    let kept = direct_entries(after, target);
    let is_kept = |name: &str| kept.iter().any(|(kept_name, _)| *kept_name == name);
    let mut pending: Vec<Found> = kept
        .iter()
        .filter_map(|(name, entry)| {
            let package = after.packages.get(&entry.version)?;
            Some(Found {
                key: &entry.version,
                package,
                dir: node_modules.join(name),
                lost: peers_among(package, &removed),
                unprovided: peers(package).filter(|peer| !is_kept(peer)).collect(),
            })
        })
        .collect();
    let mut visited = BTreeSet::new();
    while let Some(found) = pending.pop() {
        let is_new = visited.insert((found.key, found.lost.clone(), found.unprovided.clone()));
        if !is_new {
            continue;
        }
        let parent = found.package;
        let dir = std::fs::canonicalize(&found.dir).unwrap_or(found.dir);
        if !found.lost.is_empty() {
            let optional = optional_peers(&dir).await;
            let required = found.lost.iter().filter(|peer| !optional.contains(**peer));
            lost_peers.extend(required.map(|peer| (parent.name.clone(), peer.to_string())));
        }

        let installed_beside = parent
            .peer_dependencies
            .iter()
            .filter(|(name, _)| found.unprovided.contains(name.as_str()));
        let children = own_dependencies(parent).chain(installed_beside);
        pending.extend(children.filter_map(|(name, key)| {
            let package = after.packages.get(key)?;
            let is_provided = |peer: &str| is_own(parent, peer) || is_peer(parent, peer);
            // A peer comes from the parent's dependencies, else from the parent's peers, else from
            // the target.
            let is_lost = |peer: &&str| {
                let is_lost_above = found.lost.contains(peer) && !is_own(parent, peer);
                is_lost_above || !is_provided(peer)
            };
            let lost = peers_among(package, &removed)
                .into_iter()
                .filter(is_lost)
                .collect();
            let unprovided = peers(package)
                .filter(|peer| !is_kept(peer))
                .filter(|peer| !is_provided(peer))
                .collect();
            Some(Found {
                key,
                package,
                dir: modules_dir(&dir).join(name),
                lost,
                unprovided,
            })
        }));
    }
    lost_peers
}

/// A package as reached through the one that depends on it.
struct Found<'a> {
    key: &'a str,
    package: &'a LockedPackage,
    dir: PathBuf,
    /// Its peers that came from a removed dependency.
    lost: BTreeSet<&'a str>,
    /// Its peers that nothing above it provides now, installed for it alone.
    unprovided: BTreeSet<&'a str>,
}

fn peers(package: &LockedPackage) -> impl Iterator<Item = &str> {
    package.peer_dependencies.keys().map(String::as_str)
}

fn peers_among<'a>(package: &'a LockedPackage, names: &BTreeSet<&str>) -> BTreeSet<&'a str> {
    peers(package).filter(|peer| names.contains(peer)).collect()
}

fn own_dependencies(package: &LockedPackage) -> impl Iterator<Item = (&String, &String)> {
    package
        .dependencies
        .iter()
        .chain(&package.optional_dependencies)
}

fn is_own(package: &LockedPackage, name: &str) -> bool {
    package.dependencies.contains_key(name) || package.optional_dependencies.contains_key(name)
}

fn is_peer(package: &LockedPackage, name: &str) -> bool {
    package.peer_dependencies.contains_key(name)
}

/// The `node_modules` a package is in, where its dependencies are linked beside it.
fn modules_dir(package_dir: &Path) -> &Path {
    package_dir
        .ancestors()
        .find(|dir| dir.ends_with("node_modules"))
        .unwrap_or(package_dir)
}

async fn optional_peers(package_dir: &Path) -> BTreeSet<String> {
    let Ok(manifest) = PackageJson::from_file(&package_dir.join("package.json")).await else {
        return BTreeSet::new();
    };
    let peers = manifest.peer_dependencies().into_iter();
    peers
        .filter(|peer| peer.optional)
        .map(|peer| peer.name)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use lockfile::ROOT_IMPORTER;
    use serde_json::{Map, Value, json};

    /// The peers lost by removing `react` from a project that lists it and `direct`. Each package
    /// is `(name, dependencies, peers)`.
    async fn lost_without_react(
        direct: &[&str],
        packages: &[(&str, &[&str], &[&str])],
    ) -> Vec<String> {
        let keys = |names: &[&str]| -> Map<String, Value> {
            let entries = names.iter().map(|name| (name.to_string(), json!(name)));
            entries.collect()
        };
        let listed: Map<String, Value> = direct
            .iter()
            .chain(&["react"])
            .map(|name| {
                let entry = json!({ "specifier": "*", "version": name });
                (name.to_string(), entry)
            })
            .collect();
        let packages: Map<String, Value> = packages
            .iter()
            .chain(&[("react", &[][..], &[][..])])
            .map(|(name, dependencies, peers)| {
                let package = json!({
                    "name": name,
                    "version": "1.0.0",
                    "resolution": { "type": "registry", "tarball": "" },
                    "dependencies": keys(dependencies),
                    "peerDependencies": keys(peers),
                });
                (name.to_string(), package)
            })
            .collect();
        let content = json!({
            "lockfileVersion": 1,
            "importers": { ".": { "dependencies": listed } },
            "packages": packages,
        });
        let before = Lockfile::parse(&content.to_string()).unwrap();
        let mut after = before.clone();
        after.remove_dependency(ROOT_IMPORTER, "react");

        let node_modules = Path::new("/nonexistent/node_modules");
        lost_required_peers(&before, &after, ROOT_IMPORTER, node_modules)
            .await
            .into_iter()
            .map(|(package, peer)| format!("{package} {peer}"))
            .collect()
    }

    #[tokio::test]
    async fn test_finds_direct_and_deeper_packages_once() {
        let packages: [(&str, &[&str], &[&str]); 3] = [
            ("uik", &[], &["react"]),
            ("other", &["uik"], &[]),
            ("plain", &["other"], &[]),
        ];
        let lost = lost_without_react(&["uik", "other", "plain"], &packages).await;
        assert_eq!(lost, ["uik react"]);
    }

    #[tokio::test]
    async fn test_a_peer_from_a_parents_own_dependency_is_not_lost() {
        let packages: [(&str, &[&str], &[&str]); 2] =
            [("uik", &[], &["react"]), ("other", &["uik", "react"], &[])];
        assert!(lost_without_react(&["other"], &packages).await.is_empty());
    }

    #[tokio::test]
    async fn test_a_parents_lost_peer_is_lost_below_it_too() {
        let packages: [(&str, &[&str], &[&str]); 2] =
            [("uik", &[], &["react"]), ("other", &["uik"], &["react"])];
        let lost = lost_without_react(&["other"], &packages).await;
        assert_eq!(lost, ["other react", "uik react"]);
    }

    #[tokio::test]
    async fn test_a_parents_peer_from_further_up_is_not_lost() {
        let packages: [(&str, &[&str], &[&str]); 3] = [
            ("uik", &[], &["react"]),
            ("other", &["uik"], &["react"]),
            ("app", &["other", "react"], &[]),
        ];
        assert!(lost_without_react(&["app"], &packages).await.is_empty());
    }

    #[tokio::test]
    async fn test_a_peer_installed_for_one_package_can_lose_its_own() {
        let packages: [(&str, &[&str], &[&str]); 2] =
            [("dom", &[], &["react"]), ("uik", &[], &["dom"])];
        let lost = lost_without_react(&["uik"], &packages).await;
        assert_eq!(lost, ["dom react"]);
    }

    #[tokio::test]
    async fn test_dependency_cycles_end() {
        let packages: [(&str, &[&str], &[&str]); 2] =
            [("a", &["b"], &["react"]), ("b", &["a"], &[])];
        assert_eq!(lost_without_react(&["a"], &packages).await, ["a react"]);
    }
}
