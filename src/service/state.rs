use crate::ble::{
    Base64HexBytes, SetHumidifierMode, SetHumidifierNightlightParams, SetMusicPalette,
};
use crate::lan_api::{
    dreamview_ptreal_commands, segment_color_ptreal_commands, Client as LanClient, DeviceColor,
    DeviceStatus as LanDeviceStatus, LanDevice,
};
use crate::platform_api::{DeviceCapability, DeviceType, GoveeApiClient, HttpRequestFailed};
use crate::service::control::ControlMode;
use crate::service::coordinator::Coordinator;
use crate::service::device::Device;
use crate::service::hass::{topic_safe_id, topic_safe_string, HassClient};
use crate::service::iot::IotClient;
use crate::service::virtual_controls::{
    aggregate_virtual_state, definition_matches_device, VirtualControlDefinition, VirtualDeviceKind,
};
use crate::temperature::{TemperatureScale, TemperatureValue};
use crate::undoc_api::{GoveeUndocumentedApi, LightEffectCategory};
use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{MappedMutexGuard, Mutex, MutexGuard, Semaphore};
use tokio::time::{sleep, Duration};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SceneCatalogCategory {
    pub name: String,
    pub scenes: Vec<SceneCatalogEntry>,
}

#[derive(Clone, Debug)]
pub struct SceneCatalogCache {
    /// Fingerprint of the Platform API metadata used to build the catalog.
    /// A catalog fetched before that metadata arrives is refreshed once it does.
    pub platform_signature: Option<String>,
    pub categories: Vec<SceneCatalogCategory>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SceneCatalogEntry {
    pub name: String,
    pub icon_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

pub struct State {
    devices_by_id: Mutex<HashMap<String, Device>>,
    semaphore_by_id: Mutex<HashMap<String, Arc<Semaphore>>>,
    lan_client: Mutex<Option<LanClient>>,
    platform_client: Mutex<Option<GoveeApiClient>>,
    undoc_client: Mutex<Option<GoveeUndocumentedApi>>,
    iot_client: Mutex<Option<IotClient>>,
    hass_client: Mutex<Option<HassClient>>,
    hass_discovery_prefix: Mutex<String>,
    temperature_scale: Mutex<TemperatureScale>,
    control_mode: std::sync::atomic::AtomicU8,
    virtual_controls: Mutex<Vec<VirtualControlDefinition>>,
    video_dreamview_centers: Mutex<HashSet<String>>,
    pub one_click_sync_complete: std::sync::atomic::AtomicBool,
    pub iot_connected: std::sync::atomic::AtomicBool,
    pub platform_inventory_complete: std::sync::atomic::AtomicBool,
    pub virtual_topology_complete: std::sync::atomic::AtomicBool,
    pub event_bus: crate::service::event_bus::EventBus,
    /// Govee official MQTT push stats
    pub push_connected: std::sync::atomic::AtomicBool,
    pub push_event_count: std::sync::atomic::AtomicU64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            devices_by_id: Default::default(),
            semaphore_by_id: Default::default(),
            lan_client: Default::default(),
            platform_client: Default::default(),
            undoc_client: Default::default(),
            iot_client: Default::default(),
            hass_client: Default::default(),
            hass_discovery_prefix: Default::default(),
            temperature_scale: Default::default(),
            control_mode: std::sync::atomic::AtomicU8::new(ControlMode::default() as u8),
            virtual_controls: Default::default(),
            video_dreamview_centers: Default::default(),
            one_click_sync_complete: std::sync::atomic::AtomicBool::new(false),
            iot_connected: std::sync::atomic::AtomicBool::new(false),
            platform_inventory_complete: std::sync::atomic::AtomicBool::new(false),
            virtual_topology_complete: std::sync::atomic::AtomicBool::new(false),
            event_bus: crate::service::event_bus::EventBus::new(),
            push_connected: std::sync::atomic::AtomicBool::new(false),
            push_event_count: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

pub type StateHandle = Arc<State>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FeatureTransport {
    Lan,
    Iot,
    Platform,
}

fn feature_transport_order(has_lan: bool, mode: ControlMode) -> Vec<FeatureTransport> {
    scene_transport_order(has_lan, true, true, mode)
}

fn scene_transport_order(
    has_lan: bool,
    has_platform: bool,
    has_iot: bool,
    mode: ControlMode,
) -> Vec<FeatureTransport> {
    let mut order = vec![];
    if mode.allows_lan() && has_lan {
        order.push(FeatureTransport::Lan);
    }
    if mode.allows_cloud() {
        if has_platform {
            order.push(FeatureTransport::Platform);
        }
        if has_iot {
            order.push(FeatureTransport::Iot);
        }
    }
    order
}

impl State {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn set_temperature_scale(&self, scale: TemperatureScale) {
        *self.temperature_scale.lock().await = scale;
    }

    pub async fn get_temperature_scale(&self) -> TemperatureScale {
        *self.temperature_scale.lock().await
    }

    pub fn set_control_mode(&self, mode: ControlMode) {
        self.control_mode
            .store(mode as u8, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn control_mode(&self) -> ControlMode {
        match self.control_mode.load(std::sync::atomic::Ordering::Relaxed) {
            1 => ControlMode::LanOnly,
            2 => ControlMode::Cloud,
            _ => ControlMode::LanFirst,
        }
    }

    pub async fn set_virtual_controls(&self, controls: Vec<VirtualControlDefinition>) {
        log::info!(
            "Loaded topology for {} virtual group/scene controls",
            controls.len()
        );
        let devices = self.devices().await;
        let mut current = self.virtual_controls.lock().await;
        let mut next = controls;
        // A partial layout may omit an entry for a known Platform object.
        // An explicit group/scene match always supersedes the earlier kind.
        for device in devices.iter().filter(|d| d.sku == "GeneralGroup") {
            if !next.iter().any(|d| definition_matches_device(d, device)) {
                if let Some(prior) = current.iter().find(|d| definition_matches_device(d, device)) {
                    next.push(prior.clone());
                }
            }
        }
        *current = next;
    }

    pub async fn set_video_dreamview_centers(&self, centers: HashSet<String>) {
        log::info!(
            "Loaded {} selected video DreamView sync center(s)",
            centers.len()
        );
        *self.video_dreamview_centers.lock().await = centers;
    }

    pub async fn virtual_controls(&self) -> Vec<VirtualControlDefinition> {
        self.virtual_controls.lock().await.clone()
    }

    pub async fn device_supports_dreamview(&self, device: &Device) -> bool {
        device.supports_dreamview()
            && (device
                .resolve_quirk()
                .is_some_and(|quirk| quirk.supports_dreamview)
                || self
                    .video_dreamview_centers
                    .lock()
                    .await
                    .contains(&device.id.to_ascii_lowercase()))
    }

    pub async fn virtual_control_by_id(&self, id: &str) -> Option<VirtualControlDefinition> {
        self.virtual_controls
            .lock()
            .await
            .iter()
            .find(|definition| {
                topic_safe_string(&definition.stable_id()).eq_ignore_ascii_case(id)
                    || definition.name.eq_ignore_ascii_case(id)
                    || definition
                        .ids
                        .iter()
                        .any(|candidate| candidate.eq_ignore_ascii_case(id))
            })
            .cloned()
    }

    pub async fn seed_scenic_controls(&self, topics: &[String]) {
        let devices = self.devices().await;
        let known = crate::service::virtual_controls::known_scenic_controls(&devices, topics);
        let mut current = self.virtual_controls.lock().await;
        for previous in known {
            if !current.iter().any(|entry| entry.ids.iter().any(|id| previous.ids.contains(id))) {
                current.push(previous);
            }
        }
    }

    pub async fn virtual_kind(&self, device: &Device) -> Option<VirtualDeviceKind> {
        if device.sku == "GeneralGroup" {
            if let Some(definition) = self.virtual_control_for_device(device).await {
                return Some(definition.kind);
            }
        }
        VirtualDeviceKind::from_sku(&device.sku)
    }

    pub async fn virtual_control_for_device(
        &self,
        device: &Device,
    ) -> Option<VirtualControlDefinition> {
        if device.sku == "GeneralGroup" {
            let definitions = self.virtual_controls.lock().await;
            // Do not infer identity from labels or a single remaining candidate.
            return definitions.iter()
                .find(|d| definition_matches_device(d, device)).cloned();
        }
        let kind = VirtualDeviceKind::from_sku(&device.sku)?;
        let selected = {
            let definitions = self.virtual_controls.lock().await;
            let candidates: Vec<_> = definitions
                .iter()
                .filter(|definition| definition.kind == kind)
                .collect();

            candidates
                .iter()
                .find(|definition| definition_matches_device(definition, device))
                .map(|definition| (**definition).clone())
                // Some API generations omit a usable group ID. A unique
                // control of the same semantic kind is still unambiguous.
                .or_else(|| (candidates.len() == 1).then(|| (*candidates[0]).clone()))
        };
        // A locally configured group with the same ID or name is a useful
        // secondary source of membership for a matching Platform BaseGroup.
        let local_group = if kind == VirtualDeviceKind::BaseGroup {
            let mut matching_group = None;
            for (id, group) in crate::service::device_config::get_groups() {
                if id.eq_ignore_ascii_case(&device.id)
                    || id.eq_ignore_ascii_case(&device.name())
                    || group.name.eq_ignore_ascii_case(&device.name())
                {
                    matching_group = Some(VirtualControlDefinition {
                        kind,
                        ids: vec![id],
                        name: group.name,
                        member_ids: group.members,
                        control_device_id: None,
                    });
                    break;
                }
            }
            matching_group
        } else {
            None
        };

        if let Some(mut selected) = selected {
            if selected.member_ids.is_empty() {
                if let Some(local_group) = local_group {
                    selected.member_ids = local_group.member_ids;
                }
            }
            return Some(selected);
        }

        local_group
    }

    /// State for a physical device, or an aggregate of every known member for
    /// a virtual BaseGroup/DreamView scene. Unknown membership stays unknown;
    /// it is never silently converted to OFF.
    pub async fn effective_device_state(
        &self,
        device: &Device,
    ) -> Option<crate::service::device::DeviceState> {
        match self.virtual_kind(device).await {
            None => return device.device_state(),
            Some(VirtualDeviceKind::DreamViewScene) => return None,
            _ => {}
        }

        let Some(definition) = self.virtual_control_for_device(device).await else {
            return device.device_state();
        };
        let devices = self.devices_by_id.lock().await;
        aggregate_virtual_state(&definition, &devices).or_else(|| device.device_state())
    }

    pub async fn effective_virtual_control_state(
        &self,
        definition: &VirtualControlDefinition,
    ) -> Option<crate::service::device::DeviceState> {
        let devices = self.devices_by_id.lock().await;
        let aggregate = aggregate_virtual_state(definition, &devices);
        if definition.kind != VirtualDeviceKind::MusicDreamView {
            return aggregate;
        }

        let center_id = definition.control_device_id.as_ref()?;
        let center = devices.values().find(|device| {
            device.id.eq_ignore_ascii_case(center_id)
                || topic_safe_id(device).eq_ignore_ascii_case(center_id)
        })?;
        let enabled = center.dreamview_enabled()?;
        let mut state = aggregate.or_else(|| center.device_state())?;
        state.on = enabled;
        state.light_on = Some(enabled);
        state.source = "PLATFORM MODE";
        Some(state)
    }

    pub async fn virtual_devices_for_member(&self, member_id: &str) -> Vec<Device> {
        let devices = self.devices().await;
        let mut result = vec![];
        for device in devices {
            if VirtualDeviceKind::from_sku(&device.sku).is_none() {
                continue;
            }
            let Some(definition) = self.virtual_control_for_device(&device).await else {
                continue;
            };
            if definition
                .member_ids
                .iter()
                .any(|id| id.eq_ignore_ascii_case(member_id))
            {
                result.push(device);
            }
        }
        result
    }

    pub async fn set_hass_disco_prefix(&self, prefix: String) {
        *self.hass_discovery_prefix.lock().await = prefix;
    }

    pub async fn get_hass_disco_prefix(&self) -> String {
        self.hass_discovery_prefix.lock().await.to_string()
    }

    /// Returns a mutable version of the specified device, creating
    /// an entry for it if necessary.
    pub async fn device_mut(&self, sku: &str, id: &str) -> MappedMutexGuard<'_, Device> {
        let devices = self.devices_by_id.lock().await;
        MutexGuard::map(devices, |devices| {
            devices
                .entry(id.to_string())
                .or_insert_with(|| Device::new(sku, id))
        })
    }

    pub async fn devices(&self) -> Vec<Device> {
        self.devices_by_id.lock().await.values().cloned().collect()
    }

    /// Returns an immutable copy of the specified Device
    pub async fn device_by_id(&self, id: &str) -> Option<Device> {
        let devices = self.devices_by_id.lock().await;
        devices.get(id).cloned()
    }

    async fn semaphore_for_device(&self, device: &Device) -> Arc<Semaphore> {
        self.semaphore_by_id
            .lock()
            .await
            .entry(device.id.clone())
            .or_insert_with(|| Arc::new(Semaphore::new(1)))
            .clone()
    }

    pub async fn resolve_device_read_only(self: &Arc<Self>, label: &str) -> anyhow::Result<Device> {
        self.resolve_device(label)
            .await
            .ok_or_else(|| anyhow::anyhow!("device '{label}' not found"))
    }

    /// Resolve a device based on its label.
    /// Assuming the device is found, returns a Coordinator, which is a
    /// struct that ensures that only one task at a time can be processing
    /// control requests for a device.
    /// This method will not return until the calling task is permitted
    /// to proceed with its control attempt.
    pub async fn resolve_device_for_control(
        self: &Arc<Self>,
        label: &str,
    ) -> anyhow::Result<Coordinator> {
        let device = self
            .resolve_device(label)
            .await
            .ok_or_else(|| anyhow::anyhow!("device '{label}' not found"))?;
        let semaphore = self.semaphore_for_device(&device).await;
        let permit = semaphore.acquire_owned().await?;
        let (tx, rx) = tokio::sync::oneshot::channel();

        // Schedule a task that will poll the device a short
        // time after the Coordinator is dropped, to reconcile
        // any changed state
        let state = self.clone();
        let device_id = device.id.to_string();
        tokio::spawn(async move {
            let _ = rx.await;
            state.poll_after_control(device_id).await
        });

        Ok(Coordinator::new(device, permit, tx))
    }

    /// Resolve a device using its name, computed name, id or label,
    /// ignoring case.
    pub async fn resolve_device(&self, label: &str) -> Option<Device> {
        let devices = self.devices_by_id.lock().await;

        // Try by id first
        if let Some(device) = devices.get(label) {
            return Some(device.clone());
        }

        for d in devices.values() {
            if d.name().eq_ignore_ascii_case(label)
                || d.id.eq_ignore_ascii_case(label)
                || topic_safe_id(d).eq_ignore_ascii_case(label)
                || topic_safe_string(&d.id).eq_ignore_ascii_case(label)
                || d.ip_addr()
                    .map(|ip| ip.to_string().eq_ignore_ascii_case(label))
                    .unwrap_or(false)
                || d.computed_name().eq_ignore_ascii_case(label)
            {
                return Some(d.clone());
            }
        }

        None
    }

    pub async fn set_hass_client(&self, client: HassClient) {
        self.hass_client.lock().await.replace(client);
    }

    pub async fn get_hass_client(&self) -> Option<HassClient> {
        self.hass_client.lock().await.clone()
    }

    pub async fn set_iot_client(&self, client: IotClient) {
        self.iot_client.lock().await.replace(client);
    }

    pub async fn set_iot_connected(self: &Arc<Self>, connected: bool) {
        use std::sync::atomic::Ordering;
        let changed = self.iot_connected.swap(connected, Ordering::Relaxed) != connected;
        if let Some(hass) = self.get_hass_client().await {
            let available = connected && self.one_click_sync_complete.load(Ordering::Relaxed);
            let _ = hass
                .publish_retained(
                    crate::service::one_click::AVAILABILITY_TOPIC,
                    if available { "online" } else { "offline" },
                )
                .await;
            if changed {
                let state = self.clone();
                tokio::spawn(async move {
                    if let Err(err) = hass.re_register(&state).await {
                        log::warn!("Unable to refresh One Click availability: {err}");
                    }
                });
            }
        }
    }

    pub async fn has_iot_session(&self) -> bool {
        self.iot_client.lock().await.is_some()
    }

    pub async fn get_iot_client(&self) -> Option<IotClient> {
        if !self.control_mode().allows_cloud()
            || !self
                .iot_connected
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            return None;
        }
        self.iot_client.lock().await.clone()
    }

    pub async fn set_lan_client(&self, client: LanClient) {
        self.lan_client.lock().await.replace(client);
    }

    pub async fn get_lan_client(&self) -> Option<LanClient> {
        if !self.control_mode().allows_lan() {
            return None;
        }
        self.lan_client.lock().await.clone()
    }

    pub async fn set_platform_client(&self, client: GoveeApiClient) {
        self.platform_client.lock().await.replace(client);
    }

    pub async fn get_platform_client(&self) -> Option<GoveeApiClient> {
        if !self.control_mode().allows_cloud() {
            return None;
        }
        self.platform_client.lock().await.clone()
    }

    /// Keep per-device cloud reachability independent from the most recent
    /// combined state source. A successful Platform command proves that the
    /// cloud path is usable; Govee's explicit "device is offline" response is
    /// the corresponding negative observation. Other transport/server errors
    /// leave the last known status unchanged.
    async fn observe_platform_result<T>(
        &self,
        device: &Device,
        result: anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let cloud_online = match &result {
            Ok(_) => Some(true),
            Err(err) => HttpRequestFailed::from_err(err).and_then(|http_err| {
                (http_err.content_contains("Device is offline")
                    || http_err.content_contains("device is offline"))
                .then_some(false)
            }),
        };

        if let Some(online) = cloud_online {
            self.device_mut(&device.sku, &device.id)
                .await
                .set_cloud_online(online);
        }

        result
    }

    pub async fn set_undoc_client(&self, client: GoveeUndocumentedApi) {
        self.undoc_client.lock().await.replace(client);
    }

    pub async fn get_undoc_client(&self) -> Option<GoveeUndocumentedApi> {
        if !self.control_mode().allows_cloud() {
            return None;
        }
        self.undoc_client.lock().await.clone()
    }

    /// Returns the IoT client and device's undoc entry if IoT control
    /// is available for the given device.
    async fn iot_for_device<'d>(
        &self,
        device: &'d Device,
    ) -> Option<(IotClient, &'d crate::undoc_api::DeviceEntry)> {
        if !device.iot_api_supported() {
            return None;
        }
        let iot = self.get_iot_client().await?;
        let entry = match device.undoc_device_info.as_ref() {
            Some(info) => &info.entry,
            None => {
                log::trace!(
                    "device {device} reports IoT supported but has no undoc entry; \
                     falling back to Platform API"
                );
                return None;
            }
        };
        Some((iot, entry))
    }

    /// Use a feature's advertised IoT topic when an account connection is available.
    async fn iot_feature_path<'d>(
        &self,
        device: &'d Device,
    ) -> Option<(IotClient, &'d crate::undoc_api::DeviceEntry)> {
        let iot = self.get_iot_client().await?;
        let entry = &device.undoc_device_info.as_ref()?.entry;
        iot.is_device_compatible(entry).then_some((iot, entry))
    }

    pub async fn poll_iot_api(self: &Arc<Self>, device: &Device) -> anyhow::Result<bool> {
        if let Some(iot) = self.get_iot_client().await {
            if let Some(info) = device.undoc_device_info.clone() {
                if iot.is_device_compatible(&info.entry) {
                    let device_state = device.device_state();
                    log::trace!("requesting update via IoT MQTT {device} {device_state:?}");
                    match iot
                        .request_status_update(&info.entry)
                        .await
                        .context("iot.request_status_update")
                    {
                        Err(err) => {
                            log::error!("IoT status request failed for {device}: {err:#}");
                        }
                        Ok(()) => {
                            // The response will come in async via the mqtt loop in iot.rs
                            // However, if the device is offline, nothing will change our state.
                            // Let's explicitly mark the device as having been polled so that
                            // we don't keep sending a request every minute.
                            self.device_mut(&device.sku, &device.id)
                                .await
                                .set_last_polled();

                            return Ok(true);
                        }
                    }
                }
            }
        }
        Ok(false)
    }

    pub async fn poll_platform_api(self: &Arc<Self>, device: &Device) -> anyhow::Result<bool> {
        if VirtualDeviceKind::from_sku(&device.sku).is_some() {
            return Ok(false);
        }
        // `device` is a cloned snapshot from state.devices(). The cooldown field
        // may be stale within a single poll cycle, but is accurate across cycles
        // since the 30-min cooldown far exceeds the 30s poll interval.
        if let Some(until) = device.platform_not_belong_until {
            if chrono::Utc::now() < until {
                log::trace!(
                    "device {device} skipped: 'devices not belong you' cooldown until {until}"
                );
                return Ok(false);
            }
        }

        if let Some(client) = self.get_platform_client().await {
            if let DeviceType::Other(other) = &device.device_type() {
                // Cannot poll an unknown device
                // <https://github.com/wez/govee2mqtt/issues/391>
                // <https://github.com/wez/govee2mqtt/issues/501>
                // <https://github.com/wez/govee2mqtt/issues/394>
                log::trace!("device {device} cannot be polled because it has type Other: {other}");
                return Ok(false);
            }

            let device_state = device.device_state();
            log::trace!("requesting update via Platform API {device} {device_state:?}");
            if let Some(info) = &device.http_device_info {
                match client.get_device_state(info).await {
                    Ok(http_state) => {
                        log::trace!("updated state for {device}");
                        {
                            let mut device = self.device_mut(&device.sku, &device.id).await;
                            device.set_http_device_state(http_state);
                            device.set_last_polled();
                        }
                        self.notify_of_state_change(&device.id)
                            .await
                            .context("state.notify_of_state_change")?;
                        return Ok(true);
                    }
                    Err(err) => {
                        // Preserve an explicit cloud-offline answer for the
                        // Web UI even when the state poll itself failed.
                        // Transient HTTP/TLS failures are deliberately left
                        // as "last known" rather than mislabeling the device.
                        if let Some(http_err) = HttpRequestFailed::from_err(&err) {
                            if http_err.content_contains("Device is offline")
                                || http_err.content_contains("device is offline")
                            {
                                self.device_mut(&device.sku, &device.id)
                                    .await
                                    .set_cloud_online(false);
                            }
                        }

                        // Govee returns HTTP 200 with embedded status 400 and
                        // msg "devices not belong you" for devices no longer
                        // associated with the account (or BLE-only devices).
                        if let Some(http_err) = HttpRequestFailed::from_err(&err) {
                            if http_err.content_contains("devices not belong you") {
                                let retry_at = chrono::Utc::now() + chrono::Duration::minutes(30);
                                log::warn!(
                                    "Device {device} is not associated with your Govee account \
                                     (or is BLE-only). Skipping Platform API polls for 30 minutes. \
                                     If this device should be yours, re-add it in the Govee app."
                                );
                                self.device_mut(&device.sku, &device.id)
                                    .await
                                    .platform_not_belong_until = Some(retry_at);
                                return Ok(false);
                            }
                        }
                        return Err(err).context("get_device_state");
                    }
                }
            }
        } else {
            log::trace!(
                "device {device} wanted a status update, but there is no platform client available"
            );
        }
        Ok(false)
    }

    /// Independently verify per-device cloud reachability without changing
    /// normal LAN-first polling decisions. Cached account-list online flags
    /// are stale for many devices, so only live IoT traffic, a direct Platform
    /// response, or its explicit "Device is offline" result is authoritative.
    pub async fn probe_platform_cloud_status(
        self: &Arc<Self>,
        device: &Device,
    ) -> anyhow::Result<bool> {
        if VirtualDeviceKind::from_sku(&device.sku).is_some()
            || matches!(device.device_type(), DeviceType::Other(_))
        {
            return Ok(false);
        }

        let Some(client) = self.get_platform_client().await else {
            return Ok(false);
        };
        let Some(info) = &device.http_device_info else {
            return Ok(false);
        };

        self.device_mut(&device.sku, &device.id)
            .await
            .mark_cloud_probe_attempt();

        match client.get_device_state(info).await {
            Ok(http_state) => {
                // This probe exists only to establish reachability. Do not
                // replace a fresher/preferred LAN state with cloud data.
                self.device_mut(&device.sku, &device.id)
                    .await
                    .observe_http_device_state(&http_state);
                Ok(true)
            }
            Err(err) => {
                let explicitly_offline = HttpRequestFailed::from_err(&err)
                    .map(|http_err| {
                        http_err.content_contains("Device is offline")
                            || http_err.content_contains("device is offline")
                    })
                    .unwrap_or(false);
                if explicitly_offline {
                    self.device_mut(&device.sku, &device.id)
                        .await
                        .set_cloud_online(false);
                    return Ok(true);
                }
                Err(err).context("probe Platform cloud status")
            }
        }
    }

    async fn poll_lan_api<F: Fn(&LanDeviceStatus) -> bool>(
        self: &Arc<Self>,
        device: &LanDevice,
        acceptor: F,
    ) -> anyhow::Result<()> {
        match self.get_lan_client().await {
            Some(client) => {
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() <= deadline {
                    let status = client.query_status(device).await?;
                    let accepted = (acceptor)(&status);
                    self.device_mut(&device.sku, &device.device)
                        .await
                        .set_lan_device_status(status);
                    if accepted {
                        break;
                    }
                    sleep(Duration::from_millis(100)).await;
                }
                self.notify_of_state_change(&device.device).await?;
                Ok(())
            }
            None => anyhow::bail!("no lan client"),
        }
    }

    /// Deliver a feature packet over LAN, then require a `devStatus` reply.
    /// `ptReal` itself is UDP and has no acknowledgement, so the status query
    /// is a liveness check rather than value verification. Its retry schedule
    /// is the configured `GOVEE_LAN_QUERY_ATTEMPTS` policy.
    async fn send_lan_feature_command(
        self: &Arc<Self>,
        device: &Device,
        feature: &str,
        commands: Vec<String>,
    ) -> anyhow::Result<()> {
        let lan_device = device
            .lan_device
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("{device} was not discovered on the LAN"))?;
        let client = self
            .get_lan_client()
            .await
            .ok_or_else(|| anyhow::anyhow!("LAN client is not running"))?;

        log::info!("Using LAN API to set {feature} for {device}");
        lan_device
            .send_real(commands)
            .await
            .with_context(|| format!("send {feature} to {device} over LAN"))?;

        let status = client.query_status(lan_device).await.with_context(|| {
            format!("{device} did not answer LAN status probes after {feature}")
        })?;
        self.device_mut(&device.sku, &device.id)
            .await
            .set_lan_device_status(status);
        Ok(())
    }

