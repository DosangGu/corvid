use std::io::{self, Write};
use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use corvid_plugin_sdk::{AgentKey, AttentionKey, HubClient, HubEvent, HubTopic};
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
    /// List live coding agents across hosts.
    Agents {
        #[arg(long)]
        host: Option<Uuid>,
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
        /// Comma-separated topics: hosts, agents, attention, terminals.
        #[arg(long, value_delimiter = ',')]
        topics: Vec<String>,
        /// Skip replaying current Hub state on subscribe.
        #[arg(long)]
        no_replay: bool,
        #[arg(long)]
        json: bool,
    },
    /// Focus an agent's terminal pane in Corvid Desktop.
    Focus {
        #[arg(long)]
        host: Uuid,
        #[arg(long)]
        epoch: Uuid,
        #[arg(long)]
        run: Uuid,
    },
    /// Acknowledge an attention record.
    Ack {
        #[arg(long)]
        host: Uuid,
        #[arg(long)]
        epoch: Uuid,
        #[arg(long)]
        run: Uuid,
        #[arg(long)]
        attention: String,
    },
}

pub(crate) fn run(options: Options) -> Result<u32> {
    let client = match options.hub_runtime_dir.as_deref() {
        Some(dir) => HubClient::connect(dir, "corvid-cli")?,
        None => {
            if let Ok(desktop_dir) = corvid_protocol::paths::desktop_hub_runtime(None)
                && let Ok(client) = HubClient::connect(desktop_dir.path(), "corvid-cli")
            {
                client
            } else {
                HubClient::connect_default("corvid-cli")?
            }
        }
    };
    let mut stdout = io::BufWriter::new(io::stdout().lock());

    match options.command {
        HubCommand::Hosts { json } => {
            let hosts = client.list_hosts()?;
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
        HubCommand::Agents { host, json } => {
            let agents = client.list_agents(host)?;
            if json {
                serde_json::to_writer(&mut stdout, &agents)?;
                writeln!(stdout)?;
            } else {
                for agent in agents {
                    let title = agent
                        .session_title
                        .as_deref()
                        .map(corvid_core::layout::clean_title)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "-".to_owned());
                    writeln!(
                        stdout,
                        "{}  {}  {:?}  pending={}  {}",
                        agent.key.agent_run_id,
                        corvid_core::layout::clean_title(&agent.provider_id),
                        agent.badge,
                        agent.pending_requests,
                        title
                    )?;
                }
            }
        }
        HubCommand::Attention { host, json } => {
            let records = client.list_attention(host)?;
            if json {
                serde_json::to_writer(&mut stdout, &records)?;
                writeln!(stdout)?;
            } else {
                for record in records {
                    writeln!(
                        stdout,
                        "{}  {}  {:?}  ack={}",
                        corvid_core::layout::clean_title(&record.key.attention_id),
                        corvid_core::layout::clean_title(&record.provider_id),
                        record.reason,
                        record.acknowledged
                    )?;
                }
            }
        }
        HubCommand::Terminals { host, json } => {
            let terminals = client.list_terminals(host)?;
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
            let mut sub = client.subscribe(&parsed_topics, !no_replay)?;
            for event in sub.initial_events() {
                write_event(&mut stdout, event, json)?;
            }
            stdout.flush()?;
            while let Some(batch) = sub.next_batch()? {
                for event in &batch {
                    write_event(&mut stdout, event, json)?;
                }
                stdout.flush()?;
            }
        }
        HubCommand::Focus { host, epoch, run } => {
            client.focus_agent(AgentKey {
                host_id: host,
                epoch,
                agent_run_id: run,
            })?;
        }
        HubCommand::Ack {
            host,
            epoch,
            run,
            attention,
        } => {
            client.acknowledge_attention(AttentionKey {
                host_id: host,
                epoch,
                agent_run_id: run,
                attention_id: attention,
            })?;
        }
    }
    stdout.flush()?;
    Ok(0)
}

fn parse_topics(raw: &[String]) -> Result<Vec<HubTopic>> {
    if raw.is_empty() {
        return Ok(vec![
            HubTopic::Hosts,
            HubTopic::Agents,
            HubTopic::Attention,
            HubTopic::Terminals,
        ]);
    }
    let mut topics = Vec::with_capacity(raw.len());
    for item in raw {
        match item.trim().to_ascii_lowercase().as_str() {
            "hosts" => topics.push(HubTopic::Hosts),
            "agents" => topics.push(HubTopic::Agents),
            "attention" => topics.push(HubTopic::Attention),
            "terminals" => topics.push(HubTopic::Terminals),
            other => bail!(
                "unknown Hub topic '{other}' (expected hosts, agents, attention, or terminals)"
            ),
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
    use corvid_plugin_sdk::{HostConnection, HostInfo};

    #[test]
    fn parses_hub_topics_and_rejects_unknown() {
        assert_eq!(
            parse_topics(&[]).unwrap(),
            vec![
                HubTopic::Hosts,
                HubTopic::Agents,
                HubTopic::Attention,
                HubTopic::Terminals,
            ]
        );
        assert_eq!(
            parse_topics(&["hosts".into(), "Agents".into(), "Terminals".into()]).unwrap(),
            vec![HubTopic::Hosts, HubTopic::Agents, HubTopic::Terminals]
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
