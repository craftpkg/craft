use std::path::Path;

use contract::{Context, Pipeline, Result, ScriptError};
use package::PackageJson;
use pipeline::{
    LifecyclePipe, ScriptPolicy, forget_installed_state, run_member_scripts, run_project_scripts,
};
use resolver::ResolutionGraph;

use crate::active_workspace::ActiveWorkspace;
use crate::summary::packages;

/// Dependencies may run install scripts only when package.json lists them in
/// `trustedDependencies`; `--ignore-scripts` turns all scripts off.
pub(crate) fn script_policy(package_json: &PackageJson, ignore_scripts: bool) -> ScriptPolicy {
    ScriptPolicy {
        ignore_scripts,
        trusted: package_json.trusted_dependencies().into_iter().collect(),
    }
}

/// Runs trusted dependencies' install scripts, reports the ones skipped, then (for a full
/// install) the lifecycle scripts of the workspace's packages, the root's last. After a failure
/// nothing counts as installed, even if a script ran an install of its own.
pub(crate) async fn run_install_scripts(
    context: &Context,
    graph: ResolutionGraph,
    active: &ActiveWorkspace,
    policy: &ScriptPolicy,
    include_project: bool,
) -> Result<()> {
    let Err(error) = run_scripts(context, graph, active, policy, include_project).await else {
        return Ok(());
    };
    match forget_installed_state(&context.root_node_modules()).await {
        Ok(()) => Err(error),
        Err(forget_error) => Err(error.context(format!(
            "the next install may wrongly find nothing to do: {forget_error}"
        ))),
    }
}

/// Fails when nobody may execute the bin `name`, naming the file that `bin` leads to.
pub(crate) async fn ensure_executable(name: &str, bin: &Path) -> Result<()> {
    if fsutil::is_executable(bin).await {
        return Ok(());
    }
    let file = tokio::fs::canonicalize(bin).await?;
    let file_arg = file.display().to_string();
    Err(ScriptError::NotExecutable {
        name: name.to_string(),
        command: process::with_args("chmod +x", &[file_arg], &file),
    }
    .into())
}

async fn run_scripts(
    context: &Context,
    graph: ResolutionGraph,
    active: &ActiveWorkspace,
    policy: &ScriptPolicy,
    include_project: bool,
) -> Result<()> {
    let report = LifecyclePipe::new(context, graph, policy.clone())
        .run()
        .await?;
    if !report.skipped.is_empty() {
        let is_started_in_member = context.project != context.root;
        let manifest = if is_started_in_member {
            "the workspace root's package.json"
        } else {
            "package.json"
        };
        context.reporter.warn(format!(
            "skipped install scripts of {} not in trustedDependencies: {}\n  to allow them, add their names to \"trustedDependencies\" in {manifest} and run `craft install`",
            packages(report.skipped.len()),
            report.skipped.join(", ")
        ));
    }

    let runs_project_scripts = include_project && !policy.ignore_scripts;
    if runs_project_scripts {
        run_member_scripts(context, &active.workspace).await?;
        run_project_scripts(context, active.root_manifest()?).await?;
    }
    Ok(())
}
