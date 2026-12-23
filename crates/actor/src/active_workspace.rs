use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use anyhow::Context as _;
use contract::{Context, Result};
use fsutil::Protection;
use lockfile::{Lockfile, ROOT_IMPORTER};
use package::{DependencySpec, InstallPackage, PackageJson, ProjectGraph, Workspace};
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
    /// Discovers the workspace, warning about problems that don't stop an install.
    pub fn load(context: &Context) -> Result<Self> {
        let workspace = Workspace::discover(&context.root)?;
        protect_sources(&workspace);
        for warning in &workspace.warnings {
            context.reporter.warn(warning);
        }
        let graph = ProjectGraph::new(&workspace);
        for members in graph.cycles() {
            context.reporter.warn(format!(
                "workspace packages depend on each other in a cycle: {}",
                cycle_path(&graph, &members).join(" → ")
            ));
        }
        let target = workspace
            .containing(&context.project)
            .map_or(ROOT_IMPORTER, |package| &package.dir)
            .to_string();
        Ok(Self { workspace, target })
    }

    pub fn root_manifest(&self) -> Result<&PackageJson> {
        self.manifest(ROOT_IMPORTER)
    }

    pub fn target_manifest(&self) -> Result<&PackageJson> {
        self.manifest(&self.target)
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
                packages: manifest_packages(&package.manifest)
                    .into_iter()
                    .filter(|dependency| is_installed(dependency, production))
                    .map(|dependency| with_lock_use(lockfile, &package.dir, dependency))
                    .collect(),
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
        self.workspace
            .packages
            .get(id)
            .map(|package| &package.manifest)
            .with_context(|| format!("{id} is not a package in this workspace"))
    }
}

/// Makes deleting the folder of a workspace package, or one that a `file:` or `link:` dependency of
/// a package points at, an error.
pub(crate) fn protect_sources(workspace: &Workspace) {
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

/// A production install leaves `devDependencies` out.
fn is_installed(package: &InstallPackage, production: bool) -> bool {
    let is_omitted = production && package.is_dev;
    !is_omitted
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
