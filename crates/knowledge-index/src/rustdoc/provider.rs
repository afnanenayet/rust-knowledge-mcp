//! Rustdoc JSON generation, isolated behind a trait so the nightly/unstable
//! command construction does not leak through the codebase.
//!
//! Empirically verified command shape (see docs/design.md):
//! cargo rustdoc -p name@version --lib -- -Zunstable-options --output-format json
//! Artifacts from one invocation are copied before the next package can
//! overwrite a same-name crate's output. Each provider run has its own
//! scratch target directory.

use std::path::{Path, PathBuf};
use std::process::Command;

use cargo_metadata::{Package, TargetKind};
use knowledge_core::PackageIdentity;
use serde::Deserialize;
use tracing::{info, info_span};

use crate::cargo::{CargoRun, CargoUniverse};
use crate::error::IndexError;

/// A rustdoc JSON artifact for one resolved package.
#[derive(Clone, Debug)]
pub struct RustdocArtifact {
    pub package: PackageIdentity,
    pub path: PathBuf,
    /// Output of the cargo version query (e.g. "cargo 1.100.0-nightly (..)").
    pub cargo_version: Option<String>,
}

/// Result of a generation run over a set of packages.
#[derive(Debug, Default)]
pub struct GeneratedRustdocs {
    /// Generated paths remain valid for the lifetime of this result.
    pub artifacts: Vec<RustdocArtifact>,
    /// (package spec, reason) for every package where generation was
    /// attempted and failed.
    pub skipped: Vec<(String, String)>,
    /// Packages that structurally cannot have rustdoc JSON (e.g. binary-only
    /// crates). Benign: they may still have README documentation.
    pub unsupported: Vec<String>,
    scratch: Option<tempfile::TempDir>,
}

/// Generates or locates rustdoc JSON artifacts for packages.
pub trait RustdocProvider {
    /// Generates or locates artifacts for the selected packages.
    ///
    /// # Errors
    ///
    /// Returns an error when the provider cannot inspect the workspace or
    /// invoke the configured rustdoc toolchain.
    fn generate(
        &self,
        universe: &CargoUniverse,
        packages: &[&Package],
    ) -> Result<GeneratedRustdocs, IndexError>;
}

/// Generates rustdoc JSON by invoking cargo (nightly toolchain required;
/// rustdoc JSON output is an unstable rustdoc feature).
pub struct GeneratedRustdocProvider {
    run: CargoRun,
    workspace_manifest: PathBuf,
    /// Scratch parent, e.g. <index>/cache/rustdoc.
    artifact_dir: PathBuf,
}

impl GeneratedRustdocProvider {
    #[must_use]
    pub fn new(
        universe: &CargoUniverse,
        artifact_dir: PathBuf,
        toolchain: Option<String>,
        cargo: Option<&Path>,
    ) -> Self {
        Self::new_with_env(
            universe,
            artifact_dir,
            toolchain,
            cargo,
            crate::cargo::cargo_env_value(),
        )
    }

    /// [new] with the [`crate::cargo::CARGO_ENV_VAR`] value supplied by the
    /// caller. The process environment cannot be swapped in-process (and
    /// mutating it would race other tests), so this is the seam that lets
    /// tests pin the constructor's resolution — the same
    /// [`crate::cargo::resolve_cargo`] precedence the metadata spawn
    /// applies: explicit `--cargo` over the env var over $PATH.
    fn new_with_env(
        universe: &CargoUniverse,
        artifact_dir: PathBuf,
        toolchain: Option<String>,
        cargo: Option<&Path>,
        env_cargo: Option<String>,
    ) -> Self {
        let mut run = universe.cargo_run.clone().unwrap_or_else(|| CargoRun {
            manifest_path: Some(universe.workspace_root().join("Cargo.toml")),
            cwd: universe.workspace_root().to_path_buf(),
            cargo: None,
            toolchain: None,
        });
        run.cargo = crate::cargo::resolve_cargo(cargo, env_cargo);
        run.toolchain = toolchain;
        Self {
            run,
            workspace_manifest: universe.workspace_root().join("Cargo.toml"),
            artifact_dir,
        }
    }

    /// Reuse the exact Cargo invocation settings that resolved the workspace.
    #[must_use]
    pub fn for_universe(universe: &CargoUniverse, artifact_dir: PathBuf) -> Self {
        match &universe.cargo_run {
            Some(run) => Self {
                run: run.clone(),
                workspace_manifest: universe.workspace_root().join("Cargo.toml"),
                artifact_dir,
            },
            None => Self::new(universe, artifact_dir, None, None),
        }
    }

    #[must_use]
    pub fn manifest_path(&self) -> &Path {
        &self.workspace_manifest
    }

