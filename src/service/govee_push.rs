//! Official Govee MQTT push API client.
//!
//! Connects to mqtt.openapi.govee.com:8883 using the Platform API key
//! and subscribes to `GA/{api_key}` for real-time device state events.
//!
//! This provides push-based state updates without polling, complementing
//! the LAN and IoT (undocumented) channels.
//!
//! Discovered via bigboxer23/govee-java-api.

use crate::service::state::StateHandle;
use anyhow::Context;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{lookup_host, TcpStream};
use tokio::time::{sleep, timeout};
use tokio_native_tls::{native_tls, TlsConnector, TlsStream};
use serde::Deserialize;
use serde_json::Value as JsonValue;
use std::time::Duration;

const GOVEE_MQTT_HOST: &str = "mqtt.openapi.govee.com";
const GOVEE_MQTT_PORT: u16 = 8883;

/// A push event received from Govee's official MQTT API.
#[derive(Deserialize, Debug)]
pub struct GoveeEvent {
    pub sku: Option<String>,
    pub device: Option<String>,
    #[serde(rename = "deviceName")]
    pub device_name: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<GoveeEventCapability>,
}

#[derive(Deserialize, Debug)]
pub struct GoveeEventCapability {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub instance: Option<String>,
    pub state: Option<JsonValue>,
}