    async fn send_platform_segment_command(
        self: &Arc<Self>,
        device: &Device,
        segment: u32,
        off: bool,
        brightness: Option<u8>,
        color: Option<DeviceColor>,
    ) -> anyhow::Result<()> {
        if off {
            anyhow::bail!(
                "Platform API cannot safely turn off one segment; LAN or IoT ptReal is required"
            );
        }
        let client = self
            .get_platform_client()
            .await
            .ok_or_else(|| anyhow::anyhow!("Platform API is unavailable"))?;
        let info = device
            .http_device_info
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Platform metadata is missing for {device}"))?;

        log::info!("Using Platform API for {device} segment {segment}");
        if let Some(brightness) = brightness {
            let result = client
                .set_segment_brightness(info, segment, brightness)
                .await;
            self.observe_platform_result(device, result).await?;
        }
        if let Some(color) = color {
            let result = client
                .set_segment_rgb(info, segment, color.r, color.g, color.b)
                .await;
            self.observe_platform_result(device, result).await?;
        }
        Ok(())
    }

    async fn send_platform_dreamview_command(
        self: &Arc<Self>,
        device: &Device,
        enabled: bool,
    ) -> anyhow::Result<()> {
        let client = self
            .get_platform_client()
            .await
            .ok_or_else(|| anyhow::anyhow!("Platform API is unavailable"))?;
        let info = device
            .http_device_info
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Platform metadata is missing for {device}"))?;

        log::info!("Using Platform API to request DreamView for {device}; acceptance does not confirm the current mode");
        let result = client
            .set_toggle_state(info, "dreamViewToggle", enabled)
            .await;
        self.observe_platform_result(device, result).await?;
        Ok(())
    }

