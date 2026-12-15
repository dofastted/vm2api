//! The image a KVM runner is (re)created from — DIFFERENCES.md D11 at the
//! execution layer.
//!
//! [`crate::recreate::replacement_image`] decides *which* image: the pin
//! (`vm.machine.kvm_image_id`), else — for an unpinned runner that is being
//! replaced — the old runner's image ID, unless the driver verified that the
//! catalog tag carries the slot's base (`overlay.id`). This module makes that
//! choice safe to execute: the chosen image ID must exist on this host
//! (`GET /images/{id}/json`), and when it does not — or the old runner's ID
//! is unknown — the start stops with an error. It never falls back to the
//! mutable catalog tag and never pulls: a tag that moved to a new base makes
//! `kin-kvm-entry` recreate `kvm/disk.qcow2` (guest disk wiped).
//!
//! Docker slots and brand-new runners (no previous container) keep Node's
//! behaviour (catalog tag; the caller pulls it).

use crate::docker_api::{DockerApi, DockerError};
use crate::env::SlotEnv;
use crate::jscompat_local::json::JsValue;
use crate::kind::is_kvm_runtime;
use crate::naming::{InspectInfo, is_sha256_image_id};
use crate::recreate::replacement_image;
use crate::spec::{ImageChoice, ImageSource};

/// Why a runner must not be created.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RunnerImageError {
    /// The image ID of the runner being replaced is gone from this host (pruned,
    /// re-pulled, other host): only the same base keeps the guest disk.
    #[error(
        "refusing to recreate the KVM runner: its image {image} is not on this host (the catalog tag could rebuild the guest disk)"
    )]
    InheritedImageMissing { image: String },
    /// An unpinned runner is being replaced but its image ID is unknown.
    #[error(
        "refusing to recreate the KVM runner: the old runner's image ID is unknown (the catalog tag could rebuild the guest disk)"
    )]
    OldImageUnknown,
    /// `vm.machine.kvm_image_id` is not on this host.
    #[error("the slot's pinned KVM image {image} is not on this host")]
    PinnedImageMissing { image: String },
    #[error("docker: {0}")]
    Docker(DockerError),
}

async fn require_local<D: DockerApi>(api: &D, image: &str) -> Result<bool, RunnerImageError> {
    match api.image_id(image).await {
        Ok(Some(id)) => Ok(id == image),
        Ok(None) | Err(DockerError::NotFound) => Ok(false),
        Err(e) => Err(RunnerImageError::Docker(e)),
    }
}

/// The image to create the runner from, verified to be on this host.
///
/// * `old` — the runner being replaced (`None`: no previous container);
/// * `catalog_base_matches_overlay` — the driver's check that the catalog tag's
///   `/opt/kin-kvm/base.id` equals the slot's `kvm/overlay.id` (`Some(true)` only).
pub async fn resolve_runner_image<D: DockerApi>(
    api: &D,
    vm: &JsValue,
    env: &SlotEnv,
    old: Option<&InspectInfo>,
    catalog_base_matches_overlay: Option<bool>,
) -> Result<ImageChoice, RunnerImageError> {
    let choice = replacement_image(vm, env, old, catalog_base_matches_overlay);
    if !is_kvm_runtime(vm) {
        return Ok(choice);
    }
    match choice.source {
        ImageSource::Pinned => {
            if !require_local(api, &choice.image).await? {
                return Err(RunnerImageError::PinnedImageMissing {
                    image: choice.image,
                });
            }
        }
        ImageSource::InheritedFromRunner => {
            if !is_sha256_image_id(&choice.image) || !require_local(api, &choice.image).await? {
                return Err(RunnerImageError::InheritedImageMissing {
                    image: choice.image,
                });
            }
        }
        // `replacement_image` fell back to the tag although a runner is being replaced
        // and nobody verified the tag's base: the old image ID was missing or invalid.
        ImageSource::Catalog if old.is_some() && catalog_base_matches_overlay != Some(true) => {
            return Err(RunnerImageError::OldImageUnknown);
        }
        ImageSource::Catalog => {}
    }
    Ok(choice)
}
