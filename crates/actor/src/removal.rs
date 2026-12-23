//! Whether `node_modules` is still a complete install after packages were taken out of it.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use lockfile::{
    Importer, LOCAL_LINK_PREFIX, LockedDependency, LockedPackage, Lockfile, ROOT_IMPORTER,
};
use package::PackageJson;
use pipeline::package_bins;

/// What was taken out of `node_modules`.
#[derive(Debug, Default)]
pub(crate) struct Removal {
    pub packages: Vec<String>,
    pub bins: Vec<String>,
    /// Names that nothing is hoisted under any more.
    pub unhoisted: Vec<String>,
    /// Whether a symlinked `@scope` folder, which held other packages too, was replaced.
    pub replaced_scope: bool,
    /// Whether some package had no `node_modules` of its own, as [`shares_folders`] tells.
    pub shares_folders: bool,
}

impl Removal {
    /// Whether an install would lay `node_modules` out differently than the removal left it.
    /// `before` and `after` are the lockfiles around it, and `node_modules` is the `target`'s.
    pub async fn leaves_gaps(
        &self,
        before: &Lockfile,
        after: &Lockfile,
        target: &str,
        node_modules: &Path,
    ) -> bool {
        self.shares_folders
            || self.replaced_scope
            || self.deleted_unlisted(before, target)
            || self.changes_hoisting(before, after, target)
            || loses_a_peer(before, after, target)
            || self.hid_a_bin(after, target, node_modules).await
    }

    /// On a case-insensitive disk, `MS` also deletes `ms`.
    fn deleted_unlisted(&self, before: &Lockfile, target: &str) -> bool {
        let listed = direct_names(before, target);
        self.packages.iter().any(|name| !listed.contains(&name))
    }

    /// Whether a remaining package asks for a name that is hoisted no more, or that the root's own
    /// dependency decided so far.
    fn changes_hoisting(&self, before: &Lockfile, after: &Lockfile, target: &str) -> bool {
        let decided_by_root = if target == ROOT_IMPORTER {
            removed_names(before, after, target)
        } else {
            Vec::new()
        };
        self.unhoisted.iter().chain(decided_by_root).any(|name| {
            after
                .packages
                .values()
                .any(|package| asks_for(package, name))
        })
    }

    /// Whether another dependency of the target declares a bin that was removed.
    async fn hid_a_bin(&self, after: &Lockfile, target: &str, node_modules: &Path) -> bool {
        if self.bins.is_empty() {
            return false;
        }
        for name in direct_names(after, target) {
            let package_dir = node_modules.join(name);
            let Ok(manifest) = PackageJson::from_file(&package_dir.join("package.json")).await
            else {
                continue;
            };
            let package_name = manifest.name.as_deref().unwrap_or(name);
            let bins = package_bins(package_name, &manifest, &package_dir);
            if self.bins.iter().any(|bin| bins.contains_key(bin)) {
                return true;
            }
        }
        false
    }
}

/// Whether a member's `node_modules` is a symlink, or the root's leads to a member's. An install
/// gives each of them its own.
pub(crate) fn shares_folders(root_node_modules: &Path, importers: &[PathBuf]) -> bool {
    let has_linked_member = members(root_node_modules, importers).any(|member| member.is_symlink());
    has_linked_member || leads_to_a_member(root_node_modules, importers)
}

/// Whether `node_modules` is a symlink to a folder craft must not remove packages from: anything for
/// a member, another member's for the root, whose own may be kept elsewhere.
pub(crate) fn is_foreign(
    node_modules: &Path,
    root_node_modules: &Path,
    importers: &[PathBuf],
) -> bool {
    let is_root = node_modules == root_node_modules;
    node_modules.is_symlink() && (!is_root || leads_to_a_member(root_node_modules, importers))
}

fn leads_to_a_member(root_node_modules: &Path, importers: &[PathBuf]) -> bool {
    let Ok(real_root) = std::fs::canonicalize(root_node_modules) else {
        return false;
    };
    root_node_modules.is_symlink()
        && members(root_node_modules, importers)
            .any(|member| std::fs::canonicalize(member).is_ok_and(|real| real == real_root))
}

fn members<'a>(
    root_node_modules: &'a Path,
    importers: &'a [PathBuf],
) -> impl Iterator<Item = &'a PathBuf> {
    importers
        .iter()
        .filter(move |node_modules| *node_modules != root_node_modules)
}

