use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use corvid_hub::dto::{HostInfo, HubEvent, HubTopic, TerminalInfo};
use corvid_hub::{HubClient, HubServiceEvent, HubTerminalTarget};
use uuid::Uuid;

#[derive(Args)]
pub(crate) struct Options {
    /// Override the Hub socket/pipe directory (defaults to CORVID_HUB_RUNTIME_DIR).
    #[arg(long)]
    hub_runtime_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: HubCommand,
}

#[derive(Subcommand)]
enum HubCommand {
    /// List connected hosts known to the local Hub.
    Hosts {
        #[arg(long)]
        json: bool,
    },
    /// List live terminals and empty panes carrying persisted OSC resume metadata.
    Terminals {
        #[arg(long)]
        host: Option<Uuid>,
        #[arg(long)]
        json: bool,
    },
    /// Stream Hub events (one JSON object per line with --json).
    Events {
        /// Comma-separated topics: hosts, terminals.
        #[arg(long, value_delimiter = ',')]
        topics: Vec<String>,
        /// Skip replaying current Hub state on subscribe.
        #[arg(long)]
        no_replay: bool,
        #[arg(long)]
        json: bool,
    },
    /// Focus a terminal pane in Corvid Desktop.
    Focus {
        #[arg(long)]
        host: Uuid,
        #[arg(long)]
        epoch: Uuid,
        #[arg(long)]
        terminal: Uuid,
    },
    /// Call or subscribe to allowlisted services bridged through the local Hub.
    Service {
        #[command(subcommand)]
        command: HubServiceCommand,
    },
}

#[derive(Subcommand)]
enum HubServiceCommand {
    /// Invoke an allowlisted service method and print its JSON response.
    Call {
        service: String,
        method: String,
        /// Optional JSON request payload (defaults to "{}").
        #[arg(long)]
        payload: Option<String>,
    },
    /// Subscribe to allowlisted service events (NDJSON with --json).
    Events {
        service: String,
        /// Comma-separated topic names.
        #[arg(long, value_delimiter = ',')]
        topics: Vec<String>,
        #[arg(long)]
        json: bool,
    },
}

pub(crate) fn run(options: Options) -> Result<u32> {
    corvid_async::task::block_on(run_async(options))?
}

async fn connect_hub(hub_runtime_dir: Option<&Path>) -> Result<HubClient> {
    if let Some(dir) = hub_runtime_dir {
        return HubClient::connect(dir, "corvid-cli").await;
    }

    if let Ok(desktop_dir) = corvid_protocol::paths::desktop_hub_runtime(None)
        && let Ok(client) = HubClient::connect(desktop_dir.path(), "corvid-cli").await
    {
        return Ok(client);
    }

    let runtime = corvid_protocol::paths::hub_runtime(None)?.prepare()?;
    HubClient::connect(&runtime, "corvid-cli").await
}

