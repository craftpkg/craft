use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;

use anyhow::Context as _;
use contract::{Context, LockfileError, Result};
use fsutil::Protection;
use lockfile::{LOCKFILE_NAME, Lockfile, ROOT_IMPORTER};
use package::{
    DependencySpec, InstallPackage, PackageJson, ProjectGraph, Workspace, WorkspacePackage,
};
use pipeline::{ImporterRequest, Specifiers, protect_importer};
use resolver::resolve_path;

use crate::install_actor::manifest_packages;
use crate::lock_state::with_lock_use;

/// The workspace a command works on; a project outside any workspace is a workspace of one.
pub(crate) struct ActiveWorkspace {
    pub workspace: Workspace,
    /// The importer id of the package the command was started in.
    pub target: String,
}

impl ActiveWorkspace {
    /// [`ActiveWorkspace::discover`], warning about problems that don't stop an install.
    pub fn load(context: &Context) -> Result<Self> {
        let active = Self::discover(context)?;
        for warning in &active.workspace.warnings {
            context.reporter.warn(warning);
        }
        let graph = ProjectGraph::new(&active.workspace);
        for members in graph.cycles() {
            context.reporter.warn(format!(
                "workspace packages depend on each other in a cycle: {}",
                cycle_path(&graph, &members).join(" → ")
            ));
        }
        Ok(active)
    }

    /// Discovers the workspace without a word. A craft.lock in a member's directory is an error,
    /// since only the root's is used.
    pub fn discover(context: &Context) -> Result<Self> {
        let workspace = Workspace::discover(&context.root)?;
        refuse_stray_lockfiles(&workspace)?;
        protect_sources(&workspace);
        let target = workspace
            .containing(&context.project)
            .map_or(ROOT_IMPORTER, |package| &package.dir)
            .to_string();
        Ok(Self { workspace, target })
    }

    /// For commands that ask a registry: names each member's `.npmrc`, which isn't read.
    pub fn warn_about_ignored_npmrc(&self, context: &Context) {
        for package in members(&self.workspace) {
            if self.workspace.dir_of(package).join(".npmrc").is_file() {
                context.reporter.warn(format!(
                    "ignoring {}/.npmrc: a workspace uses the .npmrc at its root",
                    package.dir
                ));
            }
        }
    }

    /// For commands that run install scripts: names each member that lists `trustedDependencies`,
    /// which only count in the root's package.json.
    pub fn warn_about_ignored_trust(&self, context: &Context) {
        for package in members(&self.workspace) {
            if !package.manifest.trusted_dependencies().is_empty() {
                context.reporter.warn(format!(
                    "ignoring trustedDependencies in {}/package.json: a workspace uses those in the package.json at its root",
                    package.dir
                ));
            }
        }
    }

    pub fn root_manifest(&self) -> Result<&PackageJson> {
        self.manifest(ROOT_IMPORTER)
    }

    pub fn target_manifest(&self) -> Result<&PackageJson> {
        self.manifest(&self.target)
    }

    pub fn target_package(&self) -> Result<&WorkspacePackage> {
        self.package(&self.target)
    }

    /// Whether the command acts on the root of a workspace that has other packages.
    pub fn targets_shared_root(&self) -> bool {
        self.target == ROOT_IMPORTER && self.has_members()
    }

    /// Whether there is any package but the root.
    pub fn has_members(&self) -> bool {
        members(&self.workspace).next().is_some()
    }

    /// The `node_modules` of every package, whether or not it exists.
    pub fn node_modules_dirs(&self) -> Vec<PathBuf> {
        self.workspace
            .packages
            .values()
            .map(|package| self.workspace.dir_of(package).join("node_modules"))
            .collect()
    }

    /// The spec to save for a dependency of the target that came from the registry: `range`, or an
    /// alias when `range` would link to a member from the next install on.
    pub fn registry_spec(&self, name: &str, range: String) -> Result<String> {
        let target = self.target_package()?;
        let would_link = self.workspace.local_target(target, name, &range)?.is_some();
        Ok(if would_link {
            format!("npm:{name}@{range}")
        } else {
            range
        })
    }

    /// What every package of the workspace asks for, as far as possible at its locked versions.
    pub fn requests(&self, lockfile: Option<&Lockfile>, production: bool) -> Vec<ImporterRequest> {
        self.workspace
            .packages
            .values()
            .map(|package| ImporterRequest {
                id: package.dir.clone(),
                dir: self.workspace.dir_of(package),
                manifest: package.manifest.clone(),
                packages: installed_dependencies(package, production)
                    .into_iter()
                    .map(|dependency| with_lock_use(lockfile, &package.dir, dependency))
                    .collect(),
            })
            .collect()
    }

    /// The dev dependencies a production install keeps, as `<member>: <name>`.
    pub fn kept_dev_dependencies(&self) -> Vec<String> {
        members(&self.workspace)
            .flat_map(|package| {
                let kept = installed_dependencies(package, true).into_iter();
                kept.filter(|dependency| dependency.is_dev)
                    .map(|dependency| format!("{}: {}", package.dir, dependency.name))
            })
            .collect()
    }

    /// Each package's dependency specs as its package.json lists them.
    pub fn specifiers(&self) -> Specifiers {
        self.workspace
            .packages
            .iter()
            .map(|(id, package)| (id.clone(), manifest_specifiers(&package.manifest)))
            .collect()
    }

