use std::collections::BTreeMap;

use contract::{Context, Result};
use lockfile::{LockedDependency, LockedSource, Lockfile, ROOT_IMPORTER};
use node_semver::Version;
use package::{DependencySection, InstallPackage, LockUse, PackageJson};
use pipeline::{INSTALLED_STATE, ScriptPolicy, Specifiers, VIRTUAL_STORE_DIR, lockfile_from_graph};
use resolver::ResolutionGraph;

use crate::install_actor::manifest_packages;

/// Besides the lockfile, what decides whether `node_modules` is current: which install scripts
/// may run, and whether dev dependencies were left out.
pub(crate) struct InstallMode<'a> {
    pub policy: &'a ScriptPolicy,
    pub production: bool,
}

/// Records `graph` in craft.lock and marks `node_modules` as matching it.
pub(crate) async fn save_lockfile(
    context: &Context,
    graph: &ResolutionGraph,
    specifiers: &Specifiers,
    mode: &InstallMode<'_>,
) -> Result<Lockfile> {
    let lockfile = lockfile_from_graph(graph, specifiers, &context.root);
    lockfile.save(&context.root).await?;
    mark_installed(context, &lockfile, mode).await?;
    Ok(lockfile)
}

pub(crate) async fn mark_installed(
    context: &Context,
    lockfile: &Lockfile,
    mode: &InstallMode<'_>,
) -> Result<()> {
    let marker = installed_state_path(context);
    fsutil::write_if_changed(&marker, installed_state(lockfile, mode)?.as_bytes()).await?;
    Ok(())
}

/// The lockfile plus the install mode: changing any of them means the next install has work.
fn installed_state(lockfile: &Lockfile, mode: &InstallMode<'_>) -> Result<String> {
    let omitted = if mode.production { "omit: dev\n" } else { "" };
    Ok(format!(
        "{}{}\n{omitted}",
        lockfile.render()?,
        mode.policy.describe()
    ))
}

/// How the lockfile answers one of `importer`'s own dependencies: with the version its entry
/// locked while package.json still lists it with that specifier, else with the highest version
/// another importer locked for the same name and specifier. Otherwise it is resolved afresh,
/// though its own dependencies may still come from the lockfile.
pub(crate) fn lock_use(
    lockfile: Option<&Lockfile>,
    importer: &str,
    package: &InstallPackage,
) -> LockUse {
    let Some(lockfile) = lockfile else {
        return LockUse::Fresh;
    };
    locked_entry(lockfile, importer, package)
        .and_then(|entry| pinned_key(lockfile, entry))
        .or_else(|| highest_key_elsewhere(lockfile, importer, package))
        .map_or(LockUse::Fresh, |key| LockUse::Pinned(key.to_string()))
}

/// True when package.json, craft.lock and `node_modules` all agree, so there is nothing to do.
/// `file:` directories always reinstall, since their source may have changed.
pub(crate) async fn is_up_to_date(
    context: &Context,
    lockfile: Option<&Lockfile>,
    package_json: &PackageJson,
    mode: &InstallMode<'_>,
) -> bool {
    let Some(lockfile) = lockfile else {
        return false;
    };
    let matches_manifest = lock_differences(lockfile, package_json).is_empty();
    let has_directories = lockfile
        .packages
        .values()
        .any(|package| matches!(package.resolution, LockedSource::Directory { .. }));
    let may_skip_install = matches_manifest && !has_directories;
    if !may_skip_install {
        return false;
    }

    let marker = installed_state_path(context);
    let installed = tokio::fs::read_to_string(&marker).await.ok();
    let current = installed_state(lockfile, mode).ok();
    installed.is_some() && installed == current
}

/// How package.json and craft.lock's project entry disagree, one phrase per dependency.
pub(crate) fn lock_differences(lockfile: &Lockfile, package_json: &PackageJson) -> Vec<String> {
    let packages = manifest_packages(package_json);
    let mut differences: Vec<String> = packages
        .iter()
        .filter(|package| locked_entry(lockfile, ROOT_IMPORTER, package).is_none())
        .map(|package| {
            let specifier = package.version.as_deref().unwrap_or_default();
            let locked = locked_section(lockfile, ROOT_IMPORTER, package.section())
                .and_then(|section| section.get(&package.name));
            match locked {
                Some(locked) => format!(
                    "{} ({specifier} in package.json, {} in craft.lock)",
                    package.name, locked.specifier
                ),
                None => format!("{} (not in craft.lock)", package.name),
            }
        })
        .collect();

    for section in DependencySection::INSTALLED {
        let Some(locked) = locked_section(lockfile, ROOT_IMPORTER, section) else {
            continue;
        };
        let unlisted = locked.keys().filter(|name| {
            !packages
                .iter()
                .any(|package| is_declared_in(package, name, section))
        });
        differences.extend(unlisted.map(|name| format!("{name} (not in package.json)")));
    }
    differences.sort();
    differences
}