    /// Set a segment through the selected control mode.
    /// Independent segment brightness requires the Platform capability.
    pub async fn device_set_segment(
        self: &Arc<Self>,
        device: &Device,
        segment: u32,
        off: bool,
        brightness: Option<u8>,
        color: Option<DeviceColor>,
    ) -> anyhow::Result<()> {
        if !off && brightness.is_none() && color.is_none() {
            return Ok(());
        }

        let mode = self.control_mode();
        let order = feature_transport_order(device.lan_device.is_some(), mode);
        if order.is_empty() {
            anyhow::bail!(
                "Unable to control segment {segment} for {device}: device was not discovered on \
                 LAN and LAN cloud control is disabled in LAN only mode"
            );
        }

        let local_color = if off {
            Some(DeviceColor { r: 0, g: 0, b: 0 })
        } else {
            color
        };
        let mut failures = vec![];

        for transport in order {
            let result = match transport {
                FeatureTransport::Lan => match local_color {
                    Some(color) => {
                        if brightness.is_some() && !off {
                            log::debug!(
                                "LAN segment packets do not expose independent brightness; \
                                 applying RGB locally for {device} segment {segment}"
                            );
                        }
                        self.send_lan_feature_command(
                            device,
                            &format!("segment {segment}"),
                            segment_color_ptreal_commands(segment, color.r, color.g, color.b),
                        )
                        .await
                    }
                    None => Err(anyhow::anyhow!(
                        "independent segment brightness is not supported by the LAN protocol"
                    )),
                },
                FeatureTransport::Iot => match local_color {
                    Some(color) => match self.iot_feature_path(device).await {
                        Some((iot, entry)) => {
                            log::info!("Using IoT API for {device} segment {segment}");
                            iot.send_real(
                                entry,
                                segment_color_ptreal_commands(segment, color.r, color.g, color.b),
                            )
                            .await
                        }
                        None => Err(anyhow::anyhow!("IoT API is unavailable for {device}")),
                    },
                    None => Err(anyhow::anyhow!(
                        "independent segment brightness is not supported by the IoT ptReal path"
                    )),
                },
                FeatureTransport::Platform => {
                    self.send_platform_segment_command(device, segment, off, brightness, color)
                        .await
                }
            };

            match result {
                Ok(()) => {
                    if local_color.is_some() {
                        let mut stored = self.device_mut(&device.sku, &device.id).await;
                        stored.set_active_scene(None);
                        stored.set_dreamview_enabled(false);
                    }
                    self.notify_of_state_change(&device.id).await?;
                    return Ok(());
                }
                Err(err) => {
                    log::warn!(
                        "{transport:?} segment control failed for {device} segment {segment}: \
                         {err:#}"
                    );
                    failures.push(format!("{transport:?}: {err:#}"));
                }
            }
        }

        let fallback_hint = if !mode.allows_cloud() {
            "; cloud control is disabled in LAN only mode"
        } else {
            ""
        };
        anyhow::bail!(
            "Unable to control segment {segment} for {device}{fallback_hint}: {}",
            failures.join("; ")
        )
    }

