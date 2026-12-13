use std::time::Instant;

use anyhow::{Context, Result, ensure};
use corvid_protocol::COMMAND_TIMEOUT;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{InputChunk, PasteBegin, PasteChunk, PasteEnd, ResizeViewport};
use uuid::Uuid;

use super::INPUT_CHUNK;
use super::negotiate::{check_viewport_support, wire_viewport};
use super::pump::Interactive;
use super::tty_ui::PendingResize;
use crate::attach::keys::Input;
use crate::attach::tty::Tty;

impl Interactive {
    pub(super) async fn forward(&mut self, tty: &Tty, events: Vec<Input>) -> Result<()> {
        if self.pending_resize.is_some() || self.restoring {
            return Ok(());
        }
        for event in events {
            match event {
                Input::Keys(data) => {
                    let sequence = self.next_input_sequence()?;
                    self.send(Body::InputChunk(InputChunk {
                        route_token: Some(self.route.clone()),
                        input_sequence: sequence,
                        data,
                    }))
                    .await?;
                }
                Input::Paste(bytes) => {
                    let sequence = self.next_input_sequence()?;
                    self.paste(sequence, &bytes).await?;
                }
                Input::OversizedPaste => {
                    let _ = tty.write_all(b"\x07").await;
                }
            }
        }
        Ok(())
    }

    fn next_input_sequence(&mut self) -> Result<u64> {
        self.input_sequence = self
            .input_sequence
            .checked_add(1)
            .context("input sequence exhausted")?;
        Ok(self.input_sequence)
    }

    async fn paste(&mut self, sequence: u64, bytes: &[u8]) -> Result<()> {
        let id = Uuid::new_v4().to_string();
        self.send(Body::PasteBegin(PasteBegin {
            route_token: Some(self.route.clone()),
            input_sequence: sequence,
            paste_id: id.clone(),
        }))
        .await?;
        for chunk in bytes.chunks(INPUT_CHUNK) {
            self.send(Body::PasteChunk(PasteChunk {
                paste_id: id.clone(),
                data: chunk.to_vec(),
            }))
            .await?;
        }
        self.send(Body::PasteEnd(PasteEnd { paste_id: id })).await?;
        Ok(())
    }

    pub(super) async fn resize(&mut self) -> Result<()> {
        if let Some(resize) = &self.pending_resize {
            ensure!(
                Instant::now() < resize.deadline,
                "daemon resize reply timed out"
            );
            return Ok(());
        }
        let Ok((viewport, mut cell_width_px, mut cell_height_px)) = Tty::viewport_with_cell_size()
        else {
            return Ok(());
        };
        if cell_width_px == 0 || cell_height_px == 0 {
            cell_width_px = self.fallback_cell_size.0;
            cell_height_px = self.fallback_cell_size.1;
        }
        if let Some(kg) = &mut self.kitty_graphics {
            kg.set_cell_size(cell_width_px, cell_height_px);
        }
        if viewport == self.viewport || self.keys.capturing_paste() {
            return Ok(());
        }
        check_viewport_support(self.connection.session(), viewport)?;
        self.keys.retire();
        let request_id = self
            .send(Body::ResizeViewport(ResizeViewport {
                client_id: self.route.client_id.clone(),
                connection_generation: self.route.connection_generation,
                viewport: Some(wire_viewport(viewport, cell_width_px, cell_height_px)),
            }))
            .await?;
        self.pending_resize = Some(PendingResize {
            viewport,
            request_id,
            deadline: Instant::now() + COMMAND_TIMEOUT,
        });
        Ok(())
    }
}
