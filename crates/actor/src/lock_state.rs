use std::collections::{BTreeMap, BTreeSet};

use contract::{Context, LockfileError, Result, WorkspaceError};
use lockfile::{Importer, LockedDependency, LockedSource, Lockfile, ROOT_IMPORTER};
use node_semver::Version;
use package::{
    DependencySection, DependencySpec, InstallPackage, LockUse, ProjectManifest, Workspace,
    WorkspacePackage,
};
use pipeline::{
    INSTALLED_STATE, ScriptPolicy, Specifiers, VIRTUAL_STORE_DIR, declared_bins,
    lockfile_from_graph,
};
use resolver::{ResolutionGraph, local_tarballs_match};

use crate::active_workspace::installed_dependencies;
use crate::install_actor::manifest_packages;

/// Raise it when an unchanged lockfile has to be laid out differently.
const LAYOUT: &str = "layout: 2\n";

/// What craft.lock records for the package `id`. A member it doesn't know was added after the last
/// install.
pub(crate) fn locked_importer<'a>(
    lockfile: &'a Lockfile,
    id: &str,
) -> Result<Option<&'a Importer>> {
    let importer = lockfile.importer(id);
    let is_new_member = importer.is_none() && id != ROOT_IMPORTER;
    if is_new_member {
        let dependency = id.to_string();
        return Err(LockfileError::NotLocked { dependency }.into());
    }
    Ok(importer)
}

/// Besides the lockfile, what decides whether `node_modules` is current: which install scripts
/// may run, which dev dependencies were left out, and which bins linked members have.
pub(crate) struct InstallMode<'a> {
    pub workspace: &'a Workspace,
    pub policy: &'a ScriptPolicy,
    pub production: bool,
    /// Whether peers that no longer fit were resolved again although craft.lock stays as it is. A
    /// frozen install uses the recorded ones, so it can't take this one for its own.
    pub refits_peers: bool,
    /// What a production install keeps although it is a dev dependency, as `<member>: <name>`.
    /// Not visible in craft.lock, which doesn't record a member's peers.
    pub kept_dev: Vec<String>,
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

/// [`save_lockfile`] together with the changed package.json of the project, as [`save_both`] does.
pub(crate) async fn save_manifest_and_lockfile(
    context: &Context,
    manifest: &ProjectManifest,
    graph: &ResolutionGraph,
    specifiers: &Specifiers,
    mode: &InstallMode<'_>,
) -> Result<Lockfile> {
    let lockfile = lockfile_from_graph(graph, specifiers, &context.root);
    save_both(context, manifest, &lockfile).await?;
    mark_installed(context, &lockfile, mode).await?;
    Ok(lockfile)
}

/// Writes the project's package.json and craft.lock. When craft.lock can't be written, package.json
/// gets its old content back; if that fails too, the error says so.
pub(crate) async fn save_both(
    context: &Context,
    manifest: &ProjectManifest,
    lockfile: &Lockfile,
) -> Result<()> {
    let manifest_path = context.project_package_json();
    let original = tokio::fs::read(&manifest_path).await?;
    manifest.save().await?;
    if let Err(error) = lockfile.save(&context.root).await {
        return Err(
            match fsutil::write_if_changed(&manifest_path, &original).await {
                Ok(_) => error,
                Err(restore_error) => error.context(format!(
                    "package.json has changed but craft.lock has not: {restore_error}"
                )),
            },
        );
    }
    Ok(())
}

pub(crate) async fn mark_installed(
    context: &Context,
    lockfile: &Lockfile,
    mode: &InstallMode<'_>,
) -> Result<()> {
    let marker = installed_state_path(context);
    let state = installed_state(lockfile, mode, mode.refits_peers)?;
    fsutil::write_if_changed(&marker, state.as_bytes()).await?;
    Ok(())
}

/// The lockfile plus the install mode: changing any of them means the next install has work.
fn installed_state(
    lockfile: &Lockfile,
    mode: &InstallMode<'_>,
    refits_peers: bool,
) -> Result<String> {
    let omitted = if mode.production { "omit: dev\n" } else { "" };
    let peers = if refits_peers { "peers: refit\n" } else { "" };
    let kept: String = mode
        .kept_dev
        .iter()
        .map(|dependency| format!("keep: {dependency}\n"))
        .collect();
    let bins = linked_member_bins(lockfile, mode.workspace);
    Ok(format!(
        "{}{}\n{LAYOUT}{omitted}{peers}{kept}{bins}",
        lockfile.render()?,
        mode.policy.describe()
    ))
}

