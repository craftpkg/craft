use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use lockfile::{Importer, LOCAL_LINK_PREFIX, LockedPackage, Lockfile};
use node_semver::Version;

use crate::locked::{LockedRelease, release};

/// The peers each locked package had to bring itself, because neither the package that depends on
/// it nor the importer above provided them: peer name → craft.lock keys. An install gives a release
/// one, but `craft remove` can leave several, as it doesn't resolve again. The highest version comes
/// first, after keys without an entry, which a frozen install has to report.
///
/// A peer that is brought along is installed beside the package that needs it, so its own peers
/// are looked for in the same place.
pub(crate) fn unprovided_peers(
    lockfile: &Lockfile,
) -> HashMap<LockedRelease<'_>, BTreeMap<&str, Vec<&str>>> {
    let mut importers = ImporterProvisions::new(lockfile);
    let mut unprovided: HashMap<_, BTreeMap<&str, Vec<&str>>> = HashMap::new();
    let scopes = lockfile
        .importers
        .values()
        .map(Scope::of_importer)
        .chain(lockfile.packages.iter().map(Scope::of_package));
    for scope in scopes {
        let mut visited = HashSet::new();
        let mut pending = scope.dependencies.clone();
        while let Some(key) = pending.pop() {
            if !visited.insert(key) {
                continue;
            }
            let Some(package) = lockfile.packages.get(key) else {
                continue;
            };
            for (name, peer) in &package.peer_dependencies {
                let is_provided = scope.provided.contains(name.as_str())
                    || importers.all_provide(name, scope.package);
                let is_member = peer.starts_with(LOCAL_LINK_PREFIX);
                let is_brought_along = !is_provided && !is_member;
                if !is_brought_along {
                    continue;
                }
                pending.push(peer);
                let peers = unprovided.entry(release(package)).or_default();
                let keys = peers.entry(name).or_default();
                if !keys.contains(&peer.as_str()) {
                    keys.push(peer);
                }
            }
        }
    }
    for keys in unprovided.values_mut().flat_map(BTreeMap::values_mut) {
        keys.sort_by_cached_key(|key| Reverse(rank(lockfile, key)));
    }
    unprovided
}

/// Whether some package has several versions of a peer it brought itself. An install gives it one,
/// so it can't match such a lockfile.
pub fn has_conflicting_peers(lockfile: &Lockfile) -> bool {
    unprovided_peers(lockfile)
        .values()
        .flat_map(BTreeMap::values)
        .any(|keys| {
            let packages = keys.iter().filter_map(|key| lockfile.packages.get(*key));
            let releases: HashSet<_> = packages.map(release).collect();
            releases.len() > 1
        })
}

/// One `node_modules` directory: an importer's, or the one a package shares with what it needs.
struct Scope<'l> {
    /// Its craft.lock key; `None` for an importer.
    package: Option<&'l str>,
    dependencies: Vec<&'l str>,
    /// The names of its dependencies and peers.
    provided: HashSet<&'l str>,
}

impl<'l> Scope<'l> {
    fn of_importer(importer: &'l Importer) -> Self {
        Self {
            package: None,
            dependencies: importer
                .all_dependencies()
                .map(|(_, dependency)| dependency.version.as_str())
                .collect(),
            provided: importer
                .all_dependencies()
                .map(|(name, _)| name.as_str())
                .collect(),
        }
    }

    fn of_package((key, package): (&'l String, &'l LockedPackage)) -> Self {
        let dependencies = package
            .dependencies
            .iter()
            .chain(&package.optional_dependencies);
        Self {
            package: Some(key),
            dependencies: dependencies.clone().map(|(_, key)| key.as_str()).collect(),
            provided: dependencies
                .chain(&package.peer_dependencies)
                .map(|(name, _)| name.as_str())
                .collect(),
        }
    }
}

/// What importers provide to the packages below them, worked out once per name.
struct ImporterProvisions<'l> {
    lockfile: &'l Lockfile,
    /// The name of every dependency any importer has.
    listed: HashSet<&'l str>,
    /// Name → the packages reached from an importer without that dependency.
    reachable: HashMap<&'l str, BTreeSet<String>>,
}

impl<'l> ImporterProvisions<'l> {
    fn new(lockfile: &'l Lockfile) -> Self {
        let importers = lockfile.importers.values();
        Self {
            lockfile,
            listed: importers
                .flat_map(Importer::all_dependencies)
                .map(|(name, _)| name.as_str())
                .collect(),
            reachable: HashMap::new(),
        }
    }

