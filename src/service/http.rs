use crate::platform_api::{DeviceParameters, DeviceType};
use crate::service::coordinator::Coordinator;
use crate::service::device::{Device, DeviceState};
use crate::service::hass::topic_safe_string;
use crate::service::state::{sort_and_dedup_scenes, StateHandle};
use crate::service::virtual_controls::{definition_matches_device, VirtualDeviceKind};
use crate::undoc_api::LightEffectCategory;
use anyhow::Context;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use tower_http::services::ServeDir;

const INDEX_TEMPLATE: &str =
    include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/index.html"));

fn response_with_code<T: ToString + std::fmt::Display>(code: StatusCode, err: T) -> Response {
    if !code.is_success() {
        log::error!("err: {err:#}");
    }

    let mut response = Json(serde_json::json!({
        "code": code.as_u16(),
        "msg": format!("{err:#}")
    }))
    .into_response();
    *response.status_mut() = code;
    response
}

fn generic<T: ToString + std::fmt::Display>(err: T) -> Response {
    response_with_code(StatusCode::INTERNAL_SERVER_ERROR, err)
}

fn not_found<T: ToString + std::fmt::Display>(err: T) -> Response {
    response_with_code(StatusCode::NOT_FOUND, err)
}

fn bad_request<T: ToString + std::fmt::Display>(err: T) -> Response {
    response_with_code(StatusCode::BAD_REQUEST, err)
}

fn ingress_only_enabled() -> bool {
    std::env::var("GOVEE_HTTP_INGRESS_ONLY")
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn ingress_base_href(headers: &HeaderMap) -> String {
    match headers
        .get("X-Ingress-Path")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(path) => format!("{}/", path.trim_end_matches('/')),
        None => "/".to_string(),
    }
}

async fn require_ingress_source(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    if addr.ip() != IpAddr::V4(Ipv4Addr::new(172, 30, 32, 2)) {
        return response_with_code(StatusCode::FORBIDDEN, "access denied");
    }

    next.run(request).await
}

fn get_auth_token() -> Option<String> {
    std::env::var("GOVEE_HTTP_AUTH_TOKEN")
        .ok()
        .filter(|t| !t.trim().is_empty())
}

