use std::io;
use std::path::{Path, PathBuf};

use tokio::fs;

/// Where the folders craft links between really are. The OS follows a relative link from the real
/// folder it is in, which for a workspace package that is a symlink isn't the listed one.
pub(crate) struct RealPaths {
    root: PathBuf,
    real_root: PathBuf,
    real_node_modules: PathBuf,
    /// Folders that aren't at the same place below the real root, as `(listed, real)`, deepest
    /// first.
    moved: Vec<(PathBuf, PathBuf)>,
}

impl RealPaths {
    /// `root_node_modules` and `importers`, all below `root`, must exist.
    pub async fn read(
        root: &Path,
        root_node_modules: &Path,
        importers: &[&Path],
    ) -> io::Result<Self> {
        let real_root = fs::canonicalize(root).await?;
        let mut moved = Vec::new();
        for dir in importers.iter().copied().chain([root_node_modules]) {
            let real_dir = fs::canonicalize(dir).await?;
            let is_in_place = dir
                .strip_prefix(root)
                .is_ok_and(|relative| real_dir == real_root.join(relative));
            if !is_in_place {
                moved.push((dir.to_path_buf(), real_dir));
            }
        }
        moved.sort_by_key(|(dir, _)| std::cmp::Reverse(dir.components().count()));
        Ok(Self {
            root: root.to_path_buf(),
            real_root,
            real_node_modules: fs::canonicalize(root_node_modules).await?,
            moved,
        })
    }

    /// What a link at `link` to `target` says: relative when both can be moved together, being in
    /// the root or in its `node_modules`, and absolute otherwise.
    pub fn link_text(&self, target: &Path, link: &Path) -> PathBuf {
        // Junctions are always absolute.
        if cfg!(windows) {
            return target.to_path_buf();
        }
        let real_link = match (link.parent(), link.file_name()) {
            (Some(parent), Some(name)) => self.real(parent).join(name),
            _ => link.to_path_buf(),
        };
        let real_target = self.real(target);
        let move_together = [&self.real_root, &self.real_node_modules]
            .into_iter()
            .any(|dir| real_link.starts_with(dir) && real_target.starts_with(dir));
        if move_together {
            fsutil::relative_target(&real_link, &real_target)
        } else {
            target.to_path_buf()
        }
    }

    fn real(&self, path: &Path) -> PathBuf {
        let moved = self.moved.iter().find_map(|(dir, real_dir)| {
            let inside = path.strip_prefix(dir).ok()?;
            Some(join(real_dir, inside))
        });
        moved.unwrap_or_else(|| match path.strip_prefix(&self.root) {
            Ok(inside) => join(&self.real_root, inside),
            Err(_) => path.to_path_buf(),
        })
    }
}

/// `dir.join(inside)`, without the trailing separator an empty `inside` would add.
fn join(dir: &Path, inside: &Path) -> PathBuf {
    if inside.as_os_str().is_empty() {
        return dir.to_path_buf();
    }
    dir.join(inside)
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[tokio::test]
    async fn test_links_are_relative_between_real_folders() {
        let temp = tempfile::tempdir().unwrap();
        let (root, outside) = (temp.path().join("repo"), temp.path().join("outside"));
        let node_modules = root.join("node_modules");
        for dir in [
            &node_modules,
            &root.join("packages/ui"),
            &root.join("vendor/deep/web"),
            &root.join("apps"),
            &outside,
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let (ui, web) = (root.join("packages/ui"), root.join("apps/web"));
        let api = root.join("apps/api");
        symlink("../vendor/deep/web", &web).unwrap();
        symlink(&outside, &api).unwrap();
        let importers = [root.as_path(), &ui, &web, &api];
        let paths = RealPaths::read(&root, &node_modules, &importers)
            .await
            .unwrap();

        let text = |target: &Path, link: &Path| paths.link_text(target, link);
        assert_eq!(
            text(&web, &ui.join("node_modules/web")),
            Path::new("../../../vendor/deep/web")
        );
        assert_eq!(
            text(&ui, &web.join("node_modules/ui")),
            Path::new("../../../../packages/ui")
        );
        assert_eq!(text(&api, &ui.join("node_modules/api")), api);
        assert_eq!(text(&ui, &api.join("node_modules/ui")), ui);
        let stored = node_modules.join(".craft/ms/node_modules/ms");
        assert_eq!(
            text(&stored, &node_modules.join("ms")),
            Path::new(".craft/ms/node_modules/ms")
        );
    }
}
