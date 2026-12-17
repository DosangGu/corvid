use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use corvid_hub::dto::{AttentionInfo, HostInfo, HubEvent, HubTopic, TerminalInfo};
use corvid_hub::{HubAttentionKey, HubClient, HubTerminalTarget};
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
    /// List unresolved or recent attention records.
    Attention {
        #[arg(long)]
        host: Option<Uuid>,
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
        /// Comma-separated topics: hosts, attention, terminals.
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
    /// Acknowledge an attention record.
    Ack {
        #[arg(long)]
        host: Uuid,
        #[arg(long)]
        epoch: Uuid,
        #[arg(long)]
        terminal: Uuid,
        #[arg(long)]
        attention: String,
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
        HubCommand::Attention { host, json } => {
            let records: Vec<AttentionInfo> = client
                .list_attention(host)
                .await?
                .into_iter()
                .map(AttentionInfo::from)
                .collect();
            if json {
                serde_json::to_writer(&mut stdout, &records)?;
                writeln!(stdout)?;
            } else {
                for record in records {
                    let app = record
                        .app_id
                        .as_deref()
                        .map(corvid_core::layout::clean_title)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "terminal".to_owned());
                    writeln!(
                        stdout,
                        "{}  {}  {:?}  ack={}",
                        corvid_core::layout::clean_title(&record.key.attention_id),
                        app,
                        record.reason,
                        record.acknowledged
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
                            if info.osc_7577 {
                                format!("{prog}(osc7577)")
                            } else {
                                prog
                            }
                        },
                    );
                    writeln!(
                        stdout,
                        "{}  {}  resume={}  {}",
                        term.key.pane_id, state, resume, title
                    )?;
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
        HubCommand::Ack {
            host,
            epoch,
            terminal,
            attention,
        } => {
            client
                .acknowledge_attention(HubAttentionKey {
                    host_id: host,
                    epoch,
                    terminal_id: terminal,
                    attention_id: attention,
                })
                .await?;
        }
    }
    stdout.flush()?;
    Ok(0)
}

fn parse_topics(raw: &[String]) -> Result<Vec<HubTopic>> {
    if raw.is_empty() {
        return Ok(vec![
            HubTopic::Hosts,
            HubTopic::Attention,
            HubTopic::Terminals,
        ]);
    }
    let mut topics = Vec::with_capacity(raw.len());
    for item in raw {
        match item.trim().to_ascii_lowercase().as_str() {
            "hosts" => topics.push(HubTopic::Hosts),
            "attention" => topics.push(HubTopic::Attention),
            "terminals" => topics.push(HubTopic::Terminals),
            other => {
                bail!("unknown Hub topic '{other}' (expected hosts, attention, or terminals)")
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

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_hub::dto::{HostConnection, HostInfo};

    #[test]
    fn parses_hub_topics_and_rejects_unknown() {
        assert_eq!(
            parse_topics(&[]).unwrap(),
            vec![HubTopic::Hosts, HubTopic::Attention, HubTopic::Terminals]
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
}