    /// Toggle an automatically identified video center using the selected mode.
    /// Command acceptance never substitutes for an observed mode state.
    pub async fn device_set_dreamview(
        self: &Arc<Self>,
        device: &Device,
        enabled: bool,
    ) -> anyhow::Result<()> {
        if !self.device_supports_dreamview(device).await {
            anyhow::bail!(
                "Unable to set video DreamView for {device}: it is not a selected video sync center"
            );
        }
        let mode = self.control_mode();
        let order = feature_transport_order(device.lan_device.is_some(), mode);
        if order.is_empty() {
            anyhow::bail!(
                "Unable to set DreamView for {device}: device was not discovered on LAN and LAN \
                 cloud control is disabled in LAN only mode"
            );
        }

        let mut failures = vec![];
        for transport in order {
            let result = match transport {
                FeatureTransport::Lan => {
                    self.send_lan_feature_command(
                        device,
                        "DreamView",
                        dreamview_ptreal_commands(enabled),
                    )
                    .await
                }
                FeatureTransport::Iot => match self.iot_feature_path(device).await {
                    Some((iot, entry)) => {
                        log::info!("Using IoT API to set DreamView for {device}");
                        iot.send_real(entry, dreamview_ptreal_commands(enabled))
                            .await
                    }
                    None => Err(anyhow::anyhow!("IoT API is unavailable for {device}")),
                },
                FeatureTransport::Platform => {
                    self.send_platform_dreamview_command(device, enabled).await
                }
            };

            match result {
                Ok(()) => {
                    self.device_mut(&device.sku, &device.id)
                        .await
                        .request_dreamview(enabled);
                    self.notify_of_state_change(&device.id).await?;
                    return Ok(());
                }
                Err(err) => {
                    log::warn!("{transport:?} DreamView control failed for {device}: {err:#}");
                    failures.push(format!("{transport:?}: {err:#}"));
                }
            }
        }

        let fallback_hint = if !mode.allows_cloud() {
            "; cloud control is disabled in LAN only mode"
        } else {
            ""
        };
        anyhow::bail!(
            "Unable to set DreamView for {device}{fallback_hint}: {}",
            failures.join("; ")
        )
    }

