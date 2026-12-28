use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use contract::Context;
use lockfile::{LockedDependency, LockedSource, Lockfile, ROOT_IMPORTER};
use resolver::ResolutionGraph;

/// Prints how direct dependencies changed between two lockfiles: `+ react 19.2.0`,
/// `- lodash 4.17.21`, `~ ms 2.1.3 → 2.1.4`. In a workspace the root's changes come first, then
/// each member's under its directory. Last come the tarballs, deeper ones included, that have new
/// contents: `new contents: foo (https://example.com/foo.tgz)`.
pub(crate) fn report_changes(context: &Context, before: Option<&Lockfile>, after: &Lockfile) {
    context.reporter.finish();
    let importers = before
        .into_iter()
        .chain([after])
        .flat_map(|lockfile| lockfile.importers.keys());
    let members: BTreeSet<&str> = importers
        .map(String::as_str)
        .filter(|id| *id != ROOT_IMPORTER)
        .collect();

    for line in importer_changes(before, after, ROOT_IMPORTER) {
        context.reporter.line(line);
    }
    for member in members {
        let changes = importer_changes(before, after, member);
        if changes.is_empty() {
            continue;
        }
        context.reporter.line(member);
        for line in changes {
            context.reporter.line(line);
        }
    }
    for line in before.map_or_else(BTreeSet::new, |before| content_changes(before, after)) {
        context.reporter.line(line);
    }
}

fn importer_changes(before: Option<&Lockfile>, after: &Lockfile, importer: &str) -> Vec<String> {
    let before = before
        .map(|lockfile| direct_dependencies(lockfile, importer))
        .unwrap_or_default();
    let after = direct_dependencies(after, importer);
    let names: BTreeSet<&String> = before.keys().chain(after.keys()).collect();

    names
        .into_iter()
        .filter_map(|name| match (before.get(name), after.get(name)) {
            (None, Some(added)) => Some(format!("+ {name} {}", added.describe())),
            (Some(removed), None) => Some(format!("- {name} {}", removed.version)),
            (Some(old), Some(new)) if old.version != new.version => {
                Some(format!("~ {name} {} → {}", old.version, new.version))
            }
            _ => None,
        })
        .collect()
}

/// Each package is compared with its own old hash, as craft.lock can have conflicting ones for an
/// address; one that is new there with all of them. A tarball that had no hash isn't known to have
/// changed.
fn content_changes(before: &Lockfile, after: &Lockfile) -> BTreeSet<String> {
    let old_tarballs: Vec<_> = hashed_tarballs(before).collect();
    let mut changed: BTreeMap<&str, &str> = BTreeMap::new();
    for tarball in hashed_tarballs(after) {
        let same_address = || {
            let old = old_tarballs.iter();
            old.filter(|old| old.address == tarball.address)
        };
        let own = same_address().find(|old| old.key == tarball.key);
        let is_changed = match own {
            Some(own) => own.hash != tarball.hash,
            None => same_address().any(|old| old.hash != tarball.hash),
        };
        if is_changed {
            changed.insert(tarball.address, tarball.name);
        }
    }
    changed
        .into_iter()
        .map(|(address, name)| format!("new contents: {name} ({address})"))
        .collect()
}

struct HashedTarball<'l> {
    key: &'l str,
    name: &'l str,
    address: &'l str,
    hash: &'l str,
}

fn hashed_tarballs(lockfile: &Lockfile) -> impl Iterator<Item = HashedTarball<'_>> {
    lockfile
        .packages
        .iter()
        .filter_map(|(key, package)| match &package.resolution {
            LockedSource::Tarball {
                url: address,
                integrity,
            }
            | LockedSource::LocalTarball {
                path: address,
                integrity,
            } => Some(HashedTarball {
                key,
                name: &package.name,
                address,
                hash: integrity.as_deref()?,
            }),
            _ => None,
        })
}

/// Prints how many packages the install laid out and how long it took.
pub(crate) fn report_installed(context: &Context, graph: &ResolutionGraph, started: Instant) {
    let installed = graph
        .nodes
        .values()
        .filter(|node| node.artifact.platform.supports(&context.platform))
        .count();
    context.reporter.finish();
    context.reporter.line(format!(
        "{} installed in {:.1}s",
        packages(installed),
        started.elapsed().as_secs_f64()
    ));
}