    fn query_cargo_version(&self) -> Option<String> {
        self.run
            .command()
            .arg("--version")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    }

    fn rustdoc_command(&self, pkg: &Package, target_dir: &Path, member: bool) -> Command {
        let mut command = self.run.command();
        command
            .args([
                "rustdoc",
                "--locked",
                "-p",
                &pkg.id.repr,
                "--lib",
                "--target-dir",
            ])
            .arg(target_dir);
        self.run.manifest_arg(&mut command);
        if member {
            command.arg("--all-features");
        }
        command
    }
}

#[derive(Deserialize)]
struct DocUnitGraph {
    units: Vec<DocUnit>,
    roots: Vec<usize>,
}

#[derive(Deserialize)]
struct DocUnit {
    pkg_id: cargo_metadata::PackageId,
    platform: Option<String>,
    features: Vec<String>,
}

fn run_rustdoc(command: &mut Command) -> Result<std::process::Output, IndexError> {
    command.output().map_err(|e| IndexError::RustdocSpawn {
        command: format!("{command:?}"),
        cause: e.to_string(),
    })
}

fn cargo_failure(output: &std::process::Output) -> String {
    format!(
        "cargo rustdoc failed ({}); stderr: {}",
        output.status,
        stderr_tail(&output.stderr, 4000)
    )
}

impl RustdocProvider for GeneratedRustdocProvider {
    fn generate(
        &self,
        universe: &CargoUniverse,
        packages: &[&Package],
    ) -> Result<GeneratedRustdocs, IndexError> {
        let span = info_span!("rustdoc_generation");
        let _enter = span.enter();
        if packages.is_empty() {
            return Ok(GeneratedRustdocs::default());
        }
        std::fs::create_dir_all(&self.artifact_dir)
            .map_err(|e| IndexError::io(&self.artifact_dir, e))?;
        let scratch = tempfile::tempdir_in(&self.artifact_dir)
            .map_err(|e| IndexError::io(&self.artifact_dir, e))?;
        // Cargo interprets this path relative to the workspace invocation.
        let scratch_path =
            std::path::absolute(scratch.path()).map_err(|e| IndexError::io(scratch.path(), e))?;
        let target_dir = scratch_path.join("target");

        let cargo_version = self.query_cargo_version();
        let mut out = GeneratedRustdocs::default();

        for pkg in packages {
            let spec = &pkg.id.repr;
            let Some(lib_name) = lib_crate_name(pkg) else {
                out.unsupported.push(spec.clone());
                continue;
            };

            let member = universe.is_workspace_member(&pkg.id);
            match self.generate_package(universe, pkg, member, &target_dir, &lib_name) {
                Ok(src) => {
                    let dest = scratch_path.join(format!("{}.json", out.artifacts.len()));
                    std::fs::rename(&src, &dest).map_err(|e| IndexError::io(&src, e))?;
                    info!(package = %spec, artifact = %dest.display(), "generated rustdoc JSON");
                    out.artifacts.push(RustdocArtifact {
                        package: universe.identity(pkg),
                        path: dest,
                        cargo_version: cargo_version.clone(),
                    });
                }
                Err(IndexError::RustdocFailed { spec, reason }) => out.skipped.push((spec, reason)),
                Err(error) => return Err(error),
            }
        }
        out.scratch = Some(scratch);

        Ok(out)
    }
}

