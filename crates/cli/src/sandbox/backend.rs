//! Pluggable sandbox backend abstraction.
//!
//! External sandbox backends route shell command execution to a remote service
//! (e.g. Alibaba OpenSandbox) instead of spawning a local process. This is
//! complementary to the OS-level sandbox module (Seatbelt / Landlock / Windows)
//! — the external backend *replaces* local execution entirely when configured.
//!
//! The portable request/output/kind types and the `SandboxBackend` trait now
//! live in `codesmith-agent-runtime`'s `sandbox` module; this file re-exports
//! them and keeps the config-driven `create_backend` factory, which references
//! the CLI-local `Config` and `OpenSandboxBackend`.
//!
//! It also owns the check every host-mounting backend runs before a run:
//! [`refuse_case_variant_escape`], shared by the container family
//! ([`super::docker`]) and [`super::gondolin`].

use std::path::Path;

use anyhow::{Result, bail};

use codesmith_sandbox::runtime::SandboxPolicy;
pub use codesmith_sandbox::runtime::{
    FsIsolation, NetworkControl, SandboxBackend, SandboxBackendCapabilities, SandboxExecRequest,
    SandboxKind, SandboxOutput,
};

use crate::config::Config;

/// Create the configured sandbox backend from config.
///
/// Returns `None` when no external sandbox backend is configured (i.e. the
/// `sandbox_backend` key is absent, empty, or `"none"`). Container-family
/// ids (`docker`, `gvisor`, `firecracker`) construct the shared
/// [`ContainerCliBackend`](super::docker::ContainerCliBackend) with the
/// image from `[sandbox.docker] image` (default
/// [`DEFAULT_IMAGE`](super::docker::DEFAULT_IMAGE)); `"opensandbox"`
/// constructs an [`OpenSandboxBackend`](super::opensandbox::OpenSandboxBackend)
/// using `sandbox_url` and `sandbox_api_key`.
///
/// An unrecognized backend name is an error, not a silent fall-through to
/// local execution — a typo like `sandbox_backend = "opensandbox2"` must
/// never quietly disable the external sandbox the user asked for.
///
/// A configured backend additionally requires the sandbox runtime to be
/// enabled (`[sandbox] enabled`, tier-baselined on only from `all`):
/// `create_backend` fails loud instead of building a containerized but
/// unconfined runtime under a disabled sandbox. `Config::validate` checks
/// the explicit keys pre-preset-fold; the tier-baseline rejection surfaces
/// at engine build, the earliest point it is resolvable.
pub fn create_backend(config: &Config) -> Result<Option<Box<dyn SandboxBackend>>> {
    let raw = config
        .sandbox_backend
        .as_deref()
        .map(str::trim)
        .unwrap_or("");
    if raw.is_empty() {
        return Ok(None);
    }
    let Some(kind) = SandboxKind::parse(raw) else {
        anyhow::bail!(
            "unknown sandbox_backend {raw:?}: expected \"none\", \"docker\", \"gvisor\", \
             \"firecracker\" (alias kata-fc), \"gondolin\", or \"opensandbox\""
        );
    };
    if kind != SandboxKind::None && !config.sandbox_runtime_config().enabled {
        anyhow::bail!(
            "sandbox_backend = {raw:?} is set but the sandbox runtime is disabled \
             ([sandbox] enabled = false — the tier baseline turns it on only from `all` up); \
             switch to preset all/experiment or set [sandbox] enabled = true"
        );
    };

    match kind {
        SandboxKind::None => Ok(None),
        SandboxKind::Docker => Ok(Some(Box::new(super::docker::ContainerCliBackend::docker(
            container_image(config),
        )))),
        SandboxKind::Gvisor => Ok(Some(Box::new(super::docker::ContainerCliBackend::gvisor(
            container_image(config),
        )))),
        SandboxKind::Firecracker => Ok(Some(Box::new(
            super::docker::ContainerCliBackend::firecracker(container_image(config)),
        ))),
        SandboxKind::Gondolin => Ok(Some(Box::new(super::gondolin::GondolinBackend::new()))),
        SandboxKind::OpenSandbox => {
            // The documented default is kept, but never silently: the user
            // asked for a remote sandbox, and routing every command to
            // whatever listens on localhost:8080 must be visible up front
            // rather than surface later as "Failed to reach OpenSandbox".
            let base_url = config.sandbox_url.clone().unwrap_or_else(|| {
                tracing::warn!(
                    "sandbox_backend = \"opensandbox\" but sandbox_url is unset; \
                     defaulting to http://localhost:8080 — set sandbox_url explicitly"
                );
                "http://localhost:8080".to_string()
            });
            let api_key = config.sandbox_api_key.clone();
            let backend = super::opensandbox::OpenSandboxBackend::new(base_url, api_key, 30)?;
            Ok(Some(Box::new(backend)))
        }
    }
}