    fn manifest(&self, id: &str) -> Result<&PackageJson> {
        Ok(&self.package(id)?.manifest)
    }

    fn package(&self, id: &str) -> Result<&WorkspacePackage> {
        self.workspace
            .packages
            .get(id)
            .with_context(|| format!("{id} is not a package in this workspace"))
    }
}

/// Makes deleting the folder of a workspace package, or one that a `file:` or `link:` dependency of
/// a package points at, an error.
fn protect_sources(workspace: &Workspace) {
    for (id, package) in &workspace.packages {
        let dir = workspace.dir_of(package);
        protect_importer(id, &dir);
        for dependency in manifest_packages(&package.manifest) {
            let spec = DependencySpec::parse(&dependency.name, dependency.version.as_deref());
            if let Ok(DependencySpec::File { path, .. } | DependencySpec::Link { path, .. }) = spec
            {
                fsutil::protect(&resolve_path(&dir, &path), Protection::Contents);
            }
        }
    }
}

/// The direct dependencies of `package` that an install includes. A production install leaves
/// `devDependencies` out, except a member's own peers: packages linking to the member load it
/// from its folder, so it has to find them there.
pub(crate) fn installed_dependencies(
    package: &WorkspacePackage,
    production: bool,
) -> Vec<InstallPackage> {
    let mut dependencies = manifest_packages(&package.manifest);
    if production {
        let is_member = package.dir != ROOT_IMPORTER;
        let peers = package.manifest.peer_dependencies();
        dependencies.retain(|dependency| {
            let is_own_peer = is_member && peers.iter().any(|peer| peer.name == dependency.name);
            let is_omitted = dependency.is_dev && !is_own_peer;
            !is_omitted
        });
    }
    dependencies
}

fn refuse_stray_lockfiles(workspace: &Workspace) -> Result<()> {
    let stray =
        members(workspace).find(|package| workspace.dir_of(package).join(LOCKFILE_NAME).is_file());
    match stray {
        Some(package) => Err(LockfileError::Stray {
            path: format!("{}/{LOCKFILE_NAME}", package.dir),
            root: workspace.root.display().to_string(),
        }
        .into()),
        None => Ok(()),
    }
}

/// Every package but the root.
fn members(workspace: &Workspace) -> impl Iterator<Item = &WorkspacePackage> {
    workspace
        .packages
        .values()
        .filter(|package| package.dir != ROOT_IMPORTER)
}

fn manifest_specifiers(package_json: &PackageJson) -> HashMap<String, String> {
    manifest_packages(package_json)
        .into_iter()
        .filter_map(|package| Some((package.name, package.version?)))
        .collect()
}

/// The shortest way from the first of `members` back to itself. They all depend on each other in
/// some way, but not necessarily in the order they are listed.
fn cycle_path<'a>(graph: &'a ProjectGraph, members: &'a [String]) -> Vec<&'a str> {
    let Some(start) = members.first() else {
        return Vec::new();
    };
    let start = start.as_str();
    let mut reached = BTreeSet::new();
    let mut came_from: BTreeMap<&str, &str> = BTreeMap::new();
    let mut pending = VecDeque::from([start]);
    while let Some(dir) = pending.pop_front() {
        for edge in graph.dependencies(dir) {
            if reached.insert(edge.dir.as_str()) {
                came_from.insert(&edge.dir, dir);
                pending.push_back(&edge.dir);
            }
        }
    }

    let mut path = vec![start];
    let mut current = start;
    while let Some(previous) = came_from.get(current) {
        path.push(previous);
        current = previous;
        if current == start {
            break;
        }
    }
    path.reverse();
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn load(members: &[(&str, &[&str])]) -> (tempfile::TempDir, ActiveWorkspace) {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("package.json"),
            json!({ "workspaces": ["*"] }).to_string(),
        )
        .unwrap();
        for (name, dependencies) in members {
            let specs: HashMap<&str, &str> = dependencies
                .iter()
                .map(|dependency| (*dependency, "workspace:*"))
                .collect();
            std::fs::create_dir(root.path().join(name)).unwrap();
            std::fs::write(
                root.path().join(name).join("package.json"),
                json!({ "name": name, "dependencies": specs }).to_string(),
            )
            .unwrap();
        }
        let context = Context::new(root.path().into(), root.path().join(".craft"), false);
        let active = ActiveWorkspace::load(&context).unwrap();
        (root, active)
    }

    #[test]
    fn test_a_cycle_is_listed_in_dependency_order() {
        let (_root, active) = load(&[("a", &["c"]), ("b", &["a"]), ("c", &["b", "d"]), ("d", &[])]);
        let graph = ProjectGraph::new(&active.workspace);

        let cycles = graph.cycles();

        assert_eq!(cycles, [["a", "b", "c"]]);
        assert_eq!(cycle_path(&graph, &cycles[0]), ["a", "c", "b", "a"]);
    }

    #[test]
    fn test_requests_cover_the_root_even_without_dependencies() {
        let (_root, active) = load(&[("a", &["b"]), ("b", &[])]);

        let ids: Vec<String> = active
            .requests(None, false)
            .into_iter()
            .map(|request| request.id)
            .collect();

        assert_eq!(active.target, ".");
        assert_eq!(ids, [".", "a", "b"]);
    }
}
