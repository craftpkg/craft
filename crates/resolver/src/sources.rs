use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, anyhow, bail};
use contract::{
    Context, IntegrityError, LockfileError, NetworkMode, PackageError, Result, UpdateHint,
};
use lockfile::{LockedSource, Lockfile};
use network::{Integrity, Network};
use package::{PackageJson, PlatformConstraints};
use tarball::gzip::unzip;

use crate::git::{GitSpec, checkout, is_commit, resolve_commit};
use crate::locked::LockedTarball;
use crate::resolved_artifact::{git_package_dir, short_hash, store_entry};
use crate::{ArtifactSource, ResolvedArtifact};

const COPY_EXCLUDED: [&str; 2] = ["node_modules", ".git"];
const UNVERSIONED: &str = "0.0.0";

/// `file:<dir>`: read in place; the linker copies it into the project on every install, so
/// edits to the source show up.
pub(crate) async fn resolve_directory(
    requested_name: Option<&str>,
    path: PathBuf,
) -> Result<ResolvedArtifact> {
    let manifest = read_manifest(&path)
        .await?
        .ok_or_else(|| anyhow!("{} has no package.json", path.display()))?;
    artifact_from(
        Some(manifest),
        requested_name,
        ArtifactSource::Directory { path },
        None,
    )
}

/// `link:<dir>`: used in place; its own dependencies are the linked project's business.
pub(crate) async fn resolve_link(
    requested_name: Option<&str>,
    path: PathBuf,
) -> Result<ResolvedArtifact> {
    let is_dir = tokio::fs::metadata(&path)
        .await
        .is_ok_and(|metadata| metadata.is_dir());
    if !is_dir {
        bail!("link target {} is not a directory", path.display());
    }

    let manifest = read_manifest(&path).await?;
    artifact_from(
        manifest,
        requested_name,
        ArtifactSource::Link { path },
        None,
    )
}

/// `file:<tarball>`: extracted into the cache by content hash, so an unchanged file is reused. It
/// must match `required`, the hash in craft.lock, if there is one.
pub(crate) async fn resolve_local_tarball(
    context: &Context,
    requested_name: Option<&str>,
    path: PathBuf,
    required: Option<&Integrity>,
) -> Result<ResolvedArtifact> {
    let bytes = tokio::fs::read(&path)
        .await
        .with_context(|| format!("failed to read {}", path.display()))?;
    if let Some(required) = required {
        required.verify(&bytes).map_err(local_tarball_changed)?;
    }
    let integrity = store_tarball(context, &bytes)
        .await
        .with_context(|| format!("failed to extract {}", path.display()))?;
    let source = ArtifactSource::LocalTarball { path };
    stored_tarball(context, requested_name, source, integrity).await
}

/// What became of a tarball URL, the same for every dependency on it.
#[derive(Debug, Clone)]
pub(crate) enum RemoteTarball {
    /// Extracted into the store under this hash.
    Stored(Integrity),
    /// The server's file isn't the locked one.
    Changed { expected: String, actual: String },
}

/// Puts the tarball at `url` in the store, from an earlier download where `locked` allows it. The
/// download is kept per URL and shared with other projects, which may have locked another version
/// of the file.
pub(crate) async fn fetch_remote_tarball(
    context: &Context,
    network: &Network,
    network_mode: NetworkMode,
    url: &str,
    locked: &LockedTarball,
) -> Result<RemoteTarball> {
    let expected = match locked {
        LockedTarball::Hash(expected) | LockedTarball::HashOrNew(expected) => Some(expected),
        LockedTarball::Unlocked | LockedTarball::WithoutHash => None,
    };
    let required = match locked {
        LockedTarball::Hash(expected) => Some(expected),
        LockedTarball::HashOrNew(_) | LockedTarball::Unlocked | LockedTarball::WithoutHash => None,
    };
    if let Some(expected) = expected {
        let is_stored = tarball_entry(context, expected).exists();
        if is_stored {
            return Ok(RemoteTarball::Stored(expected.clone()));
        }
    }

    let cache_dir = context.store_dir();
    fsutil::ensure_dir(&cache_dir).await?;
    let kept_path = cache_dir.join(format!("tarball-url-{}.tgz", short_hash(url)));
    let accepts_any_kept = match locked {
        LockedTarball::Hash(_) => false,
        LockedTarball::WithoutHash => true,
        LockedTarball::Unlocked => network_mode != NetworkMode::Online,
        LockedTarball::HashOrNew(_) => network_mode == NetworkMode::Offline,
    };
    let kept = read_if_exists(&kept_path).await?.filter(|bytes| {
        let matches = expected.is_some_and(|expected| expected.verify(bytes).is_ok());
        matches || accepts_any_kept
    });

    let bytes = match kept {
        Some(bytes) => bytes,
        None => match download_and_keep(network, url, &kept_path, required).await {
            Ok(bytes) => bytes,
            Err(error) => {
                let Some(IntegrityError::Mismatch { expected, actual }) = error.downcast_ref()
                else {
                    return Err(error.context(format!("failed to download {url}")));
                };
                return Ok(RemoteTarball::Changed {
                    expected: expected.clone(),
                    actual: actual.clone(),
                });
            }
        },
    };
    let integrity = store_tarball(context, &bytes)
        .await
        .with_context(|| format!("failed to extract {url}"))?;
    Ok(RemoteTarball::Stored(integrity))
}

