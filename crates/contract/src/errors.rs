use std::fmt::Display;

use thiserror::Error;

#[derive(Error, Debug)]
pub enum PipelineError {
    #[error("Network error: {message}")]
    NetworkError { message: String },

    #[error("Unzip error: {message}")]
    UnzipError { message: String },

    #[error("IO error: {message}")]
    IoError { message: String },

    #[error("Parse error: {message}")]
    ParseError { message: String },

    #[error("Download error: {message}")]
    DownloadError { message: String },
}

#[derive(Error, Debug)]
pub enum NetworkError {
    #[error("GET {url} returned HTTP {status}")]
    Status { url: String, status: u16 },

    #[error("{url} is not cached and craft is offline")]
    Offline { url: String },
}

#[derive(Error, Debug)]
pub enum IntegrityError {
    #[error("tarball integrity mismatch: expected {expected}, got {actual}")]
    Mismatch { expected: String, actual: String },

    #[error("unsupported or malformed integrity: {integrity}")]
    Invalid { integrity: String },
}

#[derive(Error, Debug)]
pub enum RegistryError {
    #[error("package {name} not found in {registry}")]
    PackageNotFound { name: String, registry: String },

    #[error("{registry} denied access to {name} (HTTP {status}); check your registry credentials")]
    AccessDenied {
        name: String,
        registry: String,
        status: u16,
    },
}

#[derive(Error, Debug)]
pub enum ContextError {
    #[error("could not determine home directory; set CRAFT_HOME")]
    NoHomeDir,
}

#[derive(Error, Debug)]
pub enum WorkspaceError {
    #[error("invalid workspaces pattern \"{pattern}\": {reason}")]
    InvalidPattern { pattern: String, reason: String },

    #[error("two workspace packages are named {name}: {first} and {second}")]
    DuplicateName {
        name: String,
        first: String,
        second: String,
    },

    #[error("{dependency} doesn't match {dir} ({version})")]
    VersionMismatch {
        dependency: String,
        dir: String,
        version: String,
    },

    #[error("{dependency} is not a package in this workspace")]
    NotAMember { dependency: String },

    #[error("{dependency} is the package itself")]
    SelfDependency { dependency: String },
}

#[derive(Error, Debug)]
pub enum SpecError {
    #[error("invalid dependency spec: {dependency}")]
    Invalid { dependency: String },

    #[error(
        "{dependency} can't be installed: workspace: only works in the packages of the workspace"
    )]
    OutsideWorkspace { dependency: String },
}

#[derive(Error, Debug)]
pub enum TarballError {
    #[error("tarball entry escapes the package directory: {path}")]
    UnsafePath { path: String },
}

#[derive(Error, Debug)]
pub enum ScriptError {
    #[error("script \"{name}\" not found{}", available_scripts(.available))]
    NotFound {
        name: String,
        available: Vec<String>,
    },

    #[error("{name} exited with code {code}")]
    Failed { name: String, code: i32 },

    #[error(
        "no {name} in node_modules/.bin; add the package that provides it, or try `craft dlx {name}`"
    )]
    BinNotFound { name: String },

    #[error("{name} isn't executable; run \"{command}\" or let the package's build set it")]
    NotExecutable { name: String, command: String },

    #[error("{package} has no bin named {name}; it provides: {}", .available.join(", "))]
    NoSuchBin {
        package: String,
        name: String,
        available: Vec<String>,
    },

    #[error("{event} script of {package} failed with exit code {code}:\n{output}")]
    InstallFailed {
        package: String,
        event: String,
        code: i32,
        output: String,
    },
}

#[derive(Error, Debug)]
pub enum LockfileError {
    #[error("craft.lock is missing; run `craft install` to create it")]
    Missing,

    #[error("craft.lock is out of date with package.json: {}; run `craft install` to update it", .differences.join(", "))]
    OutOfDate { differences: Vec<String> },

    #[error("{dependency} is not in craft.lock; run `craft install` to update it")]
    NotLocked { dependency: String },

