pub mod dependency_spec;
pub mod install_package;
pub mod npm;
pub mod platform;
pub mod project_manifest;
pub mod workspace;

pub use dependency_spec::{DependencySpec, VersionRequirement};
pub use install_package::{InstallPackage, LockUse};
pub use npm::{PackageBin, PackageJson, PeerSpec};
pub use platform::PlatformConstraints;
pub use project_manifest::{DependencySection, ProjectManifest};
pub use workspace::{ProjectGraph, Workspace, WorkspacePackage, locate};