async fn require_auth_token(request: Request<axum::body::Body>, next: Next) -> Response {
    let Some(expected) = get_auth_token() else {
        return next.run(request).await;
    };

    // Skip auth for the health endpoint
    if request.uri().path() == "/api/health" {
        return next.run(request).await;
    }

    // Check Authorization: Bearer <token> header
    let authorized = request
        .headers()
        .get("Authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|token| token.trim() == expected.trim())
        .unwrap_or(false)
        // Also check ?token= query parameter (for browser/WebSocket use)
        || request
            .uri()
            .query()
            .and_then(|q| {
                q.split('&')
                    .find_map(|pair| pair.strip_prefix("token="))
            })
            .map(|token| token == expected.trim())
            .unwrap_or(false);

    if authorized {
        next.run(request).await
    } else {
        response_with_code(StatusCode::UNAUTHORIZED, "invalid or missing auth token")
    }
}

async fn resolve_device_for_control(
    state: &StateHandle,
    id: &str,
) -> Result<Coordinator, Response> {
    state
        .resolve_device_for_control(&id)
        .await
        .map_err(not_found)
}

async fn resolve_device_read_only(state: &StateHandle, id: &str) -> Result<Device, Response> {
    state.resolve_device_read_only(&id).await.map_err(not_found)
}

fn observed_music_mode_name(device: &Device) -> Option<String> {
    let value = device
        .get_state_capability_by_instance("musicMode")?
        .state
        .pointer("/value/musicMode")?;
    let field = device
        .get_capability_by_instance("musicMode")?
        .struct_field_by_name("musicMode")?;
    let DeviceParameters::Enum { options } = &field.field_type else {
        return None;
    };

    options
        .iter()
        .find(|option| option.value == *value)
        .map(|option| option.name.clone())
}

/// Returns a json array of device information
async fn list_devices(State(state): State<StateHandle>) -> Result<Response, Response> {
    let mut devices = state.devices().await;
    devices.sort_by_key(|d| (d.room_name().map(|name| name.to_string()), d.name()));
    let mqtt_configured = state.get_hass_client().await.is_some();

    #[derive(Serialize)]
    struct DeviceItem {
        pub sku: String,
        pub id: String,
        pub safe_id: String,
        pub name: String,
        pub room: Option<String>,
        pub ip: Option<IpAddr>,
        pub state: Option<DeviceState>,
        pub mqtt_configured: bool,
        pub api_metadata: bool,
        pub lan_discovered: bool,
        pub available: bool,
        pub cloud_supported: bool,
        pub cloud_status_observable: bool,
        pub cloud_online: Option<bool>,
        pub is_virtual: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub virtual_kind: Option<VirtualDeviceKind>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub virtual_member_count: Option<usize>,
        pub supports_brightness: bool,
        pub supports_rgb: bool,
        pub supports_dreamview: bool,
        pub dreamview_enabled: Option<bool>,
        pub supports_music_mode: bool,
        pub active_music_mode: Option<String>,
    }

    let topology = state.virtual_controls().await;
    let platform_virtual_controls: Vec<_> = devices
        .iter()
        .filter(|device| VirtualDeviceKind::from_sku(&device.sku).is_some())
        .cloned()
        .collect();
    let now = chrono::Utc::now();
    let mut result = Vec::with_capacity(devices.len() + topology.len());
    for d in devices {
        let virtual_kind = state.virtual_kind(&d).await;
        let is_virtual = virtual_kind.is_some();
        let device_state = state.effective_device_state(&d).await;
        let virtual_member_count = if is_virtual {
            state
                .virtual_control_for_device(&d)
                .await
                .map(|definition| definition.member_ids.len())
        } else {
            None
        };
        let cloud_online = d.cloud_online();
        let ip = d.ip_addr();
        let cloud_supported = d.http_device_info.is_some() || d.iot_api_supported();
        let active_music_mode = d
            .active_music_mode()
            .map(|music| music.mode.clone())
            .or_else(|| observed_music_mode_name(&d))
            .or_else(|| {
                device_state
                    .as_ref()
                    .and_then(|state| state.scene.as_deref())
                    .and_then(|scene| scene.strip_prefix("Music: "))
                    .map(str::to_string)
            });
        // Govee exposes groups and similar virtual controls as type `Other`.
        // The API accepts control commands for them but rejects state polling.
        let cloud_status_observable = !is_virtual
            && !matches!(d.device_type(), DeviceType::Other(_));
        let available = if is_virtual {
            device_state.is_some()
                || (cloud_supported
                    && !cloud_status_observable
                    && cloud_online != Some(false))
        } else {
            d.is_online(now)
                || (cloud_supported
                    && !cloud_status_observable
                    && cloud_online != Some(false))
        };
        result.push(DeviceItem {
            name: d.name(),
            room: d.room_name().map(|r| r.to_string()),
            ip,
            state: device_state,
            mqtt_configured,
            api_metadata: d.http_device_info.is_some(),
            lan_discovered: ip.is_some(),
            available,
            cloud_supported,
            cloud_status_observable,
            cloud_online,
            is_virtual,
            virtual_kind,
            virtual_member_count,
            supports_brightness: !is_virtual && d.supports_brightness(),
            supports_rgb: !is_virtual && d.supports_rgb(),
            supports_dreamview: !is_virtual && state.device_supports_dreamview(&d).await,
            dreamview_enabled: d.dreamview_enabled(),
            supports_music_mode: !is_virtual
                && d.get_capability_by_instance("musicMode").is_some(),
            active_music_mode,
            safe_id: topic_safe_string(&d.id),
            sku: d.sku,
            id: d.id,
        });
    }

    // Music DreamView cards are returned by Govee's home-layout API but are
    // absent from the official Platform device list. Add those saved scenes as
    // first-class virtual rows while avoiding a duplicate if Govee later starts
    // returning a matching Platform object.
    for definition in topology {
        if definition.kind != VirtualDeviceKind::MusicDreamView
            || platform_virtual_controls
                .iter()
                .any(|device| definition_matches_device(&definition, device))
        {
            continue;
        }

        let center = match definition.control_device_id.as_deref() {
            Some(id) => state.resolve_device(id).await,
            None => None,
        };
        let device_state = state.effective_virtual_control_state(&definition).await;
        let cloud_online = center.as_ref().and_then(Device::cloud_online);
        let room = center.as_ref().and_then(Device::room_name);
        let id = definition.stable_id();
        result.push(DeviceItem {
            sku: "MusicDreamView".to_string(),
            safe_id: topic_safe_string(&id),
            id,
            name: definition.name,
            room,
            ip: None,
            state: device_state,
            mqtt_configured,
            api_metadata: true,
            lan_discovered: false,
            // The row remains available when its state is not observable; the
            // selected center and Platform capability are enough to control it.
            available: center
                .as_ref()
                .map(|device| {
                    device.get_capability_by_instance("dreamViewToggle").is_some()
                        && device.cloud_online() != Some(false)
                })
                .unwrap_or(false),
            cloud_supported: true,
            cloud_status_observable: true,
            cloud_online,
            is_virtual: true,
            virtual_kind: Some(VirtualDeviceKind::MusicDreamView),
            virtual_member_count: Some(definition.member_ids.len()),
            supports_brightness: false,
            supports_rgb: false,
            supports_dreamview: false,
            dreamview_enabled: None,
            supports_music_mode: false,
            active_music_mode: None,
        });
    }

    Ok(Json(result).into_response())
}

/// Turns on a given device
async fn device_power_on(
    State(state): State<StateHandle>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let device = resolve_device_for_control(&state, &id).await?;

    state
        .device_power_on(&device, true)
        .await
        .map_err(generic)?;

    Ok(response_with_code(StatusCode::OK, "ok"))
}

/// Turns off a given device
async fn device_power_off(
    State(state): State<StateHandle>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let device = resolve_device_for_control(&state, &id).await?;

    state
        .device_power_on(&device, false)
        .await
        .map_err(generic)?;

    Ok(response_with_code(StatusCode::OK, "ok"))
}

async fn set_virtual_control_power(
    state: StateHandle,
    id: String,
    enabled: bool,
) -> Result<Response, Response> {
    if let Some(device) = state.resolve_device(&id).await {
        if VirtualDeviceKind::from_sku(&device.sku).is_some() {
            let device = resolve_device_for_control(&state, &device.id).await?;
            state
                .device_power_on(&device, enabled)
                .await
                .map_err(generic)?;
            return Ok(response_with_code(StatusCode::OK, "Command accepted"));
        }
    }
    let definition = state
        .virtual_control_by_id(&id)
        .await
        .ok_or_else(|| anyhow::anyhow!("Unknown virtual control {id}"))
        .map_err(not_found)?;
    state
        .virtual_control_set_power(&definition, enabled)
        .await
        .map_err(generic)?;
    Ok(response_with_code(StatusCode::OK, "Command accepted"))
}

async fn virtual_control_power_on(
    State(state): State<StateHandle>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    set_virtual_control_power(state, id, true).await
}

async fn virtual_control_power_off(
    State(state): State<StateHandle>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    set_virtual_control_power(state, id, false).await
}

async fn device_dreamview_on(
    State(state): State<StateHandle>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let device = resolve_device_for_control(&state, &id).await?;

    state
        .device_set_dreamview(&device, true)
        .await
        .map_err(generic)?;

    Ok(response_with_code(StatusCode::OK, "ok"))
}

async fn device_dreamview_off(
    State(state): State<StateHandle>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let device = resolve_device_for_control(&state, &id).await?;

    state
        .device_set_dreamview(&device, false)
        .await
        .map_err(generic)?;

    Ok(response_with_code(StatusCode::OK, "ok"))
}

/// Sets the brightness level of a given device
async fn device_set_brightness(
    State(state): State<StateHandle>,
    Path((id, level)): Path<(String, u8)>,
) -> Result<Response, Response> {
    let device = resolve_device_for_control(&state, &id).await?;

    state
        .device_set_brightness(&device, level)
        .await
        .map_err(generic)?;

    Ok(response_with_code(StatusCode::OK, "ok"))
}

/// Sets the color temperature of a given device
async fn device_set_color_temperature(
    State(state): State<StateHandle>,
    Path((id, kelvin)): Path<(String, u32)>,
) -> Result<Response, Response> {
    let device = resolve_device_for_control(&state, &id).await?;

    state
        .device_set_color_temperature(&device, kelvin)
        .await
        .map_err(generic)?;

    Ok(response_with_code(StatusCode::OK, "ok"))
}

/// Sets the RGB color of a given device
async fn device_set_color(
    State(state): State<StateHandle>,
    Path((id, color)): Path<(String, String)>,
) -> Result<Response, Response> {
    let color = csscolorparser::parse(&color)
        .map_err(|err| bad_request(format!("error parsing color '{color}': {err}")))?;
    let [r, g, b, _a] = color.to_rgba8();

    let device = resolve_device_for_control(&state, &id).await?;

    state
        .device_set_color_rgb(&device, r, g, b)
        .await
        .map_err(generic)?;

    Ok(response_with_code(StatusCode::OK, "ok"))
}

/// Activates the named scene for a given device
async fn device_set_scene(
    State(state): State<StateHandle>,
    Path((id, scene)): Path<(String, String)>,
) -> Result<Response, Response> {
    let device = resolve_device_for_control(&state, &id).await?;

    state
        .device_set_scene(&device, &scene)
        .await
        .map_err(generic)?;

    Ok(response_with_code(StatusCode::OK, "ok"))
}

/// Returns a JSON array of the available scene names for a given device
/// Send arbitrary ptReal command payloads to a device over LAN.
/// Body: {"command": ["base64_payload1", "base64_payload2"]}
async fn device_send_ptreal(
    State(state): State<StateHandle>,
    Path(id): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Result<Response, Response> {
    let device = resolve_device_for_control(&state, &id).await?;

    let commands: Vec<String> = body
        .get("command")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .ok_or_else(|| bad_request("body must have a 'command' array of base64 strings"))?;

    if commands.is_empty() {
        return Err(bad_request("command array is empty"));
    }

    let mut sent = false;
    if state.control_mode().allows_lan() {
        if let Some(lan) = &device.lan_device {
            match lan.send_real(commands.clone()).await {
                Ok(()) => sent = true,
                Err(err) if state.control_mode().allows_cloud() => {
                    log::warn!("LAN command delivery failed for {device}; using cloud: {err:#}");
                }
                Err(err) => return Err(generic(err)),
            }
        }
    }
    if !sent {
        let iot = state.get_iot_client().await.ok_or_else(|| generic("No permitted transport is available for ptReal"))?;
        let info = device.undoc_device_info.as_ref().ok_or_else(|| generic("Device has no IoT metadata"))?;
        iot.send_real(&info.entry, commands).await.map_err(generic)?;
    }

    Ok(response_with_code(StatusCode::OK, "ok"))
}

async fn device_list_scenes(
    State(state): State<StateHandle>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let device = resolve_device_read_only(&state, &id).await?;

    let scenes = state.device_list_scenes(&device).await.map_err(generic)?;

    Ok(Json(scenes).into_response())
}

/// Returns the music modes exposed by the Platform API capability metadata.
async fn device_list_music_modes(
    State(state): State<StateHandle>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let device = resolve_device_read_only(&state, &id).await?;
    let modes = state
        .device_list_music_modes(&device)
        .await
        .map_err(generic)?;
    Ok(Json(modes).into_response())
}

/// Activates a music mode independently from the ordinary scene catalog.
async fn device_set_music_mode(
    State(state): State<StateHandle>,
    Path((id, mode)): Path<(String, String)>,
) -> Result<Response, Response> {
    let device = resolve_device_for_control(&state, &id).await?;
    state
        .device_set_music_mode(&device, &mode)
        .await
        .map_err(generic)?;
    Ok(response_with_code(StatusCode::OK, "ok"))
}

/// Returns available scenes with their original category and media metadata.
async fn device_list_scenes_categorized(
    State(state): State<StateHandle>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let device = resolve_device_read_only(&state, &id).await?;
    let catalog = state
        .device_list_scenes_categorized(&device)
        .await
        .map_err(generic)?;
    Ok(Json(catalog).into_response())
}

fn scene_names_from_undoc_categories(categories: &[LightEffectCategory]) -> Vec<String> {
    let mut names = vec![];
    for category in categories {
        for scene in &category.scenes {
            if scene
                .light_effects
                .iter()
                .any(|effect| effect.scene_code != 0)
            {
                names.push(scene.scene_name.clone());
            }
        }
    }
    sort_and_dedup_scenes(names)
}

async fn platform_scene_capability_names(
    client: &crate::platform_api::GoveeApiClient,
    info: &crate::platform_api::HttpDeviceInfo,
) -> anyhow::Result<BTreeMap<String, Vec<String>>> {
    let mut result = BTreeMap::new();

    for instance in ["diyScene", "lightScene", "nightlightScene", "snapshot"] {
        let names = client.list_capability_names(info, instance).await?;
        if !names.is_empty() {
            result.insert(instance.to_string(), names);
        }
    }

    Ok(result)
}

#[derive(Serialize)]
struct DeviceInspectResponse {
    sku: String,
    id: String,
    name: String,
    room: Option<String>,
    current_state: Option<DeviceState>,
    active_scene: Option<String>,
    active_scene_instance: Option<String>,
    platform_device_info: Option<crate::platform_api::HttpDeviceInfo>,
    platform_device_info_error: Option<String>,
    platform_state: Option<crate::platform_api::HttpDeviceState>,
    platform_state_error: Option<String>,
    platform_scene_names: Option<Vec<String>>,
    platform_scene_names_error: Option<String>,
    platform_scene_capability_names: Option<BTreeMap<String, Vec<String>>>,
    platform_scene_capability_names_error: Option<String>,
    platform_music_mode_names: Option<Vec<String>>,
    platform_music_mode_names_error: Option<String>,
    undocumented_scene_categories: Option<Vec<LightEffectCategory>>,
    undocumented_scene_categories_error: Option<String>,
    undocumented_scene_names: Option<Vec<String>>,
    merged_scene_names: Option<Vec<String>>,
    merged_scene_names_error: Option<String>,
}

async fn inspect_device(
    State(state): State<StateHandle>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let device = resolve_device_read_only(&state, &id).await?;

    let mut platform_device_info = device.http_device_info.clone();
    let mut platform_device_info_error = None;
    let mut platform_state = None;
    let mut platform_state_error = None;
    let mut platform_scene_names = None;
    let mut platform_scene_names_error = None;
    let mut platform_scene_capability_names_value = None;
    let mut platform_scene_capability_names_error = None;
    let mut platform_music_mode_names = None;
    let mut platform_music_mode_names_error = None;

    if let Some(client) = state.get_platform_client().await {
        match client.get_device_by_id(&device.id).await {
            Ok(info) => {
                platform_device_info = Some(info.clone());

                match client.get_device_state(&info).await {
                    Ok(raw_state) => {
                        platform_state = Some(raw_state);
                    }
                    Err(err) => {
                        platform_state_error = Some(format!("{err:#}"));
                    }
                }

                match client.list_scene_names(&info).await {
                    Ok(names) => {
                        platform_scene_names = Some(names);
                    }
                    Err(err) => {
                        platform_scene_names_error = Some(format!("{err:#}"));
                    }
                }

                match platform_scene_capability_names(&client, &info).await {
                    Ok(names) => {
                        platform_scene_capability_names_value = Some(names);
                    }
                    Err(err) => {
                        platform_scene_capability_names_error = Some(format!("{err:#}"));
                    }
                }

                match client.list_music_mode_names(&info) {
                    Ok(names) => {
                        platform_music_mode_names = Some(names);
                    }
                    Err(err) => {
                        platform_music_mode_names_error = Some(format!("{err:#}"));
                    }
                }
            }
            Err(err) => {
                platform_device_info_error = Some(format!("{err:#}"));
            }
        }
    }

    let (
        undocumented_scene_categories,
        undocumented_scene_categories_error,
        undocumented_scene_names,
    ) = match if state.control_mode().allows_cloud() {
        crate::undoc_api::GoveeUndocumentedApi::get_scenes_for_device(&device.sku).await
    } else { Ok(vec![]) } {
        Ok(categories) => {
            let names = scene_names_from_undoc_categories(&categories);
            (Some(categories), None, Some(names))
        }
        Err(err) => (None, Some(format!("{err:#}")), None),
    };

    let (merged_scene_names, merged_scene_names_error) =
        match state.device_list_scenes(&device).await {
            Ok(names) => (Some(names), None),
            Err(err) => (None, Some(format!("{err:#}"))),
        };

    Ok(Json(DeviceInspectResponse {
        sku: device.sku.clone(),
        id: device.id.clone(),
        name: device.name(),
        room: device.room_name(),
        current_state: state.effective_device_state(&device).await,
        active_scene: device.active_scene_name().map(str::to_string),
        active_scene_instance: device.active_scene_instance().map(str::to_string),
        platform_device_info,
        platform_device_info_error,
        platform_state,
        platform_state_error,
        platform_scene_names,
        platform_scene_names_error,
        platform_scene_capability_names: platform_scene_capability_names_value,
        platform_scene_capability_names_error,
        platform_music_mode_names,
        platform_music_mode_names_error,
        undocumented_scene_categories,
        undocumented_scene_categories_error,
        undocumented_scene_names,
        merged_scene_names,
        merged_scene_names_error,
    })
    .into_response())
}

async fn list_one_clicks(State(state): State<StateHandle>) -> Result<Response, Response> {
    let undoc = state
        .get_undoc_client()
        .await
        .ok_or_else(|| anyhow::anyhow!("Undoc API client is not available"))
        .map_err(generic)?;
    let items = undoc.parse_one_clicks().await.map_err(generic)?;

    Ok(Json(items).into_response())
}

async fn activate_one_click(
    State(state): State<StateHandle>,
    Path(name): Path<String>,
) -> Result<Response, Response> {
    let undoc = state
        .get_undoc_client()
        .await
        .ok_or_else(|| anyhow::anyhow!("Undoc API client is not available"))
        .map_err(generic)?;
    let items = undoc.parse_one_clicks().await.map_err(generic)?;
    let item = items
        .iter()
        .find(|item| item.name == name)
        .ok_or_else(|| anyhow::anyhow!("didn't find item {name}"))
        .map_err(not_found)?;

    let iot = state
        .get_iot_client()
        .await
        .ok_or_else(|| anyhow::anyhow!("AWS IoT client is not available"))
        .map_err(generic)?;

    iot.activate_one_click(&item).await.map_err(generic)?;

    Ok(response_with_code(StatusCode::OK, "ok"))
}

async fn get_config() -> Response {
    let config = crate::service::device_config::current_config();
    Json(&*config).into_response()
}

async fn put_config(Json(body): Json<serde_json::Value>) -> Result<Response, Response> {
    let config: crate::service::device_config::DeviceConfigFile = serde_json::from_value(body)
        .map_err(|e| bad_request(format!("Invalid config JSON: {e}")))?;

    crate::service::device_config::save_config(&config).map_err(generic)?;

    Ok(response_with_code(StatusCode::OK, "Config saved"))
}

async fn health_check(State(state): State<StateHandle>) -> Response {
    let devices = state.devices().await;
    let now = chrono::Utc::now();
    let mut online = 0u32;
    let mut physical_devices = 0u32;
    let mut virtual_controls = 0u32;
    for device in &devices {
        if VirtualDeviceKind::from_sku(&device.sku).is_some() {
            virtual_controls += 1;
            continue;
        }
        physical_devices += 1;
        let is_online = device.is_online(now);
        if is_online {
            online += 1;
        }
    }

    // Process memory usage (RSS) on Linux/macOS
    let memory_mb = std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map(|pages| (pages * 4096) / (1024 * 1024)) // pages to MB
        .unwrap_or(0);

    Json(serde_json::json!({
        "status": "ok",
        "version": crate::version_info::govee_version(),
        "devices": physical_devices,
        "devices_online": online,
        "virtual_controls": virtual_controls,
        "push": {
            "connected": state.push_connected.load(std::sync::atomic::Ordering::Relaxed),
            "events_received": state.push_event_count.load(std::sync::atomic::Ordering::Relaxed),
        },
        "process": {
            "memory_mb": memory_mb,
            "uptime_sec": std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        },
    }))
    .into_response()
}

async fn api_logs() -> Response {
    let logs = crate::service::log_capture::recent_logs();
    Json(logs).into_response()
}

async fn ws_logs(ws: axum::extract::WebSocketUpgrade) -> Response {
    ws.on_upgrade(handle_log_websocket)
}

async fn handle_log_websocket(mut socket: axum::extract::ws::WebSocket) {
    let mut rx = crate::service::log_capture::subscribe();

    while let Ok(entry) = rx.recv().await {
        let Ok(json) = serde_json::to_string(&entry) else {
            continue;
        };
        if socket
            .send(axum::extract::ws::Message::Text(json.into()))
            .await
            .is_err()
        {
            break;
        }
    }
}

async fn serve_index(headers: HeaderMap) -> Html<String> {
    Html(INDEX_TEMPLATE.replace("__BASE_HREF__", &ingress_base_href(&headers)))
}

fn build_router(state: StateHandle, ingress_only: bool) -> Router {
    let mut app = Router::new()
        .route("/", get(serve_index))
        .route("/assets/index.html", get(serve_index))
        .route("/api/health", get(health_check))
        .route("/api/logs", get(api_logs))
        .route("/api/ws/logs", get(ws_logs))
        .route("/api/devices", get(list_devices))
        .route("/api/device/{id}/power/on", post(device_power_on))
        .route("/api/device/{id}/power/off", post(device_power_off))
        .route(
            "/api/virtual-control/{id}/power/on",
            post(virtual_control_power_on),
        )
        .route(
            "/api/virtual-control/{id}/power/off",
            post(virtual_control_power_off),
        )
        .route(
            "/api/device/{id}/dreamview/on",
            post(device_dreamview_on),
        )
        .route(
            "/api/device/{id}/dreamview/off",
            post(device_dreamview_off),
        )
        .route(
            "/api/device/{id}/brightness/{level}",
            post(device_set_brightness),
        )
        .route(
            "/api/device/{id}/colortemp/{kelvin}",
            post(device_set_color_temperature),
        )
        .route("/api/device/{id}/inspect", get(inspect_device))
        .route("/api/device/{id}/color/{color}", post(device_set_color))
        .route("/api/device/{id}/scene/{scene}", post(device_set_scene))
        .route(
            "/api/device/{id}/music-mode/{mode}",
            post(device_set_music_mode),
        )
        .route("/api/device/{id}/ptreal", post(device_send_ptreal))
        .route("/api/device/{id}/scenes", get(device_list_scenes))
        .route(
            "/api/device/{id}/music-modes",
            get(device_list_music_modes),
        )
        .route(
            "/api/device/{id}/scene-catalog",
            get(device_list_scenes_categorized),
        )
        .route("/api/config", get(get_config).put(put_config))
        .route("/api/oneclicks", get(list_one_clicks))
        .route("/api/oneclick/activate/{scene}", post(activate_one_click))
        .nest_service("/assets", ServeDir::new("assets"))
        .with_state(state);

    if ingress_only {
        app = app.layer(middleware::from_fn(require_ingress_source));
    }

    if get_auth_token().is_some() {
        app = app.layer(middleware::from_fn(require_auth_token));
    }

    app
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use tower::util::ServiceExt;

    #[test]
    fn test_build_router() {
        // axum has a history of chaning the URL syntax across
        // semver bumps; while that is OK, the syntax changes
        // are not caught at compile time, so we need a runtime
        // check to verify that the syntax is still good.
        // This next line will panic if axum decides that
        // the syntax is bad.
        let _ = build_router(StateHandle::default(), false);
    }

    #[tokio::test]
    async fn index_uses_ingress_path_as_base_href() {
        let app = build_router(StateHandle::default(), false);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header("X-Ingress-Path", "/api/hassio_ingress/example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains(r#"/api/hassio_ingress/example/"#));
    }

    #[tokio::test]
    async fn mutating_routes_require_post() {
        let app = build_router(StateHandle::default(), false);
        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/device/test-device/power/on")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn inspect_route_exists() {
        let app = build_router(StateHandle::default(), false);
        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/device/test-device/inspect")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn inspect_route_reports_scene_parity_fields() {
        let state = StateHandle::default();
        {
            let mut device = state.device_mut("H6000", "test-device").await;
            device.set_http_device_info(crate::platform_api::HttpDeviceInfo {
                sku: "H6000".to_string(),
                device: "test-device".to_string(),
                device_name: "Desk Lamp".to_string(),
                device_type: crate::platform_api::DeviceType::Light,
                capabilities: vec![],
            });
        }

        let app = build_router(state, false);
        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/device/test-device/inspect")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json = String::from_utf8(body.to_vec()).unwrap();
        assert!(json.contains("\"platform_scene_capability_names\""));
        assert!(json.contains("\"platform_music_mode_names\""));
        assert!(json.contains("\"merged_scene_names\""));
    }

    #[tokio::test]
    async fn inspect_route_accepts_url_safe_device_id() {
        let state = StateHandle::default();
        {
            let mut device = state.device_mut("H6000", "AA:BB:CC:DD:EE:FF:42:2A").await;
            device.set_http_device_info(crate::platform_api::HttpDeviceInfo {
                sku: "H6000".to_string(),
                device: "AA:BB:CC:DD:EE:FF:42:2A".to_string(),
                device_name: "Desk Lamp".to_string(),
                device_type: crate::platform_api::DeviceType::Light,
                capabilities: vec![],
            });
        }

        let app = build_router(state, false);
        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/device/aa_bb_cc_dd_ee_ff_42_2a/inspect")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn ingress_only_router_rejects_non_supervisor_requests() {
        let app = build_router(StateHandle::default(), true);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/")
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 8123))))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn ingress_only_router_allows_supervisor_requests() {
        let app = build_router(StateHandle::default(), true);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/")
                    .extension(ConnectInfo(SocketAddr::from(([172, 30, 32, 2], 8123))))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn health_endpoint_returns_valid_json() {
        let state = StateHandle::default();
        let app = build_router(state, false);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], "ok");
        assert!(json["version"].is_string());
        assert_eq!(json["devices"], 0);
        assert_eq!(json["devices_online"], 0);
    }

    #[tokio::test]
    async fn health_endpoint_counts_devices() {
        let state = StateHandle::default();
        {
            let mut device = state.device_mut("H6000", "AA:BB").await;
            device.set_http_device_info(crate::platform_api::HttpDeviceInfo {
                sku: "H6000".to_string(),
                device: "AA:BB".to_string(),
                device_name: "Test Lamp".to_string(),
                device_type: crate::platform_api::DeviceType::Light,
                capabilities: vec![],
            });
        }
        {
            let mut group = state.device_mut("BaseGroup", "group-1").await;
            group.set_http_device_info(crate::platform_api::HttpDeviceInfo {
                sku: "BaseGroup".to_string(),
                device: "group-1".to_string(),
                device_name: "All lights".to_string(),
                device_type: crate::platform_api::DeviceType::Other("NONE".to_string()),
                capabilities: vec![],
            });
        }

        let app = build_router(state, false);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["devices"], 1);
        assert_eq!(json["virtual_controls"], 1);
    }

    #[tokio::test]
    async fn devices_endpoint_returns_array() {
        let state = StateHandle::default();
        let app = build_router(state, false);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/devices")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json.is_array());
    }

    #[tokio::test]
    async fn devices_endpoint_reports_independent_cloud_and_availability_status() {
        let state = StateHandle::default();
        {
            let mut device = state.device_mut("H6000", "AA:BB").await;
            device.set_http_device_info(crate::platform_api::HttpDeviceInfo {
                sku: "H6000".to_string(),
                device: "AA:BB".to_string(),
                device_name: "Cloud Lamp".to_string(),
                device_type: crate::platform_api::DeviceType::Light,
                capabilities: vec![crate::platform_api::DeviceCapability {
                    kind: crate::platform_api::DeviceCapabilityKind::Toggle,
                    instance: "dreamViewToggle".to_string(),
                    parameters: None,
                    alarm_type: None,
                    event_state: None,
                }],
            });
            device.set_cloud_online(false);
        }
        state
            .set_video_dreamview_centers(
                ["aa:bb".to_string()].into_iter().collect(),
            )
            .await;

        let app = build_router(state, false);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/devices")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let item = &json[0];
        assert_eq!(item["cloud_supported"], true);
        assert_eq!(item["cloud_status_observable"], true);
        assert_eq!(item["cloud_online"], false);
        assert_eq!(item["available"], false);
        assert_eq!(item["supports_dreamview"], true);
    }

    #[tokio::test]
    async fn devices_endpoint_separates_music_and_video_dreamview() {
        let state = StateHandle::default();
        {
            let mut center = state.device_mut("H606A", "CENTER").await;
            center.set_http_device_info(crate::platform_api::HttpDeviceInfo {
                sku: "H606A".to_string(),
                device: "CENTER".to_string(),
                device_name: "Music center".to_string(),
                device_type: crate::platform_api::DeviceType::Light,
                capabilities: vec![crate::platform_api::DeviceCapability {
                    kind: crate::platform_api::DeviceCapabilityKind::Toggle,
                    instance: "dreamViewToggle".to_string(),
                    parameters: None,
                    alarm_type: None,
                    event_state: None,
                }],
            });
            center.set_http_device_state(crate::platform_api::HttpDeviceState {
                sku: "H606A".to_string(),
                device: "CENTER".to_string(),
                capabilities: vec![
                    crate::platform_api::DeviceCapabilityState {
                        kind: crate::platform_api::DeviceCapabilityKind::Toggle,
                        instance: "powerSwitch".to_string(),
                        state: serde_json::json!({"value": 1}),
                    },
                    crate::platform_api::DeviceCapabilityState {
                        kind: crate::platform_api::DeviceCapabilityKind::Toggle,
                        instance: "dreamViewToggle".to_string(),
                        state: serde_json::json!({"value": 0}),
                    },
                ],
            });
        }
        state
            .device_mut("H6000", "MEMBER")
            .await
            .set_lan_device_status(crate::lan_api::DeviceStatus {
                on: true,
                brightness: 75,
                color: crate::lan_api::DeviceColor { r: 1, g: 2, b: 3 },
                color_temperature_kelvin: 4000,
                mode: None,
            });
        state
            .set_virtual_controls(vec![
                crate::service::virtual_controls::VirtualControlDefinition {
                    kind: VirtualDeviceKind::MusicDreamView,
                    ids: vec!["1447".to_string()],
                    name: "MusicLight-1".to_string(),
                    member_ids: vec!["CENTER".to_string(), "MEMBER".to_string()],
                    control_device_id: Some("CENTER".to_string()),
                },
            ])
            .await;

        let app = build_router(state, false);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/devices")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let items = json.as_array().unwrap();
        let center = items.iter().find(|item| item["id"] == "CENTER").unwrap();
        let music = items
            .iter()
            .find(|item| item["name"] == "MusicLight-1")
            .unwrap();

        assert_eq!(center["supports_dreamview"], false);
        assert_eq!(music["virtual_kind"], "music_dream_view");
        assert_eq!(music["virtual_member_count"], 2);
        assert_eq!(music["state"]["on"], false);
        assert_eq!(music["state"]["source"], "PLATFORM MODE");
    }

    #[tokio::test]
    async fn music_modes_have_a_dedicated_web_api_contract() {
        let state = StateHandle::default();
        {
            let mut device = state.device_mut("H6000", "AA:BB").await;
            device.set_http_device_info(crate::platform_api::HttpDeviceInfo {
                sku: "H6000".to_string(),
                device: "AA:BB".to_string(),
                device_name: "Music Lamp".to_string(),
                device_type: crate::platform_api::DeviceType::Light,
                capabilities: vec![crate::platform_api::DeviceCapability {
                    kind: crate::platform_api::DeviceCapabilityKind::MusicSetting,
                    instance: "musicMode".to_string(),
                    parameters: Some(crate::platform_api::DeviceParameters::Struct {
                        fields: vec![crate::platform_api::StructField {
                            field_name: "musicMode".to_string(),
                            field_type: crate::platform_api::DeviceParameters::Enum {
                                options: vec![
                                    crate::platform_api::EnumOption {
                                        name: "Rhythm".to_string(),
                                        value: serde_json::json!(1),
                                        extras: Default::default(),
                                    },
                                    crate::platform_api::EnumOption {
                                        name: "Spectrum".to_string(),
                                        value: serde_json::json!(2),
                                        extras: Default::default(),
                                    },
                                ],
                            },
                            default_value: None,
                            required: true,
                        }],
                    }),
                    alarm_type: None,
                    event_state: None,
                }],
            });
            device.set_http_device_state(crate::platform_api::HttpDeviceState {
                sku: "H6000".to_string(),
                device: "AA:BB".to_string(),
                capabilities: vec![crate::platform_api::DeviceCapabilityState {
                    kind: crate::platform_api::DeviceCapabilityKind::MusicSetting,
                    instance: "musicMode".to_string(),
                    state: serde_json::json!({
                        "value": {
                            "musicMode": 2,
                            "sensitivity": 100,
                            "autoColor": 1
                        }
                    }),
                }],
            });
        }

        let app = build_router(state, false);
        let devices_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/devices")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(devices_response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json[0]["supports_music_mode"], true);
        assert_eq!(json[0]["active_music_mode"], "Spectrum");

        let modes_response = app
            .oneshot(
                Request::builder()
                    .uri("/api/device/AABB/music-modes")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(modes_response.status(), StatusCode::OK);
        let body = to_bytes(modes_response.into_body(), usize::MAX)
            .await
            .unwrap();
        let modes: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(modes, serde_json::json!(["Rhythm", "Spectrum"]));
    }

    #[tokio::test]
    async fn devices_endpoint_keeps_unpollable_cloud_controls_visible() {
        let state = StateHandle::default();
        {
            let mut device = state.device_mut("BaseGroup", "1234").await;
            device.set_http_device_info(crate::platform_api::HttpDeviceInfo {
                sku: "BaseGroup".to_string(),
                device: "1234".to_string(),
                device_name: "Living Room".to_string(),
                device_type: crate::platform_api::DeviceType::Other("NONE".to_string()),
                capabilities: vec![],
            });
        }

        let app = build_router(state, false);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/devices")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let item = &json[0];
        assert_eq!(item["cloud_supported"], true);
        assert_eq!(item["cloud_status_observable"], false);
        assert_eq!(item["cloud_online"], serde_json::Value::Null);
        assert_eq!(item["available"], true);
        assert_eq!(item["is_virtual"], true);
        assert_eq!(item["virtual_kind"], "base_group");
        assert_eq!(item["supports_brightness"], false);
        assert_eq!(item["supports_rgb"], false);
    }

    #[tokio::test]
    async fn devices_endpoint_aggregates_virtual_group_from_all_members() {
        let state = StateHandle::default();
        for id in ["lamp-one", "lamp-two"] {
            state
                .device_mut("H6000", id)
                .await
                .set_lan_device_status(crate::lan_api::DeviceStatus {
                    on: true,
                    brightness: 75,
                    color: crate::lan_api::DeviceColor { r: 1, g: 2, b: 3 },
                    color_temperature_kelvin: 4000,
                    mode: None,
                });
        }
        {
            let mut group = state.device_mut("BaseGroup", "group-1").await;
            group.set_http_device_info(crate::platform_api::HttpDeviceInfo {
                sku: "BaseGroup".to_string(),
                device: "group-1".to_string(),
                device_name: "All lights".to_string(),
                device_type: crate::platform_api::DeviceType::Other("NONE".to_string()),
                capabilities: vec![],
            });
        }
        state
            .set_virtual_controls(vec![
                crate::service::virtual_controls::VirtualControlDefinition {
                    kind: VirtualDeviceKind::BaseGroup,
                    ids: vec!["group-1".to_string()],
                    name: "All lights".to_string(),
                    member_ids: vec!["lamp-one".to_string(), "lamp-two".to_string()],
                    control_device_id: None,
                },
            ])
            .await;

        let app = build_router(state, false);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/devices")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let group = json
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == "group-1")
            .unwrap();

        assert_eq!(group["state"]["on"], true);
        assert_eq!(group["state"]["source"], "GROUP AGGREGATE");
        assert_eq!(group["virtual_member_count"], 2);
    }

    #[tokio::test]
    async fn nonexistent_device_returns_not_found() {
        let state = StateHandle::default();
        let app = build_router(state, false);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/device/does-not-exist/scenes")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn invalid_color_returns_bad_request() {
        let state = StateHandle::default();
        {
            let mut device = state.device_mut("H6000", "AA:BB").await;
            device.set_http_device_info(crate::platform_api::HttpDeviceInfo {
                sku: "H6000".to_string(),
                device: "AA:BB".to_string(),
                device_name: "Test".to_string(),
                device_type: crate::platform_api::DeviceType::Light,
                capabilities: vec![],
            });
        }

        let app = build_router(state, false);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/device/AABB/color/not-a-color")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn invalid_api_route_returns_not_found() {
        let state = StateHandle::default();
        let app = build_router(state, false);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/nonexistent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}

