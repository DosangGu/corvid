use std::path::PathBuf;

use anyhow::{Result, bail};
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

pub const ACTION_AGENT_SLOT: &str = "app.corvid.streamdeck.agent-slot";
pub const ACTION_QUEUE_PAGE: &str = "app.corvid.streamdeck.queue-page";
pub const ACTION_FOCUS_NEXT: &str = "app.corvid.streamdeck.focus-next";
pub const ACTION_HOSTS_STATUS: &str = "app.corvid.streamdeck.hosts-status";

/// Stream Deck SDK v2 launch arguments passed by the host application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchArgs {
    pub port: u16,
    pub plugin_uuid: String,
    pub register_event: String,
    pub info: String,
    pub runtime_dir: Option<PathBuf>,
}

impl LaunchArgs {
    /// Parses Elgato's single-dash flags (`-port`, `-pluginUUID`, `-registerEvent`, `-info`)
    /// along with an optional `--runtime-dir <path>` override for testing or custom setups.
    pub fn parse_from<I, S>(args: I) -> Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut iter = args.into_iter().map(Into::into);
        // Skip argv[0].
        let _program = iter.next();

        let mut port: Option<u16> = None;
        let mut plugin_uuid: Option<String> = None;
        let mut register_event: Option<String> = None;
        let mut info: Option<String> = None;
        let mut runtime_dir: Option<PathBuf> = None;

        while let Some(flag) = iter.next() {
            match flag.as_str() {
                "-port" | "--port" => {
                    let raw = next_value(&mut iter, &flag)?;
                    let parsed: u16 = raw
                        .parse()
                        .map_err(|_| anyhow::anyhow!("invalid -port value: {raw}"))?;
                    port = Some(parsed);
                }
                "-pluginUUID" | "--pluginUUID" | "--plugin-uuid" => {
                    plugin_uuid = Some(next_value(&mut iter, &flag)?);
                }
                "-registerEvent" | "--registerEvent" | "--register-event" => {
                    register_event = Some(next_value(&mut iter, &flag)?);
                }
                "-info" | "--info" => {
                    info = Some(next_value(&mut iter, &flag)?);
                }
                "-runtimeDir" | "--runtime-dir" => {
                    runtime_dir = Some(PathBuf::from(next_value(&mut iter, &flag)?));
                }
                other => {
                    bail!("unknown Stream Deck launch flag: {other}");
                }
            }
        }

        Ok(Self {
            port: port.ok_or_else(|| anyhow::anyhow!("missing required -port argument"))?,
            plugin_uuid: plugin_uuid
                .ok_or_else(|| anyhow::anyhow!("missing required -pluginUUID argument"))?,
            register_event: register_event
                .ok_or_else(|| anyhow::anyhow!("missing required -registerEvent argument"))?,
            info: info.unwrap_or_default(),
            runtime_dir,
        })
    }

    pub fn websocket_url(&self) -> String {
        format!("ws://127.0.0.1:{}", self.port)
    }
}

