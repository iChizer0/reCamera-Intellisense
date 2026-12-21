use std::sync::Arc;
use tokio::sync::RwLock;

use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::*,
    tool, tool_handler, tool_router, ServerHandler,
};

use crate::api::{
    acoustic as api_acoustic, apps as api_apps, backup as api_backup, capture as api_capture,
    clock as api_clock, daemon as api_daemon, gpio as api_gpio, image as api_image,
    notify as api_notify, rule as api_rule, storage as api_storage, system as api_system,
    video as api_video,
};
use crate::api_client::ApiClient;
use crate::detection;
use crate::device_store::DeviceStore;
use crate::records::{self, RelayCache};
use crate::types::*;
use crate::util::mime_from_ext;

// MARK: Helpers

macro_rules! try_tool {
    ($result:expr) => {
        match $result {
            Ok(val) => val,
            Err(e) => return Ok(CallToolResult::error(vec![Content::text(format!("{e}"))])),
        }
    };
}

fn validate_not_empty(value: &str, field: &str) -> anyhow::Result<()> {
    anyhow::ensure!(!value.trim().is_empty(), "'{field}' must not be empty.");
    Ok(())
}

fn validate_token(token: &str) -> anyhow::Result<()> {
    if token.chars().any(|c| c.is_whitespace()) {
        anyhow::bail!("Token must not contain whitespace; leave empty for local/trusted devices.");
    }
    Ok(())
}

fn text_result(text: &str) -> CallToolResult {
    CallToolResult::success(vec![Content::text(text)])
}

fn json_result<T: serde::Serialize>(value: &T) -> anyhow::Result<CallToolResult> {
    let json = serde_json::to_string_pretty(value)?;
    Ok(CallToolResult::success(vec![Content::text(json)]))
}

const MAX_INLINE_BYTES: usize = 5 * 1024 * 1024;

fn b64(bytes: &[u8]) -> String {
    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
}

fn render_bytes(path: &str, bytes: Vec<u8>, url_hint: Option<&str>) -> CallToolResult {
    let mime = mime_from_ext(path);
    if mime.starts_with("video/") {
        return text_result(&format!(
            "File '{}' is a video ({}). Video files are too large for inline transfer.{}",
            path,
            mime,
            url_hint
                .map(|u| format!(" Direct URL: {u}"))
                .unwrap_or_default()
        ));
    }
    if bytes.len() > MAX_INLINE_BYTES {
        return text_result(&format!(
            "File '{}' is {:.1} MB which is too large for inline transfer.{}",
            path,
            bytes.len() as f64 / (1024.0 * 1024.0),
            url_hint
                .map(|u| format!(" Direct URL: {u}"))
                .unwrap_or_default()
        ));
    }
    if mime.starts_with("image/") {
        return CallToolResult::success(vec![Content::image(b64(&bytes), mime)]);
    }
    if mime.starts_with("text/") || mime == "application/json" || mime == "application/xml" {
        return match String::from_utf8(bytes) {
            Ok(text) => CallToolResult::success(vec![Content::text(text)]),
            Err(e) => {
                let raw = e.into_bytes();
                CallToolResult::success(vec![Content::text(format!(
                    "File '{}' (not valid UTF-8, {} bytes, base64-encoded):\n{}",
                    path,
                    raw.len(),
                    b64(&raw)
                ))])
            }
        };
    }
    CallToolResult::success(vec![Content::text(format!(
        "File '{}' ({}, {} bytes, base64-encoded):\n{}",
        path,
        mime,
        bytes.len(),
        b64(&bytes)
    ))])
}

// MARK: Server

#[derive(Clone)]
pub struct ReCameraServer {
    store: Arc<RwLock<DeviceStore>>,
    client: Arc<ApiClient>,
    relay_cache: RelayCache,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl ReCameraServer {
    pub fn new(store: DeviceStore, client: ApiClient) -> Self {
        Self {
            store: Arc::new(RwLock::new(store)),
            client: Arc::new(client),
            relay_cache: RelayCache::new(),
            tool_router: Self::tool_router(),
        }
    }

    // MARK: Device management

    #[tool(
        description = "Detect a reCamera device by probing its IP/host for HTTP/HTTPS API. Returns a structured result: {detected: bool, host: string, port: number, protocol: string, allow_unsecured: bool, hint?: string}. Tries HTTPS (validated), HTTPS (self-signed), then HTTP.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn detect_local_device(
        &self,
        Parameters(params): Parameters<DetectLocalDeviceParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let host = params.host.trim();
        try_tool!(validate_not_empty(host, "host"));
        let token = params.token.as_deref().unwrap_or("").trim();
        try_tool!(validate_token(token));
        let result = try_tool!(self.client.detect_device(host, params.port, token).await);
        let payload = if let Some(d) = result {
            serde_json::json!({
                "detected": true,
                "host": d.host,
                "port": d.port,
                "protocol": d.protocol,
                "allow_unsecured": d.allow_unsecured,
            })
        } else {
            serde_json::json!({
                "detected": false,
                "host": host,
                "hint": format!(
                    "No reCamera API found at {host}{} over HTTPS (validated or self-signed) or HTTP. Verify the device is powered on and reachable.",
                    params.port.map(|p| format!(":{p}")).unwrap_or_default()
                ),
            })
        };
        Ok(try_tool!(json_result(&payload)))
    }

