use corvid_protocol::wire::envelope::Body;

use crate::error::SdkError;
use crate::types::{HostInfo, HubEvent, PluginConfigFile, TerminalInfo};

pub(crate) fn unexpected_reply(expected: &str, got: Body) -> SdkError {
    SdkError::Protocol {
        code: "UnexpectedReply".into(),
        message: format!("expected {expected}, got {got:?}"),
    }
}

pub(crate) fn decode_unit(body: Body) -> Result<(), SdkError> {
    match body {
        Body::Pong(_) => Ok(()),
        Body::HubActionResult(res) if res.ok => Ok(()),
        Body::HubActionResult(res) => Err(SdkError::Protocol {
            code: res.error_code.unwrap_or_else(|| "HubActionFailed".into()),
            message: res
                .error_message
                .unwrap_or_else(|| "hub action failed".into()),
        }),
        other => Err(unexpected_reply("Pong or HubActionResult", other)),
    }
}

pub(crate) fn decode_services(body: Body) -> Result<Vec<String>, SdkError> {
    match body {
        Body::ServiceRegistered(reg) => Ok(reg.registered_service_ids),
        other => Err(unexpected_reply("ServiceRegistered", other)),
    }
}

pub(crate) fn decode_service_bytes(body: Body) -> Result<Vec<u8>, SdkError> {
    match body {
        Body::ServiceResponse(resp) if resp.ok => Ok(resp.payload_json),
        Body::ServiceResponse(resp) => Err(SdkError::Protocol {
            code: resp.error_code.unwrap_or_else(|| "ServiceError".into()),
            message: resp
                .error_message
                .unwrap_or_else(|| "service call failed".into()),
        }),
        other => Err(unexpected_reply("ServiceResponse", other)),
    }
}

pub(crate) fn decode_storage_get(body: Body) -> Result<Option<Vec<u8>>, SdkError> {
    match body {
        Body::PluginStorageResult(r) => Ok(r.found.then(|| r.value.unwrap_or_default())),
        other => Err(unexpected_reply("PluginStorageResult", other)),
    }
}

pub(crate) fn decode_storage_set(body: Body) -> Result<(), SdkError> {
    match body {
        Body::PluginStorageResult(_) => Ok(()),
        other => Err(unexpected_reply("PluginStorageResult", other)),
    }
}

pub(crate) fn decode_storage_delete(body: Body) -> Result<bool, SdkError> {
    match body {
        Body::PluginStorageResult(r) => Ok(r.found),
        other => Err(unexpected_reply("PluginStorageResult", other)),
    }
}

pub(crate) fn decode_config_dir(body: Body) -> Result<Vec<PluginConfigFile>, SdkError> {
    match body {
        Body::ReadPluginConfigDirResponse(r) => Ok(r
            .files
            .into_iter()
            .map(|entry| PluginConfigFile {
                name: entry.name,
                content: entry.content,
            })
            .collect()),
        other => Err(unexpected_reply("ReadPluginConfigDirResponse", other)),
    }
}

pub(crate) fn decode_hub_hosts(body: Body) -> Result<Vec<HostInfo>, SdkError> {
    match body {
        Body::HubHostList(list) => list
            .hosts
            .iter()
            .map(corvid_hub::wire::host_from_wire)
            .collect::<anyhow::Result<Vec<_>>>()
            .map(|v| v.into_iter().map(Into::into).collect())
            .map_err(SdkError::from_anyhow),
        other => Err(unexpected_reply("HubHostList", other)),
    }
}

pub(crate) fn decode_hub_terminals(body: Body) -> Result<Vec<TerminalInfo>, SdkError> {
    match body {
        Body::HubTerminalList(list) => list
            .terminals
            .iter()
            .map(corvid_hub::wire::terminal_from_wire)
            .collect::<anyhow::Result<Vec<_>>>()
            .map(|v| v.into_iter().map(Into::into).collect())
            .map_err(SdkError::from_anyhow),
        other => Err(unexpected_reply("HubTerminalList", other)),
    }
}

pub(crate) fn decode_hub_events(body: Body) -> Result<Vec<HubEvent>, SdkError> {
    match body {
        Body::HubEventBatch(batch) => batch
            .events
            .iter()
            .map(corvid_hub::wire::event_from_wire)
            .collect::<anyhow::Result<Vec<_>>>()
            .map(|v| v.into_iter().map(Into::into).collect())
            .map_err(SdkError::from_anyhow),
        other => Err(unexpected_reply("HubEventBatch", other)),
    }
}