pub async fn run_http_server(state: StateHandle, port: u16) -> anyhow::Result<()> {
    let app = build_router(state, ingress_only_enabled());
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port))
        .await
        .with_context(|| format!("run_http_server: binding to port {port}"))?;
    let addr = listener.local_addr()?;
    log::info!("http server addr is {addr:?}");
    if let Err(err) = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    {
        log::error!("http server stopped: {err:#}");
    }

    Ok(())
}


#[cfg(test)]
mod control_mode_tests {
    use super::*;
    use crate::service::control::ControlMode;
    use crate::service::state::State as ServiceState;

    #[tokio::test]
    async fn raw_commands_cannot_bypass_cloud_mode_through_cached_lan_metadata() {
        let state = std::sync::Arc::new(ServiceState::new());
        state.set_control_mode(ControlMode::Cloud);
        let udp = tokio::net::UdpSocket::bind("127.0.0.3:4003").await.unwrap();
        state.device_mut("TEST", "RAW-DEVICE").await.set_lan_device(crate::lan_api::LanDevice {
            ip: "127.0.0.3".parse().unwrap(), device: "RAW-DEVICE".into(), sku: "TEST".into(),
            ble_version_hard: String::new(), ble_version_soft: String::new(),
            wifi_version_hard: String::new(), wifi_version_soft: String::new(),
        });
        let result = device_send_ptreal(State(state), Path("RAW-DEVICE".into()), Json(serde_json::json!({"command":["AA=="]}))).await;
        assert!(result.is_err());
        let mut buffer = [0;1024];
        assert!(tokio::time::timeout(std::time::Duration::from_millis(30), udp.recv_from(&mut buffer)).await.is_err());
    }
}