    /// Toggle a saved Music DreamView scene through its API-advertised sync
    /// center. This deliberately uses the Platform capability directly: the
    /// same `dreamViewToggle` instance means video DreamView on video centers,
    /// but Music DreamView on music centers, so the generic LAN packet must not
    /// be sent to the latter.
    pub async fn virtual_control_set_power(
        self: &Arc<Self>,
        definition: &VirtualControlDefinition,
        enabled: bool,
    ) -> anyhow::Result<()> {
        if definition.kind == VirtualDeviceKind::DreamViewScene {
            let device = self
                .devices()
                .await
                .into_iter()
                .find(|device| definition_matches_device(definition, device))
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "ScenicView {} has no matching Platform powerSwitch control",
                        definition.name
                    )
                })?;
            let device = self.resolve_device_for_control(&device.id).await?;
            return self.device_power_on(&device, enabled).await;
        }
        if definition.kind != VirtualDeviceKind::MusicDreamView {
            anyhow::bail!(
                "{} is not an API-backed Music DreamView scene",
                definition.name
            );
        }
        let center_id = definition.control_device_id.as_deref().ok_or_else(|| {
            anyhow::anyhow!(
                "Music DreamView scene {} has no sync center",
                definition.name
            )
        })?;
        let center = self.resolve_device_for_control(center_id).await?;
        if self.device_supports_dreamview(&center).await {
            return self.device_set_dreamview(&center, enabled).await;
        }
        if center
            .get_capability_by_instance("dreamViewToggle")
            .is_none()
        {
            anyhow::bail!(
                "Music DreamView sync center {center} does not advertise dreamViewToggle"
            );
        }

        log::info!(
            "Using Platform API to set Music DreamView scene {} through {center}",
            definition.name
        );
        self.send_platform_dreamview_command(&center, enabled)
            .await?;
        self.device_mut(&center.sku, &center.id)
            .await
            .request_dreamview(enabled);
        self.notify_of_state_change(&center.id).await?;
        Ok(())
    }

    pub async fn device_control<V: Into<JsonValue>>(
        self: &Arc<Self>,
        device: &Device,
        capability: &DeviceCapability,
        value: V,
    ) -> anyhow::Result<()> {
        let value: JsonValue = value.into();
        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                log::info!("Using Platform API to send {value:?} control to {device}");
                let result = client.control_device(info, capability, value).await;
                self.observe_platform_result(device, result).await?;
                return Ok(());
            }
        }

        anyhow::bail!("Unable to use Platform API to control {device}");
    }

    pub async fn device_light_power_on(
        self: &Arc<Self>,
        device: &Device,
        on: bool,
    ) -> anyhow::Result<()> {
        let instance_name = device
            .get_light_power_toggle_instance_name()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Don't know how to toggle just the light portion of {device}. \
                     Please share the device metadata and state if you report this issue"
                )
            })?;

        if self.control_mode().allows_lan() {
            if let Some(lan_dev) = &device.lan_device {
                let result: anyhow::Result<()> = async {
                    log::info!("Using LAN API to set {device} light power state");
                    lan_dev.send_turn(on).await?;
                    self.poll_lan_api(lan_dev, |status| status.on == on).await?;
                    if !on {
                        self.device_mut(&device.sku, &device.id)
                            .await
                            .set_active_scene(None);
                    }
                    return Ok(());
                }
                .await;
                match result {
                    Ok(()) => return Ok(()),
                    Err(err) if self.control_mode().allows_cloud() => {
                        log::warn!("LAN control failed for {device}; using cloud: {err:#}");
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        if self
            .try_humidifier_set_nightlight(device, |p| p.on = on)
            .await?
        {
            return Ok(());
        }

        if let Some((iot, entry)) = self.iot_for_device(device).await {
            log::info!("Using IoT API to set {device} light power state");
            iot.set_power_state(entry, on).await?;
            if !on {
                self.device_mut(&device.sku, &device.id)
                    .await
                    .set_active_scene(None);
            }
            return Ok(());
        }

        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                log::info!("Using Platform API to set {device} light {instance_name} state");
                let result = client.set_toggle_state(info, instance_name, on).await;
                self.observe_platform_result(device, result).await?;
                if !on {
                    self.device_mut(&device.sku, &device.id)
                        .await
                        .set_active_scene(None);
                }
                return Ok(());
            }
        }

        anyhow::bail!("Unable to control light power state for {device}");
    }

    pub async fn device_power_on(
        self: &Arc<Self>,
        device: &Device,
        on: bool,
    ) -> anyhow::Result<()> {
        if VirtualDeviceKind::from_sku(&device.sku).is_some() {
            let client = self
                .get_platform_client()
                .await
                .ok_or_else(|| anyhow::anyhow!("Platform API is unavailable for {device}"))?;
            let info = device
                .http_device_info
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Platform metadata is missing for {device}"))?;
            let result = client.set_power_state(info, on).await;
            self.observe_platform_result(device, result).await?;
            return Ok(());
        }
        if self.control_mode().allows_lan() {
            if let Some(lan_dev) = &device.lan_device {
                let result: anyhow::Result<()> = async {
                    log::info!("Using LAN API to set {device} power state");
                    lan_dev.send_turn(on).await?;
                    self.poll_lan_api(lan_dev, |status| status.on == on).await?;
                    if !on {
                        self.device_mut(&device.sku, &device.id)
                            .await
                            .set_active_scene(None);
                    }
                    return Ok(());
                }
                .await;
                match result {
                    Ok(()) => return Ok(()),
                    Err(err) if self.control_mode().allows_cloud() => {
                        log::warn!("LAN control failed for {device}; using cloud: {err:#}");
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        if let Some((iot, entry)) = self.iot_for_device(device).await {
            log::info!("Using IoT API to set {device} power state");
            iot.set_power_state(entry, on).await?;
            if !on {
                self.device_mut(&device.sku, &device.id)
                    .await
                    .set_active_scene(None);
            }
            return Ok(());
        }

        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                log::info!("Using Platform API to set {device} power state");
                let result = client.set_power_state(info, on).await;
                self.observe_platform_result(device, result).await?;
                if !on {
                    self.device_mut(&device.sku, &device.id)
                        .await
                        .set_active_scene(None);
                }
                return Ok(());
            }
        }

        anyhow::bail!("Unable to control power state for {device}");
    }

    pub async fn device_set_brightness(
        self: &Arc<Self>,
        device: &Device,
        percent: u8,
    ) -> anyhow::Result<()> {
        if self.control_mode().allows_lan() {
            if let Some(lan_dev) = &device.lan_device {
                let result: anyhow::Result<()> = async {
                    log::info!("Using LAN API to set {device} brightness");
                    lan_dev.send_brightness(percent).await?;
                    self.poll_lan_api(lan_dev, |status| status.brightness == percent)
                        .await?;
                    return Ok(());
                }
                .await;
                match result {
                    Ok(()) => return Ok(()),
                    Err(err) if self.control_mode().allows_cloud() => {
                        log::warn!("LAN control failed for {device}; using cloud: {err:#}");
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        if self
            .try_humidifier_set_nightlight(device, |p| {
                p.brightness = percent;
                p.on = true;
            })
            .await?
        {
            return Ok(());
        }

        if let Some((iot, entry)) = self.iot_for_device(device).await {
            log::info!("Using IoT API to set {device} brightness");
            iot.set_brightness(entry, percent).await?;
            return Ok(());
        }

        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                log::info!("Using Platform API to set {device} brightness");
                let result = client.set_brightness(info, percent).await;
                self.observe_platform_result(device, result).await?;
                return Ok(());
            }
        }
        anyhow::bail!("Unable to control brightness for {device}");
    }

    pub async fn device_set_color_temperature(
        self: &Arc<Self>,
        device: &Device,
        kelvin: u32,
    ) -> anyhow::Result<()> {
        if self.control_mode().allows_lan() {
            if let Some(lan_dev) = &device.lan_device {
                let result: anyhow::Result<()> = async {
                    log::info!("Using LAN API to set {device} color temperature");
                    lan_dev.send_color_temperature_kelvin(kelvin).await?;
                    self.poll_lan_api(lan_dev, |status| status.color_temperature_kelvin == kelvin)
                        .await?;
                    self.device_mut(&device.sku, &device.id)
                        .await
                        .set_active_scene(None);
                    return Ok(());
                }
                .await;
                match result {
                    Ok(()) => return Ok(()),
                    Err(err) if self.control_mode().allows_cloud() => {
                        log::warn!("LAN control failed for {device}; using cloud: {err:#}");
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        if let Some((iot, entry)) = self.iot_for_device(device).await {
            log::info!("Using IoT API to set {device} color temperature");
            iot.set_color_temperature(entry, kelvin).await?;
            self.device_mut(&device.sku, &device.id)
                .await
                .set_active_scene(None);
            return Ok(());
        }

        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                log::info!("Using Platform API to set {device} color temperature");
                let result = client.set_color_temperature(info, kelvin).await;
                self.observe_platform_result(device, result).await?;
                self.device_mut(&device.sku, &device.id)
                    .await
                    .set_active_scene(None);
                return Ok(());
            }
        }
        anyhow::bail!("Unable to control color temperature for {device}");
    }

    // FIXME: this function probably shouldn't exist here
    async fn try_humidifier_set_nightlight<F: Fn(&mut SetHumidifierNightlightParams)>(
        self: &Arc<Self>,
        device: &Device,
        apply: F,
    ) -> anyhow::Result<bool> {
        let mut params: SetHumidifierNightlightParams =
            device.nightlight_state.clone().unwrap_or_default().into();
        (apply)(&mut params);

        if let Ok(command) = Base64HexBytes::encode_for_sku(&device.sku, &params) {
            if let Some(iot) = self.get_iot_client().await {
                if let Some(info) = &device.undoc_device_info {
                    log::info!("Using IoT API to set {device} color");
                    iot.send_real(&info.entry, command.base64()).await?;
                    return Ok(true);
                }
            }
        }

        Ok(false)
    }

    pub async fn humidifier_set_parameter(
        self: &Arc<Self>,
        device: &Device,
        work_mode: i64,
        value: i64,
    ) -> anyhow::Result<()> {
        if let Ok(command) = Base64HexBytes::encode_for_sku(
            &device.sku,
            &SetHumidifierMode {
                mode: work_mode as u8,
                param: value as u8,
            },
        ) {
            if let Some(iot) = self.get_iot_client().await {
                if let Some(info) = &device.undoc_device_info {
                    iot.send_real(&info.entry, command.base64()).await?;
                    return Ok(());
                }
            }
        }

        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                let result = client.set_work_mode(info, work_mode, value).await;
                self.observe_platform_result(device, result).await?;
                return Ok(());
            }
        }
        anyhow::bail!("Unable to control humidifier parameter work_mode={work_mode} for {device}");
    }

    pub async fn device_set_color_rgb(
        self: &Arc<Self>,
        device: &Device,
        r: u8,
        g: u8,
        b: u8,
    ) -> anyhow::Result<()> {
        if self.control_mode().allows_lan() {
            if let Some(lan_dev) = &device.lan_device {
                let result: anyhow::Result<()> = async {
                    let color = crate::lan_api::DeviceColor { r, g, b };
                    log::info!("Using LAN API to set {device} color");
                    lan_dev.send_color_rgb(color).await?;
                    self.poll_lan_api(lan_dev, |status| status.color == color)
                        .await?;
                    self.device_mut(&device.sku, &device.id)
                        .await
                        .set_active_scene(None);
                    return Ok(());
                }
                .await;
                match result {
                    Ok(()) => return Ok(()),
                    Err(err) if self.control_mode().allows_cloud() => {
                        log::warn!("LAN control failed for {device}; using cloud: {err:#}");
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        if self
            .try_humidifier_set_nightlight(device, |p| {
                p.r = r;
                p.g = g;
                p.b = b;
                p.on = true;
            })
            .await?
        {
            return Ok(());
        }

        if let Some((iot, entry)) = self.iot_for_device(device).await {
            log::info!("Using IoT API to set {device} color");
            iot.set_color_rgb(entry, r, g, b).await?;
            self.device_mut(&device.sku, &device.id)
                .await
                .set_active_scene(None);
            return Ok(());
        }

        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                log::info!("Using Platform API to set {device} color");
                let result = client.set_color_rgb(info, r, g, b).await;
                self.observe_platform_result(device, result).await?;
                self.device_mut(&device.sku, &device.id)
                    .await
                    .set_active_scene(None);
                return Ok(());
            }
        }
        anyhow::bail!("Unable to control color for {device}");
    }

    pub async fn poll_after_control(self: &Arc<Self>, id: String) {
        let Some(device) = self.device_by_id(&id).await else {
            return;
        };

        if VirtualDeviceKind::from_sku(&device.sku).is_some() {
            let Some(definition) = self.virtual_control_for_device(&device).await else {
                log::warn!(
                    "Cannot refresh {device} after control because its member topology is unknown"
                );
                return;
            };

            // The Platform API cannot poll BaseGroup/DreamViewScenic objects.
            // Refresh their real members instead so aggregate state converges
            // promptly after a successful group command.
            sleep(Duration::from_secs(2)).await;
            log::info!("Polling members of {device} to refresh aggregate state after control");
            for member_id in definition.member_ids {
                let Some(member) = self.resolve_device(&member_id).await else {
                    log::debug!("Virtual control {device} references unknown member {member_id}");
                    continue;
                };
                if let Some(lan_device) = &member.lan_device {
                    if let Err(err) = self.poll_lan_api(lan_device, |_| true).await {
                        log::warn!("Polling {member} via LAN after group control failed: {err:#}");
                    }
                } else {
                    match self.poll_platform_api(&member).await {
                        Ok(true) => {}
                        Ok(false) => {
                            if let Err(err) = self.poll_iot_api(&member).await {
                                log::warn!(
                                    "Polling {member} via IoT after group control failed: {err:#}"
                                );
                            }
                        }
                        Err(err) => {
                            log::warn!(
                                "Polling {member} via Platform after group control failed: {err:#}"
                            );
                            if let Err(err) = self.poll_iot_api(&member).await {
                                log::warn!(
                                    "Polling {member} via IoT after Platform failure failed: {err:#}"
                                );
                            }
                        }
                    }
                }
            }
            return;
        }

        let iot_available = self.get_iot_client().await.is_some();

        if device.pollable_via_iot() && iot_available {
            return;
        }
        if self.control_mode().allows_lan() && device.pollable_via_lan() {
            return;
        }

        // Add a slight delay, as the status returned
        // by the platform API isn't guaranteed to be
        // coherent with the command we just issued
        // right away :-/
        sleep(Duration::from_secs(5)).await;

        log::info!("Polling {device} to get latest state after control");
        if let Err(err) = self.poll_platform_api(&device).await {
            log::error!("Polling {device} failed: {err:#}");
        }
    }

    pub async fn device_list_scenes(&self, device: &Device) -> anyhow::Result<Vec<String>> {
        let catalog = self.device_list_scenes_categorized(device).await?;
        Ok(sort_and_dedup_scenes(
            catalog
                .into_iter()
                .flat_map(|category| category.scenes.into_iter().map(|scene| scene.name))
                .collect(),
        ))
    }

    /// Clears every device's in-memory scene catalog. The MQTT cache-purge
    /// controls clear both this cache and the on-disk API cache.
    pub async fn clear_scene_catalogs(&self) {
        for device in self.devices_by_id.lock().await.values_mut() {
            device.clear_scene_catalog();
        }
    }

    /// Returns the merged scene catalog while preserving Govee's categories,
    /// thumbnails and hints. Platform-only and decoded-database scenes are kept
    /// in an additional category, so no control path loses scenes supplied by
    /// another source.
    pub async fn device_list_scenes_categorized(
        &self,
        device: &Device,
    ) -> anyhow::Result<Vec<SceneCatalogCategory>> {
        let device = self
            .device_by_id(&device.id)
            .await
            .unwrap_or_else(|| device.clone());
        let cached = device.scene_catalog_cache().cloned();

        if let Some(cached) = &cached {
            if !self.should_refresh_scene_catalog(&device, cached).await {
                return Ok(cached.categories.clone());
            }
        }

        let mut catalog = self.fetch_scene_catalog(&device).await;
        if catalog.categories.is_empty() {
            if let Some(cached) = &cached {
                if !cached.categories.is_empty() {
                    log::warn!(
                        "Scene catalog refresh returned no scenes for {device}; using cached catalog"
                    );
                    catalog.categories = cached.categories.clone();
                }
            }
        }

        // Do not pin a device to an empty result: its cloud metadata may not
        // have arrived yet and a later registration should retry the lookup.
        if !catalog.categories.is_empty() {
            self.device_mut(&device.sku, &device.id)
                .await
                .set_scene_catalog(catalog.clone());
        }

        Ok(catalog.categories)
    }

    async fn fetch_scene_catalog(&self, device: &Device) -> SceneCatalogCache {
        let platform_signature = scene_platform_signature(device);
        let mut platform_names = vec![];

        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                match client.list_scene_names(info).await {
                    Ok(names) => platform_names = sort_and_dedup_scenes(names),
                    Err(err) => {
                        log::warn!("Unable to list Platform API scenes for {device}: {err:#}");
                    }
                }
            }
        }

        let undoc_categories = if !self.control_mode().allows_cloud() {
            vec![]
        } else {
            match GoveeUndocumentedApi::get_scenes_for_device(&device.sku).await {
                Ok(categories) => categories,
                Err(err) => {
                    log::trace!("Undocumented scene catalog unavailable for {device}: {err:#}");
                    vec![]
                }
            }
        };
        let decoded_names = crate::service::scene_database::scene_names_for_sku(&device.sku);
        let categories =
            merge_scene_catalog_sources(undoc_categories, platform_names, decoded_names);

        if categories.is_empty() {
            log::trace!("No scene data available for {device} from any source");
        }

        SceneCatalogCache {
            platform_signature,
            categories,
        }
    }

    async fn should_refresh_scene_catalog(
        &self,
        device: &Device,
        cache: &SceneCatalogCache,
    ) -> bool {
        if self.get_platform_client().await.is_none() {
            return false;
        }

        let current_signature = scene_platform_signature(device);
        current_signature.is_some() && current_signature != cache.platform_signature
    }

    pub async fn device_list_capability_options(
        &self,
        device: &Device,
        instance: &str,
    ) -> anyhow::Result<Vec<String>> {
        if instance.eq_ignore_ascii_case("lightScene") {
            let options = self
                .device_list_scenes(device)
                .await?
                .into_iter()
                .filter(|scene| !scene.is_empty() && !scene.starts_with("Music: "))
                .collect::<Vec<_>>();

            if !options.is_empty() {
                return Ok(options);
            }
        }

        if let Some(info) = &device.http_device_info {
            if let Some(client) = self.get_platform_client().await {
                return Ok(sort_and_dedup_scenes(
                    client.list_capability_names(info, instance).await?,
                ));
            }
        }

        let options = enum_capability_names_from_device_info(device, instance);
        if !options.is_empty() {
            return Ok(sort_and_dedup_scenes(options));
        }

        Ok(vec![])
    }

    pub async fn device_list_music_modes(&self, device: &Device) -> anyhow::Result<Vec<String>> {
        if let Some(info) = &device.http_device_info {
            if let Some(client) = self.get_platform_client().await {
                return Ok(sort_and_dedup_scenes(client.list_music_mode_names(info)?));
            }

            let options = info
                .capability_by_instance("musicMode")
                .and_then(|cap| cap.struct_field_by_name("musicMode"))
                .and_then(|field| match &field.field_type {
                    crate::platform_api::DeviceParameters::Enum { options } => {
                        Some(options.iter().map(|opt| opt.name.to_string()).collect())
                    }
                    _ => None,
                })
                .unwrap_or_default();

            return Ok(sort_and_dedup_scenes(options));
        }

        Ok(vec![])
    }

    pub async fn device_set_target_temperature(
        self: &Arc<Self>,
        device: &Device,
        instance_name: &str,
        target: TemperatureValue,
    ) -> anyhow::Result<()> {
        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                log::info!("Using Platform API to set {device} target temperature to {target}");
                let result = client
                    .set_target_temperature(info, instance_name, target)
                    .await;
                self.observe_platform_result(device, result).await?;
                return Ok(());
            }
        }

        anyhow::bail!("Unable to set temperature for {device}");
    }

    pub async fn device_set_scene(
        self: &Arc<Self>,
        device: &Device,
        scene: &str,
    ) -> anyhow::Result<()> {
        let avoid_platform_api = device.avoid_platform_api();
        let decoded_commands = crate::service::scene_database::scene_commands(&device.sku, scene);
        let platform_path = if avoid_platform_api {
            None
        } else {
            self.get_platform_client()
                .await
                .and_then(|client| device.http_device_info.as_ref().map(|info| (client, info)))
        };
        let iot_path = if decoded_commands.is_some() {
            self.iot_for_device(device).await
        } else {
            None
        };
        let order = scene_transport_order(
            device.lan_device.is_some(),
            platform_path.is_some(),
            iot_path.is_some(),
            self.control_mode(),
        );

        if order.is_empty() {
            anyhow::bail!(
                "Unable to set scene {scene} for {device}: no LAN, Platform, or IoT scene path is available"
            );
        }

        let mut failures = vec![];
        for transport in order {
            let result = match transport {
                FeatureTransport::Lan => {
                    if let Some(commands) = decoded_commands.clone() {
                        self.send_lan_feature_command(device, &format!("scene {scene}"), commands)
                            .await
                    } else {
                        let lan_device = device
                            .lan_device
                            .as_ref()
                            .expect("scene transport order requires a LAN device");
                        log::debug!(
                            "Trying LAN API (undocumented catalog) for {device} scene {scene}"
                        );
                        let result = if self.control_mode().allows_cloud() {
                            lan_device.set_scene_by_name(scene).await
                        } else {
                            Err(anyhow::anyhow!(
                                "Scene has no local encoding in LAN only mode"
                            ))
                        };
                        match result {
                            Ok(()) => async {
                                let client = self.get_lan_client().await.ok_or_else(|| {
                                    anyhow::anyhow!("LAN client is not running")
                                })?;
                                let status = client.query_status(lan_device).await.with_context(
                                    || {
                                        format!(
                                            "{device} did not answer LAN status probes after scene {scene}"
                                        )
                                    },
                                )?;
                                self.device_mut(&device.sku, &device.id)
                                    .await
                                    .set_lan_device_status(status);
                                log::info!(
                                    "Using LAN API (undocumented catalog) to set {device} to scene {scene}"
                                );
                                Ok::<(), anyhow::Error>(())
                            }
                            .await,
                            Err(err) => Err(err),
                        }
                    }
                }
                FeatureTransport::Platform => {
                    let (client, info) = platform_path
                        .as_ref()
                        .expect("scene transport order requires a Platform path");
                    if device.lan_device.is_some() {
                        log::info!(
                            "Using Platform API to set {device} to scene {scene} after the local path was unavailable"
                        );
                    } else {
                        log::info!(
                            "Using Platform API to set {device} to scene {scene} (device not discovered on LAN)"
                        );
                    }
                    let result = client.set_scene_by_name(info, scene).await;
                    self.observe_platform_result(device, result)
                        .await
                        .map(|_| ())
                }
                FeatureTransport::Iot => {
                    let (iot, entry) = iot_path
                        .as_ref()
                        .expect("scene transport order requires an IoT path");
                    let commands = decoded_commands
                        .clone()
                        .expect("IoT scene path requires decoded commands");
                    log::info!("Using IoT API (decoded database) to set {device} to scene {scene}");
                    iot.send_real(entry, commands).await
                }
            };

            match result {
                Ok(()) => {
                    let mut stored = self.device_mut(&device.sku, &device.id).await;
                    if let Some(mode) = scene.strip_prefix("Music: ") {
                        stored.set_active_music_mode(mode, 100, true);
                    } else {
                        stored.set_active_scene(Some(scene));
                    }
                    drop(stored);
                    self.notify_of_state_change(&device.id).await?;
                    return Ok(());
                }
                Err(err) => {
                    log::warn!(
                        "{transport:?} scene control failed for {device} scene {scene}: {err:#}"
                    );
                    failures.push(format!("{transport:?}: {err:#}"));
                }
            }
        }

        anyhow::bail!(
            "Unable to set scene {scene} for {device}: {}",
            failures.join("; ")
        );
    }

    pub async fn device_set_capability_option(
        self: &Arc<Self>,
        device: &Device,
        instance: &str,
        option: &str,
    ) -> anyhow::Result<()> {
        if matches!(instance, "lightScene" | "diyScene") {
            self.device_set_scene(device, option).await?;
            self.device_mut(&device.sku, &device.id)
                .await
                .set_active_scene_for_instance(Some(instance), Some(option));
            return Ok(());
        }

        let avoid_platform_api = device.avoid_platform_api();

        if !avoid_platform_api {
            if let Some(client) = self.get_platform_client().await {
                if let Some(info) = &device.http_device_info {
                    log::info!("Using Platform API to set {device} {instance} to {option}");
                    let result = client.set_capability_by_name(info, instance, option).await;
                    self.observe_platform_result(device, result).await?;
                    self.device_mut(&device.sku, &device.id)
                        .await
                        .set_active_scene_for_instance(Some(instance), Some(option));
                    return Ok(());
                }
            }
        }

        anyhow::bail!("Unable to set {instance} for {device}");
    }

    pub async fn device_set_music_mode(
        self: &Arc<Self>,
        device: &Device,
        mode: &str,
    ) -> anyhow::Result<()> {
        let (sensitivity, auto_color) = device
            .active_music_mode()
            .map(|music| (music.sensitivity, music.auto_color))
            .unwrap_or((100, true));

        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                log::info!("Using Platform API to set {device} music mode to {mode}");
                let result = client
                    .set_music_mode(info, mode, sensitivity, auto_color)
                    .await;
                self.observe_platform_result(device, result).await?;
                self.device_mut(&device.sku, &device.id)
                    .await
                    .set_active_music_mode(mode, sensitivity, auto_color);
                return Ok(());
            }
        }

        anyhow::bail!("Unable to set music mode for {device}");
    }

    pub async fn device_set_music_sensitivity(
        self: &Arc<Self>,
        device: &Device,
        sensitivity: u32,
    ) -> anyhow::Result<()> {
        let music = device
            .active_music_mode()
            .cloned()
            .or_else(|| {
                device.active_scene_name().and_then(|scene| {
                    scene.strip_prefix("Music: ").map(|mode| {
                        crate::service::device::ActiveMusicModeInfo {
                            mode: mode.to_string(),
                            sensitivity: 100,
                            auto_color: true,
                        }
                    })
                })
            })
            .ok_or_else(|| anyhow::anyhow!("Music mode is not currently active for {device}"))?;

        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                log::info!("Using Platform API to set {device} music sensitivity to {sensitivity}");
                let result = client
                    .set_music_mode(info, &music.mode, sensitivity, music.auto_color)
                    .await;
                self.observe_platform_result(device, result).await?;
                self.device_mut(&device.sku, &device.id)
                    .await
                    .update_active_music_mode(Some(sensitivity), None)?;
                return Ok(());
            }
        }

        anyhow::bail!("Unable to set music sensitivity for {device}");
    }

    pub async fn device_set_music_auto_color(
        self: &Arc<Self>,
        device: &Device,
        auto_color: bool,
    ) -> anyhow::Result<()> {
        let music = device
            .active_music_mode()
            .cloned()
            .or_else(|| {
                device.active_scene_name().and_then(|scene| {
                    scene.strip_prefix("Music: ").map(|mode| {
                        crate::service::device::ActiveMusicModeInfo {
                            mode: mode.to_string(),
                            sensitivity: 100,
                            auto_color: true,
                        }
                    })
                })
            })
            .ok_or_else(|| anyhow::anyhow!("Music mode is not currently active for {device}"))?;

        if let Some(client) = self.get_platform_client().await {
            if let Some(info) = &device.http_device_info {
                log::info!("Using Platform API to set {device} music autoColor to {auto_color}");
                let result = client
                    .set_music_mode(info, &music.mode, music.sensitivity, auto_color)
                    .await;
                self.observe_platform_result(device, result).await?;
                self.device_mut(&device.sku, &device.id)
                    .await
                    .update_active_music_mode(None, Some(auto_color))?;
                return Ok(());
            }
        }

        anyhow::bail!("Unable to set music autoColor for {device}");
    }

    /// Program music mode with a caller-chosen palette. LAN-only: the
    /// frames ride `ptReal`, and no other transport is verified for them
    /// (docs/MUSIC_MODE.md). The burst is UDP without acknowledgement, so
    /// it is sent twice, like the Govee app does — the sequence is
    /// idempotent, and a lost burst otherwise means a silently ignored
    /// command.
    pub async fn device_set_music_palette(
        self: &Arc<Self>,
        device: &Device,
        command: &SetMusicPalette,
    ) -> anyhow::Result<()> {
        let encoded = Base64HexBytes::encode_for_sku("Generic:Light", command)?.base64();

        if let Some(lan_dev) = device
            .lan_device
            .as_ref()
            .filter(|_| self.control_mode().allows_lan())
        {
            log::info!("Using LAN API to set {device} music palette");
            lan_dev.send_real(encoded.clone()).await?;
            sleep(Duration::from_millis(300)).await;
            lan_dev.send_real(encoded).await?;
            // The device no longer shows whatever scene the bridge last
            // applied; music mode replaces it.
            self.device_mut(&device.sku, &device.id)
                .await
                .set_active_scene(None);
            return Ok(());
        }

        anyhow::bail!(
            "Unable to set music palette for {device}: it was not discovered \
             on the LAN. Music palettes are LAN-only; check that LAN Control \
             is enabled for this device in the Govee Home app"
        );
    }

    // Take care not to call this while you hold a mutable device
    // reference, as that will deadlock!
    pub async fn notify_of_state_change(self: &Arc<Self>, device_id: &str) -> anyhow::Result<()> {
        let Some(canonical_device) = self.device_by_id(&device_id).await else {
            anyhow::bail!("cannot find device {device_id}!?");
        };

        // Emit event for any interested extensions
        self.event_bus
            .emit(crate::service::event_bus::Event::DeviceStateChanged {
                device_id: device_id.to_string(),
            });

        if let Some(hass) = self.get_hass_client().await {
            // Mark device as online since we just got a state update
            let avail_topic = crate::service::hass::device_availability_topic(&canonical_device);
            if let Err(err) = hass.publish_retained(&avail_topic, "online").await {
                log::warn!("Failed to publish device availability for {device_id}: {err:#}");
            }

            hass.advise_hass_of_light_state(&canonical_device, self)
                .await?;

            // Virtual Platform controls derive their switch state from member
            // devices, so member updates must refresh those switch topics too.
            for virtual_device in self.virtual_devices_for_member(device_id).await {
                hass.advise_hass_of_light_state(&virtual_device, self)
                    .await?;
            }

            // Keep locally configured MQTT group entities synchronized for the
            // same reason. They are not part of devices_by_id and therefore do
            // not receive the normal per-device notification automatically.
            for (group_id, group) in crate::service::device_config::get_groups() {
                if group
                    .members
                    .iter()
                    .any(|member| member.eq_ignore_ascii_case(device_id))
                {
                    let entity =
                        crate::hass_mqtt::group_light::GroupLight::new(&group_id, &group, self);
                    crate::hass_mqtt::instance::EntityInstance::notify_state(&entity, &hass)
                        .await?;
                }
            }
        }

        Ok(())
    }

    /// Publish bridge-level "offline" status and disconnect cleanly.
    /// Per-device availability is handled by AvailabilityExtension::stop().
    pub async fn graceful_shutdown(self: &Arc<Self>) {
        log::info!("Graceful shutdown: publishing offline status");

        if let Some(hass) = self.get_hass_client().await {
            // Mark global bridge as offline
            if let Err(err) = hass
                .publish_retained(crate::service::hass::availability_topic(), "offline")
                .await
            {
                log::warn!("Failed to publish bridge offline: {err:#}");
            }

            // Publish bridge info with offline state
            let bridge_info = serde_json::json!({
                "version": crate::version_info::govee_version(),
                "state": "offline",
            });
            let _ = hass
                .publish_retained("gv2mqtt/bridge/info", bridge_info.to_string())
                .await;

            // Give MQTT time to flush
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }

        log::info!("Graceful shutdown complete");
    }
}