/// A git dependency, pinned to `locked_commit` or else to the commit its committish names. Hosted
/// repositories are downloaded as the host's tarball of that commit; others, or hosted ones the
/// tarball can't be fetched for (private repositories), are checked out with git.
pub(crate) async fn resolve_git(
    context: &Context,
    network: &Network,
    requested_name: Option<&str>,
    spec: &str,
    locked_commit: Option<&str>,
) -> Result<ResolvedArtifact> {
    let git_spec = GitSpec::parse(spec).ok_or_else(|| anyhow!("invalid git dependency: {spec}"))?;
    git_spec
        .check()
        .with_context(|| format!("invalid git dependency: {spec}"))?;
    let sha = match locked_commit {
        Some(commit) => commit.to_string(),
        None => resolve_commit(&git_spec).await?,
    };
    if !is_commit(&sha) {
        bail!("{sha}, for {spec}, is not a commit");
    }
    let package_dir = git_package_dir(context, &git_spec.clone_url, &sha);

    if !package_dir.exists() {
        let downloaded = match &git_spec.hosted {
            Some(hosted) => {
                download_tarball(context, network, &hosted.tarball_url(&sha), &package_dir).await
            }
            None => Err(anyhow!("{} is not a hosted repository", git_spec.clone_url)),
        };
        if let Err(error) = downloaded {
            debug::info!("Checking out {} with git: {error:#}", git_spec.clone_url);
            check_out_into(context, &git_spec.clone_url, &sha, &package_dir).await?;
        }
    }

    let manifest = read_manifest(&package_dir).await?;
    let source = ArtifactSource::Git {
        url: git_spec.clone_url,
        sha,
    };
    artifact_from(manifest, requested_name, source, None)
}

/// Where a `file:` or `link:` path points: relative paths are taken from `base_dir`, `~/` from
/// the user's home directory.
pub fn resolve_path(base_dir: &Path, path: &str) -> PathBuf {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    let joined = match (path.strip_prefix("~/"), home) {
        (Some(relative), Some(home)) => PathBuf::from(home).join(relative),
        _ => base_dir.join(path),
    };
    fsutil::normalize_lexically(&joined)
}