impl GeneratedRustdocProvider {
    fn generate_package(
        &self,
        universe: &CargoUniverse,
        pkg: &Package,
        member: bool,
        target_dir: &Path,
        lib_name: &str,
    ) -> Result<PathBuf, IndexError> {
        let failed = |reason| IndexError::RustdocFailed {
            spec: pkg.id.repr.clone(),
            reason,
        };
        // Cargo accepts feature flags for workspace members only. For all
        // packages, verify what it will actually document before indexing it.
        let plan = run_rustdoc(self.rustdoc_command(pkg, target_dir, member).args([
            "-Z",
            "unstable-options",
            "--unit-graph",
        ]))?;
        if !plan.status.success() {
            return Err(failed(cargo_failure(&plan)));
        }
        let graph: DocUnitGraph = serde_json::from_slice(&plan.stdout)
            .map_err(|error| failed(format!("invalid Cargo rustdoc unit graph: {error}")))?;
        let [root] = graph.roots.as_slice() else {
            return Err(failed(
                "expected a single rustdoc target in the Cargo unit graph".into(),
            ));
        };
        let Some(unit) = graph.units.get(*root).filter(|unit| unit.pkg_id == pkg.id) else {
            return Err(failed(
                "Cargo selected a different package for rustdoc".into(),
            ));
        };
        if universe.node(&pkg.id).is_some() {
            let mut expected = universe.enabled_features(&pkg.id);
            let mut actual = unit.features.clone();
            expected.sort_unstable();
            actual.sort_unstable();
            if expected != actual {
                return Err(failed(format!(
                    "rustdoc selected features {actual:?}, but the workspace resolved {expected:?}"
                )));
            }
        }
        let mut doc_dir = target_dir.to_path_buf();
        if let Some(platform) = &unit.platform {
            let Some(target) = Path::new(platform)
                .file_name()
                .and_then(|name| name.to_str())
            else {
                return Err(failed(format!("invalid Cargo target {platform:?}")));
            };
            doc_dir.push(target.strip_suffix(".json").unwrap_or(target));
        }
        let src = doc_dir.join("doc").join(format!("{lib_name}.json"));
        let output = run_rustdoc(self.rustdoc_command(pkg, target_dir, member).args([
            "--",
            "-Zunstable-options",
            "--output-format",
            "json",
        ]))?;
        if !output.status.success() {
            return Err(failed(cargo_failure(&output)));
        }
        if !src.is_file() {
            return Err(failed(format!(
                "rustdoc JSON not produced at {}",
                src.display()
            )));
        }
        Ok(src)
    }
}

/// Reads pre-existing rustdoc JSON artifacts named <name>-<version>.json from
/// a directory. Used by tests (stable, no nightly needed) and by users who
/// generate rustdoc JSON with a pinned toolchain out of band.
pub struct PrebuiltRustdocProvider {
    pub dir: PathBuf,
}

impl RustdocProvider for PrebuiltRustdocProvider {
    fn generate(
        &self,
        universe: &CargoUniverse,
        packages: &[&Package],
    ) -> Result<GeneratedRustdocs, IndexError> {
        let mut out = GeneratedRustdocs::default();
        for pkg in packages {
            let identity = universe.identity(pkg);
            let spec = format!("{}@{}", pkg.name, pkg.version);
            let path = self.dir.join(format!("{}-{}.json", pkg.name, pkg.version));
            if path.is_file() {
                out.artifacts.push(RustdocArtifact {
                    package: identity,
                    path,
                    cargo_version: None,
                });
            } else {
                out.skipped
                    .push((spec, format!("no prebuilt artifact at {}", path.display())));
            }
        }
        Ok(out)
    }
}

/// The lib target's crate name (rustdoc output filename), if the package
/// has a library-like target at all.
fn lib_crate_name(pkg: &Package) -> Option<String> {
    const LIB_KINDS: [TargetKind; 6] = [
        TargetKind::Lib,
        TargetKind::RLib,
        TargetKind::DyLib,
        TargetKind::CDyLib,
        TargetKind::StaticLib,
        TargetKind::ProcMacro,
    ];
    pkg.targets
        .iter()
        .find(|t| t.kind.iter().any(|k| LIB_KINDS.contains(k)))
        .map(|t| t.name.clone())
}