/// `1 package`, `2 packages`.
pub(crate) fn packages(count: usize) -> String {
    if count == 1 {
        "1 package".to_string()
    } else {
        format!("{count} packages")
    }
}

struct DirectDependency {
    /// Or where it is linked from: `(workspace: packages/ui)`.
    version: String,
    label: Option<&'static str>,
}

impl DirectDependency {
    fn describe(&self) -> String {
        match self.label {
            Some(label) => format!("{} ({label})", self.version),
            None => self.version.clone(),
        }
    }
}

fn direct_dependencies(lockfile: &Lockfile, importer: &str) -> BTreeMap<String, DirectDependency> {
    let Some(importer) = lockfile.importer(importer) else {
        return BTreeMap::new();
    };
    let sections = [
        (&importer.dependencies, None),
        (&importer.dev_dependencies, Some("dev")),
        (&importer.optional_dependencies, Some("optional")),
    ];
    sections
        .into_iter()
        .flat_map(|(section, label)| section.iter().map(move |entry| (entry, label)))
        .map(|((name, locked), label)| {
            let version = displayed_version(lockfile, locked);
            (name.clone(), DirectDependency { version, label })
        })
        .collect()
}

fn displayed_version(lockfile: &Lockfile, locked: &LockedDependency) -> String {
    if let Some(dir) = locked.local_dir() {
        return format!("(workspace: {dir})");
    }
    lockfile
        .packages
        .get(&locked.version)
        .map_or_else(|| locked.version.clone(), |package| package.version.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lockfile::LockedPackage;

    /// Tarballs as `(key, url, hash)`, the key starting with the package's name.
    fn lockfile(tarballs: &[(&str, &str, Option<&str>)]) -> Lockfile {
        let mut lockfile = Lockfile::default();
        for (key, url, integrity) in tarballs {
            let source = LockedSource::Tarball {
                url: url.to_string(),
                integrity: integrity.map(str::to_string),
            };
            let name = key.split('@').next().unwrap();
            let package = LockedPackage::new(name, "1.0.0", source);
            lockfile.packages.insert(key.to_string(), package);
        }
        lockfile
    }

    #[test]
    fn test_reports_each_tarball_with_another_hash_once() {
        let before = lockfile(&[
            ("same@1", "u/same", Some("sha512-a")),
            ("ms@1", "u/ms", Some("sha512-a")),
            ("ms@1_peer@1", "u/ms", Some("sha512-a")),
            ("foo@1", "u/foo", Some("sha512-a")),
            ("unhashed@1", "u/unhashed", None),
            ("gone@1", "u/gone", Some("sha512-a")),
        ]);
        let after = lockfile(&[
            ("same@1_peer@1", "u/same", Some("sha512-a")),
            ("ms@1", "u/ms", Some("sha512-b")),
            ("ms@1_peer@2", "u/ms", Some("sha512-b")),
            ("foo@1", "u/foo", Some("sha512-b")),
            ("unhashed@1", "u/unhashed", Some("sha512-b")),
            ("new@1", "u/new", Some("sha512-a")),
        ]);

        let lines: Vec<String> = content_changes(&before, &after).into_iter().collect();

        assert_eq!(
            lines,
            ["new contents: foo (u/foo)", "new contents: ms (u/ms)"]
        );
    }

    #[test]
    fn test_of_conflicting_hashes_only_a_replaced_one_is_reported() {
        let ms = ("ms@1", "u/ms", Some("sha512-a"));
        let other = ("aaa@1", "u/ms", Some("sha512-b"));
        let before = lockfile(&[ms, other]);
        let changes = |after: &[_]| content_changes(&before, &lockfile(after)).len();

        assert_eq!(changes(&[ms, other]), 0);
        assert_eq!(changes(&[ms]), 0);
        assert_eq!(changes(&[("ms@1", "u/ms", Some("sha512-b"))]), 1);
        assert_eq!(changes(&[("ms@1_peer@1", "u/ms", Some("sha512-b"))]), 1);
    }
}
