//! Local VM image storage inspection and sparse disk provisioning under
//! `~/.local/share/glyph-appbox/` (strictly outside git repositories).

use std::fs;
use std::path::PathBuf;

use serde::Serialize;

use crate::config::AppBoxConfig;
use crate::lifecycle::create_sparse_raw_disk;

/// Inventory of local VM images under `~/.local/share/glyph-appbox/`.
#[derive(Clone, Debug, Serialize)]
pub struct ImageInventory {
    pub data_dir: PathBuf,
    pub kernel_path: PathBuf,
    pub kernel_present: bool,
    pub rootfs_path: PathBuf,
    pub rootfs_present: bool,
    pub overlay_path: PathBuf,
    pub overlay_present: bool,
    pub golden_save_path: PathBuf,
    pub golden_checkpoint_present: bool,
    pub spike_dir: PathBuf,
    pub spike_kernel_present: bool,
    pub spike_initrd_present: bool,
}

/// Inspect local VM image files under `cfg.resolved_data_dir()`.
pub fn inspect_images(cfg: &AppBoxConfig) -> Result<ImageInventory, String> {
    let data_dir = cfg.resolved_data_dir()?;
    let kernel_path = cfg.resolved_kernel_path()?;
    let rootfs_path = cfg.resolved_rootfs_path()?;
    let overlay_path = cfg.resolved_overlay_path()?;
    let golden_save_path = cfg.resolved_golden_save_path()?;
    let golden_manifest_path = cfg.resolved_golden_manifest_path()?;
    let spike_dir = cfg.resolved_spike_dir()?;

    Ok(ImageInventory {
        data_dir,
        kernel_present: kernel_path.is_file(),
        kernel_path,
        rootfs_present: rootfs_path.is_file(),
        rootfs_path,
        overlay_present: overlay_path.is_file(),
        overlay_path,
        golden_checkpoint_present: golden_save_path.is_file() && golden_manifest_path.is_file(),
        golden_save_path,
        spike_kernel_present: spike_dir.join("Image").is_file(),
        spike_initrd_present: spike_dir.join("initrd.cpio.gz").is_file(),
        spike_dir,
    })
}

/// Ensure `~/.local/share/glyph-appbox/` (and optional sparse overlay disk) exists.
pub fn init_data_dir(
    cfg: &AppBoxConfig,
    overlay_mib: Option<u64>,
) -> Result<ImageInventory, String> {
    let data_dir = cfg.resolved_data_dir()?;
    fs::create_dir_all(&data_dir)
        .map_err(|e| format!("failed creating {}: {e}", data_dir.display()))?;
    let spike_dir = cfg.resolved_spike_dir()?;
    fs::create_dir_all(&spike_dir)
        .map_err(|e| format!("failed creating {}: {e}", spike_dir.display()))?;
    if let Some(mib) = overlay_mib {
        let overlay = cfg.resolved_overlay_path()?;
        if !overlay.exists() {
            create_sparse_raw_disk(&overlay, mib * 1024 * 1024)
                .map_err(|e| format!("failed creating overlay {}: {e}", overlay.display()))?;
        }
    }
    inspect_images(cfg)
}