/// The bins of every package another one links to, whose changes craft.lock doesn't show.
fn linked_member_bins(lockfile: &Lockfile, workspace: &Workspace) -> String {
    let linked: BTreeSet<&str> = lockfile
        .importers
        .values()
        .flat_map(all_sections)
        .flat_map(BTreeMap::values)
        .filter_map(LockedDependency::local_dir)
        .collect();
    linked
        .into_iter()
        .filter_map(|dir| {
            let bins = declared_bins(&workspace.packages.get(dir)?.manifest)?;
            Some(format!("bins: {dir} {bins}\n"))
        })
        .collect()
}

/// `package` as one of `importer`'s own dependencies, answered by the lockfile as [`lock_use`]
/// decides.
pub(crate) fn with_lock_use(
    lockfile: Option<&Lockfile>,
    importer: &str,
    package: InstallPackage,
) -> InstallPackage {
    InstallPackage {
        lock_use: lock_use(lockfile, importer, &package),
        ..package
    }
}

/// How the lockfile answers one of `importer`'s own dependencies: with the version its entry
/// locked while package.json still lists it with that specifier, in any section, else with the
/// highest version another importer locked for the same name and specifier. Otherwise it is
/// resolved afresh, though its own dependencies may still come from the lockfile. A tarball URL
/// must match the hash another package locked it with, so the lockfile answers for it too.
fn lock_use(lockfile: Option<&Lockfile>, importer: &str, package: &InstallPackage) -> LockUse {
    let Some(lockfile) = lockfile else {
        return LockUse::Fresh;
    };
    let in_any_section = || {
        let importer = lockfile.importer(importer)?;
        entries_in_any_section(importer, package).next()
    };
    let key = locked_entry(lockfile, importer, package)
        .or_else(in_any_section)
        .and_then(|entry| pinned_key(lockfile, entry))
        .or_else(|| highest_key_elsewhere(lockfile, importer, package));
    match key {
        Some(key) => LockUse::Pinned(key.to_string()),
        None if is_tarball_url(package) => LockUse::Preferred,
        None => LockUse::Fresh,
    }
}

/// True when `node_modules` is what `lockfile` describes, so there is nothing to do as long as
/// [`lock_differences`] finds none. `file:` directories always reinstall, since their source may
/// have changed; `file:` tarballs do when they have. An install that `keeps_lockfile` can't add the
/// hash of a tarball that craft.lock has none for.
pub(crate) async fn is_up_to_date(
    context: &Context,
    lockfile: &Lockfile,
    mode: &InstallMode<'_>,
    keeps_lockfile: bool,
) -> bool {
    let has_directories = lockfile
        .packages
        .values()
        .any(|package| matches!(package.resolution, LockedSource::Directory { .. }));
    let has_hashes_to_add = !keeps_lockfile && lacks_tarball_hash(lockfile);
    let always_has_work = has_directories || has_hashes_to_add;
    !always_has_work
        && is_marked_installed(context, lockfile, mode).await
        && local_tarballs_match(lockfile, &context.root).await
}

fn lacks_tarball_hash(lockfile: &Lockfile) -> bool {
    lockfile.packages.values().any(|package| {
        matches!(
            package.resolution,
            LockedSource::Tarball {
                integrity: None,
                ..
            } | LockedSource::LocalTarball {
                integrity: None,
                ..
            }
        )
    })
}

/// True when `node_modules` was last laid out from `lockfile`, and no package has lost its own
/// `node_modules` since.
pub(crate) async fn is_marked_installed(
    context: &Context,
    lockfile: &Lockfile,
    mode: &InstallMode<'_>,
) -> bool {
    if !has_every_node_modules(mode.workspace, mode.production) {
        return false;
    }

    let marker = installed_state_path(context);
    let Ok(installed) = tokio::fs::read_to_string(&marker).await else {
        return false;
    };
    let is_state = |refits_peers: bool| {
        installed_state(lockfile, mode, refits_peers).is_ok_and(|state| state == installed)
    };
    is_state(false) || (mode.refits_peers && is_state(true))
}

fn has_every_node_modules(workspace: &Workspace, production: bool) -> bool {
    workspace.packages.values().all(|package| {
        let needs_node_modules = !installed_dependencies(package, production).is_empty();
        let is_missing =
            needs_node_modules && !workspace.dir_of(package).join("node_modules").is_dir();
        !is_missing
    })
}