    /// Another package in craft.lock records it, but its own entry is gone.
    #[error("{dependency} is not in craft.lock; run `craft install` to update it")]
    EntryLost { dependency: String },

    #[error("tarball integrity mismatch: expected {expected}, got {actual}")]
    TarballChanged {
        expected: String,
        actual: String,
        hint: UpdateHint,
    },

    #[error("craft.lock has different hashes for {address}")]
    DifferentHashes { address: String, hint: UpdateHint },

    #[error("{error}")]
    UnreadableHash {
        error: IntegrityError,
        hint: UpdateHint,
    },

    #[error("{path} is locked as a tarball but is a directory")]
    TarballIsDirectory { path: String },

    #[error(
        "craft.lock has lockfileVersion {found}, but this craft reads up to {supported}; upgrade craft"
    )]
    UnsupportedVersion { found: u32, supported: u32 },

    #[error("{path} is inside the workspace at {root}; remove it")]
    Stray { path: String, root: String },
}

impl LockfileError {
    /// How to accept a tarball that craft.lock refuses.
    pub fn update_hint_mut(&mut self) -> Option<&mut UpdateHint> {
        match self {
            Self::TarballChanged { hint, .. }
            | Self::DifferentHashes { hint, .. }
            | Self::UnreadableHash { hint, .. } => Some(hint),
            _ => None,
        }
    }
}

/// The command that accepts the contents a tarball has now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateHint {
    Update {
        /// The dependency to update; `None` for all.
        name: Option<String>,
        /// The workspace package to run it in, when it matters and isn't the root.
        member: Option<String>,
    },
    /// `craft install`, which accepts every local tarball wherever it runs.
    Install,
}

impl UpdateHint {
    /// `craft update` without names, which accepts every tarball wherever it runs.
    pub fn everything() -> Self {
        Self::Update {
            name: None,
            member: None,
        }
    }

    /// Says to run it in the workspace package `importer`, if that matters.
    pub fn run_in(&mut self, importer: &str) {
        if let Self::Update { member, .. } = self {
            *member = Some(importer.to_string());
        }
    }
}

impl Display for UpdateHint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self::Update { name, member } = self else {
            return write!(f, "`craft install`");
        };
        match name {
            Some(name) => write!(f, "`craft update {name}`")?,
            None => write!(f, "`craft update`")?,
        }
        match member {
            Some(member) => write!(f, " in {member}"),
            None => Ok(()),
        }
    }
}

#[derive(Error, Debug)]
pub enum PlatformError {
    #[error("{package} does not support {platform}, but {dependent} requires it")]
    Unsupported {
        package: String,
        platform: String,
        dependent: String,
    },
}

#[derive(Error, Debug)]
pub enum PackageError {
    #[error("no package.json found; run `craft init` to create one")]
    NoPackageJson,

    #[error("package.json already exists")]
    AlreadyExists,

    #[error("package.json must contain a JSON object")]
    NotAnObject,

    #[error("invalid package name \"{name}\"")]
    InvalidName { name: String },

    #[error("invalid package name \"{name}\" in the dependencies of {listed_by}")]
    InvalidDependencyName { name: String, listed_by: String },
}

#[derive(Error, Debug)]
pub enum PeerError {
    #[error("these packages need each other as dependencies and as peers in a loop that never ends: {}", shortened(.packages))]
    EndlessNesting { packages: Vec<String> },
}

/// The first few names, and how many more there are.
fn shortened(names: &[String]) -> String {
    const SHOWN: usize = 6;
    let shown = names[..names.len().min(SHOWN)].join(", ");
    let hidden = names.len().saturating_sub(SHOWN);
    if hidden == 0 {
        return shown;
    }
    format!("{shown} and {hidden} more")
}

fn available_scripts(available: &[String]) -> String {
    if available.is_empty() {
        return String::new();
    }
    format!("; available scripts: {}", available.join(", "))
}
