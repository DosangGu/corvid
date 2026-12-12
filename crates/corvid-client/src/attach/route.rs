use std::fmt::Write as _;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use compio::time::timeout;
use corvid_protocol::COMMAND_TIMEOUT;
use corvid_protocol::controller::PAIRING_SECONDS;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    InputChunk, PairingCode, PasteBegin, PasteChunk, PasteEnd, RedrawView, ResizeViewport,
};
use uuid::Uuid;

use super::INPUT_CHUNK;
use super::negotiate::{check_viewport_support, wire_viewport};
use super::pump::Interactive;
use super::tty_ui::{PairingDisplay, PendingResize};
use crate::attach::keys::Input;
use crate::attach::tty::Tty;

impl Interactive {
    pub(super) async fn forward(&mut self, tty: &Tty, events: Vec<Input>) -> Result<()> {
        if self.pending_resize.is_some() || self.pairing.is_some() || self.restoring {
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

    pub(super) async fn show_pairing(&mut self, tty: &Tty, code: PairingCode) -> Result<()> {
        ensure!(
            (1..=PAIRING_SECONDS).contains(&code.expires_in_seconds),
            "invalid pairing expiry"
        );
        let code_id = Uuid::parse_str(&code.code)?;
        ensure!(!code_id.is_nil(), "invalid pairing code");
        self.keys.retire();
        self.pairing = Some(PairingDisplay {
            code: code_id,
            deadline: Instant::now() + Duration::from_secs(u64::from(code.expires_in_seconds)),
        });
        self.paint_pairing(tty).await
    }

    pub(super) async fn paint_pairing(&self, tty: &Tty) -> Result<()> {
        let pairing = self
            .pairing
            .as_ref()
            .context("pairing display is unavailable")?;
        let cols = usize::from(self.viewport.cols.get());
        let rows = usize::from(self.viewport.rows.get());
        let code = pairing.code.to_string();
        let text = if cols * rows >= code.len() {
            format!("{code}\nController pairing code\nEnter or Esc to return")
        } else {
            "Resize to show pairing code".to_owned()
        };
        let mut output = String::from("\x1b[?6l\x1b[r\x1b[0m\x1b[?25l\x1b[2J");
        for (index, line) in text
            .lines()
            .flat_map(|line| line.as_bytes().chunks(cols))
            .take(rows)
            .enumerate()
        {
            write!(
                output,
                "\x1b[{};1H{}",
                index + 1,
                std::str::from_utf8(line)?
            )?;
        }
        timeout(COMMAND_TIMEOUT, tty.write_all(output.as_bytes())).await??;
        Ok(())
    }

    pub(super) async fn dismiss_pairing(&mut self, tty: &Tty) -> Result<()> {
        self.pairing = None;
        self.restoring = true;
        self.keys.retire();
        tty.discard_input()?;
        let request_id = self
            .send(Body::RedrawView(RedrawView {
                view_revision: Some(self.route.view_revision),
            }))
            .await?;
        self.pending_redraw_id = Some(request_id);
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