/// How the workspace and craft.lock disagree, one phrase per dependency or package, sorted by
/// directory. Those about a member's dependencies start with its directory.
pub(crate) fn lock_differences(lockfile: &Lockfile, workspace: &Workspace) -> Result<Vec<String>> {
    let ids: BTreeSet<&String> = workspace
        .packages
        .keys()
        .chain(lockfile.importers.keys())
        .collect();
    let mut differences = Vec::new();
    for id in ids {
        let is_root = id == ROOT_IMPORTER;
        let Some(package) = workspace.packages.get(id) else {
            differences.push(format!("{id} is not in the workspace"));
            continue;
        };
        let is_new_member = !is_root && lockfile.importer(id).is_none();
        if is_new_member {
            differences.push(format!("{id} is not in craft.lock"));
            continue;
        }
        let prefix = if is_root {
            String::new()
        } else {
            format!("{id}: ")
        };
        let own_differences = importer_differences(lockfile, workspace, package)?;
        differences.extend(
            own_differences
                .into_iter()
                .map(|difference| format!("{prefix}{difference}")),
        );
    }
    Ok(differences)
}

fn importer_differences(
    lockfile: &Lockfile,
    workspace: &Workspace,
    package: &WorkspacePackage,
) -> Result<Vec<String>> {
    let importer = &package.dir;
    let dependencies = manifest_packages(&package.manifest);
    let mut differences = Vec::new();
    for dependency in &dependencies {
        let difference = match locked_entry(lockfile, importer, dependency) {
            Some(locked) => link_difference(workspace, package, dependency, locked)?
                .or_else(|| missing_package(lockfile, &dependency.name, locked)),
            None => Some(specifier_difference(lockfile, importer, dependency)),
        };
        differences.extend(difference);
    }

    for section in DependencySection::INSTALLED {
        let Some(locked) = locked_section(lockfile, importer, section) else {
            continue;
        };
        let unlisted = locked.keys().filter(|name| {
            !dependencies
                .iter()
                .any(|dependency| is_declared_in(dependency, name, section))
        });
        differences.extend(unlisted.map(|name| format!("{name} (not in package.json)")));
    }
    differences.sort();
    Ok(differences)
}

fn specifier_difference(
    lockfile: &Lockfile,
    importer: &str,
    dependency: &InstallPackage,
) -> String {
    let name = &dependency.name;
    let locked = locked_section(lockfile, importer, dependency.section())
        .and_then(|section| section.get(name));
    match locked {
        Some(locked) => format!(
            "{name} ({} in package.json, {} in craft.lock)",
            dependency.version.as_deref().unwrap_or_default(),
            locked.specifier
        ),
        None => format!("{name} (not in craft.lock)"),
    }
}

/// Changing a member's version or name can change whether an unchanged specifier links to it.
fn link_difference(
    workspace: &Workspace,
    package: &WorkspacePackage,
    dependency: &InstallPackage,
    locked: &LockedDependency,
) -> Result<Option<String>> {
    let (name, specifier) = (&dependency.name, &locked.specifier);
    let target = match workspace.local_target(package, name, specifier) {
        Ok(target) => target.map(|target| target.dir.as_str()),
        Err(error) if error.is::<WorkspaceError>() => return Ok(Some(error.to_string())),
        Err(error) => return Err(error),
    };
    if target == locked.local_dir() {
        return Ok(None);
    }
    let source = |dir: Option<&str>| dir.unwrap_or("the registry's").to_string();
    Ok(Some(format!(
        "{name} ({specifier} now means {}, {} in craft.lock)",
        source(target),
        source(locked.local_dir())
    )))
}

/// Merging craft.lock by hand can leave an entry whose package is gone.
fn missing_package(lockfile: &Lockfile, name: &str, locked: &LockedDependency) -> Option<String> {
    let key = &locked.version;
    let is_missing = locked.local_dir().is_none() && !lockfile.packages.contains_key(key);
    is_missing.then(|| format!("{name} ({key} has no entry in craft.lock's packages)"))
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

/// The importer's entries with the name and specifier of `package`.
fn entries_in_any_section<'a>(
    importer: &'a Importer,
    package: &InstallPackage,
) -> impl Iterator<Item = &'a LockedDependency> {
    all_sections(importer)
        .into_iter()
        .filter_map(|section| section.get(&package.name))
        .filter(|entry| Some(&entry.specifier) == package.version.as_ref())
}

