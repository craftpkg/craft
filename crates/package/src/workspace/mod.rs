mod discover;
mod graph;
mod local;
mod locate;
pub(crate) mod patterns;

pub use discover::{ROOT_DIR, Workspace, WorkspacePackage};
pub use graph::{ProjectEdge, ProjectGraph};
pub use locate::locate;
pub use patterns::WorkspacePatterns;
pub(crate) use patterns::{is_malformed_field, patterns_from_field};