impl GoveeEvent {
    pub fn is_lack_water_event(&self) -> bool {
        self.capabilities
            .first()
            .and_then(|cap| cap.instance.as_deref())
            .map(|inst| inst.eq_ignore_ascii_case("lackWaterEvent"))
            .unwrap_or(false)
    }
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const BACKOFF: [u64; 6] = [15, 30, 60, 120, 240, 300];

/// Push is independent of bridge startup and the local MQTT session.
pub fn start_govee_push_client(api_key: String, state: StateHandle) {
    tokio::spawn(async move {
        let mut failures = 0usize;
        loop {
            let addresses = timeout(CONNECT_TIMEOUT, lookup_host((GOVEE_MQTT_HOST, GOVEE_MQTT_PORT))).await;
            let mut tried = std::collections::HashSet::new();
            if let Ok(Ok(addresses)) = addresses {
                for addr in addresses {
                    if !tried.insert(addr) {
                        continue;
                    }
                    let mut stream = match timeout(CONNECT_TIMEOUT, connect(addr, &api_key)).await {
                        Ok(Ok(stream)) => stream,
                        Ok(Err(err)) => {
                            log::debug!("Govee push {addr}: {err:#}");
                            continue;
                        }
                        Err(_) => {
                            log::debug!("Govee push {addr}: connection or subscription timed out");
                            continue;
                        }
                    };
                    let connected_at = tokio::time::Instant::now();
                    state.push_connected.store(true, Ordering::Release);
                    if failures < BACKOFF.len() - 1 {
                        log::info!("Subscribed to Govee push via {addr}");
                    }
                    let result = run_push_loop(&mut stream, &state, &api_key).await;
                    state.push_connected.store(false, Ordering::Release);
                    if connected_at.elapsed() >= Duration::from_secs(60) {
                        failures = 0;
                    }
                    if let Err(err) = result {
                        log::debug!("Govee push session {addr} ended: {err:#}");
                    }
                }
            }
            let delay = BACKOFF[failures];
            if failures == 0 || failures == BACKOFF.len() - 2 {
                log::warn!("Govee push unavailable after {} address attempts, retry in {delay}s", tried.len());
            }
            failures = (failures + 1).min(BACKOFF.len() - 1);
            sleep(Duration::from_secs(delay)).await;
        }
    });
}

async fn connect(addr: SocketAddr, key: &str) -> anyhow::Result<TlsStream<TcpStream>> {
    let tcp = TcpStream::connect(addr).await.context("TCP")?;
    let tls = TlsConnector::from(native_tls::TlsConnector::new()?);
    // Always use the broker hostname for SNI and certificate verification.
    let mut stream = tls.connect(GOVEE_MQTT_HOST, tcp).await.context("TLS")?;
    subscribe(&mut stream, key).await?;
    Ok(stream)
}

// This read-only MQTT 3.1.1 session requires a checked SUBACK and an
// independently selected TCP address. Never include a topic or packet in logs.
fn field(buf: &mut Vec<u8>, value: &str) -> anyhow::Result<()> {
    buf.extend_from_slice(&u16::try_from(value.len())?.to_be_bytes());
    buf.extend_from_slice(value.as_bytes());
    Ok(())
}

async fn send<W: AsyncWrite + Unpin>(
    io: &mut W, header: u8, data: &[u8],
) -> anyhow::Result<()> {
    let mut packet = vec![header];
    let mut n = data.len();
    while n >= 128 {
        packet.push((n % 128) as u8 | 128);
        n /= 128;
    }
    packet.push(n as u8);
    packet.extend_from_slice(data);
    timeout(CONNECT_TIMEOUT, async {
        io.write_all(&packet).await?;
        io.flush().await
    }).await??;
    Ok(())
}

async fn receive<R: AsyncRead + Unpin>(io: &mut R) -> anyhow::Result<(u8, Vec<u8>)> {
    let header = io.read_u8().await?;
    let mut size = 0usize;
    for shift in [0, 7, 14, 21] {
        let byte = io.read_u8().await?;
        size |= usize::from(byte & 127) << shift;
        anyhow::ensure!(size <= 1024 * 1024, "Oversized push frame");
        if byte & 128 == 0 {
            let mut data = vec![0; size];
            io.read_exact(&mut data).await?;
            return Ok((header, data));
        }
    }
    anyhow::bail!("Invalid MQTT length")
}

async fn subscribe<S: AsyncRead + AsyncWrite + Unpin>(io: &mut S, key: &str) -> anyhow::Result<()> {
    let mut login = Vec::new();
    field(&mut login, "MQTT")?;
    login.extend_from_slice(&[4, 0xc2, 0, 120]); // clean session, username and password
    field(&mut login, &format!("govee2mqtt-push-{}", uuid::Uuid::new_v4().simple()))?;
    field(&mut login, key)?;
    field(&mut login, key)?;
    send(io, 0x10, &login).await?;
    let (header, ack) = receive(io).await.context("CONNACK")?;
    anyhow::ensure!(header == 0x20 && ack == [0, 0], "Broker declined CONNECT");
    let mut request = vec![0, 1];
    field(&mut request, &format!("GA/{key}"))?;
    request.push(1);
    send(io, 0x82, &request).await?;
    let (header, ack) = receive(io).await.context("SUBACK")?;
    anyhow::ensure!(header == 0x90 && matches!(ack.as_slice(), [0, 1, 0 | 1]),
        "Subscription not confirmed");
    Ok(())
}

async fn run_push_loop<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S, state: &StateHandle, key: &str,
) -> anyhow::Result<()> {
    let (mut reader, mut writer) = tokio::io::split(stream);
    let period = Duration::from_secs(45);
    let mut heartbeat = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut awaiting_pong = false;
    let topic = format!("GA/{key}");
    loop {
        // Keep a partially read frame alive across heartbeat ticks.
        let frame = receive(&mut reader);
        tokio::pin!(frame);
        let (header, data) = loop {
            tokio::select! {
                packet = &mut frame => break packet?,
                _ = heartbeat.tick() => {
                    anyhow::ensure!(!awaiting_pong, "PINGRESP timeout");
                    send(&mut writer, 0xc0, &[]).await?;
                    awaiting_pong = true;
                }
            }
        };
        match header {
            0xd0 if data.is_empty() => awaiting_pong = false,
            h if h >> 4 == 3 => {
                let qos = (h >> 1) & 3;
                anyhow::ensure!(qos <= 1 && data.len() >= 2, "Invalid PUBLISH");
                let end = 2 + usize::from(u16::from_be_bytes([data[0], data[1]]));
                anyhow::ensure!(data.get(2..end) == Some(topic.as_bytes()), "Unexpected push topic");
                let payload = if qos == 1 {
                    let id = data.get(end..end+2).context("Missing packet identifier")?;
                    send(&mut writer, 0x40, id).await?;
                    &data[end+2..]
                } else {
                    &data[end..]
                };
                match serde_json::from_slice::<GoveeEvent>(payload) {
                    Ok(event) => process_push_event(state, &event).await,
                    Err(_) => log::debug!("Invalid Govee push JSON"),
                }
            }
            _ => anyhow::bail!("Unexpected MQTT packet type {}", header >> 4),
        }
    }
}

