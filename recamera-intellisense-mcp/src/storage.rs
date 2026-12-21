//! High-level storage orchestration. HTTP details live in `api::storage`.

use anyhow::{bail, Result};
use std::time::{Duration, Instant};

use crate::api::storage as api_storage;
use crate::api_client::ApiClient;
use crate::types::{DeviceRecord, StorageSlot};

// MARK: Constants

const DEFAULT_INTERNAL_DEV_PATH: &str = "/dev/mmcblk0p8";
const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_INTERVAL: Duration = Duration::from_millis(500);

// MARK: Public entry point

fn is_trigger_recording_slot(slot: &StorageSlot) -> bool {
    !slot.internal && slot.dev_path != DEFAULT_INTERNAL_DEV_PATH
}

/// Make sure a non-internal storage slot is enabled and configured with quota
/// rotation for trigger recording. Standalone capture does not use this helper
/// and retains its own internal-storage fallback.
pub async fn ensure_storage(client: &ApiClient, device: &DeviceRecord) -> Result<()> {
    let slots = api_storage::get_status(client, device).await?;

    if !slots
        .iter()
        .any(|s| is_trigger_recording_slot(s) && s.enabled)
    {
        let default = slots
            .iter()
            .find(|s| is_trigger_recording_slot(s) && s.selected)
            .or_else(|| slots.iter().find(|s| is_trigger_recording_slot(s)))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "no non-internal storage slot found for trigger recording; \
                     provision a non-internal storage slot, then call set_storage_slot"
                )
            })?
            .clone();
        api_storage::set_selection(client, device, &default.dev_path, "").await?;
        wait_until_ready(client, device, &default.dev_path, DEFAULT_READY_TIMEOUT).await?;
        api_storage::control_config(client, device, &default.dev_path, -1, true).await?;
        return Ok(());
    }

    for slot in slots
        .iter()
        .filter(|s| is_trigger_recording_slot(s) && s.enabled && !s.quota_rotate)
    {
        api_storage::control_config(client, device, &slot.dev_path, slot.quota_limit_bytes, true)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(dev_path: &str, internal: bool) -> StorageSlot {
        StorageSlot {
            dev_path: dev_path.to_string(),
            mount_path: String::new(),
            removable: !internal,
            internal,
            label: None,
            uuid: None,
            fs_type: None,
            selected: false,
            enabled: false,
            syncing: false,
            writing: false,
            rotating: false,
            state_code: 0,
            state: String::new(),
            size_bytes: 0,
            free_bytes: 0,
            quota_min_recommend_bytes: 0,
            quota_preserved_bytes: 0,
            quota_used_bytes: None,
            quota_limit_bytes: -1,
            quota_rotate: true,
            data_dir: String::new(),
        }
    }

    #[test]
    fn trigger_recording_rejects_internal_slots() {
        assert!(!is_trigger_recording_slot(&slot(
            DEFAULT_INTERNAL_DEV_PATH,
            false
        )));
        assert!(!is_trigger_recording_slot(&slot("/dev/sda1", true)));
        assert!(is_trigger_recording_slot(&slot("/dev/sda1", false)));
    }
}

// MARK: Helpers

async fn wait_until_ready(
    client: &ApiClient,
    device: &DeviceRecord,
    dev_path: &str,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let slots = api_storage::get_status(client, device).await?;
        if let Some(s) = slots.iter().find(|s| s.dev_path == dev_path) {
            if s.enabled && s.is_configured() {
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "timeout waiting for slot '{}' to become enabled + configured",
                dev_path
            );
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}