    /// Whether every importer that leads to `package` has a dependency called `name`. An importer's
    /// own `node_modules`, without a package, has nothing above it.
    fn all_provide(&mut self, name: &'l str, package: Option<&str>) -> bool {
        let Some(package) = package.filter(|_| self.listed.contains(name)) else {
            return false;
        };
        let reachable = self
            .reachable
            .entry(name)
            .or_insert_with(|| self.lockfile.reachable_without(name));
        !reachable.contains(package)
    }
}

/// Orders keys by version, those without an entry above all others.
fn rank<'l>(lockfile: &Lockfile, key: &'l str) -> (bool, Option<Version>, &'l str) {
    let package = lockfile.packages.get(key);
    let version = package.and_then(|package| Version::parse(&package.version).ok());
    (package.is_none(), version, key)
}

#[cfg(test)]
mod tests {
    use lockfile::{LockedDependency, LockedSource};

    use super::*;

    /// `name@version` keys and importers, both with the keys of what they depend on.
    fn lockfile(importers: &[(&str, &[&str])], packages: &[(&str, &[&str], &[&str])]) -> Lockfile {
        let importers = importers
            .iter()
            .map(|(id, dependencies)| {
                let dependencies = named(dependencies).map(|(name, version)| {
                    let specifier = "*".to_string();
                    (name, LockedDependency { specifier, version })
                });
                let importer = Importer {
                    dependencies: dependencies.collect(),
                    ..Importer::default()
                };
                (id.to_string(), importer)
            })
            .collect();
        let packages = packages
            .iter()
            .map(|(key, dependencies, peers)| {
                let (name, version) = key.split('_').next().unwrap().split_once('@').unwrap();
                let source = LockedSource::Registry {
                    tarball: format!("https://registry.test/{name}-{version}.tgz"),
                    integrity: None,
                };
                let package = LockedPackage {
                    dependencies: named(dependencies).collect(),
                    peer_dependencies: named(peers).collect(),
                    ..LockedPackage::new(name, version, source)
                };
                (key.to_string(), package)
            })
            .collect();
        Lockfile::new(importers, packages)
    }

    fn named(keys: &[&str]) -> impl Iterator<Item = (String, String)> {
        keys.iter().map(|key| {
            let (name, _) = key.split_once('@').unwrap();
            (name.to_string(), key.to_string())
        })
    }