pub fn sort_and_dedup_scenes(scenes: Vec<String>) -> Vec<String> {
    let mut deduped = vec![];
    let mut seen = HashSet::new();
    let mut has_empty = false;

    for scene in scenes {
        if scene.is_empty() {
            has_empty = true;
            continue;
        }

        if seen.insert(scene.to_ascii_lowercase()) {
            deduped.push(scene);
        }
    }

    if has_empty {
        deduped.insert(0, String::new());
    }

    deduped
}

fn scene_platform_signature(device: &Device) -> Option<String> {
    let info = device.http_device_info.as_ref()?;
    let mut capabilities: Vec<_> = info
        .capabilities
        .iter()
        .map(|capability| format!("{capability:?}"))
        .collect();
    capabilities.sort();
    Some(format!(
        "{}:{}:{}",
        info.sku,
        info.device,
        capabilities.join("|")
    ))
}

fn merge_scene_catalog_sources(
    undoc_categories: Vec<LightEffectCategory>,
    platform_names: Vec<String>,
    decoded_names: Vec<String>,
) -> Vec<SceneCatalogCategory> {
    let mut seen = HashSet::new();
    let mut categories = vec![];

    for category in undoc_categories {
        let mut scenes = vec![];
        for scene in category.scenes {
            let valid = scene
                .light_effects
                .iter()
                .any(|effect| effect.scene_code != 0);
            let key = scene.scene_name.to_ascii_lowercase();
            if valid && !scene.scene_name.is_empty() && seen.insert(key) {
                scenes.push(SceneCatalogEntry {
                    name: scene.scene_name,
                    icon_urls: scene.icon_urls,
                    hint: (!scene.scenes_hint.is_empty()).then_some(scene.scenes_hint),
                });
            }
        }

        if !scenes.is_empty() {
            categories.push(SceneCatalogCategory {
                name: category.category_name,
                scenes,
            });
        }
    }

    let mut additional = vec![];
    for name in platform_names.into_iter().chain(decoded_names) {
        let key = name.to_ascii_lowercase();
        if !name.is_empty() && seen.insert(key) {
            additional.push(SceneCatalogEntry {
                name,
                icon_urls: vec![],
                hint: None,
            });
        }
    }

    if !additional.is_empty() {
        categories.push(SceneCatalogCategory {
            name: if categories.is_empty() {
                "All".to_string()
            } else {
                "Additional".to_string()
            },
            scenes: additional,
        });
    }

    categories
}

