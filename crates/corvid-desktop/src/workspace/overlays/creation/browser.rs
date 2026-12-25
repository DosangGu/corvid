use anyhow::{Result, ensure};
use corvid_client::InteractiveConnection;
use corvid_protocol::ProtocolFault;

use super::*;
use crate::terminal::session::prepare_destination;

type Query = (u64, BrowseDirectories, bool);
type Updates = mpsc::UnboundedSender<Update>;
type Channels = (
    watch::Sender<Query>,
    mpsc::UnboundedReceiver<Update>,
    mpsc::UnboundedReceiver<Prompt>,
);

pub(super) enum Update {
    Status(String),
    Ready(Prepared),
    SetupFailed(String),
    Listed(u64, Result<DirectoryListing>),
}

impl Draft {
    pub(super) fn update(&mut self, update: Update) -> bool {
        if self.creating.is_some() {
            return false;
        }
        match update {
            Update::Status(status) => self.status = Some(status),
            Update::SetupFailed(error) => {
                self.connecting = false;
                self.status = Some(error);
            }
            Update::Ready(prepared) => {
                let supports_directory = prepared.supports_directory;
                self.field = if supports_directory {
                    Field::Folder
                } else {
                    Field::Name
                };
                self.prepared = Some(prepared);
                self.connecting = false;
                self.status = None;
                if supports_directory {
                    self.browse_folder("~".into(), None);
                }
            }
            Update::Listed(revision, result) if self.revision == revision => {
                let Some(kind) = self.pending.take() else {
                    return false;
                };
                match result {
                    Ok(listing) => {
                        self.status = None;
                        return self.apply_listing(kind, listing);
                    }
                    Err(error) => {
                        self.status = Some(crate::error_format::format_desktop_error(&error));
                        self.pending_tab_complete = false;
                        if matches!(kind, FolderQuery::Complete) {
                            self.listing = None;
                            self.choice = None;
                            self.selection_explicit = false;
                        }
                    }
                }
            }
            Update::Listed(..) => {}
        }
        false
    }

    fn apply_listing(&mut self, kind: FolderQuery, listing: DirectoryListing) -> bool {
        match kind {
            FolderQuery::Validate => {
                self.folder.set(listing.directory);
                self.propose_name(listing.folder_name);
                return true;
            }
            FolderQuery::Browse { reselect } => {
                let sep = paths::host_separator(Some(&listing), &self.folder.value);
                self.folder
                    .set(paths::with_trailing_separator(&listing.directory, sep));
                self.propose_name(listing.folder_name.clone());
                self.full_cache = (!listing.truncated).then(|| listing.clone());
                let selected = reselect
                    .and_then(|path| listing.entries.iter().position(|entry| entry.path == path));
                self.choice = selected;
                self.selection_explicit = selected.is_some();
                self.reveal_folder = true;
                self.listing = Some(listing);
            }
            FolderQuery::Complete => {
                let filter = paths::split_dir_and_filter(&self.folder.value).1.to_owned();
                if filter.is_empty() {
                    self.full_cache = (!listing.truncated).then(|| listing.clone());
                    self.propose_name(listing.folder_name.clone());
                    self.choice = None;
                    self.selection_explicit = false;
                } else {
                    self.choice = (!listing.entries.is_empty()).then_some(0);
                    self.selection_explicit = false;
                }
                self.reveal_folder = true;
                self.listing = Some(listing);
                if std::mem::take(&mut self.pending_tab_complete) {
                    self.complete_with_tab();
                }
            }
        }
        false
    }
}

pub(in crate::workspace) fn start(
    destination: Destination,
    known: Option<ControlEndpoint>,
    host: Option<String>,
    store: corvid_client::view_state::ViewStore,
) -> Result<Channels> {
    let (queries, mut pending) = watch::channel((0, BrowseDirectories::default(), false));
    let (updates, receive) = mpsc::unbounded_channel();
    let (prompts, prompt_receiver) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("corvid-folder-browser".into())
        .spawn(move || {
            let runtime = match compio::runtime::Runtime::new() {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = updates.send(Update::SetupFailed(
                        crate::error_format::sanitize_desktop_message(&error.to_string()),
                    ));
                    return;
                }
            };
            let host = host.or_else(|| {
                store
                    .for_target(&destination.saved_target())
                    .map(|saved| saved.host_id.to_string())
            });
            runtime.block_on(async {
                let status = |status: &str| {
                    let _ = updates.send(Update::Status(status.into()));
                };
                let prompts = Prompts(prompts);
                let setup = async {
                    match known {
                        Some(endpoint) => {
                            let link = endpoint.interactive(Vec::new()).await?;
                            Ok((endpoint, link))
                        }
                        None => {
                            prepare_destination(
                                &destination,
                                Vec::new(),
                                true,
                                host.as_deref(),
                                &prompts,
                                status,
                            )
                            .await
                        }
                    }
                };
                let result = corvid_async::select! {
                    _ = updates.closed() => return,
                    result = setup => result,
                };
                match result {
                    Ok((endpoint, link))
                        if host
                            .as_deref()
                            .is_none_or(|host| host == link.session().host_id) =>
                    {
                        let host = link.session().host_id.clone();
                        let ready = Prepared {
                            endpoint: endpoint.clone(),
                            host: host.clone(),
                            epoch: link.session().server_epoch.clone(),
                            supports_directory: true,
                        };
                        if updates.send(Update::Ready(ready)).is_ok() {
                            browse(endpoint, host, link, &mut pending, &updates).await;
                        }
                    }
                    Ok(_) => {
                        let _ = updates.send(Update::SetupFailed(
                            "The connection points to a different Corvid host.".into(),
                        ));
                    }
                    Err(error) => {
                        let detail = crate::error_format::format_desktop_error(&error);
                        let _ = updates.send(Update::SetupFailed(detail));
                    }
                }
            });
        })?;
    Ok((queries, receive, prompt_receiver))
}

async fn browse(
    endpoint: ControlEndpoint,
    host: String,
    mut link: InteractiveConnection,
    pending: &mut watch::Receiver<Query>,
    updates: &Updates,
) {
    while pending.changed().await.is_ok() {
        let (mut revision, mut query, mut immediate) = pending.borrow_and_update().clone();
        if !immediate {
            // Coalesce rapid typing bursts while letting explicit navigation flush immediately.
            let deadline = corvid_async::time::sleep(Duration::from_millis(60));
            corvid_async::pin!(deadline);
            loop {
                corvid_async::select! {
                    _ = updates.closed() => return,
                    _ = &mut deadline => break,
                    changed = pending.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        (revision, query, immediate) = pending.borrow_and_update().clone();
                        if immediate {
                            break;
                        }
                    }
                }
            }
        }
        let result = corvid_async::select! {
            _ = updates.closed() => return,
            result = list(&endpoint, &host, &mut link, query) => result,
        };
        if updates.send(Update::Listed(revision, result)).is_err() {
            break;
        }
    }
}

async fn list(
    endpoint: &ControlEndpoint,
    host: &str,
    link: &mut InteractiveConnection,
    query: BrowseDirectories,
) -> Result<DirectoryListing> {
    match link.browse_directories(query.clone()).await {
        Err(error) if error.downcast_ref::<ProtocolFault>().is_none() => {
            let next = endpoint.interactive(Vec::new()).await?;
            ensure!(
                next.session().host_id == host,
                "The connection points to a different Corvid host."
            );
            *link = next;
            link.browse_directories(query).await
        }
        result => result,
    }
}
