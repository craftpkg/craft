use contract::{Actor, Context, Result};
use package::{ProjectManifest, validate_name};

use crate::active_workspace::ActiveWorkspace;
use crate::{InstallActor, InstallOptions};

/// Adds packages to the `trustedDependencies` of the project or workspace root, then installs so
/// their scripts run right away.
pub struct TrustActor {
    context: Context,
    packages: Vec<String>,
}

impl Actor<Vec<String>> for TrustActor {
    fn with(context: Context, packages: Vec<String>) -> Self {
        Self { context, packages }
    }

    async fn run(&self) -> Result<()> {
        for name in &self.packages {
            validate_name(name)?;
        }
        // The install below warns about the workspace; here it only has to be one that installs.
        ActiveWorkspace::discover(&self.context)?;
        let root_package_json = self.context.root.join("package.json");
        let mut manifest = ProjectManifest::open(&root_package_json).await?;
        if manifest.trust(&self.packages) {
            manifest.save().await?;
        }
        for name in &self.packages {
            self.context.reporter.line(format!("Trusted {name}"));
        }
        InstallActor::with(self.context.clone(), InstallOptions::default())
            .run()
            .await
    }
}