fn enum_capability_names_from_device_info(device: &Device, instance: &str) -> Vec<String> {
    let Some(info) = &device.http_device_info else {
        return vec![];
    };

    let Some(cap) = info.capability_by_instance(instance) else {
        return vec![];
    };

    let Some(crate::platform_api::DeviceParameters::Enum { options }) = &cap.parameters else {
        return vec![];
    };

    options.iter().map(|opt| opt.name.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::{
        feature_transport_order, merge_scene_catalog_sources, scene_transport_order,
        sort_and_dedup_scenes, FeatureTransport, State,
    };
    use crate::lan_api::LanDevice;
    use crate::platform_api::HttpDeviceInfo;
    use crate::service::control::ControlMode;
    use crate::undoc_api::{LightEffectCategory, LightEffectEntry, LightEffectScene};
    use serde_json::json;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;

    #[test]
    fn all_transport_orders_follow_the_selected_mode() {
        assert_eq!(
            feature_transport_order(true, ControlMode::LanFirst),
            vec![
                FeatureTransport::Lan,
                FeatureTransport::Platform,
                FeatureTransport::Iot
            ]
        );
        assert_eq!(
            feature_transport_order(true, ControlMode::LanOnly),
            vec![FeatureTransport::Lan]
        );
        assert_eq!(
            feature_transport_order(true, ControlMode::Cloud),
            vec![FeatureTransport::Platform, FeatureTransport::Iot]
        );
        assert!(feature_transport_order(false, ControlMode::LanOnly).is_empty());
        assert_eq!(
            scene_transport_order(true, true, false, ControlMode::Cloud),
            vec![FeatureTransport::Platform]
        );
        assert_eq!(State::new().control_mode(), ControlMode::LanFirst);
    }

    #[tokio::test]
    async fn resolve_device_matches_supported_labels_case_insensitively() {
        let state = Arc::new(State::new());
        let id = "AA:BB:CC:DD:EE:FF:42:2A";
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50));

        {
            let mut device = state.device_mut("H6000", id).await;
            device.set_lan_device(LanDevice {
                ip,
                device: id.to_string(),
                sku: "H6000".to_string(),
                ble_version_hard: String::new(),
                ble_version_soft: String::new(),
                wifi_version_hard: String::new(),
                wifi_version_soft: String::new(),
            });
            device.http_device_info = Some(HttpDeviceInfo {
                sku: "H6000".to_string(),
                device: id.to_string(),
                device_name: "Desk Lamp".to_string(),
                device_type: Default::default(),
                capabilities: vec![],
            });
        }

        for label in [
            "Desk Lamp",
            "desk lamp",
            id,
            "aabbccddeeff422a",
            "aa_bb_cc_dd_ee_ff_42_2a",
            "H6000_422A",
            "192.168.1.50",
        ] {
            let resolved = state.resolve_device(label).await;
            assert_eq!(resolved.as_ref().map(|device| device.id.as_str()), Some(id));
        }
    }

    #[tokio::test]
    async fn resolve_device_read_only_returns_error_for_missing_device() {
        let state = Arc::new(State::new());
        let error = state
            .resolve_device_read_only("missing-device")
            .await
            .unwrap_err();

        assert!(error
            .to_string()
            .contains("device 'missing-device' not found"));
    }

    #[test]
    fn scene_catalog_only_includes_runnable_undocumented_scenes() {
        let categories = vec![LightEffectCategory {
            category_id: 1,
            category_name: "Life".to_string(),
            scenes: vec![
                LightEffectScene {
                    scene_id: 10,
                    icon_urls: vec!["https://example.invalid/forest.png".to_string()],
                    scene_name: "Forest".to_string(),
                    analytic_name: "forest".to_string(),
                    scene_type: 0,
                    scene_code: 0,
                    scence_category_id: 1,
                    pop_up_prompt: 0,
                    scenes_hint: "Animated greens".to_string(),
                    rule: json!({}),
                    light_effects: vec![LightEffectEntry {
                        scence_param_id: 100,
                        scence_name: "Forest".to_string(),
                        scence_param: String::new(),
                        scene_code: 1,
                        special_effect: vec![],
                        cmd_version: None,
                        scene_type: 0,
                        diy_effect_code: vec![],
                        diy_effect_str: String::new(),
                        rules: vec![],
                        speed_info: json!({}),
                    }],
                    voice_url: String::new(),
                    create_time: 0,
                },
                LightEffectScene {
                    scene_id: 11,
                    icon_urls: vec![],
                    scene_name: "Broken".to_string(),
                    analytic_name: "broken".to_string(),
                    scene_type: 0,
                    scene_code: 0,
                    scence_category_id: 1,
                    pop_up_prompt: 0,
                    scenes_hint: String::new(),
                    rule: json!({}),
                    light_effects: vec![LightEffectEntry {
                        scence_param_id: 101,
                        scence_name: "Broken".to_string(),
                        scence_param: String::new(),
                        scene_code: 0,
                        special_effect: vec![],
                        cmd_version: None,
                        scene_type: 0,
                        diy_effect_code: vec![],
                        diy_effect_str: String::new(),
                        rules: vec![],
                        speed_info: json!({}),
                    }],
                    voice_url: String::new(),
                    create_time: 0,
                },
            ],
        }];

        let catalog = merge_scene_catalog_sources(categories, vec![], vec![]);
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].name, "Life");
        assert_eq!(catalog[0].scenes.len(), 1);
        assert_eq!(catalog[0].scenes[0].name, "Forest");
        assert_eq!(
            catalog[0].scenes[0].hint.as_deref(),
            Some("Animated greens")
        );
        assert_eq!(catalog[0].scenes[0].icon_urls.len(), 1);
    }

    #[test]
    fn sort_and_dedup_scenes_preserves_first_seen_order() {
        let merged = sort_and_dedup_scenes(vec![
            "Sunrise".to_string(),
            "Forest".to_string(),
            "forest".to_string(),
            "DIY Holiday".to_string(),
        ]);

        assert_eq!(
            merged,
            vec![
                "Sunrise".to_string(),
                "Forest".to_string(),
                "DIY Holiday".to_string(),
            ]
        );
    }

    #[test]
    fn sort_and_dedup_scenes_keeps_empty_option_first() {
        let merged = sort_and_dedup_scenes(vec![
            "Aurora".to_string(),
            "".to_string(),
            "Forest".to_string(),
            "aurora".to_string(),
        ]);

        assert_eq!(
            merged,
            vec!["".to_string(), "Aurora".to_string(), "Forest".to_string(),]
        );
    }

    #[test]
    fn scene_catalog_merges_platform_and_decoded_names_case_insensitively() {
        let catalog = merge_scene_catalog_sources(
            vec![],
            vec![
                "".to_string(),
                "Rainbow-B".to_string(),
                "Sunrise".to_string(),
                "Work".to_string(),
                "Music: Dynamic".to_string(),
            ],
            vec![
                "sunrise".to_string(),
                "Aurora".to_string(),
                "work".to_string(),
            ],
        );

        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].name, "All");
        let merged: Vec<_> = catalog[0]
            .scenes
            .iter()
            .map(|scene| scene.name.as_str())
            .collect();

        assert_eq!(
            merged,
            vec!["Rainbow-B", "Sunrise", "Work", "Music: Dynamic", "Aurora",]
        );
    }
}
