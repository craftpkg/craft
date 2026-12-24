use std::path::{Path, PathBuf};

use contract::Context;

/// The files a package's bins may lead to for craft to make them executable, as real folders.
pub(crate) struct OwnFiles {
    package_dir: PathBuf,
    /// Set for a workspace package, whose build may write elsewhere in the workspace.
    workspace: Option<WorkspaceFolders>,
}

struct WorkspaceFolders {
    root: PathBuf,
    store: PathBuf,
}

impl OwnFiles {
    pub async fn of_package(package_dir: &Path) -> Self {
        Self {
            package_dir: real(package_dir).await,
            workspace: None,
        }
    }

    pub async fn of_member(context: &Context, package_dir: &Path) -> Self {
        Self {
            package_dir: real(package_dir).await,
            workspace: Some(WorkspaceFolders {
                root: real(&context.root).await,
                store: real(&context.store_dir()).await,
            }),
        }
    }

    /// Lets the package's `bin_name`, which runs `file`, be run directly, or warns that it can't
    /// be. A file that doesn't exist yet is passed over.
    pub async fn make_executable(
        &self,
        context: &Context,
        package_name: &str,
        bin_name: &str,
        file: &Path,
    ) {
        let Ok(file) = tokio::fs::canonicalize(file).await else {
            return;
        };
        if !file.is_file() {
            return;
        }
        if self.contains(&file) {
            fsutil::make_executable(&file).await;
            return;
        }
        if !fsutil::is_executable(&file).await {
            let target = fsutil::relative_target(&self.package_dir.join("package.json"), &file);
            context.reporter.warn_once(format!(
                "bin {bin_name} of {package_name} points outside the package ({}) and isn't executable; craft leaves it as it is",
                target.display()
            ));
        }
    }

    fn contains(&self, file: &Path) -> bool {
        let Some(WorkspaceFolders { root, store }) = &self.workspace else {
            return file.starts_with(&self.package_dir);
        };
        // The folders leading to the workspace or the package may have any name.
        let Ok(inside) = file
            .strip_prefix(root)
            .or_else(|_| file.strip_prefix(&self.package_dir))
        else {
            return false;
        };
        let is_installed = has_node_modules(inside) || file.starts_with(store);
        !is_installed
    }
}

async fn real(dir: &Path) -> PathBuf {
    tokio::fs::canonicalize(dir)
        .await
        .unwrap_or_else(|_| dir.to_path_buf())
}

fn has_node_modules(path: &Path) -> bool {
    path.components()
        .any(|component| component.as_os_str() == "node_modules")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_a_package_owns_only_its_folder() {
        let files = OwnFiles {
            package_dir: "/repo/node_modules/.craft/a/node_modules/a".into(),
            workspace: None,
        };

        assert!(files.contains(Path::new(
            "/repo/node_modules/.craft/a/node_modules/a/cli.js"
        )));
        assert!(!files.contains(Path::new(
            "/repo/node_modules/.craft/a/node_modules/b/cli.js"
        )));
        assert!(!files.contains(Path::new("/repo/cli.js")));
    }

    #[test]
    fn test_a_member_owns_the_workspace_but_nothing_installed() {
        let member = |package_dir: &str| OwnFiles {
            package_dir: package_dir.into(),
            workspace: Some(WorkspaceFolders {
                root: "/node_modules/repo".into(),
                store: "/node_modules/repo/.home/store/v1".into(),
            }),
        };
        let inside = member("/node_modules/repo/packages/ui");
        let outside = member("/elsewhere/ui");

        assert!(inside.contains(Path::new("/node_modules/repo/dist/ui/cli.js")));
        for file in [
            "/node_modules/repo/node_modules/x/cli.js",
            "/node_modules/repo/packages/ui/node_modules/x/cli.js",
            "/node_modules/repo/.home/store/v1/x/cli.js",
            "/elsewhere/ui/cli.js",
        ] {
            assert!(!inside.contains(Path::new(file)), "{file}");
        }
        assert!(outside.contains(Path::new("/elsewhere/ui/dist/cli.js")));
        assert!(!outside.contains(Path::new("/elsewhere/ui/node_modules/x/cli.js")));
        assert!(!outside.contains(Path::new("/elsewhere/other/cli.js")));

        let below_node_modules = member("/node_modules/shared/ui");
        assert!(below_node_modules.contains(Path::new("/node_modules/shared/ui/dist/cli.js")));
        assert!(
            !below_node_modules
                .contains(Path::new("/node_modules/shared/ui/node_modules/x/cli.js"))
        );
    }
}