/// Whether a package that the target still leads to was locked with a removed dependency as its
/// peer. The lockfile keeps that version for it, but resolving again may pick another.
fn loses_a_peer(before: &Lockfile, after: &Lockfile, target: &str) -> bool {
    let removed = removed_names(before, after, target);
    after
        .reachable_from(target)
        .iter()
        .filter_map(|key| after.packages.get(key))
        .any(|package| {
            removed
                .iter()
                .any(|name| package.peer_dependencies.contains_key(*name))
        })
}

pub(crate) fn removed_names<'a>(
    before: &'a Lockfile,
    after: &Lockfile,
    target: &str,
) -> Vec<&'a String> {
    let kept = direct_names(after, target);
    let mut names = direct_names(before, target);
    names.retain(|name| !kept.contains(name));
    names
}

fn direct_names<'a>(lockfile: &'a Lockfile, target: &str) -> Vec<&'a String> {
    let entries = direct_entries(lockfile, target).into_iter();
    entries.map(|(name, _)| name).collect()
}

/// The target's own dependencies from every section.
pub(crate) fn direct_entries<'a>(
    lockfile: &'a Lockfile,
    target: &str,
) -> Vec<(&'a String, &'a LockedDependency)> {
    let entries = |importer: &'a Importer| {
        importer
            .dependencies
            .iter()
            .chain(&importer.dev_dependencies)
            .chain(&importer.optional_dependencies)
    };
    lockfile
        .importer(target)
        .into_iter()
        .flat_map(entries)
        .collect()
}

/// The names an install hoists: the root's own dependencies and those of every package. Workspace
/// packages are never hoisted.
pub(crate) fn hoisted_names(lockfile: &Lockfile) -> HashSet<String> {
    let direct = direct_entries(lockfile, ROOT_IMPORTER)
        .into_iter()
        .map(|(name, entry)| (name, &entry.version));
    let of_packages = lockfile.packages.values().flat_map(|package| {
        package
            .dependencies
            .iter()
            .chain(&package.peer_dependencies)
            .chain(&package.optional_dependencies)
    });
    direct
        .chain(of_packages)
        .filter(|(_, version)| !version.starts_with(LOCAL_LINK_PREFIX))
        .map(|(name, _)| name.clone())
        .collect()
}