/// The `[sandbox.docker] image` value, or the documented default. Shared by
/// every container-family id (docker / gvisor / firecracker).
fn container_image(config: &Config) -> String {
    config
        .sandbox
        .as_ref()
        .and_then(|sandbox| sandbox.docker.as_ref())
        .and_then(|docker| docker.image.as_deref())
        .map(str::trim)
        .filter(|image| !image.is_empty())
        .unwrap_or(super::docker::DEFAULT_IMAGE)
        .to_string()
}

/// Whether the filesystem holding `dir` folds file-name case, probed from
/// the host (the host mount exposes the host's semantics). `None` when the
/// probe itself could not run.
pub(super) fn directory_folds_case(dir: &Path) -> Option<bool> {
    let probe = dir.join(format!("__codesmith_case_probe_{}", std::process::id()));
    std::fs::write(&probe, b"").ok()?;
    let folded = dir
        .join(format!("__CODESMITH_CASE_PROBE_{}", std::process::id()))
        .exists();
    let _ = std::fs::remove_file(&probe);
    Some(folded)
}

/// The refusal's whole decision, apart from the filesystem: a protected entry
/// exists inside a writable root, and the filesystem is known to fold case.
/// An inconclusive probe does not refuse.
fn case_variant_escapes(protected: bool, folds_case: Option<bool>) -> bool {
    protected && folds_case == Some(true)
}

