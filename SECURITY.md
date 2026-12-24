# Security Policy

## Supported versions

Security fixes go into the [latest release](https://github.com/craftpkg/craft/releases/latest). Older versions don't get them, so please upgrade.

## Report a vulnerability

**Don't open a public issue or pull request.** [Report it privately on GitHub](https://github.com/craftpkg/craft/security/advisories/new) instead. Only you and the maintainers can see the report.

Please include:

- what an attacker can do, and what they need for it (a malicious package, registry or repository, for example);
- the steps to reproduce it, ideally with a small `package.json` or package;
- the output of `craft --version`, and your operating system.

Remove tokens and passwords from any `.npmrc` or log you attach.

We'll discuss the fix with you in the report, and publish an advisory once a release contains it. Tell us if you'd like to be credited. Please keep the details private until then.

## What counts as a vulnerability

craft installs code from people you don't know, so these are in scope:

- a dependency runs code during an install without being in `trustedDependencies`;
- a package, its name or its version makes craft write or delete files outside the folders craft manages;
- a tarball is installed although it doesn't match its integrity hash;
- registry credentials are sent to the wrong host, or show up in output or logs;
- a package changes the global store, and through it other projects;
- `install.sh` installs a binary that doesn't match its published checksum.

These are not vulnerabilities in craft:

- **Malicious code in a package you run.** craft doesn't scan packages. Once you import a package, run its bin, start it with `craft dlx` or add it to `trustedDependencies`, its code has the same access as you.
- **The scripts in your own `package.json`,** and those of your workspace's packages. `craft install` runs them, so use `--ignore-scripts` in a repository you don't trust.
- **A vulnerability in a package from the registry.** Report it to that package's maintainers.

If you're not sure, report it privately anyway.