fn next_value(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    iter.next()
        .ok_or_else(|| anyhow::anyhow!("missing value for {flag}"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ActionKind {
    AgentSlot,
    QueuePage,
    FocusNext,
    HostsStatus,
}

impl ActionKind {
    pub fn from_uuid(uuid: &str) -> Option<Self> {
        match uuid {
            ACTION_AGENT_SLOT => Some(Self::AgentSlot),
            ACTION_QUEUE_PAGE => Some(Self::QueuePage),
            ACTION_FOCUS_NEXT => Some(Self::FocusNext),
            ACTION_HOSTS_STATUS => Some(Self::HostsStatus),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
pub struct Coordinates {
    #[serde(default)]
    pub column: u32,
    #[serde(default)]
    pub row: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SlotMode {
    #[default]
    Auto,
    Manual,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LongPressAction {
    #[default]
    Pin,
    Acknowledge,
}

fn deserialize_optional_host_uuid<'de, D>(deserializer: D) -> Result<Option<Uuid>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw: Option<String> = Option::deserialize(deserializer)?;
    Ok(raw
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| Uuid::parse_str(value).ok()))
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSlotSettings {
    #[serde(default)]
    pub slot_mode: SlotMode,
    #[serde(default)]
    pub manual_index: Option<usize>,
    #[serde(default)]
    pub long_press_action: LongPressAction,
    #[serde(default, deserialize_with = "deserialize_optional_host_uuid")]
    pub host_filter: Option<Uuid>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuePageSettings {
    #[serde(default, deserialize_with = "deserialize_optional_host_uuid")]
    pub host_filter: Option<Uuid>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FocusNextSettings {
    #[serde(default, deserialize_with = "deserialize_optional_host_uuid")]
    pub host_filter: Option<Uuid>,
    #[serde(default)]
    pub include_responses: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostsStatusSettings {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionSettings {
    AgentSlot(AgentSlotSettings),
    QueuePage(QueuePageSettings),
    FocusNext(FocusNextSettings),
    HostsStatus(HostsStatusSettings),
}

impl ActionSettings {
    pub fn from_value(kind: ActionKind, value: &serde_json::Value) -> Self {
        match kind {
            ActionKind::AgentSlot => Self::AgentSlot(
                serde_json::from_value::<AgentSlotSettings>(value.clone()).unwrap_or_default(),
            ),
            ActionKind::QueuePage => Self::QueuePage(
                serde_json::from_value::<QueuePageSettings>(value.clone()).unwrap_or_default(),
            ),
            ActionKind::FocusNext => Self::FocusNext(
                serde_json::from_value::<FocusNextSettings>(value.clone()).unwrap_or_default(),
            ),
            ActionKind::HostsStatus => Self::HostsStatus(HostsStatusSettings::default()),
        }
    }

    pub fn host_filter(&self) -> Option<Uuid> {
        match self {
            Self::AgentSlot(settings) => settings.host_filter,
            Self::QueuePage(settings) => settings.host_filter,
            Self::FocusNext(settings) => settings.host_filter,
            Self::HostsStatus(_) => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum InboundEvent {
    WillAppear {
        action: String,
        context: String,
        device: String,
        coordinates: Coordinates,
        settings: serde_json::Value,
    },
    WillDisappear {
        action: String,
        context: String,
        device: String,
    },
    KeyDown {
        action: String,
        context: String,
        device: String,
    },
    KeyUp {
        action: String,
        context: String,
        device: String,
    },
    DidReceiveSettings {
        action: String,
        context: String,
        device: String,
        settings: serde_json::Value,
    },
    DeviceDidConnect {
        device: String,
    },
    DeviceDidDisconnect {
        device: String,
    },
    Unknown {
        event: String,
    },
}

#[derive(Deserialize)]
struct RawInboundEvent {
    event: String,
    #[serde(default)]
    action: String,
    #[serde(default)]
    context: String,
    #[serde(default)]
    device: String,
    #[serde(default)]
    payload: RawInboundPayload,
}

#[derive(Default, Deserialize)]
struct RawInboundPayload {
    #[serde(default)]
    coordinates: Coordinates,
    #[serde(default)]
    settings: serde_json::Value,
}

impl InboundEvent {
    pub fn parse_json(text: &str) -> Result<Self> {
        let raw: RawInboundEvent = serde_json::from_str(text)?;
        let event = match raw.event.as_str() {
            "willAppear" => Self::WillAppear {
                action: raw.action,
                context: raw.context,
                device: raw.device,
                coordinates: raw.payload.coordinates,
                settings: raw.payload.settings,
            },
            "willDisappear" => Self::WillDisappear {
                action: raw.action,
                context: raw.context,
                device: raw.device,
            },
            "keyDown" => Self::KeyDown {
                action: raw.action,
                context: raw.context,
                device: raw.device,
            },
            "keyUp" => Self::KeyUp {
                action: raw.action,
                context: raw.context,
                device: raw.device,
            },
            "didReceiveSettings" => Self::DidReceiveSettings {
                action: raw.action,
                context: raw.context,
                device: raw.device,
                settings: raw.payload.settings,
            },
            "deviceDidConnect" => Self::DeviceDidConnect { device: raw.device },
            "deviceDidDisconnect" => Self::DeviceDidDisconnect { device: raw.device },
            other => Self::Unknown {
                event: other.to_owned(),
            },
        };
        Ok(event)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutboundMessage {
    Register {
        event: String,
        uuid: String,
    },
    SetImage {
        context: String,
        image: String,
        target: u8,
    },
    SetTitle {
        context: String,
        title: String,
        target: u8,
    },
    ShowOk {
        context: String,
    },
    ShowAlert {
        context: String,
    },
    LogMessage {
        message: String,
    },
}

impl OutboundMessage {
    pub fn set_image(context: String, image: String) -> Self {
        Self::SetImage {
            context,
            image,
            target: 0,
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Register { event, uuid } => serde_json::json!({
                "event": event,
                "uuid": uuid,
            }),
            Self::SetImage {
                context,
                image,
                target,
            } => serde_json::json!({
                "event": "setImage",
                "context": context,
                "payload": {
                    "image": image,
                    "target": target,
                },
            }),
            Self::SetTitle {
                context,
                title,
                target,
            } => serde_json::json!({
                "event": "setTitle",
                "context": context,
                "payload": {
                    "title": title,
                    "target": target,
                },
            }),
            Self::ShowOk { context } => serde_json::json!({
                "event": "showOk",
                "context": context,
            }),
            Self::ShowAlert { context } => serde_json::json!({
                "event": "showAlert",
                "context": context,
            }),
            Self::LogMessage { message } => serde_json::json!({
                "event": "logMessage",
                "payload": {
                    "message": message,
                },
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_elgato_single_dash_launch_args() {
        let args = LaunchArgs::parse_from([
            "corvid-stream-deck",
            "-port",
            "28196",
            "-pluginUUID",
            "UUID-1234",
            "-registerEvent",
            "registerPlugin",
            "-info",
            r#"{"application":{}}"#,
        ])
        .unwrap();

        assert_eq!(args.port, 28196);
        assert_eq!(args.plugin_uuid, "UUID-1234");
        assert_eq!(args.register_event, "registerPlugin");
        assert_eq!(args.websocket_url(), "ws://127.0.0.1:28196");
        assert!(args.runtime_dir.is_none());
    }

    #[test]
    fn ignores_invalid_or_empty_host_filter_in_settings() {
        let empty: AgentSlotSettings =
            serde_json::from_str(r#"{"slotMode":"manual","manualIndex":2,"hostFilter":"  "}"#)
                .unwrap();
        assert_eq!(empty.slot_mode, SlotMode::Manual);
        assert_eq!(empty.manual_index, Some(2));
        assert!(empty.host_filter.is_none());

        let invalid: QueuePageSettings =
            serde_json::from_str(r#"{"hostFilter":"not-a-uuid"}"#).unwrap();
        assert!(invalid.host_filter.is_none());

        let id = Uuid::new_v4();
        let valid: FocusNextSettings = serde_json::from_str(&format!(
            r#"{{"hostFilter":"{id}","includeResponses":true}}"#
        ))
        .unwrap();
        assert_eq!(valid.host_filter, Some(id));
        assert!(valid.include_responses);
    }

    #[test]
    fn parses_inbound_events_and_tolerates_unknown_events() {
        let appear = InboundEvent::parse_json(
            r#"{
                "action": "app.corvid.streamdeck.agent-slot",
                "event": "willAppear",
                "context": "ctx-1",
                "device": "dev-1",
                "payload": {
                    "coordinates": { "column": 2, "row": 1 },
                    "settings": { "longPressAction": "acknowledge" }
                }
            }"#,
        )
        .unwrap();
        assert!(matches!(
            appear,
            InboundEvent::WillAppear {
                coordinates: Coordinates { column: 2, row: 1 },
                ..
            }
        ));

        let unknown = InboundEvent::parse_json(r#"{"event":"applicationDidLaunch"}"#).unwrap();
        assert_eq!(
            unknown,
            InboundEvent::Unknown {
                event: "applicationDidLaunch".to_owned(),
            }
        );
    }

    #[test]
    fn serializes_outbound_set_image_payload() {
        let msg = OutboundMessage::set_image(
            "ctx-1".to_owned(),
            "data:image/svg+xml;base64,AAAA".to_owned(),
        );
        let json = msg.to_json();
        assert_eq!(json["event"], "setImage");
        assert_eq!(json["context"], "ctx-1");
        assert_eq!(json["payload"]["image"], "data:image/svg+xml;base64,AAAA");
        assert_eq!(json["payload"]["target"], 0);
    }
}