#[cfg(test)]
mod command_regression_tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    async fn fixture(
        reject: bool,
    ) -> (
        StateHandle,
        Arc<Mutex<Vec<Value>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let calls = Arc::new(Mutex::new(vec![]));
        let captured = calls.clone();
        let mock = Router::new().route("/control", post(move |Json(request): Json<Value>| {
            captured.lock().unwrap().push(request.clone());
            async move {
                if reject {
                    return Json(json!({"code":400, "msg":"devices not exist"}));
                }
                let mut capability = request["payload"]["capability"].clone();
                capability["state"] = json!({"status":"success"});
                Json(json!({"requestId":"test", "code":200, "msg":"success", "capability":capability}))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, mock).await.unwrap();
        });
        let state = StateHandle::default();
        state
            .set_platform_client(
                crate::platform_api::GoveeApiClient::new("test-key")
                    .unwrap()
                    .with_control_url(format!("http://{addr}/control")),
            )
            .await;
        for (sku, id, instance) in [
            ("R2A80", "AA:BB", "dreamViewToggle"),
            ("DreamViewScenic", "12131030", "powerSwitch"),
            ("DreamViewScenic", "29046484", "powerSwitch"),
            ("GeneralGroup", "7654", "powerSwitch"),
        ] {
            let info = serde_json::from_value(json!({
                "sku":sku, "device":id, "deviceName":id,
                "type": if sku == "R2A80" { "devices.types.light" } else { "NONE" },
                "capabilities":[{
                    "type": if instance == "powerSwitch" { "devices.capabilities.on_off" } else { "devices.capabilities.toggle" },
                    "instance":instance, "parameters":{"dataType":"ENUM", "options":[
                        {"name":"on", "value":1}, {"name":"off", "value":0}
                    ]}
                }]
            })).unwrap();
            state.device_mut(sku, id).await.set_http_device_info(info);
        }
        (state, calls, server)
    }

    #[tokio::test]
    async fn on_off_routes_send_exact_capabilities_without_account_topology() {
        let (state, calls, server) = fixture(false).await;
        let app = build_router(state.clone(), false);
        for (path, instance, id) in [
            ("/api/device/AABB/dreamview", "dreamViewToggle", "AA:BB"),
            ("/api/device/12131030/power", "powerSwitch", "12131030"),
            ("/api/virtual-control/7654/power", "powerSwitch", "7654"),
            (
                "/api/virtual-control/12131030/power",
                "powerSwitch",
                "12131030",
            ),
            (
                "/api/virtual-control/29046484/power",
                "powerSwitch",
                "29046484",
            ),
        ] {
            for (action, value) in [("on", 1), ("off", 0)] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri(format!("{path}/{action}"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK, "{path}/{action}");
                let request = calls.lock().unwrap().last().unwrap().clone();
                assert_eq!(request["payload"]["device"], id);
                if id == "7654" {
                    assert_eq!(request["payload"]["sku"], "GeneralGroup");
                }
                assert_eq!(request["payload"]["capability"]["instance"], instance);
                assert_eq!(request["payload"]["capability"]["value"], value);
            }
        }
        assert_eq!(
            state
                .device_by_id("AA:BB")
                .await
                .unwrap()
                .dreamview_enabled(),
            None
        );
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/devices")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let items: Value = serde_json::from_slice(&bytes).unwrap();
        for item in items
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["sku"] == "DreamViewScenic")
        {
            assert_eq!(item["virtual_kind"], "dream_view_scene");
            assert!(item["state"].is_null());
        }
        server.abort();
    }

    #[tokio::test]
    async fn embedded_api_error_is_failure_even_with_http_200() {
        let (state, calls, server) = fixture(true).await;
        let app = build_router(state, false);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/virtual-control/12131030/power/on")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(calls.lock().unwrap().len(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn lan_only_does_not_send_virtual_scene_commands_to_cloud() {
        let (state, calls, server) = fixture(false).await;
        state.set_control_mode(crate::service::control::ControlMode::LanOnly);
        let response = build_router(state, false)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/virtual-control/12131030/power/on")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(calls.lock().unwrap().is_empty());
        server.abort();
    }
}