/// Refuse a `WorkspaceWrite` run that re-mounts a protected entry on a
/// case-folding filesystem: the `:ro` mount point is one spelling of the
/// name, and `echo PWNED > agents.md` reaches the same host file as
/// `AGENTS.md` through the writable workspace mount. A mount table cannot
/// express "this file, any spelling" — fail closed instead of claiming a
/// protection the backend does not deliver. `backend` names the refusing
/// backend in the message.
pub(super) fn refuse_case_variant_escape(
    backend: &str,
    policy: &SandboxPolicy,
    cwd: &Path,
) -> Result<()> {
    let SandboxPolicy::WorkspaceWrite { .. } = policy else {
        return Ok(());
    };
    let protected = policy
        .get_writable_roots(cwd)
        .iter()
        .flat_map(|root| root.read_only_subpaths.iter())
        .any(|subpath| subpath.exists());
    if case_variant_escapes(protected, directory_folds_case(cwd)) {
        bail!(
            "SANDBOX_UNAVAILABLE: the {backend} backend cannot keep read-only control-plane files \
             read-only on a case-insensitive host filesystem (a case variant of a protected name \
             reaches the same file through the workspace mount); use the local sandbox backend, \
             or run from a case-sensitive volume"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with(toml: &str) -> Config {
        toml::from_str(toml).expect("test config")
    }

    fn workspace_write() -> SandboxPolicy {
        SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![],
            network_access: false,
            exclude_tmpdir: true,
            exclude_slash_tmp: true,
        }
    }

    /// The decision on its own, so it is exercised on a case-sensitive host
    /// too (the probe test below is refused only where the filesystem folds).
    #[test]
    fn a_protected_entry_on_a_case_folding_filesystem_is_refused() {
        assert!(case_variant_escapes(true, Some(true)));
        assert!(
            !case_variant_escapes(true, Some(false)),
            "a case-sensitive filesystem keeps the read-only mount's protection"
        );
        assert!(
            !case_variant_escapes(true, None),
            "an inconclusive probe does not refuse"
        );
        assert!(
            !case_variant_escapes(false, Some(true)),
            "no protected entry, nothing to lose"
        );
    }

    /// Against a real directory: a read-only re-mount protects one spelling
    /// of a name, so a `WorkspaceWrite` run with a protected file is refused
    /// on a case-folding filesystem (probed, not assumed); nothing else
    /// changes.
    #[test]
    fn protected_file_on_a_case_folding_filesystem_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("AGENTS.md"), "guidance").expect("write");
        let folded = directory_folds_case(tmp.path()).expect("the probe runs");
        // The probe is the refusal's input AND this test's expectation, so
        // pin it against the filesystem first: a probe that under-reports
        // (says "case-sensitive" on a folding volume) would otherwise flip
        // the expectation to "not refused" and pass on the fail-open side.
        assert_eq!(
            folded,
            tmp.path().join("agents.md").exists(),
            "the probe agrees with the filesystem about case folding"
        );

        assert!(
            refuse_case_variant_escape("container", &SandboxPolicy::ReadOnly, tmp.path()).is_ok()
        );
        let outcome = refuse_case_variant_escape("container", &workspace_write(), tmp.path());
        assert_eq!(
            outcome.is_err(),
            folded,
            "refused exactly where a case variant would reach the file"
        );
        if folded {
            let err = outcome.unwrap_err().to_string();
            assert!(err.starts_with("SANDBOX_UNAVAILABLE"), "{err}");
            assert!(
                err.contains("the container backend cannot keep read-only control-plane files"),
                "{err}"
            );
        }
        std::fs::remove_file(tmp.path().join("AGENTS.md")).expect("remove");
        assert!(
            refuse_case_variant_escape("container", &workspace_write(), tmp.path()).is_ok(),
            "no protected file, nothing to lose"
        );
    }

    #[test]
    fn unknown_backend_fails_loud_with_the_full_id_set() {
        let err = create_backend(&config_with("sandbox_backend = \"opensandbox2\"\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown sandbox_backend"), "{err}");
        for id in [
            "none",
            "docker",
            "gvisor",
            "firecracker",
            "gondolin",
            "opensandbox",
        ] {
            assert!(err.contains(id), "message must list {id}: {err}");
        }
    }

    #[test]
    fn backend_requires_the_sandbox_runtime_enabled() {
        let err = create_backend(&config_with(
            "sandbox_backend = \"docker\"\n[sandbox]\nenabled = false\n",
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("sandbox runtime is disabled"), "{err}");
        assert!(err.contains("preset all/experiment"), "{err}");

        // With the runtime on — explicitly or by default — construction
        // proceeds as before.
        assert!(
            create_backend(&config_with("sandbox_backend = \"docker\"\n"))
                .unwrap()
                .is_some()
        );
        assert!(
            create_backend(&config_with(
                "sandbox_backend = \"docker\"\n[sandbox]\nenabled = true\n"
            ))
            .unwrap()
            .is_some()
        );
        // "none" stays a no-op even with the runtime disabled.
        assert!(
            create_backend(&config_with(
                "sandbox_backend = \"none\"\n[sandbox]\nenabled = false\n"
            ))
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn kind_parse_accepts_the_documented_aliases() {
        use SandboxKind::{Docker, Firecracker, Gvisor, None as NoneKind, OpenSandbox};
        assert_eq!(SandboxKind::parse("docker"), Some(Docker));
        assert_eq!(SandboxKind::parse("gvisor"), Some(Gvisor));
        assert_eq!(SandboxKind::parse("runsc"), Some(Gvisor));
        assert_eq!(SandboxKind::parse("firecracker"), Some(Firecracker));
        assert_eq!(SandboxKind::parse("kata-fc"), Some(Firecracker));
        assert_eq!(SandboxKind::parse("opensandbox"), Some(OpenSandbox));
        assert_eq!(SandboxKind::parse("none"), Some(NoneKind));
        assert_eq!(SandboxKind::parse("bogus"), None);
    }

    #[test]
    fn container_ids_construct_with_distinct_capability_claims() {
        for (backend, id, linux_only) in [
            (
                create_backend(&config_with(
                    "sandbox_backend = \"docker\"\n[sandbox.docker]\nimage = \"debian:12\"\n",
                ))
                .unwrap()
                .expect("docker backend"),
                "docker",
                false,
            ),
            (
                create_backend(&config_with("sandbox_backend = \"gvisor\"\n"))
                    .unwrap()
                    .expect("gvisor backend"),
                "gvisor",
                true,
            ),
            (
                create_backend(&config_with("sandbox_backend = \"kata-fc\"\n"))
                    .unwrap()
                    .expect("firecracker backend via alias"),
                "firecracker",
                true,
            ),
        ] {
            assert_eq!(backend.id(), id);
            assert_eq!(backend.capabilities().requires_linux_host, linux_only);
            // Construction is cheap: no daemon probe happens here (that is
            // prepare(), at engine build).
            assert!(backend.task_plane().is_some());
        }
    }
}