async fn run_async(options: Options) -> Result<u32> {
    let mut client = connect_hub(options.hub_runtime_dir.as_deref()).await?;
    let mut stdout = io::BufWriter::new(io::stdout().lock());

    match options.command {
        HubCommand::Hosts { json } => {
            let hosts: Vec<HostInfo> = client
                .list_hosts()
                .await?
                .into_iter()
                .map(HostInfo::from)
                .collect();
            if json {
                serde_json::to_writer(&mut stdout, &hosts)?;
                writeln!(stdout)?;
            } else {
                for host in hosts {
                    writeln!(
                        stdout,
                        "{}  {}  {:?}  seq={}",
                        host.host_id,
                        corvid_core::layout::clean_title(&host.label),
                        host.connection,
                        host.sequence
                    )?;
                }
            }
        }
        HubCommand::Terminals { host, json } => {
            let terminals: Vec<TerminalInfo> = client
                .list_terminals(host)
                .await?
                .into_iter()
                .map(TerminalInfo::from)
                .collect();
            if json {
                serde_json::to_writer(&mut stdout, &terminals)?;
                writeln!(stdout)?;
            } else {
                for term in terminals {
                    let state = if term.is_live { "live" } else { "empty" };
                    let title = term
                        .pane_title
                        .as_deref()
                        .map(corvid_core::layout::clean_title)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "-".to_owned());
                    let resume = term.program_resume.as_ref().map_or_else(
                        || "-".to_owned(),
                        |info| {
                            let prog = corvid_core::layout::clean_title(&info.program);
                            if let Some(plugin) = info
                                .source_plugin_id
                                .as_deref()
                                .map(corvid_core::layout::clean_title)
                                .filter(|s| !s.is_empty())
                            {
                                format!("{prog}({plugin})")
                            } else if info.osc_7577 {
                                format!("{prog}(osc7577)")
                            } else {
                                prog
                            }
                        },
                    );
                    let ws = term
                        .workspace_label
                        .as_deref()
                        .map(corvid_core::layout::clean_title)
                        .filter(|s| !s.is_empty());
                    if let Some(ws) = ws {
                        writeln!(
                            stdout,
                            "{}  {}  ws={}  resume={}  {}",
                            term.key.pane_id, state, ws, resume, title
                        )?;
                    } else {
                        writeln!(
                            stdout,
                            "{}  {}  resume={}  {}",
                            term.key.pane_id, state, resume, title
                        )?;
                    }
                }
            }
        }
        HubCommand::Events {
            topics,
            no_replay,
            json,
        } => {
            let parsed_topics = parse_topics(&topics)?;
            let wire_topics: Vec<corvid_protocol::wire::HubTopic> = parsed_topics
                .into_iter()
                .map(corvid_protocol::wire::HubTopic::from)
                .collect();
            let (initial, mut stream) = client.subscribe_events(wire_topics, !no_replay).await?;
            for event in initial {
                let dto = HubEvent::from(event);
                write_event(&mut stdout, &dto, json)?;
            }
            stdout.flush()?;
            while let Some(batch) = stream.next_batch().await? {
                for event in batch {
                    let dto = HubEvent::from(event);
                    write_event(&mut stdout, &dto, json)?;
                }
                stdout.flush()?;
            }
        }
        HubCommand::Focus {
            host,
            epoch,
            terminal,
        } => {
            client
                .focus_terminal(HubTerminalTarget {
                    host_id: host,
                    epoch,
                    terminal_id: terminal,
                })
                .await?;
        }
        HubCommand::Service { command } => match command {
            HubServiceCommand::Call {
                service,
                method,
                payload,
            } => {
                let payload_bytes = parse_service_payload(payload.as_deref())?;
                let resp = client
                    .call_service(&service, &method, payload_bytes)
                    .await?;
                if !resp.ok {
                    bail!(
                        "{}: {}",
                        resp.error_code.unwrap_or_else(|| "ServiceError".to_owned()),
                        resp.error_message.unwrap_or_default()
                    );
                }
                stdout.write_all(&resp.payload_json)?;
                if !resp.payload_json.ends_with(b"\n") {
                    writeln!(stdout)?;
                }
            }
            HubServiceCommand::Events {
                service,
                topics,
                json,
            } => {
                let mut stream = client.subscribe_service(&service, topics).await?;
                while let Some(event) = stream.next_event().await? {
                    write_service_event(&mut stdout, &event, json)?;
                    stdout.flush()?;
                }
            }
        },
    }
    stdout.flush()?;
    Ok(0)
}

fn parse_topics(raw: &[String]) -> Result<Vec<HubTopic>> {
    if raw.is_empty() {
        return Ok(vec![HubTopic::Hosts, HubTopic::Terminals]);
    }
    let mut topics = Vec::with_capacity(raw.len());
    for item in raw {
        match item.trim().to_ascii_lowercase().as_str() {
            "hosts" => topics.push(HubTopic::Hosts),
            "terminals" => topics.push(HubTopic::Terminals),
            other => {
                bail!("unknown Hub topic '{other}' (expected hosts or terminals)")
            }
        }
    }
    Ok(topics)
}

fn write_event(out: &mut impl Write, event: &HubEvent, json: bool) -> Result<()> {
    if json {
        serde_json::to_writer(&mut *out, event)?;
        writeln!(out)?;
    } else {
        writeln!(out, "{event:?}")?;
    }
    Ok(())
}

fn parse_service_payload(raw: Option<&str>) -> Result<Vec<u8>> {
    let text = raw.unwrap_or("{}");
    let _: serde_json::Value = serde_json::from_str(text).context("invalid JSON for --payload")?;
    Ok(text.as_bytes().to_vec())
}

