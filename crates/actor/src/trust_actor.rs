use contract::{Actor, Context, Result};
use package::{ProjectManifest, validate_name};

use crate::{InstallActor, InstallOptions};

/// Adds packages to `trustedDependencies`, then installs so their scripts run right away.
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
        let mut manifest = ProjectManifest::open(&self.context.project_package_json()).await?;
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
