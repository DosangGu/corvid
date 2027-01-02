//! Core WebAssembly plugin ABI definitions for Corvid.
//!
//! Corvid WASM plugins target `wasm32-unknown-unknown` (no WASI preopens) and
//! exchange bounded `corvid.protocol.v1.Envelope` Protobuf payloads across a
//! minimal, version-stable host/guest boundary.

pub mod control;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Version of the `corvid_host` / guest ABI contract.
pub const ABI_VERSION: u32 = 1;

/// WebAssembly import module name exposing host functions to plugins.
pub const HOST_MODULE: &str = "corvid_host";

/// Guest export allocating a byte buffer of `len` bytes inside linear memory.
pub const EXPORT_ALLOC: &str = "corvid_alloc";
/// Guest export freeing a buffer previously allocated by [`EXPORT_ALLOC`].
pub const EXPORT_DEALLOC: &str = "corvid_dealloc";
/// Guest export called once after instantiation with a JSON [`WasmPluginInit`].
pub const EXPORT_INIT: &str = "corvid_init";
/// Guest export called with an encoded [`WasmGuestEvent`].
pub const EXPORT_ON_EVENT: &str = "corvid_on_event";

/// Host import executing a synchronous Protobuf `Envelope` RPC.
///
/// Signature:
/// `fn(req_ptr: *const u8, req_len: u32, resp_ptr: *mut u8, resp_cap: u32, out_len_ptr: *mut u32) -> i32`
///
/// On `AbiStatus::Ok`, writes the encoded response envelope (up to `resp_cap` bytes)
/// to `resp_ptr` and stores its exact byte length at `out_len_ptr`. On
/// `AbiStatus::BufferTooSmall`, stores the required byte length at `out_len_ptr`
/// without mutating `resp_ptr` so the guest can resize and retry.
pub const IMPORT_RPC_CALL: &str = "rpc_call";
/// Host import sending a one-way Protobuf `Envelope` message.
pub const IMPORT_EMIT: &str = "emit";
/// Host import scheduling a one-shot timer event (`WasmGuestEvent::TimerFired`).
pub const IMPORT_SET_TIMER: &str = "set_timer";
/// Host import returning wall-clock time as Unix epoch milliseconds.
pub const IMPORT_NOW_MILLIS: &str = "now_millis";
/// Host import emitting a bounded diagnostic log message.
pub const IMPORT_LOG: &str = "log";

/// Maximum encoded size in bytes for a single ABI request, response, or event.
pub const MAX_ABI_MESSAGE_BYTES: usize = 256 * 1024;
/// Maximum delay in milliseconds accepted by [`IMPORT_SET_TIMER`] (1 hour).
pub const MAX_TIMER_DELAY_MS: u32 = 3_600_000;
/// Maximum UTF-8 byte length accepted by [`IMPORT_LOG`].
pub const MAX_LOG_BYTES: usize = 4 * 1024;

const EVENT_TAG_ENVELOPE: u8 = 1;
const EVENT_TAG_TIMER_FIRED: u8 = 2;
const EVENT_TAG_SHUTDOWN: u8 = 3;

/// Status codes returned across the WASM host/guest boundary.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AbiStatus {
    Ok = 0,
    InvalidArgument = -1,
    BufferTooSmall = -2,
    PermissionDenied = -3,
    Timeout = -4,
    PayloadTooLarge = -5,
    Closed = -6,
    Internal = -7,
}

impl AbiStatus {
    pub const fn as_code(self) -> i32 {
        self as i32
    }

    pub const fn from_code(code: i32) -> Self {
        match code {
            0 => Self::Ok,
            -1 => Self::InvalidArgument,
            -2 => Self::BufferTooSmall,
            -3 => Self::PermissionDenied,
            -4 => Self::Timeout,
            -5 => Self::PayloadTooLarge,
            -6 => Self::Closed,
            _ => Self::Internal,
        }
    }

    pub const fn is_ok(self) -> bool {
        matches!(self, Self::Ok)
    }
}

/// Log severity levels passed to [`IMPORT_LOG`].
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AbiLogLevel {
    Error = 1,
    Warn = 2,
    Info = 3,
    Debug = 4,
}

impl AbiLogLevel {
    pub const fn as_code(self) -> u32 {
        self as u32
    }

    pub const fn from_code(code: u32) -> Option<Self> {
        match code {
            1 => Some(Self::Error),
            2 => Some(Self::Warn),
            3 => Some(Self::Info),
            4 => Some(Self::Debug),
            _ => None,
        }
    }
}

/// Initialization payload delivered as JSON to [`EXPORT_INIT`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmPluginInit {
    pub abi_version: u32,
    pub plugin_id: String,
    pub plugin_version: String,
    #[serde(default)]
    pub granted_permissions: Vec<String>,
}

/// Errors produced when encoding or decoding ABI payloads.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum AbiError {
    #[error("ABI payload exceeds maximum size of {MAX_ABI_MESSAGE_BYTES} bytes")]
    PayloadTooLarge,
    #[error("ABI event payload is empty")]
    EmptyEvent,
    #[error("unknown ABI event tag {0}")]
    UnknownEventTag(u8),
    #[error("truncated ABI event payload")]
    TruncatedEvent,
    #[error("invalid JSON payload: {0}")]
    Json(String),
}

impl WasmPluginInit {
    pub fn encode_json(&self) -> Result<Vec<u8>, AbiError> {
        let bytes = serde_json::to_vec(self).map_err(|err| AbiError::Json(err.to_string()))?;
        if bytes.len() > MAX_ABI_MESSAGE_BYTES {
            return Err(AbiError::PayloadTooLarge);
        }
        Ok(bytes)
    }