    /// The keys of the peer `name` that `package`, a craft.lock key, brings along.
    fn brought<'l>(lockfile: &'l Lockfile, package: &str, name: &str) -> Vec<&'l str> {
        unprovided_peers(lockfile)
            .get(&release(&lockfile.packages[package]))
            .and_then(|peers| peers.get(name).cloned())
            .unwrap_or_default()
    }

    #[test]
    fn test_only_peers_that_nobody_provides_count() {
        let lockfile = lockfile(
            &[(".", &["app@1.0.0", "host@1.0.0", "plugin@1.0.0_core@1.0.0"])],
            &[
                ("app@1.0.0", &["plugin@1.0.0_core@1.2.0", "core@1.2.0"], &[]),
                ("host@1.0.0", &["plugin@1.0.0_core@1.1.0"], &["core@1.1.0"]),
                ("plugin@1.0.0_core@1.0.0", &[], &["core@1.0.0"]),
                ("plugin@1.0.0_core@1.1.0", &[], &["core@1.1.0"]),
                ("plugin@1.0.0_core@1.2.0", &[], &["core@1.2.0"]),
                ("core@1.0.0", &[], &[]),
                ("core@1.1.0", &[], &[]),
                ("core@1.2.0", &[], &[]),
            ],
        );

        assert_eq!(
            brought(&lockfile, "plugin@1.0.0_core@1.0.0", "core"),
            ["core@1.0.0"]
        );
        assert_eq!(brought(&lockfile, "host@1.0.0", "core"), ["core@1.1.0"]);
    }

    #[test]
    fn test_an_importer_provides_only_to_what_it_leads_to() {
        let packages: &[(&str, &[&str], &[&str])] = &[
            ("a@1.0.0_core@1.0.0", &["plugin@1.0.0_core@1.0.0"], &[]),
            ("a@1.0.0_core@1.1.0", &["plugin@1.0.0_core@1.1.0"], &[]),
            ("plugin@1.0.0_core@1.0.0", &[], &["core@1.0.0"]),
            ("plugin@1.0.0_core@1.1.0", &[], &["core@1.1.0"]),
            ("core@1.0.0", &[], &[]),
            ("core@1.1.0", &[], &[]),
        ];
        let provides: &[&str] = &["a@1.0.0_core@1.1.0", "core@1.1.0"];
        let both = lockfile(&[("x", &["a@1.0.0_core@1.0.0"]), ("y", provides)], packages);
        let plugin = "plugin@1.0.0_core@1.0.0";
        assert_eq!(brought(&both, plugin, "core"), ["core@1.0.0"]);

        let provided = lockfile(&[("y", provides)], packages);
        assert!(brought(&provided, plugin, "core").is_empty());
    }

    #[test]
    fn test_a_peer_brought_along_finds_its_own_peers_in_the_same_place() {
        let lockfile = lockfile(
            &[(".", &["app@1.0.0", "core@1.0.0_base@1.0.0"])],
            &[
                ("app@1.0.0", &["plugin@1.0.0", "base@1.1.0"], &[]),
                ("plugin@1.0.0", &[], &["view@1.0.0_base@1.1.0"]),
                ("view@1.0.0_base@1.1.0", &[], &["base@1.1.0"]),
                ("core@1.0.0_base@1.0.0", &[], &["base@1.0.0"]),
                ("base@1.0.0", &[], &[]),
                ("base@1.1.0", &[], &[]),
            ],
        );

        assert_eq!(
            brought(&lockfile, "plugin@1.0.0", "view"),
            ["view@1.0.0_base@1.1.0"]
        );
        assert!(brought(&lockfile, "view@1.0.0_base@1.1.0", "base").is_empty());
        assert_eq!(
            brought(&lockfile, "core@1.0.0_base@1.0.0", "base"),
            ["base@1.0.0"]
        );
    }

    /// `craft remove` takes the importer's dependency out before resolving again.
    #[test]
    fn test_a_link_to_a_member_is_never_brought_along() {
        let mut lockfile = lockfile(&[(".", &["plugin@1.0.0"])], &[("plugin@1.0.0", &[], &[])]);
        lockfile
            .packages
            .get_mut("plugin@1.0.0")
            .unwrap()
            .peer_dependencies =
            BTreeMap::from([("core".to_string(), "workspace:packages/core".to_string())]);

        assert!(brought(&lockfile, "plugin@1.0.0", "core").is_empty());
    }

    #[test]
    fn test_keeps_every_key_with_the_highest_version_first_after_lost_ones() {
        let importers: &[(&str, &[&str])] = &[
            ("x", &["plugin@1.0.0_core@1.9.0"]),
            ("y", &["plugin@1.0.0_core@1.10.0"]),
        ];
        let mut lockfile = lockfile(
            importers,
            &[
                ("plugin@1.0.0_core@1.9.0", &[], &["core@1.9.0"]),
                ("plugin@1.0.0_core@1.10.0", &[], &["core@1.10.0"]),
                ("core@1.9.0", &[], &[]),
                ("core@1.10.0", &[], &[]),
            ],
        );
        let plugin = "plugin@1.0.0_core@1.9.0";
        assert_eq!(
            brought(&lockfile, plugin, "core"),
            ["core@1.10.0", "core@1.9.0"]
        );

        assert!(has_conflicting_peers(&lockfile));

        // The same version from elsewhere is another package.
        let core = |key: &str| lockfile.packages[key].clone();
        let (older, newer) = (core("core@1.9.0"), core("core@1.10.0"));
        for (resolution, is_conflicting) in [(&older, true), (&newer, false)] {
            let mut same_version = lockfile.clone();
            let package = LockedPackage {
                resolution: resolution.resolution.clone(),
                ..newer.clone()
            };
            same_version
                .packages
                .insert("core@1.9.0".to_string(), package);
            assert_eq!(has_conflicting_peers(&same_version), is_conflicting);
        }

        lockfile.packages.remove("core@1.9.0");
        assert_eq!(
            brought(&lockfile, plugin, "core"),
            ["core@1.9.0", "core@1.10.0"]
        );
        assert!(!has_conflicting_peers(&lockfile));
    }
}
