//! The last line of defence against deleting a user's files: `node_modules` can hold symlinks that
//! lead back into source folders, so every removal is checked against the folders registered here.
//!
//! Folders are compared by what they are on disk, not by path, since a path can be spelled in
//! several ways: on many disks `Button` and `button` are the same folder.

use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, RwLock};

static PROTECTED: LazyLock<RwLock<Protected>> = LazyLock::new(RwLock::default);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protection {
    /// The folder can't be deleted, but what is in it can.
    Folder,
    /// Nor can anything in it, other than what is in a `node_modules` below it.
    Contents,
}

#[derive(Default)]
struct Protected {
    /// What was registered, as it was spelled.
    seen: HashSet<(PathBuf, Protection)>,
    /// Every protected folder and every folder containing one.
    undeletable: HashMap<FolderId, Holder>,
    /// The folders registered with [`Protection::Contents`].
    contents: HashMap<FolderId, PathBuf>,
}

struct Holder {
    path: PathBuf,
    /// The protected folder it is or contains.
    source: PathBuf,
}

/// Makes this process refuse to delete `dir`, or any folder containing it. Does nothing when `dir`
/// doesn't exist.
pub fn protect(dir: &Path, protection: Protection) {
    let request = (dir.to_path_buf(), protection);
    let is_seen = read().seen.contains(&request);
    if is_seen {
        return;
    }
    let Ok(real_dir) = std::fs::canonicalize(dir) else {
        return;
    };
    let mut protected = PROTECTED.write().unwrap_or_else(|error| error.into_inner());
    for folder in real_dir.ancestors() {
        let Ok(id) = folder_id(folder) else {
            continue;
        };
        let is_known = protected
            .undeletable
            .get(&id)
            .is_some_and(|holder| holder.path == folder);
        // Whatever contains a known folder is known too.
        if is_known {
            break;
        }
        let holder = Holder {
            path: folder.to_path_buf(),
            source: real_dir.clone(),
        };
        protected.undeletable.insert(id, holder);
    }
    if protection == Protection::Contents
        && let Ok(id) = folder_id(&real_dir)
    {
        protected.contents.insert(id, real_dir);
    }
    protected.seen.insert(request);
}

/// Fails when deleting `path` would delete protected files, or when that can't be told. A symlink
/// at `path` itself is not followed, since only the link would go.
pub fn check_removable(path: &Path) -> io::Result<()> {
    let Some(name) = path.file_name() else {
        return Err(refusal(path, None));
    };
    let is_symlink = std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_symlink());
    let real_path = if is_symlink {
        let parent = path.parent().filter(|parent| *parent != Path::new(""));
        std::fs::canonicalize(parent.unwrap_or(Path::new("."))).map(|parent| parent.join(name))
    } else {
        std::fs::canonicalize(path)
    };
    let real_path = match real_path {
        Ok(real_path) => real_path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };

    let protected = read();
    if !is_symlink && let Some(source) = protected.source_in(&real_path)? {
        return Err(refusal(&real_path, Some(source)));
    }
    match protected.source_around(&real_path)? {
        Some(source) => Err(refusal(&real_path, Some(source))),
        None => Ok(()),
    }
}

/// Whether [`check_removable`] is what failed, so trying again can't help.
#[cfg(any(windows, test))]
pub(crate) fn is_refusal(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<Refusal>())
}

impl Protected {
    /// The protected folder that `real_path` is or contains.
    fn source_in(&self, real_path: &Path) -> io::Result<Option<&Path>> {
        let id = folder_id(real_path)?;
        let holder = self
            .undeletable
            .get(&id)
            .filter(|holder| is_still(&holder.path, &id));
        Ok(holder.map(|holder| holder.source.as_path()))
    }

    /// The protected folder whose own files `real_path` is among.
    fn source_around(&self, real_path: &Path) -> io::Result<Option<&Path>> {
        let mut current = real_path;
        while let Some(parent) = current.parent() {
            if current.ends_with("node_modules") {
                return Ok(None);
            }
            let id = folder_id(parent)?;
            let source = self
                .contents
                .get(&id)
                .filter(|source| is_still(source, &id));
            if let Some(source) = source {
                return Ok(Some(source));
            }
            current = parent;
        }
        Ok(None)
    }
}