/// `path` as craft.lock has it: relative to `root`, the directory craft.lock is in, and with `/` on
/// every platform.
pub fn root_relative(path: &Path, root: &Path) -> String {
    fsutil::relative_target(&root.join("package.json"), path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Whether every local tarball in `lockfile`, which is in `root`, exists and matches its hash. One
/// without a hash doesn't, as it could have changed.
pub async fn local_tarballs_match(lockfile: &Lockfile, root: &Path) -> bool {
    let mut hashes_by_path: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for package in lockfile.packages.values() {
        let LockedSource::LocalTarball { path, integrity } = &package.resolution else {
            continue;
        };
        let Some(integrity) = integrity else {
            return false;
        };
        hashes_by_path.entry(path).or_default().insert(integrity);
    }
    for (path, hashes) in hashes_by_path {
        let path = fsutil::normalize_lexically(&root.join(path));
        let Ok(bytes) = tokio::fs::read(&path).await else {
            return false;
        };
        if !hashes.iter().all(|hash| matches_hash(&bytes, hash)) {
            return false;
        }
    }
    true
}

async fn download_tarball(
    context: &Context,
    network: &Network,
    url: &str,
    package_dir: &Path,
) -> Result<()> {
    let tarball_path = context.store_dir().join(format!(
        "git-{}{}",
        short_hash(url),
        crate::resolver::process_download_suffix()
    ));
    fsutil::ensure_dir(&context.store_dir()).await?;
    network.download(url, tarball_path.clone(), None).await?;
    let extracted = unzip(tarball_path.clone(), package_dir.to_path_buf()).await;
    let _ = tokio::fs::remove_file(&tarball_path).await;
    extracted
}

async fn check_out_into(
    context: &Context,
    clone_url: &str,
    sha: &str,
    package_dir: &Path,
) -> Result<()> {
    let cache_dir = context.store_dir();
    fsutil::ensure_dir(&cache_dir).await?;
    let checkout_dir = tempfile::Builder::new()
        .prefix(".git-checkout-")
        .tempdir_in(&cache_dir)?;

    checkout(clone_url, sha, checkout_dir.path()).await?;
    fsutil::replace_with_copy(checkout_dir.path(), package_dir, &COPY_EXCLUDED).await?;
    Ok(())
}

/// Reads the download before publishing it at `kept_path`, where another process may replace it
/// at any time.
async fn download_and_keep(
    network: &Network,
    url: &str,
    kept_path: &Path,
    integrity: Option<&Integrity>,
) -> Result<Vec<u8>> {
    let cache_dir = kept_path.parent().unwrap_or(Path::new("."));
    let download = tempfile::NamedTempFile::new_in(cache_dir)?.into_temp_path();
    network
        .download(url, download.to_path_buf(), integrity)
        .await?;
    let bytes = tokio::fs::read(&download).await?;
    if let Err(error) = download.persist(kept_path) {
        debug::warning!("Not keeping the download of {url}: {error}");
    }
    Ok(bytes)
}

/// Extracts a tarball into the entry named by its hash. It is extracted from a private copy, as
/// the file it was read from may have changed since.
async fn store_tarball(context: &Context, bytes: &[u8]) -> Result<Integrity> {
    let integrity = Integrity::sha512_of(bytes);
    let package_dir = tarball_entry(context, &integrity);
    if !package_dir.exists() {
        let cache_dir = context.store_dir();
        fsutil::ensure_dir(&cache_dir).await?;
        let copy = tempfile::NamedTempFile::new_in(&cache_dir)?.into_temp_path();
        tokio::fs::write(&copy, bytes).await?;
        unzip(copy.to_path_buf(), package_dir).await?;
    }
    Ok(integrity)
}

/// The package in the store entry named by `integrity`.
pub(crate) async fn stored_tarball(
    context: &Context,
    requested_name: Option<&str>,
    source: ArtifactSource,
    integrity: Integrity,
) -> Result<ResolvedArtifact> {
    let manifest = read_manifest(&tarball_entry(context, &integrity)).await?;
    artifact_from(manifest, requested_name, source, Some(integrity))
}

fn matches_hash(bytes: &[u8], integrity: &str) -> bool {
    Integrity::parse(integrity).is_ok_and(|integrity| integrity.verify(bytes).is_ok())
}

fn local_tarball_changed(error: IntegrityError) -> anyhow::Error {
    match error {
        IntegrityError::Mismatch { expected, actual } => LockfileError::TarballChanged {
            expected,
            actual,
            hint: UpdateHint::Install,
        }
        .into(),
        other => other.into(),
    }
}

fn tarball_entry(context: &Context, integrity: &Integrity) -> PathBuf {
    store_entry(context, "tarball", &integrity.to_string())
}

async fn read_if_exists(path: &Path) -> Result<Option<Vec<u8>>> {
    match tokio::fs::read(path).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
    }
}

/// Names the package after its own `package.json`, falling back to what the dependent called
/// it; a bare location such as `craft add ./lib` has only the former.
fn artifact_from(
    manifest: Option<PackageJson>,
    requested_name: Option<&str>,
    source: ArtifactSource,
    integrity: Option<Integrity>,
) -> Result<ResolvedArtifact> {
    let manifest_name = manifest.as_ref().and_then(|manifest| manifest.name.clone());
    let name = manifest_name
        .or_else(|| requested_name.map(str::to_string))
        .ok_or_else(|| anyhow!("{} has no package name", describe(&source)))?;
    let version = manifest
        .as_ref()
        .and_then(|manifest| manifest.version.clone())
        .unwrap_or_else(|| UNVERSIONED.to_string());

    Ok(ResolvedArtifact {
        name,
        version,
        source,
        integrity,
        platform: manifest
            .as_ref()
            .map(PlatformConstraints::from_manifest)
            .unwrap_or_default(),
        package: manifest,
    })
}

async fn read_manifest(dir: &Path) -> Result<Option<PackageJson>> {
    match PackageJson::from_file(&dir.join("package.json")).await {
        Ok(manifest) => Ok(Some(manifest)),
        Err(error) if matches!(error.downcast_ref(), Some(PackageError::NoPackageJson)) => Ok(None),
        Err(error) => Err(error),
    }
}

fn describe(source: &ArtifactSource) -> String {
    match source {
        ArtifactSource::Registry { tarball_url } | ArtifactSource::Tarball { url: tarball_url } => {
            tarball_url.clone()
        }
        ArtifactSource::LocalTarball { path }
        | ArtifactSource::Directory { path }
        | ArtifactSource::Link { path } => path.display().to_string(),
        ArtifactSource::Git { url, sha } => format!("{url}#{sha}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lockfile::LockedPackage;

    #[test]
    fn test_resolve_path_normalizes_relative_paths() {
        assert_eq!(
            resolve_path(Path::new("/work/app"), "./libs/../libs/local-lib"),
            PathBuf::from("/work/app/libs/local-lib")
        );
        assert_eq!(
            resolve_path(Path::new("/work/app"), "/opt/lib"),
            PathBuf::from("/opt/lib")
        );
    }

    #[test]
    fn test_paths_outside_the_root_are_relative_too() {
        assert_eq!(
            root_relative(Path::new("/work/shared/lib"), Path::new("/work/app")),
            "../shared/lib"
        );
    }

    #[tokio::test]
    async fn test_local_tarballs_match_only_with_the_locked_contents() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("app");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(dir.path().join("ms.tgz"), "ms").unwrap();
        let hash = |contents: &str| Some(Integrity::sha512_of(contents.as_bytes()).to_string());
        let matches = async |tarballs: &[(&str, Option<String>)]| {
            let mut lockfile = Lockfile::default();
            for (index, (path, integrity)) in tarballs.iter().enumerate() {
                let source = LockedSource::LocalTarball {
                    path: path.to_string(),
                    integrity: integrity.clone(),
                };
                let package = LockedPackage::new("ms", "1.0.0", source);
                lockfile.packages.insert(format!("ms@{index}"), package);
            }
            local_tarballs_match(&lockfile, &root).await
        };

        assert!(matches(&[]).await);
        assert!(matches(&[("../ms.tgz", hash("ms"))]).await);
        assert!(matches(&[("../ms.tgz", hash("ms")), ("../ms.tgz", hash("ms"))]).await);
        for (path, integrity) in [
            ("../ms.tgz", hash("other")),
            ("../ms.tgz", Some("md5-abc".to_string())),
            ("../ms.tgz", None),
            ("../gone.tgz", hash("ms")),
        ] {
            assert!(!matches(&[("../ms.tgz", hash("ms")), (path, integrity)]).await);
        }
    }

    #[tokio::test]
    async fn test_link_without_package_json_uses_the_requested_name() {
        let dir = tempfile::tempdir().unwrap();

        let artifact = resolve_link(Some("local"), dir.path().to_path_buf())
            .await
            .unwrap();

        assert_eq!(artifact.name, "local");
        assert_eq!(artifact.version, UNVERSIONED);
    }

    #[tokio::test]
    async fn test_bare_link_without_a_name_is_an_error() {
        let dir = tempfile::tempdir().unwrap();

        let error = resolve_link(None, dir.path().to_path_buf())
            .await
            .unwrap_err();

        assert!(error.to_string().ends_with("has no package name"));
    }

    #[tokio::test]
    async fn test_link_to_a_missing_directory_is_an_error() {
        let error = resolve_link(Some("x"), PathBuf::from("/nonexistent/x"))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "link target /nonexistent/x is not a directory"
        );
    }
}