async fn process_push_event(state: &StateHandle, event: &GoveeEvent) {
    let Some(device_id) = &event.device else {
        return;
    };
    let Some(sku) = &event.sku else {
        return;
    };

    state
        .push_event_count
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    log::info!(
        "Govee push: state update for {} ({})",
        event.device_name.as_deref().unwrap_or(device_id),
        sku
    );

    // Publish the raw push event to MQTT for user visibility
    if let Some(hass) = state.get_hass_client().await {
        let safe_id = crate::service::hass::topic_safe_id_str(device_id);
        let topic = format!("gv2mqtt/{safe_id}/push_event");
        let payload = serde_json::json!({
            "device": device_id,
            "sku": sku,
            "name": event.device_name,
            "capabilities": event.capabilities.iter().map(|c| {
                serde_json::json!({
                    "type": c.kind,
                    "instance": c.instance,
                    "state": c.state,
                })
            }).collect::<Vec<_>>(),
        });
        let _ = hass.publish(&topic, payload.to_string()).await;
    }

    // Check for special events
    if event.is_lack_water_event() {
        log::warn!(
            "Govee push: lack water event for {} ({})",
            device_id, sku
        );

        // Publish to MQTT so HA automations can react
        if let Some(hass) = state.get_hass_client().await {
            let topic = format!(
                "gv2mqtt/{}/lack_water",
                crate::service::hass::topic_safe_id_str(device_id)
            );
            let _ = hass.publish(&topic, "true").await;
        }
    }

    // Update device state from capabilities
    {
        let device = state.device_by_id(device_id).await;
        if device.is_none() {
            // Device not yet known — create it
            let mut device = state.device_mut(sku, device_id).await;
            if device.http_device_info.is_none() {
                if let Some(name) = &event.device_name {
                    device.set_http_device_info(crate::platform_api::HttpDeviceInfo {
                        sku: sku.clone(),
                        device: device_id.clone(),
                        device_name: name.clone(),
                        device_type: Default::default(),
                        capabilities: vec![],
                    });
                }
            }
        }
    }

    // Receiving a device-scoped event is direct evidence that the cloud path
    // for this device is alive, even when the event carries no state fields.
    state
        .device_mut(sku, device_id)
        .await
        .set_cloud_online(true);

    // Update capability states on the device
    if !event.capabilities.is_empty() {
        let mut device = state.device_mut(sku, device_id).await;
        let mut snapshot = device.http_device_state.clone().unwrap_or_else(|| {
            crate::platform_api::HttpDeviceState {
                sku: sku.clone(),
                device: device_id.clone(),
                capabilities: vec![],
            }
        });
        for cap in &event.capabilities {
            if let (Some(instance), Some(value)) = (&cap.instance, &cap.state) {
                if let Some(existing) = snapshot
                    .capabilities
                    .iter_mut()
                    .find(|existing| existing.instance.eq_ignore_ascii_case(instance))
                {
                    existing.state = value.clone();
                } else {
                    snapshot
                        .capabilities
                        .push(crate::platform_api::DeviceCapabilityState {
                            kind: cap
                                .kind
                                .as_ref()
                                .and_then(|kind| {
                                    serde_json::from_value(JsonValue::String(kind.clone())).ok()
                                })
                                .unwrap_or(crate::platform_api::DeviceCapabilityKind::Toggle),
                            instance: instance.clone(),
                            state: value.clone(),
                        });
                }
            }
        }
        device.set_http_device_state(snapshot);
        device.set_cloud_online(true);
        device.set_last_polled();
    }

    // Notify HA of the state change
    if let Err(err) = state.notify_of_state_change(device_id).await {
        log::debug!("Failed to notify state change from push event: {err:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn push_requires_matching_successful_suback() {
        for (ack, accepted) in [([0, 1, 1], true), ([0, 1, 0], true),
                                ([0, 1, 128], false), ([0, 2, 1], false)] {
            let (mut client, mut broker) = tokio::io::duplex(2048);
            let key = "test".repeat(40);
            let server = async {
                let (header, bytes) = receive(&mut broker).await.unwrap();
                assert_eq!(header, 0x10);
                assert!(bytes.starts_with(b"\0\x04MQTT\x04\xc2\0\x78"));
                send(&mut broker, 0x20, &[0, 0]).await.unwrap();
                let (header, data) = receive(&mut broker).await.unwrap();
                assert_eq!(header, 0x82);
                assert_eq!(&data[4..data.len()-1], format!("GA/{key}").as_bytes());
                assert_eq!(data.last(), Some(&1));
                send(&mut broker, 0x90, &ack).await.unwrap();
            };
            let (result, ()) = tokio::join!(subscribe(&mut client, &key), server);
            assert_eq!(result.is_ok(), accepted);
        }
    }

    #[tokio::test]
    async fn push_frames_are_bounded_and_qos_one_is_acknowledged() {
        let (mut client, mut broker) = tokio::io::duplex(1024);
        let state = StateHandle::default();
        let server = async {
            let mut payload = vec![];
            field(&mut payload, "GA/dummy").unwrap();
            payload.extend_from_slice(&[0, 7]);
            payload.extend_from_slice(br#"{"device":"A1","sku":"TEST","capabilities":[]}"#);
            send(&mut broker, 0x32, &payload).await.unwrap();
            assert_eq!(receive(&mut broker).await.unwrap(), (0x40, vec![0, 7]));
            broker.write_all(&[0x30, 0xff, 0xff, 0xff, 0x7f]).await.unwrap();
        };
        let (result, ()) = tokio::join!(run_push_loop(&mut client, &state, "dummy"), server);
        assert!(result.unwrap_err().to_string().contains("Oversized"));
        assert_eq!(state.push_event_count.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn mode_push_reconciles_before_first_poll_and_preserves_other_capabilities() {
        let state = StateHandle::default();
        for value in [json!(1), json!(0), json!(true), json!(false), json!("")] {
            let event: GoveeEvent = serde_json::from_value(json!({
                "sku":"R2A80", "device":"CENTER", "capabilities":[{
                    "type":"devices.capabilities.toggle", "instance":"dreamViewToggle",
                    "state":{"value":value}
                }]
            }))
            .unwrap();
            process_push_event(&state, &event).await;
            let device = state.device_by_id("CENTER").await.unwrap();
            let expected = value.as_bool().or_else(|| value.as_i64().map(|v| v == 1));
            assert_eq!(device.dreamview_enabled(), expected);
            assert_eq!(device.cloud_online(), Some(true));
        }
        let event: GoveeEvent = serde_json::from_value(json!({
            "sku":"R2A80", "device":"CENTER", "capabilities":[{
                "type":"devices.capabilities.range", "instance":"brightness", "state":{"value":73}
            }]
        }))
        .unwrap();
        process_push_event(&state, &event).await;
        let device = state.device_by_id("CENTER").await.unwrap();
        assert_eq!(device.http_device_state.unwrap().capabilities.len(), 2);
    }
}