    #[tool(
        description = "Register (add) a new reCamera device. Connectivity is tested before saving.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn add_device(
        &self,
        Parameters(params): Parameters<AddDeviceParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let name = params.name.trim();
        let host = params.host.trim();
        let token = params.token.trim();
        try_tool!(validate_not_empty(name, "name"));
        try_tool!(validate_not_empty(host, "host"));
        try_tool!(validate_token(token));
        let protocol = params.protocol.unwrap_or(Protocol::Http);
        let allow_unsecured = params.allow_unsecured.unwrap_or(false);
        try_tool!(
            self.client
                .test_connection(host, token, protocol.as_str(), allow_unsecured, params.port)
                .await
        );
        let mut store = self.store.write().await;
        try_tool!(
            store
                .add_device(
                    name,
                    host,
                    token,
                    protocol.as_str(),
                    allow_unsecured,
                    params.port
                )
                .await
        );
        Ok(text_result(&format!(
            "Device '{}' added successfully.",
            name
        )))
    }

    #[tool(
        description = "Update an existing reCamera device's credentials. Connectivity is re-tested only when network-relevant fields change.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn update_device(
        &self,
        Parameters(params): Parameters<UpdateDeviceParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device_name = params.device_name.trim();
        try_tool!(validate_not_empty(device_name, "device_name"));
        let new_host = params.host.as_deref().map(str::trim);
        let new_token = params.token.as_deref().map(str::trim);
        if let Some(token) = new_token {
            try_tool!(validate_token(token));
        }
        let (host, token, protocol, allow_unsecured, port, must_reprobe) = {
            let store = self.store.read().await;
            let existing = match store.get_device(device_name) {
                Some(d) => d,
                None => {
                    return Ok(CallToolResult::error(vec![Content::text(format!(
                        "Device '{}' not found. Use list_devices to see registered profiles.",
                        device_name
                    ))]))
                }
            };
            let host_changed = new_host.is_some_and(|h| h != existing.host);
            let token_changed = new_token.is_some_and(|t| t != existing.token);
            let proto_changed = params
                .protocol
                .as_ref()
                .is_some_and(|p| p.as_str() != existing.protocol);
            let port_changed = matches!(params.port, Some(p) if Some(p) != existing.port);
            let unsec_changed = params
                .allow_unsecured
                .is_some_and(|u| u != existing.allow_unsecured);
            let host = new_host
                .map(|h| h.to_string())
                .unwrap_or(existing.host.clone());
            let token = new_token
                .map(|t| t.to_string())
                .unwrap_or(existing.token.clone());
            let protocol = params
                .protocol
                .map(|p| p.as_str().to_string())
                .unwrap_or(existing.protocol);
            let allow_unsecured = params.allow_unsecured.unwrap_or(existing.allow_unsecured);
            let port = params.port.or(existing.port);
            let must_reprobe =
                host_changed || token_changed || proto_changed || port_changed || unsec_changed;
            (host, token, protocol, allow_unsecured, port, must_reprobe)
        };
        if must_reprobe {
            try_tool!(
                self.client
                    .test_connection(&host, &token, &protocol, allow_unsecured, port)
                    .await
            );
        }
        let mut store = self.store.write().await;
        try_tool!(
            store
                .replace_device(device_name, &host, &token, &protocol, allow_unsecured, port)
                .await
        );
        Ok(text_result(&format!(
            "Device '{}' updated successfully.",
            device_name
        )))
    }

    #[tool(
        description = "Remove a registered reCamera device.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn remove_device(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device_name = params.device_name.trim();
        try_tool!(validate_not_empty(device_name, "device_name"));
        let mut store = self.store.write().await;
        if store.remove_device(device_name).await {
            Ok(text_result(&format!(
                "Device '{}' removed successfully.",
                device_name
            )))
        } else {
            Ok(CallToolResult::error(vec![Content::text(format!(
                "Device '{}' not found.",
                device_name
            ))]))
        }
    }

    #[tool(
        description = "Get the connection credentials of a registered reCamera device.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn get_device(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device_name = params.device_name.trim();
        try_tool!(validate_not_empty(device_name, "device_name"));
        let store = self.store.read().await;
        match store.get_device(device_name) {
            Some(device) => Ok(try_tool!(json_result(&device))),
            None => Ok(CallToolResult::error(vec![Content::text(format!(
                "Device '{}' not found.",
                device_name
            ))])),
        }
    }

    #[tool(
        description = "List all registered reCamera devices sorted by name.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_devices(&self) -> Result<CallToolResult, ErrorData> {
        let store = self.store.read().await;
        Ok(try_tool!(json_result(&store.list_devices())))
    }

    // MARK: System

    #[tool(
        description = "Get device identity: serial_number, firmware_version, sensor_model, base_plate_model.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_device_info(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let info = try_tool!(api_system::get_device_info(&self.client, &device).await);
        Ok(try_tool!(json_result(&info)))
    }

    #[tool(
        description = "Get CPU/NPU/memory/storage utilisation (0-100) with totals in GB.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_resource_info(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let info = try_tool!(api_system::get_resource_info(&self.client, &device).await);
        Ok(try_tool!(json_result(&info)))
    }

    #[tool(
        description = "Get the device clock, timezone, and NTP configuration.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_system_time(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let info = try_tool!(api_system::get_system_time(&self.client, &device).await);
        Ok(try_tool!(json_result(&info)))
    }

    #[tool(
        description = "Set the device clock / timezone / NTP config, then re-read and verify. \
        method='ntp' keeps/overrides the NTP server and triggers an immediate device-side sync; \
        method='manual' sets the clock to `timestamp` (default: now). `timezone` is an IANA name \
        like 'Asia/Shanghai' (omit to keep current). Note: the firmware reports success even when \
        it silently rejects an unknown timezone — this tool re-reads the device and turns such a \
        silent rejection into a loud error. Prefer `sync_system_time` for 'fix the clock' requests.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn set_system_time(
        &self,
        Parameters(params): Parameters<SetSystemTimeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let out = try_tool!(
            api_system::set_system_time(
                &self.client,
                &device,
                api_system::SetSystemTimeArgs {
                    method: params.method,
                    timezone: params.timezone,
                    timestamp: params.timestamp,
                    ntp_server: params.ntp_server,
                    ntp_port: params.ntp_port,
                },
            )
            .await
        );
        Ok(try_tool!(json_result(&out)))
    }

    #[tool(
        description = "Discover the device's timezone from clock-independent evidence — no changes. \
        Sources: plain-HTTP geo-IP (works even when the device clock is wrong, because TLS is not \
        involved), WiFi 802.11d country beacons majority-voted (only when running on the camera), \
        and DHCP RFC 4833 options 100/101 (opt-in, on-camera, DHCP interfaces only). Returns \
        `suggested_timezone`, the per-source evidence, and `needs_user_confirmation` — when that is \
        true (conflicting or host-side-only evidence), present the candidates and ASK THE USER \
        instead of guessing.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn probe_timezone(
        &self,
        Parameters(params): Parameters<ProbeTimezoneParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let out = try_tool!(
            api_clock::probe_timezone(
                &self.client,
                &device,
                params.dhcp_probe,
                params.geoip_url.as_deref(),
            )
            .await
        );
        Ok(try_tool!(json_result(&out)))
    }

    #[tool(
        description = "Fix the device clock (and optionally the timezone) in one bounded call — the \
        answer to 'please fix the device time'. Fixing the clock never requires knowing the \
        timezone first: the reference time is measured via SNTP, then plain-HTTP Date headers, then \
        the host clock when this server runs off-camera — never the camera's own suspect clock. \
        method='auto' uses NTP when reachable, else a manual stopgap (and re-arms NTP afterwards so \
        the device self-heals). timezone='auto' (default) applies probe evidence only when \
        unambiguous ('keep' leaves the current timezone untouched); conflicting evidence fixes \
        the clock anyway and asks the user about the timezone. When the result has \
        `needs_user_help`, relay `ask_user` to the user — do not retry-loop.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn sync_system_time(
        &self,
        Parameters(params): Parameters<SyncSystemTimeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let timezone = match params.timezone.as_deref() {
            Some("auto") | None => Some("auto"),
            Some("keep") => None,
            other => other,
        };
        let out = try_tool!(
            api_clock::sync_system_time(
                &self.client,
                &device,
                timezone,
                params.method.as_deref().unwrap_or("auto"),
                params.ntp_server.as_deref(),
                params.tolerance_s.unwrap_or(120),
                params.wait_s.unwrap_or(15),
                params.reference_unix,
                params.dhcp_probe,
                params.dry_run,
            )
            .await
        );
        Ok(try_tool!(json_result(&out)))
    }

    #[tool(
        description = "Reboot the device. Disruptive: all streams, captures, and sessions drop. Requires confirm=true.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn reboot_device(
        &self,
        Parameters(params): Parameters<RebootDeviceParams>,
    ) -> Result<CallToolResult, ErrorData> {
        try_tool!(crate::api::require_confirm(params.confirm, "reboot device"));
        let device = try_tool!(self.resolve(&params.device_name).await);
        try_tool!(api_system::reboot_device(&self.client, &device).await);
        Ok(text_result("Reboot command accepted."))
    }

    // MARK: Image (ISP)

    #[tool(
        description = "Get the full ISP config: video_adjustment, night_to_day, and 3 scene profiles (adjustment, exposure, backlight, white_balance, enhancement).",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_image_settings(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let info = try_tool!(api_image::get_settings(&self.client, &device).await);
        Ok(try_tool!(json_result(&info)))
    }

    #[tool(
        description = "Merge a partial 'values' object into one ISP section (read-modify-write), then re-read it as proof of application. Sections: video_adjustment, night_to_day, adjustment, exposure, backlight, white_balance, enhancement. For profile sections, scene_id (0/1/2) defaults to the profile the camera is currently using (night_to_day.profile_current) so writes take visible effect immediately; pass it explicitly to pre-configure an inactive profile. Validates ranges, enums, and the BLC/HDR/HLC mutual exclusion.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn set_image_settings(
        &self,
        Parameters(params): Parameters<SetImageSettingsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let out = try_tool!(
            api_image::set_settings(
                &self.client,
                &device,
                params.section.trim(),
                &params.values,
                params.scene_id
            )
            .await
        );
        Ok(try_tool!(json_result(&out)))
    }

    // MARK: Detection

    #[tool(
        description = "Discover installed vision models and their exact case-sensitive labels before planning detection. Match user intent to actual labels; never assume parcel/box detection, identity, or plate OCR. Vehicle detection is not OCR. Pair with get_record_sources for source/ROI support.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_detection_models_info(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let models = try_tool!(detection::get_detection_models_info(&self.client, &device).await);
        Ok(try_tool!(json_result(&models)))
    }

    #[tool(
        description = "Get the currently active detection model. Returns null if detection is disabled.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_detection_model(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let model = try_tool!(detection::get_detection_model(&self.client, &device).await);
        Ok(try_tool!(json_result(&model)))
    }

    #[tool(
        description = "Set the single shared active vision model by model_id or model_name (provide exactly one, discovered via get_detection_models_info). This can affect existing tasks; obtain permission before changing shared state and read back with get_detection_model before claiming verification.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn set_detection_model(
        &self,
        Parameters(params): Parameters<SetDetectionModelParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        try_tool!(
            detection::set_detection_model(
                &self.client,
                &device,
                params.model_id,
                params.model_name.as_deref()
            )
            .await
        );
        Ok(text_result("Detection model set successfully."))
    }

    #[tool(
        description = "Get the currently active sound-event detection (acoustic) model. AcousticsLab is stopped by default; start_app app_id=acousticslab and poll list_apps before sound discovery/rules. Returns null while stopped or if no model is active. Use its labels in an inference_set rule with source_filter=['acousticslab'].",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_active_acoustic_model(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let model = try_tool!(api_acoustic::get_active_model(&self.client, &device).await);
        Ok(try_tool!(json_result(&model)))
    }

    #[tool(
        description = "Get the current detection schedule. Returns null if disabled.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_detection_schedule(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let schedule = try_tool!(detection::get_detection_schedule(&self.client, &device).await);
        Ok(try_tool!(json_result(&schedule)))
    }

    #[tool(
        description = "Set recurring weekly detection windows (equivalent to set_schedule_rule). Use null/empty to disable. Time format: 'Day HH:MM:SS'. This is not a one-shot task lifetime: external deterministic code must enforce relative requests such as 'next 20 minutes' and task cancellation.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn set_detection_schedule(
        &self,
        Parameters(params): Parameters<SetDetectionScheduleParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        try_tool!(
            detection::set_detection_schedule(&self.client, &device, params.schedule.as_deref())
                .await
        );
        Ok(text_result("Detection schedule set successfully."))
    }

    #[tool(
        description = "Get current detection rules. Empty if prerequisites are not met or trigger is not INFERENCE_SET.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_detection_rules(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let rules = try_tool!(detection::get_detection_rules(&self.client, &device).await);
        Ok(try_tool!(json_result(&rules)))
    }

    #[tool(
        description = "Install positive-match INFERENCE_SET recording rules, not a durable observation task. Rules without source_filter default to 'builtin'; use ['acousticslab'] for sound after explicitly starting AcousticsLab (stopped by default). Source ids and non-builtin labels are checked against get_record_sources; validate builtin vision labels against get_detection_models_info yourself. Auto-enables JPG writer and non-internal recording storage; internal /dev/mmcblk0p8 is rejected, while standalone capture is unaffected. ROI filters matches; debounce counts frames/hops, not seconds. No absence/entry/exit/exact-dwell semantics. Only one trigger is active: preserve unrelated tasks, obtain permission, read back, and test controlled events. External code must own scheduling/state/history/notifications.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn set_detection_rules(
        &self,
        Parameters(params): Parameters<SetDetectionRulesParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        try_tool!(detection::set_detection_rules(&self.client, &device, &params.rules).await);
        Ok(text_result(
            "Detection recording rules updated. This does not create a durable observation task; read back configuration and verify controlled events before claiming monitoring is active.",
        ))
    }

    #[tool(
        description = "Get retained positive-rule events in the inclusive RULE-time window; this is not durable history or an absence signal. Defaults are bounded (normally 500 visible results for 100 seconds), and restart/TTL/capacity can discard rows. Poll promptly with overlap; merge by uid_str/file_id_str because late FILE updates keep the original RULE timestamp. Persist IDs and evidence externally. Empty output means no retained matching row, not proof nothing happened.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_detection_events(
        &self,
        Parameters(params): Parameters<GetDetectionEventsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let events = try_tool!(
            detection::get_detection_events(
                &self.client,
                &device,
                params.start_unix_ms,
                params.end_unix_ms
            )
            .await
        );
        Ok(try_tool!(json_result(&events)))
    }

    #[tool(
        description = "Clear all cached detection events on a reCamera device. Irreversible but ungated by design: the buffer is transient telemetry that refills itself.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn clear_detection_events(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        try_tool!(detection::clear_detection_events(&self.client, &device).await);
        Ok(text_result("Detection events cleared."))
    }

    // MARK: Rule system

    #[tool(
        description = "Get low-level rule-system info: ready flag, last event, available GPIOs/TTYs, media state.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_rule_system_info(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let info = try_tool!(api_rule::get_info(&self.client, &device).await);
        Ok(try_tool!(json_result(&info)))
    }

    #[tool(
        description = "Get the global record configuration (rule enabled + writer format/interval).",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_record_config(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let cfg = try_tool!(api_rule::get_config(&self.client, &device).await);
        Ok(try_tool!(json_result(&cfg)))
    }

    #[tool(
        description = "Set the global record configuration. writer_format: MP4 | JPG | RAW. writer_interval_ms: 0 = continuous.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn set_record_config(
        &self,
        Parameters(params): Parameters<SetRuleConfigParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let cfg = RuleConfig {
            rule_enabled: params.rule_enabled,
            writer: WriterConfig {
                format: params.writer_format.as_str().to_string(),
                interval_ms: params.writer_interval_ms,
            },
        };
        try_tool!(api_rule::set_config(&self.client, &device, &cfg).await);
        Ok(text_result("Record config updated."))
    }

    #[tool(
        description = "Get the schedule rule. Returns null if disabled.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_schedule_rule(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let s = try_tool!(api_rule::get_schedule(&self.client, &device).await);
        Ok(try_tool!(json_result(&s)))
    }

    #[tool(
        description = "Set recurring weekly schedule windows (equivalent to set_detection_schedule). Use null/empty to disable. Time format: 'Day HH:MM:SS'. This does not enforce a one-shot relative duration or cancel an external observation task; deterministic external code owns those semantics.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn set_schedule_rule(
        &self,
        Parameters(params): Parameters<SetDetectionScheduleParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        try_tool!(api_rule::set_schedule(&self.client, &device, params.schedule.as_deref()).await);
        Ok(text_result("Schedule rule updated."))
    }

    #[tool(
        description = "List recording-rule sources (id, kind, running state, producible classes, supports_roi). Use ids for source_filter and validate app/acoustic labels against classes before compiling rules. For the builtin vision source, get exact labels from get_detection_models_info. ROI support filters positive matches only; it does not provide entry/exit/dwell semantics.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_record_sources(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let sources = try_tool!(api_rule::get_record_sources(&self.client, &device).await);
        Ok(try_tool!(json_result(&sources)))
    }

    #[tool(
        description = "Get the result-push (notify) configuration: mode (off/MQTT/HTTP/UART), channel settings, and payload templates. Passwords/tokens are redacted. Shared by built-in vision and AcousticsLab results.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_notify_config(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let cfg = try_tool!(api_notify::get_notify_config(&self.client, &device).await);
        Ok(try_tool!(json_result(&cfg)))
    }

    #[tool(
        description = "List App Center applications (installed apps plus firmware system apps like 'builtin' and 'acousticslab') with status, version, and description.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn list_apps(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let apps = try_tool!(api_apps::list_apps(&self.client, &device).await);
        Ok(try_tool!(json_result(&apps)))
    }

    #[tool(
        description = "Get an app's recent log lines (spans the rotated log; tail clamped to [1, 2000]).",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_app_logs(
        &self,
        Parameters(params): Parameters<GetAppLogsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let logs = try_tool!(
            api_apps::get_app_logs(&self.client, &device, &params.app_id, params.tail.unwrap_or(200))
                .await
        );
        Ok(try_tool!(json_result(&logs)))
    }

    #[tool(
        description = "Start an app (202 queued; poll list_apps for status).",
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = true)
    )]
    async fn start_app(
        &self,
        Parameters(params): Parameters<AppActionParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let result = try_tool!(
            api_apps::app_action(&self.client, &device, &params.app_id, "start", false).await
        );
        Ok(try_tool!(json_result(&result)))
    }

    #[tool(
        description = "Stop an app (202 queued). Stopping a SYSTEM app (builtin/acousticslab) requires confirm=true: recording rules fed by it go silent.",
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = true)
    )]
    async fn stop_app(
        &self,
        Parameters(params): Parameters<AppActionParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let result = try_tool!(
            api_apps::app_action(
                &self.client, &device, &params.app_id, "stop",
                params.confirm.unwrap_or(false),
            )
            .await
        );
        Ok(try_tool!(json_result(&result)))
    }

    #[tool(
        description = "Restart an app (202 queued). Restarting a SYSTEM app (builtin/acousticslab) requires confirm=true.",
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = true)
    )]
    async fn restart_app(
        &self,
        Parameters(params): Parameters<AppActionParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let result = try_tool!(
            api_apps::app_action(
                &self.client, &device, &params.app_id, "restart",
                params.confirm.unwrap_or(false),
            )
            .await
        );
        Ok(try_tool!(json_result(&result)))
    }

    #[tool(
        description = "Update the shared inference-result push config (mode 0=off/1=MQTT/2=HTTP/3=UART, mqtt/http fields, payload templates). This does not create durable observation tasks, idempotency keys, business acknowledgement, or retries. Omitted fields keep stored values; never echo '***' secrets. Applying restarts notify/recameraipc (brief pipeline gap). Verify end-to-end delivery separately.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = true
        )
    )]
    async fn set_notify_config(
        &self,
        Parameters(params): Parameters<SetNotifyConfigParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let result =
            try_tool!(api_notify::set_notify_config(&self.client, &device, &params).await);
        Ok(try_tool!(json_result(&result)))
    }

    #[tool(
        description = "Switch the live AcousticsLab inference head (workspace_id + head_id from list_acoustic_models) or restore the factory head with default=true.",
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = true)
    )]
    async fn set_acoustic_model(
        &self,
        Parameters(params): Parameters<SetAcousticModelParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let result = try_tool!(
            api_acoustic::set_acoustic_model(
                &self.client,
                &device,
                params.workspace_id.as_deref(),
                params.head_id.as_deref(),
                params.default.unwrap_or(false),
            )
            .await
        );
        Ok(try_tool!(json_result(&result)))
    }

    #[tool(
        description = "Update video encode parameters for main|sub (codec H.264/H.265, resolution WxH, frame_rate, gop, rc_mode CBR/VBR, rc_quality, max_rate kbps, enabled). Only passed fields change; verified by re-reading. Applying briefly re-inits the encoder.",
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = true)
    )]
    async fn set_video_encode(
        &self,
        Parameters(params): Parameters<SetVideoEncodeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let result =
            try_tool!(api_video::set_video_encode(&self.client, &device, &params).await);
        Ok(try_tool!(json_result(&result)))
    }

    #[tool(
        description = "List all trained AcousticsLab heads across workspaces; the active one is marked. AcousticsLab is stopped by default; start it explicitly first. Empty while stopped.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn list_acoustic_models(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let models = try_tool!(api_acoustic::list_acoustic_models(&self.client, &device).await);
        Ok(try_tool!(json_result(&models)))
    }

    #[tool(
        description = "Get video encode parameters (codec, resolution, frame rate, GOP, RC mode, max bitrate) for the 'main' or 'sub' stream.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_video_encode(
        &self,
        Parameters(params): Parameters<GetVideoEncodeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let enc = try_tool!(
            api_video::get_video_encode(
                &self.client,
                &device,
                params.stream.as_deref().unwrap_or("main"),
            )
            .await
        );
        Ok(try_tool!(json_result(&enc)))
    }

    #[tool(
        description = "Get battery/power status (attached, charging, display steps). attached=false on base plates without a battery.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_battery_status(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let bat = try_tool!(api_system::get_battery_status(&self.client, &device).await);
        Ok(try_tool!(json_result(&bat)))
    }

    #[tool(
        description = "Export the full device configuration tarball to a LOCAL file path (read-only for the device). Useful to snapshot state before making changes.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn export_device_config(
        &self,
        Parameters(params): Parameters<ExportDeviceConfigParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let result = try_tool!(
            api_backup::export_device_config(&self.client, &device, &params.output).await
        );
        Ok(try_tool!(json_result(&result)))
    }

    #[tool(
        description = "Get the current record trigger (tagged: inference_set | timer | gpio | tty | http | always_on). The legacy 'sed' kind is retired: sound recording is an inference_set rule with source_filter=['acousticslab'].",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_record_trigger(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let trigger = try_tool!(api_rule::get_trigger(&self.client, &device).await);
        Ok(try_tool!(json_result(&trigger)))
    }

    #[tool(
        description = "Set the single shared record trigger: inference_set|timer|gpio|tty|http|always_on. Replacing it can disable an unrelated observation/recording task, so inspect current state and obtain permission first. Trigger recording requires non-internal storage; internal /dev/mmcblk0p8 is rejected, while standalone capture is unaffected. For sound use inference_set with source_filter=['acousticslab'] after starting AcousticsLab (stopped by default); legacy 'sed' is retired. Positive inference rules do not create durable task, absence, transition, or exact-dwell semantics. Read back after writing.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn set_record_trigger(
        &self,
        Parameters(params): Parameters<SetRecordTriggerParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        try_tool!(api_rule::set_trigger(&self.client, &device, &params.trigger).await);
        Ok(text_result("Record trigger updated."))
    }

    #[tool(
        description = "Fire an HTTP-triggered record event. Only valid when the current trigger kind is 'http' (call get_record_trigger first to confirm).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn activate_http_trigger(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        try_tool!(api_rule::activate_http_trigger(&self.client, &device).await);
        Ok(text_result("HTTP trigger activated."))
    }

    // MARK: Storage

    #[tool(
        description = "Get status of all storage slots with mount/state/quota details.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_storage_status(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let slots = try_tool!(api_storage::get_status(&self.client, &device).await);
        Ok(try_tool!(json_result(&slots)))
    }

    #[tool(
        description = "Select a non-internal storage slot for trigger recording; internal /dev/mmcblk0p8 is rejected. Standalone capture and reading existing internal files are unaffected. Leave both selectors empty to disable all slots.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn set_storage_slot(
        &self,
        Parameters(params): Parameters<SetStorageSlotParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        try_tool!(
            api_storage::set_selection(&self.client, &device, &params.by_dev_path, &params.by_uuid)
                .await
        );
        Ok(text_result("Storage slot selection updated."))
    }

    #[tool(
        description = "Configure quota on a slot. quota_limit_bytes: -1 = no limit. quota_rotate: recommended true.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn configure_storage_quota(
        &self,
        Parameters(params): Parameters<ConfigureStorageQuotaParams>,
    ) -> Result<CallToolResult, ErrorData> {
        try_tool!(validate_not_empty(&params.dev_path, "dev_path"));
        let device = try_tool!(self.resolve(&params.device_name).await);
        try_tool!(
            api_storage::control_config(
                &self.client,
                &device,
                &params.dev_path,
                params.quota_limit_bytes,
                params.quota_rotate
            )
            .await
        );
        Ok(text_result("Storage quota configured."))
    }

    #[tool(
        description = "Submit a storage maintenance task: FORMAT | FREE_UP | EJECT | REMOVE_FILES_OR_DIRECTORIES. Defaults to async; set sync=true only for EJECT or REMOVE_FILES_OR_DIRECTORIES. REMOVE requires non-empty 'files'. All actions are destructive: requires confirm=true.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn storage_task_submit(
        &self,
        Parameters(params): Parameters<StorageTaskSubmitParams>,
    ) -> Result<CallToolResult, ErrorData> {
        try_tool!(validate_not_empty(&params.dev_path, "dev_path"));
        try_tool!(crate::api::require_confirm(
            params.confirm,
            &format!("storage task {}", params.action.as_str())
        ));
        if matches!(params.action, StorageAction::RemoveFilesOrDirectories)
            && params.files.is_empty()
        {
            return Ok(CallToolResult::error(vec![Content::text(
                "REMOVE_FILES_OR_DIRECTORIES requires a non-empty 'files' list.".to_string(),
            )]));
        }
        if params.sync && matches!(params.action, StorageAction::Format | StorageAction::FreeUp) {
            return Ok(CallToolResult::error(vec![Content::text(format!(
                "Action '{}' may take a long time and cannot be run with sync=true. Submit async (sync=false) and poll with storage_task_status.",
                params.action.as_str()
            ))]));
        }
        let device = try_tool!(self.resolve(&params.device_name).await);
        let action_str = params.action.as_str();
        let resp = if params.sync {
            try_tool!(
                api_storage::control_sync(
                    &self.client,
                    &device,
                    action_str,
                    &params.dev_path,
                    &params.files
                )
                .await
            )
        } else {
            try_tool!(
                api_storage::control_async_submit(
                    &self.client,
                    &device,
                    action_str,
                    &params.dev_path,
                    &params.files
                )
                .await
            )
        };
        Ok(try_tool!(json_result(&resp)))
    }

    #[tool(
        description = "Query an async storage task's status history.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn storage_task_status(
        &self,
        Parameters(params): Parameters<StorageTaskQueryParams>,
    ) -> Result<CallToolResult, ErrorData> {
        try_tool!(validate_not_empty(&params.dev_path, "dev_path"));
        let device = try_tool!(self.resolve(&params.device_name).await);
        let resp = try_tool!(
            api_storage::control_async_status(
                &self.client,
                &device,
                params.action.as_str(),
                &params.dev_path,
                params.task_uid.as_deref(),
            )
            .await
        );
        Ok(try_tool!(json_result(&resp)))
    }

    #[tool(
        description = "Cancel an in-flight async storage task.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn storage_task_cancel(
        &self,
        Parameters(params): Parameters<StorageTaskQueryParams>,
    ) -> Result<CallToolResult, ErrorData> {
        try_tool!(validate_not_empty(&params.dev_path, "dev_path"));
        let device = try_tool!(self.resolve(&params.device_name).await);
        let resp = try_tool!(
            api_storage::control_async_cancel(
                &self.client,
                &device,
                params.action.as_str(),
                &params.dev_path,
                params.task_uid.as_deref(),
            )
            .await
        );
        Ok(try_tool!(json_result(&resp)))
    }

    // MARK: Records (relay-backed, recommended for browsing recordings)

    #[tool(
        description = "List entries under the record data directory on the target (or enabled) slot. path is relative to the data directory (empty = root). Supports pagination via limit (default 100, max 500) and offset (default 0); response includes total count and has_more flag. Note: internally refreshes the relay TTL.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn list_records(
        &self,
        Parameters(params): Parameters<ListRecordsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let listing = try_tool!(
            records::list_records(
                &self.relay_cache,
                &self.client,
                &device,
                params.dev_path.as_deref(),
                &params.path,
                params.limit,
                params.offset,
            )
            .await
        );
        Ok(try_tool!(json_result(&listing)))
    }

    #[tool(
        description = "Fetch a record file via the relay. path is relative to the data directory. Videos or files > 5 MB return the direct relay URL (no credentials needed, but it embeds an unguessable random UUID and dies with the relay TTL, device default 300s; avoid sharing). Note: internally refreshes the relay TTL.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn fetch_record(
        &self,
        Parameters(params): Parameters<FetchRecordParams>,
    ) -> Result<CallToolResult, ErrorData> {
        try_tool!(validate_not_empty(&params.path, "path"));
        let device = try_tool!(self.resolve(&params.device_name).await);
        let mime = mime_from_ext(&params.path);

        if mime.starts_with("video/") {
            let url = try_tool!(
                records::fetch_record_url(
                    &self.relay_cache,
                    &self.client,
                    &device,
                    params.dev_path.as_deref(),
                    &params.path
                )
                .await
            );
            return Ok(text_result(&format!(
                "Video file '{}' ({}). Direct URL (valid while relay is open): {url}",
                params.path, mime
            )));
        }

        let (bytes, url) = try_tool!(
            records::fetch_record(
                &self.relay_cache,
                &self.client,
                &device,
                params.dev_path.as_deref(),
                &params.path
            )
            .await
        );
        Ok(render_bytes(&params.path, bytes, Some(&url)))
    }

    // MARK: Files (daemon-backed, arbitrary absolute paths)

    #[tool(
        description = "Fetch an arbitrary file via the daemon (/api/v1/file). Path must be absolute and under the daemon's allowed prefix. For captures and detection-event snapshots. Images inline; videos / >5 MB skipped.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn fetch_file(
        &self,
        Parameters(params): Parameters<FetchFileParams>,
    ) -> Result<CallToolResult, ErrorData> {
        try_tool!(validate_not_empty(&params.path, "path"));
        let device = try_tool!(self.resolve(&params.device_name).await);
        let bytes = try_tool!(api_daemon::fetch_file(&self.client, &device, &params.path).await);
        Ok(render_bytes(&params.path, bytes, None))
    }

    #[tool(
        description = "Delete a file via the daemon (/api/v1/file). Path must be absolute. Destructive: requires confirm=true.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn delete_file(
        &self,
        Parameters(params): Parameters<DeleteFileParams>,
    ) -> Result<CallToolResult, ErrorData> {
        try_tool!(validate_not_empty(&params.path, "path"));
        try_tool!(crate::api::require_confirm(
            params.confirm,
            &format!("delete file {:?}", params.path)
        ));
        let device = try_tool!(self.resolve(&params.device_name).await);
        try_tool!(api_daemon::delete_file(&self.client, &device, &params.path).await);
        Ok(text_result("File deleted."))
    }

    // MARK: Capture

    #[tool(
        description = "Get the current capture status, including the last/active capture event and readiness flags.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_capture_status(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let status = try_tool!(api_capture::get_status(&self.client, &device).await);
        Ok(try_tool!(json_result(&status)))
    }

    #[tool(
        description = "Start a new capture session. Supported formats: JPG (image), RAW (image), MP4 (video). For MP4, specify video_length_seconds.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn start_capture(
        &self,
        Parameters(params): Parameters<StartCaptureParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let event = try_tool!(
            api_capture::start(
                &self.client,
                &device,
                params.output.as_deref(),
                params.format.map(|f| f.as_str()),
                params.video_length_seconds
            )
            .await
        );
        Ok(try_tool!(json_result(&event)))
    }

    #[tool(
        description = "Stop the current capture session (video only).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn stop_capture(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        try_tool!(api_capture::stop(&self.client, &device).await);
        Ok(text_result("Capture stopped."))
    }

    #[tool(
        description = "Capture a fresh JPG, wait for completion, and return its event metadata plus inline image. Use a new call for every 'now'/'again' request and bind the answer to the returned capture timestamp; never reuse stale imagery as current. On failure report failure rather than answering from an old image. No detection-rule write is needed for S01.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn capture_image(
        &self,
        Parameters(params): Parameters<CaptureImageParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let (event, bytes) = try_tool!(
            api_capture::capture_image(
                &self.client,
                &device,
                params.output.as_deref(),
                params.timeout
            )
            .await
        );
        let meta_json = try_tool!(serde_json::to_string_pretty(&event));
        Ok(CallToolResult::success(vec![
            Content::text(meta_json),
            Content::image(b64(&bytes), "image/jpeg"),
        ]))
    }

    // MARK: GPIO

    #[tool(
        description = "List all GPIO pins with their info and current settings.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn list_gpios(
        &self,
        Parameters(params): Parameters<DeviceNameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let pins = try_tool!(api_gpio::list(&self.client, &device).await);
        Ok(try_tool!(json_result(&pins)))
    }

    #[tool(
        description = "Get detailed information about a specific GPIO pin.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn get_gpio_info(
        &self,
        Parameters(params): Parameters<GpioInfoParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let pin = try_tool!(api_gpio::info(&self.client, &device, params.pin_id).await);
        Ok(try_tool!(json_result(&pin)))
    }

    #[tool(
        description = "Set the value of a GPIO pin (0 or 1). Reconfigures the pin as a push-pull output if it is not already.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn set_gpio_value(
        &self,
        Parameters(params): Parameters<SetGpioValueParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let value = try_tool!(
            api_gpio::set_value(&self.client, &device, params.pin_id, params.value).await
        );
        Ok(text_result(&format!(
            "GPIO pin {} set to {value}.",
            params.pin_id
        )))
    }

    #[tool(
        description = "Get the current value of a GPIO pin (0 or 1). Reconfigures the pin as a floating input if it is not already, so this is NOT purely read-only.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_gpio_value(
        &self,
        Parameters(params): Parameters<GetGpioValueParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let device = try_tool!(self.resolve(&params.device_name).await);
        let value = try_tool!(
            api_gpio::get_value(&self.client, &device, params.pin_id, params.debounce_ms).await
        );
        Ok(text_result(&value.to_string()))
    }
}

// MARK: Server handler + resolve

impl ReCameraServer {
    async fn resolve(&self, device_name: &str) -> anyhow::Result<DeviceRecord> {
        let device_name = device_name.trim();
        anyhow::ensure!(
            !device_name.is_empty(),
            "'device_name' must not be empty. Use list_devices to see registered devices."
        );
        let store = self.store.read().await;
        store.resolve_device(device_name)
    }
}

#[tool_handler]
impl ServerHandler for ReCameraServer {
    fn get_info(&self) -> ServerInfo {
        let _ = &self.tool_router;

        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "recamera-intellisense-mcp",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(include_str!("agent_instructions.md").to_string())
    }
}
