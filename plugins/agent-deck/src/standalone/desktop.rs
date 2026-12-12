use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use corvid_async::task::JoinSet;
use corvid_async::time::timeout;
use corvid_async::{mpsc, oneshot};
use corvid_client::ControlEndpoint;
#[cfg(windows)]
use corvid_companion::Config;
use corvid_companion::monitor::Scope;
use corvid_protocol::wire::DesktopAgentFocused;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::{COMMAND_TIMEOUT, ProtocolFault};
use uuid::Uuid;

use crate::standalone::connection::{self, Client};

pub use corvid_presentation::desktop_focus::FocusRequest;

#[derive(Default)]
pub struct Job {
    pub tasks: JoinSet<Result<()>>,
    show: Option<mpsc::Sender<()>>,
}

impl Job {
    pub fn spawn(
        &mut self,
        settings: Settings,
        endpoint: ControlEndpoint,
        host: String,
        focus: mpsc::Sender<FocusRequest>,
    ) {
        let (show, shown) = mpsc::channel(1);
        self.show = Some(show);
        self.tasks.spawn(async move {
            open(settings, endpoint, Uuid::parse_str(&host)?, shown, focus).await
        });
    }

    pub fn show(&self) {
        if let Some(show) = &self.show {
            let _ = show.try_send(());
        }
    }

    pub async fn close(&mut self) {
        self.show = None;
        // Retire only this Desktop registration. The separate Agents process keeps
        // observing its host and does not own the terminal writer's lifetime.
        self.tasks.shutdown().await;
    }
}

#[derive(Clone)]
pub struct Settings {
    pub state: PathBuf,
    #[cfg(windows)]
    pub pipe_instance: String,
    pub extension_runtime_dir: Option<PathBuf>,
    pub extension_auth_token: Option<String>,
}

impl From<PathBuf> for Settings {
    fn from(state: PathBuf) -> Self {
        Self {
            state,
            #[cfg(windows)]
            pipe_instance: "main".into(),
            extension_runtime_dir: None,
            extension_auth_token: None,
        }
    }
}

pub fn executable() -> Result<PathBuf> {
    corvid_update::layout::agent_deck_executable(&std::env::current_exe()?)
}

async fn open(
    settings: Settings,
    endpoint: ControlEndpoint,
    host: Uuid,
    shown: mpsc::Receiver<()>,
    focus: mpsc::Sender<FocusRequest>,
) -> Result<()> {
    let scope = crate::standalone::scope::shared_scope(settings.scope(&endpoint, host)?).await?;
    let register = scope.config.host_id == host;
    let config = &scope.config;
    #[cfg(windows)]
    let client = {
        let mut client = crate::standalone::lifecycle::ensure_current(
            &executable()?,
            &scope.state,
            &scope.address,
            config,
            true,
            settings.extension_runtime_dir.as_deref(),
            settings.extension_auth_token.as_deref(),
        )
        .await?
        .context("Agent Deck was not started")?;
        client.activate(register).await?;
        client
    };
    #[cfg(not(windows))]
    let client = {
        let mut client = crate::standalone::unix_lifecycle::ensure_current(
            &executable()?,
            &scope.state,
            &scope.address,
            config,
            true,
            settings.extension_runtime_dir.as_deref(),
            settings.extension_auth_token.as_deref(),
        )
        .await?
        .context("Agent Deck was not started")?;
        client.activate(register).await?;
        client
    };
    forward_focus(client, shown, focus).await
}