fn stderr_tail(stderr: &[u8], max: usize) -> String {
    let text = String::from_utf8_lossy(stderr);
    if text.len() <= max {
        text.trim().to_string()
    } else {
        let start = text.floor_char_boundary(text.len() - max);
        let tail = text.get(start..).unwrap_or_default().trim();
        format!("...{tail}")
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use cargo_metadata::Package;

    use super::{GeneratedRustdocProvider, RustdocProvider};
    use crate::cargo::CargoUniverse;
    use crate::error::IndexError;

    const BAD_CARGO: &str = "/definitely-not-a-cargo-binary-0123456789";

    /// A provider constructed through [GeneratedRustdocProvider::new_with_env]
    /// (the constructor's test seam). The caller owns the artifact-dir
    /// [tempfile::TempDir] so every run gets an isolated, self-cleaning
    /// directory (concurrent runs share nothing); the universe and paths
    /// only need to exist for the spawn, not on disk.
    fn provider(
        artifacts: &tempfile::TempDir,
        cargo: Option<&Path>,
        toolchain: Option<String>,
        env_cargo: Option<String>,
    ) -> GeneratedRustdocProvider {
        let universe = minimal_universe();
        GeneratedRustdocProvider::new_with_env(
            &universe,
            artifacts.path().to_path_buf(),
            toolchain,
            cargo,
            env_cargo,
        )
    }

    #[test]
    fn cargo_argv_uses_the_resolved_binary_and_suppresses_toolchain() {
        let artifacts = tempfile::tempdir().expect("tempdir for rustdoc artifacts");
        let provider = provider(
            &artifacts,
            Some(Path::new("/opt/cargo")),
            Some("nightly".to_string()),
            Some("/from-env".to_string()),
        );
        assert_eq!(
            provider.run.command().get_program(),
            "/opt/cargo",
            "an explicit cargo binary replaces the PATH lookup and the \
             +toolchain argument (the caller controls the toolchain)"
        );
    }

    #[test]
    fn cargo_argv_applies_the_toolchain_only_for_path_cargo() {
        let artifacts = tempfile::tempdir().expect("tempdir for rustdoc artifacts");
        let with_toolchain = provider(&artifacts, None, Some("nightly".to_string()), None);
        assert_eq!(
            with_toolchain.run.command().get_args().collect::<Vec<_>>(),
            vec!["+nightly"]
        );
        let plain = provider(&artifacts, None, None, None);
        assert_eq!(plain.run.command().get_program(), "cargo");
        assert_eq!(plain.run.command().get_args().count(), 0);
    }

    /// Pins the constructor's cargo resolution — the wiring
    /// [GeneratedRustdocProvider::new] performs — not just the argv the
    /// resolved value produces: an explicit binary beats the env var,
    /// the env var fills the gap (the same precedence the metadata
    /// spawn applies). A regression in new() (forgetting the env read,
    /// or bypassing resolve_cargo) keeps the spawn tests below green only
    /// if this one stays loud.
    #[test]
    fn constructor_resolves_cargo_explicit_over_env() {
        let artifacts = tempfile::tempdir().expect("tempdir for rustdoc artifacts");
        let explicit = provider(
            &artifacts,
            Some(Path::new("/explicit-cargo")),
            Some("nightly".to_string()),
            Some("/from-env".to_string()),
        );
        assert_eq!(
            explicit.run.cargo.as_deref(),
            Some("/explicit-cargo"),
            "an explicit --cargo must beat $RUST_KNOWLEDGE_CARGO at construction"
        );
        let via_env = provider(&artifacts, None, None, Some("/from-env".to_string()));
        assert_eq!(
            via_env.run.cargo.as_deref(),
            Some("/from-env"),
            "the env var must fill the gap when no explicit cargo was given"
        );
    }

    /// Pins the --cargo plumbing on the rustdoc-generation spawn: an
    /// explicit cargo binary must reach the spawn itself (a nonexistent
    /// path fails it) instead of silently falling back to cargo on
    /// $PATH. Constructed through the constructor seam so the flag's
    /// whole path is exercised: resolve_cargo at construction, then the
    /// spawn. Mirrors the metadata-spawn pin in
    /// [crate::pipeline::open_retriever_with].
    #[test]
    fn explicit_cargo_reaches_the_rustdoc_spawn() {
        let universe = minimal_universe();
        let artifacts = tempfile::tempdir().expect("tempdir for rustdoc artifacts");
        let provider = GeneratedRustdocProvider::new_with_env(
            &universe,
            artifacts.path().to_path_buf(),
            Some("nightly".to_string()),
            Some(Path::new(BAD_CARGO)),
            None,
        );
        let pkg = lib_package();
        let error = match provider.generate(&universe, &[&pkg]) {
            Err(error) => error,
            Ok(_) => panic!("a bad cargo path must fail the rustdoc spawn"),
        };
        match error {
            IndexError::RustdocSpawn { command, .. } => assert!(
                command.contains(BAD_CARGO),
                "the spawn error must name the explicit cargo binary, got: {command}"
            ),
            other => panic!("expected a spawn failure, got: {other:?}"),
        }
    }

    fn minimal_universe() -> CargoUniverse {
        let json = r#"{
            "packages": [],
            "workspace_members": [],
            "workspace_root": "/rustdoc-test",
            "target_directory": "/rustdoc-test/target",
            "version": 1
        }"#;
        CargoUniverse::from_metadata_json(json).expect("minimal metadata should parse")
    }

    /// A package with a lib target, so generation gets far enough to
    /// construct and run the cargo rustdoc spawn.
    fn lib_package() -> Package {
        serde_json::from_value(serde_json::json!({
            "name": "demo_lib",
            "version": "0.1.0",
            "id": "path+file:///rustdoc-test#demo_lib@0.1.0",
            "targets": [{
                "kind": ["lib"],
                "crate_types": ["lib"],
                "name": "demo_lib",
                "src_path": "/rustdoc-test/src/lib.rs",
                "edition": "2021",
                "doc": true,
                "doctest": true,
                "test": true
            }],
            "dependencies": [],
            "features": {},
            "manifest_path": "/rustdoc-test/Cargo.toml",
            "edition": "2021",
            "authors": [],
            "categories": [],
            "keywords": []
        }))
        .expect("package literal should parse")
    }
}