fn asks_for(package: &LockedPackage, name: &str) -> bool {
    package.dependencies.contains_key(name)
        || package.peer_dependencies.contains_key(name)
        || package.optional_dependencies.contains_key(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const MEMBER: &str = "packages/a";

    /// Both the root and the member depend on `react`, `ms`, `other` and `plain`. `other` needs
    /// `uik`, whose peer is `react`, and `needy` in `packages/b` needs `ms`.
    fn lockfile() -> Lockfile {
        let direct = |names: &[&str]| {
            let entries = names.iter().map(|name| {
                let locked = json!({ "specifier": "*", "version": format!("{name}@1.0.0") });
                (name.to_string(), locked)
            });
            json!({ "dependencies": entries.collect::<serde_json::Map<_, _>>() })
        };
        let package = |name: &str, dependencies: serde_json::Value, peers: serde_json::Value| {
            json!({
                "name": name,
                "version": "1.0.0",
                "resolution": { "type": "registry", "tarball": "" },
                "dependencies": dependencies,
                "peerDependencies": peers,
            })
        };
        let shared = direct(&["react", "ms", "other", "plain"]);
        let content = json!({
            "lockfileVersion": 2,
            "importers": { ".": shared, MEMBER: shared, "packages/b": direct(&["needy"]) },
            "packages": {
                "react@1.0.0": package("react", json!({}), json!({})),
                "ms@1.0.0": package("ms", json!({}), json!({})),
                "plain@1.0.0": package("plain", json!({}), json!({})),
                "needy@1.0.0": package("needy", json!({ "ms": "ms@1.0.0" }), json!({})),
                "other@1.0.0": package("other", json!({ "uik": "uik@1.0.0" }), json!({})),
                "uik@1.0.0": package("uik", json!({}), json!({ "react": "react@1.0.0" })),
            },
        });
        Lockfile::parse(&content.to_string()).unwrap()
    }

    /// Whether removing `names` from `target` leaves gaps, given what else `removal` says.
    async fn leaves_gaps(removal: Removal, target: &str, names: &[&str]) -> bool {
        let before = lockfile();
        let mut after = before.clone();
        for name in names {
            after.remove_dependency(target, name);
        }
        let node_modules = Path::new("/nonexistent/node_modules");
        removal
            .leaves_gaps(&before, &after, target, node_modules)
            .await
    }

    fn removing(name: &str) -> Removal {
        Removal {
            packages: vec![name.to_string()],
            ..Removal::default()
        }
    }

    #[tokio::test]
    async fn test_removing_what_nothing_else_needs_leaves_no_gaps() {
        for target in [ROOT_IMPORTER, MEMBER] {
            assert!(!leaves_gaps(removing("plain"), target, &["plain"]).await);
            assert!(!leaves_gaps(Removal::default(), target, &["missing"]).await);
        }
    }

    #[tokio::test]
    async fn test_a_removed_peer_is_a_gap_while_a_package_below_needs_it() {
        for target in [ROOT_IMPORTER, MEMBER] {
            assert!(leaves_gaps(removing("react"), target, &["react"]).await);
        }
        assert!(!leaves_gaps(removing("react"), MEMBER, &["other", "react"]).await);
    }

    #[tokio::test]
    async fn test_only_the_roots_dependencies_decide_what_is_hoisted() {
        assert!(leaves_gaps(removing("ms"), ROOT_IMPORTER, &["ms"]).await);
        assert!(!leaves_gaps(removing("ms"), MEMBER, &["ms"]).await);
    }

    #[tokio::test]
    async fn test_a_name_hoisted_no_more_is_a_gap_while_a_package_needs_it() {
        for (name, is_gap) in [("ms", true), ("plain", false)] {
            let removal = Removal {
                unhoisted: vec![name.to_string()],
                ..removing("plain")
            };
            assert_eq!(leaves_gaps(removal, MEMBER, &["plain"]).await, is_gap);
        }
    }

    #[tokio::test]
    async fn test_deleting_what_was_not_listed_is_a_gap() {
        assert!(leaves_gaps(removing("PLAIN"), MEMBER, &["PLAIN"]).await);
    }

    #[tokio::test]
    async fn test_replaced_folders_are_gaps() {
        let scope = Removal {
            replaced_scope: true,
            ..Removal::default()
        };
        let folder = Removal {
            shares_folders: true,
            ..Removal::default()
        };
        assert!(leaves_gaps(scope, MEMBER, &["plain"]).await);
        assert!(leaves_gaps(folder, MEMBER, &["plain"]).await);
    }

    #[tokio::test]
    async fn test_a_removed_bin_is_a_gap_while_another_package_declares_it() {
        let dir = tempfile::tempdir().unwrap();
        let package_dir = dir.path().join("other");
        std::fs::create_dir(&package_dir).unwrap();
        std::fs::write(
            package_dir.join("package.json"),
            r#"{ "name": "other", "bin": { "tool": "cli.js" } }"#,
        )
        .unwrap();
        let lockfile = lockfile();

        for (bin, is_gap) in [("tool", true), ("plain", false)] {
            let removal = Removal {
                bins: vec![bin.to_string()],
                ..Removal::default()
            };
            assert_eq!(
                removal.hid_a_bin(&lockfile, MEMBER, dir.path()).await,
                is_gap
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_folders_that_are_not_the_packages_own() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let [root, a, b] = ["root", "a", "b"].map(|name| dir.path().join(name));
        let elsewhere = dir.path().join("elsewhere");
        let importers = [root.clone(), a.clone(), b.clone()];
        for folder in [&a, &elsewhere] {
            std::fs::create_dir(folder).unwrap();
        }

        symlink(&elsewhere, &root).unwrap();
        assert!(!shares_folders(&root, &importers));
        assert!(!is_foreign(&root, &root, &importers));

        symlink(&elsewhere, &b).unwrap();
        assert!(shares_folders(&root, &importers));
        assert!(is_foreign(&b, &root, &importers));
        assert!(!is_foreign(&a, &root, &importers));

        std::fs::remove_file(&b).unwrap();
        std::fs::remove_file(&root).unwrap();
        symlink(&a, &root).unwrap();
        assert!(shares_folders(&root, &importers));
        assert!(is_foreign(&root, &root, &importers));
        assert!(!is_foreign(&a, &root, &importers));
    }
}