/// Ids are reused once a folder is gone, so a match only counts while the registered one is there.
fn is_still(path: &Path, id: &FolderId) -> bool {
    folder_id(path).is_ok_and(|current| current == *id)
}

fn read() -> std::sync::RwLockReadGuard<'static, Protected> {
    PROTECTED.read().unwrap_or_else(|error| error.into_inner())
}

#[cfg(unix)]
type FolderId = (u64, u64);

/// The device and inode of `real_path`.
#[cfg(unix)]
fn folder_id(real_path: &Path) -> io::Result<FolderId> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(real_path)?;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
type FolderId = PathBuf;

/// The canonical path, which has the letter case that is on disk.
#[cfg(not(unix))]
fn folder_id(real_path: &Path) -> io::Result<FolderId> {
    std::fs::canonicalize(real_path)
}

#[derive(Debug)]
struct Refusal {
    path: PathBuf,
    source: Option<PathBuf>,
}

fn refusal(path: &Path, source: Option<&Path>) -> io::Error {
    io::Error::other(Refusal {
        path: path.to_path_buf(),
        source: source.map(Path::to_path_buf),
    })
}

impl Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "refusing to delete {}", self.path.display())?;
        let Some(source) = &self.source else {
            return write!(f, ": it doesn't name an entry of a folder");
        };
        write!(
            f,
            ": it has files of the source folder {}. Remove the symlink in node_modules that leads there, or move a file: or link: source out of node_modules",
            source.display()
        )
    }
}

impl std::error::Error for Refusal {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_what_is_removable() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        for path in [
            "packages/ui/src",
            "packages/ui/node_modules/ms",
            "packages/ui-kit",
            "tools",
        ] {
            std::fs::create_dir_all(repo.join(path)).unwrap();
        }
        protect(&repo, Protection::Folder);
        protect(&repo.join("packages/ui"), Protection::Contents);

        for path in ["", "packages", "packages/ui", "packages/ui/src"] {
            let error = check_removable(&repo.join(path)).unwrap_err();
            assert!(is_refusal(&error), "{path}: {error}");
        }
        for path in [
            "tools",
            "packages/ui-kit",
            "packages/ui/node_modules",
            "packages/ui/node_modules/ms",
            "packages/missing",
        ] {
            assert!(check_removable(&repo.join(path)).is_ok(), "{path}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_nothing_protected_is_removed_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let ui = dir.path().join("packages/ui");
        std::fs::create_dir_all(ui.join("src")).unwrap();
        std::os::unix::fs::symlink("packages", dir.path().join("linked")).unwrap();
        protect(&ui, Protection::Contents);

        for path in ["linked/ui", "linked/ui/src", "packages"] {
            let error = crate::remove_entry(&dir.path().join(path))
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("refusing to delete"), "{error}");
        }
        assert!(ui.join("src").exists());

        assert!(
            crate::remove_entry(&dir.path().join("linked"))
                .await
                .unwrap()
        );
        assert!(ui.join("src").exists());
    }

    #[tokio::test]
    async fn test_letter_case_does_not_get_around_the_check() {
        let dir = tempfile::tempdir().unwrap();
        let button = dir.path().join("packages/Button");
        std::fs::create_dir_all(button.join("src")).unwrap();
        let other_case = dir.path().join("Packages/button");
        if !other_case.exists() {
            return;
        }
        protect(&button, Protection::Contents);

        for path in [
            other_case.clone(),
            other_case.join("SRC"),
            dir.path().join("PACKAGES"),
        ] {
            assert!(crate::remove_entry(&path).await.is_err(), "{path:?}");
        }
        assert!(button.join("src").exists());
    }

    #[tokio::test]
    async fn test_a_path_without_a_name_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules")).unwrap();

        for path in [dir.path().join("node_modules/.."), PathBuf::from("/")] {
            assert!(check_removable(&path).is_err(), "{path:?}");
        }
    }
}