fn is_declared_in(package: &InstallPackage, name: &str, section: DependencySection) -> bool {
    package.section() == section && package.name == name
}

fn locked_section<'a>(
    lockfile: &'a Lockfile,
    importer: &str,
    section: DependencySection,
) -> Option<&'a BTreeMap<String, LockedDependency>> {
    let importer = lockfile.importer(importer)?;
    match section {
        DependencySection::Dependencies => Some(&importer.dependencies),
        DependencySection::DevDependencies => Some(&importer.dev_dependencies),
        DependencySection::OptionalDependencies => Some(&importer.optional_dependencies),
        DependencySection::PeerDependencies => None,
    }
}

fn locked_entry<'a>(
    lockfile: &'a Lockfile,
    importer: &str,
    package: &InstallPackage,
) -> Option<&'a LockedDependency> {
    locked_section(lockfile, importer, package.section())?
        .get(&package.name)
        .filter(|locked| Some(&locked.specifier) == package.version.as_ref())
}

/// The package key an entry pins to: none for a local link, or when the package itself is
/// missing from the lockfile.
fn pinned_key<'a>(lockfile: &Lockfile, entry: &'a LockedDependency) -> Option<&'a str> {
    let is_locked_package =
        entry.local_dir().is_none() && lockfile.packages.contains_key(&entry.version);
    is_locked_package.then_some(entry.version.as_str())
}

fn highest_key_elsewhere<'a>(
    lockfile: &'a Lockfile,
    importer: &str,
    package: &InstallPackage,
) -> Option<&'a str> {
    lockfile
        .importers
        .iter()
        .filter(|(id, _)| *id != importer)
        .flat_map(|(_, other)| {
            [
                &other.dependencies,
                &other.dev_dependencies,
                &other.optional_dependencies,
            ]
        })
        .filter_map(|section| section.get(&package.name))
        .filter(|entry| Some(&entry.specifier) == package.version.as_ref())
        .filter_map(|entry| pinned_key(lockfile, entry))
        .max_by_key(|key| (Version::parse(&lockfile.packages[*key].version).ok(), *key))
}

/// What `node_modules` was last laid out from, so an unchanged project can skip the install
/// entirely.
fn installed_state_path(context: &Context) -> std::path::PathBuf {
    context
        .root_node_modules()
        .join(VIRTUAL_STORE_DIR)
        .join(INSTALLED_STATE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lockfile::{Importer, LockedPackage};

    #[test]
    fn test_lock_use_reuses_another_importers_version() {
        let lockfile = lockfile(&[("a", "^19", "react@19.1.0")]);

        assert_eq!(
            lock_use(Some(&lockfile), "b", &react("^19")),
            LockUse::Pinned("react@19.1.0".to_string())
        );
        assert_eq!(
            lock_use(Some(&lockfile), "b", &react("^19.1")),
            LockUse::Fresh
        );
        assert_eq!(lock_use(None, "b", &react("^19")), LockUse::Fresh);
    }

    #[test]
    fn test_lock_use_prefers_the_importers_own_version() {
        let lockfile = lockfile(&[
            ("a", "^19", "react@19.10.0"),
            ("b", "^19", "react@19.1.0"),
            ("c", "^19", "react@19.9.0"),
        ]);

        assert_eq!(
            lock_use(Some(&lockfile), "b", &react("^19")),
            LockUse::Pinned("react@19.1.0".to_string())
        );
        assert_eq!(
            lock_use(Some(&lockfile), "d", &react("^19")),
            LockUse::Pinned("react@19.10.0".to_string())
        );
    }

    #[test]
    fn test_lock_use_skips_local_links_and_missing_packages() {
        let mut lockfile = lockfile(&[
            ("a", "^19", "workspace:packages/react"),
            ("b", "^19", "react@19.1.0"),
        ]);
        lockfile.packages.clear();

        for importer in ["a", "b", "c"] {
            assert_eq!(
                lock_use(Some(&lockfile), importer, &react("^19")),
                LockUse::Fresh
            );
        }
    }

    fn react(specifier: &str) -> InstallPackage {
        InstallPackage::new("react".to_string(), Some(specifier.to_string()), false)
    }

    /// Each `(importer, specifier, key)` locks `react` in one importer.
    fn lockfile(entries: &[(&str, &str, &str)]) -> Lockfile {
        let importers = entries.iter().map(|(importer, specifier, key)| {
            let locked = LockedDependency {
                specifier: specifier.to_string(),
                version: key.to_string(),
            };
            let importer_entry = Importer {
                dependencies: BTreeMap::from([("react".to_string(), locked)]),
                ..Importer::default()
            };
            (importer.to_string(), importer_entry)
        });
        let packages = entries.iter().filter_map(|(_, _, key)| {
            let version = key.strip_prefix("react@")?;
            let source = LockedSource::Registry {
                tarball: String::new(),
                integrity: None,
            };
            let package = LockedPackage::new("react", version, source);
            Some((key.to_string(), package))
        });
        Lockfile::new(importers.collect(), packages.collect())
    }
}