fn all_sections(importer: &Importer) -> [&BTreeMap<String, LockedDependency>; 3] {
    [
        &importer.dependencies,
        &importer.dev_dependencies,
        &importer.optional_dependencies,
    ]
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
        .flat_map(|(_, other)| entries_in_any_section(other, package))
        .filter_map(|entry| pinned_key(lockfile, entry))
        .max_by_key(|key| (Version::parse(&lockfile.packages[*key].version).ok(), *key))
}

fn is_tarball_url(package: &InstallPackage) -> bool {
    let spec = DependencySpec::parse(&package.name, package.version.as_deref());
    matches!(spec, Ok(DependencySpec::Tarball { .. }))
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
    use lockfile::LockedPackage;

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
    fn test_a_dependency_moved_between_sections_keeps_its_version() {
        let lockfile = lockfile(&[
            (".", "^19", "react@19.1.0"),
            ("packages/a", "^19", "react@19.2.0"),
        ]);
        let moved = InstallPackage {
            is_dev: true,
            ..react("^19")
        };
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("package.json"),
            r#"{ "devDependencies": { "react": "^19" } }"#,
        )
        .unwrap();
        let workspace = Workspace::discover(root.path()).unwrap();

        assert_eq!(
            lock_use(Some(&lockfile), ".", &moved),
            LockUse::Pinned("react@19.1.0".to_string())
        );
        assert_eq!(
            lock_differences(&lockfile, &workspace).unwrap(),
            [
                "react (not in craft.lock)",
                "react (not in package.json)",
                "packages/a is not in the workspace",
            ]
        );
    }

    #[test]
    fn test_a_new_tarball_url_is_still_compared() {
        let lockfile = lockfile(&[("a", "^19", "react@19.1.0")]);
        let url = "https://example.com/react.tgz";

        assert_eq!(
            lock_use(Some(&lockfile), "b", &react(url)),
            LockUse::Preferred
        );
        assert_eq!(lock_use(None, "b", &react(url)), LockUse::Fresh);
        assert_eq!(
            lock_use(Some(&lockfile), "b", &react("github:o/react")),
            LockUse::Fresh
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

    #[test]
    fn test_the_installed_state_has_the_bins_of_linked_members_only() {
        let state = |member: &str| {
            let root = tempfile::tempdir().unwrap();
            let ui = r#"{ "name": "react", "bin": "cli.js" }"#;
            for (dir, manifest) in [
                (".", r#"{ "workspaces": ["packages/*"], "bin": "root.js" }"#),
                ("packages/ui", ui),
            ] {
                std::fs::create_dir_all(root.path().join(dir)).unwrap();
                std::fs::write(root.path().join(dir).join("package.json"), manifest).unwrap();
            }
            let workspace = Workspace::discover(root.path()).unwrap();
            let policy = ScriptPolicy {
                ignore_scripts: false,
                trusted: Default::default(),
            };
            let mode = InstallMode {
                workspace: &workspace,
                policy: &policy,
                production: false,
                refits_peers: false,
                kept_dev: Vec::new(),
            };
            let lockfile = lockfile(&[(".", "*", member)]);
            let without_bins = format!(
                "{}{}\n{LAYOUT}",
                lockfile.render().unwrap(),
                policy.describe()
            );
            let state = installed_state(&lockfile, &mode, false).unwrap();
            state.strip_prefix(&without_bins).unwrap().to_string()
        };

        assert_eq!(
            state("workspace:packages/ui"),
            "bins: packages/ui [\"react\",\"cli.js\"]\n"
        );
        assert_eq!(state("react@19.1.0"), "");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_a_failed_restore_keeps_the_error_that_made_it_necessary() {
        let temp = tempfile::tempdir().unwrap();
        let (project, real_project) = (temp.path().join("app"), temp.path().join("real"));
        std::fs::create_dir(&real_project).unwrap();
        std::fs::write(real_project.join("package.json"), "{}").unwrap();
        std::os::unix::fs::symlink(&real_project, &project).unwrap();
        // Saving this manifest replaces the project's folder with a file, so nothing can be written
        // in it afterwards, whoever runs the test.
        let manifest = ProjectManifest::parse(&project, "{}").unwrap();
        let context = Context::new(project, temp.path().join(".craft"), false);

        let error = save_both(&context, &manifest, &lockfile(&[])).await;

        let message = format!("{:#}", error.unwrap_err());
        assert!(message.contains("package.json has changed"), "{message}");
        assert!(message.contains("failed to write"), "{message}");
        assert!(message.contains("craft.lock"), "{message}");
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