    pub fn decode_json(bytes: &[u8]) -> Result<Self, AbiError> {
        if bytes.len() > MAX_ABI_MESSAGE_BYTES {
            return Err(AbiError::PayloadTooLarge);
        }
        serde_json::from_slice(bytes).map_err(|err| AbiError::Json(err.to_string()))
    }
}

/// Event delivered from the host to [`EXPORT_ON_EVENT`].
///
/// Uses a compact 1-byte tag framing so Protobuf `Envelope` bytes cross the
/// boundary without base64 or JSON wrapping overhead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WasmGuestEvent {
    Envelope(Vec<u8>),
    TimerFired { timer_id: u64 },
    Shutdown,
}

impl WasmGuestEvent {
    pub fn encode(&self) -> Result<Vec<u8>, AbiError> {
        match self {
            Self::Envelope(payload) => {
                if payload.len() >= MAX_ABI_MESSAGE_BYTES {
                    return Err(AbiError::PayloadTooLarge);
                }
                let mut out = Vec::with_capacity(1 + payload.len());
                out.push(EVENT_TAG_ENVELOPE);
                out.extend_from_slice(payload);
                Ok(out)
            }
            Self::TimerFired { timer_id } => {
                let mut out = Vec::with_capacity(9);
                out.push(EVENT_TAG_TIMER_FIRED);
                out.extend_from_slice(&timer_id.to_le_bytes());
                Ok(out)
            }
            Self::Shutdown => Ok(vec![EVENT_TAG_SHUTDOWN]),
        }
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, AbiError> {
        if bytes.len() > MAX_ABI_MESSAGE_BYTES {
            return Err(AbiError::PayloadTooLarge);
        }
        let (&tag, rest) = bytes.split_first().ok_or(AbiError::EmptyEvent)?;
        match tag {
            EVENT_TAG_ENVELOPE => Ok(Self::Envelope(rest.to_vec())),
            EVENT_TAG_TIMER_FIRED => {
                let id_bytes: [u8; 8] = rest.try_into().map_err(|_| AbiError::TruncatedEvent)?;
                Ok(Self::TimerFired {
                    timer_id: u64::from_le_bytes(id_bytes),
                })
            }
            EVENT_TAG_SHUTDOWN if rest.is_empty() => Ok(Self::Shutdown),
            EVENT_TAG_SHUTDOWN => Err(AbiError::TruncatedEvent),
            other => Err(AbiError::UnknownEventTag(other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_codes_round_trip() {
        let all = [
            AbiStatus::Ok,
            AbiStatus::InvalidArgument,
            AbiStatus::BufferTooSmall,
            AbiStatus::PermissionDenied,
            AbiStatus::Timeout,
            AbiStatus::PayloadTooLarge,
            AbiStatus::Closed,
            AbiStatus::Internal,
        ];
        for status in all {
            assert_eq!(AbiStatus::from_code(status.as_code()), status);
        }
        assert_eq!(AbiStatus::from_code(-999), AbiStatus::Internal);
        assert!(AbiStatus::Ok.is_ok());
        assert!(!AbiStatus::PermissionDenied.is_ok());
    }

    #[test]
    fn init_json_round_trips() {
        let init = WasmPluginInit {
            abi_version: ABI_VERSION,
            plugin_id: "corvid.ai-agents".into(),
            plugin_version: "0.2.0".into(),
            granted_permissions: vec!["read.hosts".into(), "storage.private".into()],
        };
        let encoded = init.encode_json().unwrap();
        let decoded = WasmPluginInit::decode_json(&encoded).unwrap();
        assert_eq!(decoded, init);
    }

    #[test]
    fn guest_event_encode_decode_round_trips() {
        let events = [
            WasmGuestEvent::Envelope(vec![0x08, 0x01, 0x10, 0x00]),
            WasmGuestEvent::TimerFired {
                timer_id: 0x0102_0304_0506_0708,
            },
            WasmGuestEvent::Shutdown,
        ];
        for event in events {
            let encoded = event.encode().unwrap();
            let decoded = WasmGuestEvent::decode(&encoded).unwrap();
            assert_eq!(decoded, event);
        }
    }

    #[test]
    fn guest_event_rejects_empty_unknown_truncated_and_oversize() {
        assert_eq!(WasmGuestEvent::decode(&[]), Err(AbiError::EmptyEvent));
        assert_eq!(
            WasmGuestEvent::decode(&[99]),
            Err(AbiError::UnknownEventTag(99))
        );
        assert_eq!(
            WasmGuestEvent::decode(&[EVENT_TAG_TIMER_FIRED, 1, 2, 3]),
            Err(AbiError::TruncatedEvent)
        );
        assert_eq!(
            WasmGuestEvent::decode(&[EVENT_TAG_SHUTDOWN, 1]),
            Err(AbiError::TruncatedEvent)
        );
        let oversize = vec![0u8; MAX_ABI_MESSAGE_BYTES];
        assert_eq!(
            WasmGuestEvent::Envelope(oversize).encode(),
            Err(AbiError::PayloadTooLarge)
        );
        let oversize_wire = vec![EVENT_TAG_ENVELOPE; MAX_ABI_MESSAGE_BYTES + 1];
        assert_eq!(
            WasmGuestEvent::decode(&oversize_wire),
            Err(AbiError::PayloadTooLarge)
        );
    }
}