async fn forward_focus(
    mut client: Client,
    mut shown: mpsc::Receiver<()>,
    focus: mpsc::Sender<FocusRequest>,
) -> Result<()> {
    loop {
        let request = corvid_async::select! {
            shown = shown.recv() => {
                if shown.is_none() { return Ok(()); }
                client.open(false).await?;
                continue;
            }
            request = client.reader.next_envelope() => request?,
        };
        let Some(request) = request else {
            return Ok(());
        };
        client.session.validate_scope(&request)?;
        let id = connection::request_id(&request)?.to_string();
        match request.body {
            Some(Body::AgentDeckOpened(_)) => continue,
            Some(Body::FocusDesktopAgent(request)) => {
                let run = request.run.context("missing Agent Deck run")?;
                ensure!(
                    run.host_id == client.session.host_id,
                    "Agent Deck focus belongs to another host"
                );
                let (result, done) = oneshot::channel();
                let outcome = timeout(COMMAND_TIMEOUT, async {
                    focus
                        .send(FocusRequest {
                            run,
                            result: result.into(),
                        })
                        .await
                        .context("Desktop focus channel closed")?;
                    done.await.context("Desktop focus result unavailable")
                })
                .await;
                let body = match outcome {
                    Ok(Ok(Ok(()))) => Body::DesktopAgentFocused(DesktopAgentFocused {}),
                    Ok(Ok(Err(error))) => Body::Error(error.into_wire()),
                    _ => Body::Error(ProtocolFault::new("FocusUnavailable", "The registered Desktop could not focus this run. Check the current terminal.").into_wire()),
                };
                client.reply(id, body).await?;
            }
            _ => anyhow::bail!("unsupported Agent Deck request"),
        }
    }
}

impl Settings {
    /// Refresh already-running Windows Decks without opening stopped ones.
    #[cfg(windows)]
    pub async fn refresh_running(&self, executable: &Path) -> Result<()> {
        let mut states = vec![(self.state.clone(), Some(self.pipe_instance.clone()), None)];
        match std::fs::read_dir(self.state.join("slot-board")) {
            Ok(entries) => {
                for entry in entries.take(256) {
                    let entry = entry?;
                    if entry.file_type()?.is_dir()
                        && let Some(host) = entry
                            .file_name()
                            .to_str()
                            .and_then(|name| Uuid::parse_str(name).ok())
                    {
                        states.push((entry.path(), None, Some(host)));
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut failures = Vec::new();
        for (state, address, host) in states {
            let result = async {
                let Some(config) = Config::read_if_present(&state)? else {
                    return Ok(());
                };
                if host.is_some_and(|host| host != config.host_id) {
                    return Ok(());
                }
                let address = address.unwrap_or_else(|| config.controller_id.simple().to_string());
                crate::standalone::lifecycle::ensure_current(
                    executable,
                    &state,
                    &address,
                    &config,
                    false,
                    self.extension_runtime_dir.as_deref(),
                    self.extension_auth_token.as_deref(),
                )
                .await?;
                Ok::<_, anyhow::Error>(())
            }
            .await;
            if let Err(error) = result {
                failures.push(error.to_string());
            }
        }
        ensure!(
            failures.is_empty(),
            "Could not update running Agent Decks: {}",
            failures.join("; ")
        );
        Ok(())
    }

    #[cfg(not(windows))]
    pub async fn refresh_running(&self, executable: &Path) -> Result<()> {
        crate::standalone::unix_lifecycle::refresh_profile(
            executable,
            &self.state,
            None,
            self.extension_runtime_dir.as_deref(),
            self.extension_auth_token.as_deref(),
        )
        .await
    }

    pub fn refresh_in_background(&self) -> Result<()> {
        let settings = self.clone();
        let executable = executable()?;
        corvid_async::task::worker("corvid-agent-deck-update", move |runtime| {
            if let Err(error) = runtime.block_on(settings.refresh_running(&executable)) {
                eprintln!("{error:#}");
            }
        })?;
        Ok(())
    }

    pub fn scope(&self, endpoint: &ControlEndpoint, host: Uuid) -> Result<Scope> {
        #[cfg(windows)]
        let instance = self.pipe_instance.as_str();
        #[cfg(not(windows))]
        let instance = "main";
        Scope::prepare(&self.state, endpoint, host, instance)
    }
}