fn write_service_event(out: &mut impl Write, event: &HubServiceEvent, json: bool) -> Result<()> {
    if json {
        match event {
            HubServiceEvent::Events(batch) => {
                for item in &batch.events {
                    let payload: serde_json::Value = serde_json::from_slice(&item.payload_json)
                        .unwrap_or_else(|_| {
                            serde_json::Value::String(
                                String::from_utf8_lossy(&item.payload_json).into_owned(),
                            )
                        });
                    let value = serde_json::json!({
                        "kind": "event",
                        "service_id": item.service_id,
                        "topic": item.topic,
                        "sequence": item.sequence,
                        "host_id": item.host_id,
                        "payload": payload,
                    });
                    serde_json::to_writer(&mut *out, &value)?;
                    writeln!(out)?;
                }
            }
            HubServiceEvent::ProviderChanged(changed) => {
                let value = serde_json::json!({
                    "kind": "provider_changed",
                    "service_id": changed.service_id,
                    "available": changed.available,
                    "provider_plugin_id": changed.provider_plugin_id,
                    "host_id": changed.host_id,
                });
                serde_json::to_writer(&mut *out, &value)?;
                writeln!(out)?;
            }
        }
    } else {
        writeln!(out, "{event:?}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_hub::dto::{HostConnection, HostInfo};

    #[test]
    fn parses_hub_topics_and_rejects_unknown() {
        assert_eq!(
            parse_topics(&[]).unwrap(),
            vec![HubTopic::Hosts, HubTopic::Terminals]
        );
        assert_eq!(
            parse_topics(&["hosts".into(), "Terminals".into()]).unwrap(),
            vec![HubTopic::Hosts, HubTopic::Terminals]
        );
        assert!(parse_topics(&["unknown".into()]).is_err());
    }

    #[test]
    fn writes_ndjson_event_line() {
        let event = HubEvent::HostStateChanged(HostInfo {
            host_id: Uuid::nil(),
            label: "local".into(),
            epoch: None,
            sequence: 1,
            connection: HostConnection::Ready,
        });
        let mut buf = Vec::new();
        write_event(&mut buf, &event, true).unwrap();
        let line = String::from_utf8(buf).unwrap();
        assert!(line.ends_with('\n'));
        let parsed: HubEvent = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(parsed, event);
    }

    #[test]
    fn validates_service_payload_and_writes_ndjson_service_events() {
        assert_eq!(parse_service_payload(None).unwrap(), b"{}");
        assert_eq!(
            parse_service_payload(Some(r#"{"pinned":true}"#)).unwrap(),
            br#"{"pinned":true}"#
        );
        assert!(parse_service_payload(Some("{bad json")).is_err());

        let mut buf = Vec::new();
        let ev = HubServiceEvent::ProviderChanged(corvid_protocol::wire::ServiceProviderChanged {
            service_id: "ai.agents.v1".to_owned(),
            available: true,
            provider_plugin_id: Some("corvid.ai-agents".to_owned()),
            host_id: None,
        });
        write_service_event(&mut buf, &ev, true).unwrap();
        let line = String::from_utf8(buf).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(parsed["kind"], "provider_changed");
        assert_eq!(parsed["service_id"], "ai.agents.v1");
        assert_eq!(parsed["available"], true);
        assert_eq!(parsed["provider_plugin_id"], "corvid.ai-agents");

        let mut ev_buf = Vec::new();
        let batch = HubServiceEvent::Events(corvid_protocol::wire::ServiceEventBatch {
            events: vec![corvid_protocol::wire::ServiceEventItem {
                service_id: "ai.agents.v1".to_owned(),
                topic: "agents.updated".to_owned(),
                payload_json: br#"{"count":2}"#.to_vec(),
                sequence: 9,
                host_id: None,
            }],
        });
        write_service_event(&mut ev_buf, &batch, true).unwrap();
        let ev_line = String::from_utf8(ev_buf).unwrap();
        let ev_parsed: serde_json::Value = serde_json::from_str(ev_line.trim()).unwrap();
        assert_eq!(ev_parsed["kind"], "event");
        assert_eq!(ev_parsed["topic"], "agents.updated");
        assert_eq!(ev_parsed["sequence"], 9);
        assert_eq!(ev_parsed["payload"]["count"], 2);
    }
}
