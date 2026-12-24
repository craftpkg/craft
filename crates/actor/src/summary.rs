use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use contract::Context;
use lockfile::{LockedDependency, Lockfile, ROOT_IMPORTER};
use resolver::ResolutionGraph;

/// Prints how direct dependencies changed between two lockfiles: `+ react 19.2.0`,
/// `- lodash 4.17.21`, `~ ms 2.1.3 → 2.1.4`. In a workspace the root's changes come first, then
/// each member's under its directory.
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
