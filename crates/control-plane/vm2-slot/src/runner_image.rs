//! Never fall back to the mutable catalog tag or pull when replacing a KVM runner:
//! a moved tag makes `kin-kvm-entry` wipe and recreate `kvm/disk.qcow2`.

use crate::docker_api::{DockerApi, DockerError};
use crate::env::SlotEnv;
use crate::jscompat_local::json::JsValue;
use crate::kind::is_kvm_runtime;
use crate::naming::{InspectInfo, is_sha256_image_id};
use crate::recreate::replacement_image;
use crate::spec::{ImageChoice, ImageSource};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RunnerImageError {
    #[error(
        "refusing to recreate the KVM runner: its image {image} is not on this host (the catalog tag could rebuild the guest disk)"
    )]
    InheritedImageMissing { image: String },
    #[error(
        "refusing to recreate the KVM runner: the old runner's image ID is unknown (the catalog tag could rebuild the guest disk)"
    )]
    OldImageUnknown,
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
        ImageSource::Catalog if old.is_some() && catalog_base_matches_overlay != Some(true) => {
            return Err(RunnerImageError::OldImageUnknown);
        }
        ImageSource::Catalog => {}
    }
    Ok(choice)
}
