//! `CRV1` length-prefixed framing over ordered byte streams.
//!
//! Each direction begins with `FRAME_PREAMBLE` (`CRV1`), followed by frames of
//! `u32_be length | u8 kind | payload` where `length` includes the kind byte.
//! Kind 1 (`STRUCTURED`, max `CONTROL_LIMIT` = 256 KiB) carries a Protobuf
//! `Envelope`; kind 2 (`RENDER`, max `RENDER_LIMIT` = 4 MiB, header max 16 KiB)
//! carries a `RenderHeader` plus raw ANSI bytes and is permitted only on
//! daemon-to-TUI streams; kind 3 (`END_OF_STREAM`) signals clean EOF.
//!
//! Framing errors never attempt magic-byte resynchronization: close the stream
//! and re-handshake. `Frame::Structured` retains opaque bytes so SSH/WSL relays
//! forward additive fields from newer peers without re-encoding.

#![cfg_attr(not(feature = "compio"), allow(dead_code))]

use std::io;

use prost::Message;
use thiserror::Error;

use crate::wire::{Envelope, RenderHeader};
#[cfg(feature = "compio")]
use session::COMMAND_TIMEOUT;
use session::valid_id;

/// Four-byte framing version 1 preamble required at the start of both directions.
pub const FRAME_PREAMBLE: [u8; 4] = *b"CRV1";
/// Maximum size in bytes of a kind-1 structured control frame (including kind byte).
pub const CONTROL_LIMIT: usize = 256 * 1024;
/// Maximum size in bytes of a kind-2 daemon-to-TUI render frame (including kind byte).
pub const RENDER_LIMIT: usize = 4 * 1024 * 1024;

const STRUCTURED: u8 = 1;
const RENDER: u8 = 2;
const END_OF_STREAM: u8 = 3;
const RENDER_HEADER_LIMIT: usize = 16 * 1024;

#[cfg(feature = "compio")]
pub(crate) mod compio;
mod preflight;
pub(crate) mod session;

/// Stream direction/role governing allowed frame kinds and pre-allocation bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameRole {
    StructuredOnly,
    TuiOutput,
}

impl FrameRole {
    fn limit(self) -> usize {
        match self {
            Self::StructuredOnly => CONTROL_LIMIT,
            Self::TuiOutput => RENDER_LIMIT,
        }
    }

    fn check(self, length: usize, kind: u8) -> Result<(), FrameError> {
        match kind {
            STRUCTURED if length > CONTROL_LIMIT => Err(FrameError::TooLarge),
            STRUCTURED => Ok(()),
            RENDER if self != Self::TuiOutput => Err(FrameError::WrongRole),
            RENDER if length > RENDER_LIMIT => Err(FrameError::TooLarge),
            RENDER => Ok(()),
            END_OF_STREAM if length != 1 => Err(FrameError::TooLarge),
            END_OF_STREAM => Ok(()),
            _ => Err(FrameError::UnknownKind(kind)),
        }
    }
}

/// Errors produced by `CRV1` framing, preflight bounds, or underlying stream I/O.
#[derive(Debug, Error)]
pub enum FrameError {
    #[error("unsupported framing preamble")]
    ProtocolMismatch,
    #[error("zero frame length")]
    EmptyFrame,
    #[error("frame exceeds the size limit")]
    TooLarge,
    #[error("frame ended before its declared length")]
    Truncated,
    #[error("frame assembly timed out")]
    Timeout,
    #[error("unknown frame kind {0}")]
    UnknownKind(u8),
    #[error("frame kind forbidden for this stream")]
    WrongRole,
    #[error("invalid render header")]
    RenderHeader,
    #[error("malformed Protobuf field")]
    MalformedField,
    #[error("Protobuf nesting limit exceeded")]
    NestingLimit,
    #[error("Protobuf collection limit exceeded")]
    CollectionLimit,
    #[error("malformed Protobuf")]
    Protobuf(#[from] prost::DecodeError),
    #[error("stream I/O error")]
    Io(#[from] io::Error),
}

/// Decoded `CRV1` frame keeping structured Protobuf bytes opaque for relay pass-through.
#[derive(Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Frame {
    /// Opaque bytes so a relay can retain fields from newer compatible peers.
    Structured(Vec<u8>),
    Render(RenderFrame),
}

#[derive(Debug, PartialEq)]
pub struct RenderFrame {
    pub header: RenderHeader,
    pub ansi: Vec<u8>,
}

pub fn decode_envelope(payload: &[u8]) -> Result<Envelope, FrameError> {
    if payload.len() >= CONTROL_LIMIT {
        return Err(FrameError::TooLarge);
    }

    preflight::envelope(payload)?;
    Ok(Envelope::decode(payload)?)
}

fn frame_body_length(role: FrameRole, bytes: [u8; 4]) -> Result<usize, FrameError> {
    let length = u32::from_be_bytes(bytes) as usize;
    if length == 0 {
        return Err(FrameError::EmptyFrame);
    }
    if length > role.limit() {
        return Err(FrameError::TooLarge);
    }
    Ok(length)
}

fn render_header_length(bytes: [u8; 4], data_len: usize) -> Result<usize, FrameError> {
    let length = u32::from_be_bytes(bytes) as usize;
    if length == 0 || length > RENDER_HEADER_LIMIT || length > data_len {
        return Err(FrameError::RenderHeader);
    }
    Ok(length)
}

fn decode_render_header(bytes: &[u8], ansi_len: usize) -> Result<RenderHeader, FrameError> {
    preflight::render_header(bytes)?;
    let header = RenderHeader::decode(bytes)?;
    check_render_header(&header, ansi_len)?;
    Ok(header)
}

fn as_envelope(frame: Option<Frame>) -> Result<Option<Envelope>, FrameError> {
    match frame {
        Some(Frame::Structured(payload)) => decode_envelope(&payload).map(Some),
        Some(Frame::Render(_)) => Err(FrameError::WrongRole),
        None => Ok(None),
    }
}

const _: () = assert!(
    crate::TERMINAL_IMAGE_MAX_PLACEMENTS
        + crate::dnd::MAX_DND_MIMES
        + crate::TERMINAL_RENDER_MAX_WRAPPED_ROWS
        <= preflight::MAX_REPEATED_FIELDS
);

fn valid_wrapped_rows(rows: &[u32], row_limit: Option<u32>) -> bool {
    if rows.len() > crate::TERMINAL_RENDER_MAX_WRAPPED_ROWS {
        return false;
    }
    let mut previous: Option<u32> = None;
    for &row in rows {
        if row > u32::from(u16::MAX)
            || row_limit.is_some_and(|limit| row >= limit)
            || previous.is_some_and(|prev| row <= prev)
        {
            return false;
        }
        previous = Some(row);
    }
    true
}

fn check_render_header(header: &RenderHeader, ansi_len: usize) -> Result<(), FrameError> {
    let preview_rows = header
        .preview
        .as_ref()
        .and_then(|preview| preview.viewport.as_ref())
        .map(|viewport| viewport.rows);
    if header.ansi_bytes as usize != ansi_len
        || !valid_id(&header.host_id)
        || !valid_id(&header.server_epoch)
        || !valid_id(&header.client_id)
        || header.render_generation == 0
        || header.frame_id == 0
        || header
            .base_frame_id
            .is_some_and(|base| base == 0 || base >= header.frame_id)
        || header.preview.as_ref().is_some_and(|preview| {
            header.base_frame_id.is_some()
                || !valid_id(&preview.pane_id)
                || preview.viewport.is_none()
        })
        || header.dnd_accept_mimes.len() > crate::dnd::MAX_DND_MIMES
        || header
            .dnd_accept_mimes
            .iter()
            .any(|mime| !crate::dnd::valid_dnd_mime(mime))
        || header.image_placements.len() > crate::TERMINAL_IMAGE_MAX_PLACEMENTS
        || !valid_wrapped_rows(&header.wrapped_rows, preview_rows)
    {
        return Err(FrameError::RenderHeader);
    }
    Ok(())
}

fn frame_length(payload: usize, overhead: usize) -> Result<usize, FrameError> {
    payload.checked_add(overhead).ok_or(FrameError::TooLarge)
}

fn frame_prefix(role: FrameRole, length: usize, kind: u8) -> Result<[u8; 5], FrameError> {
    role.check(length, kind)?;
    let length = u32::try_from(length).map_err(|_| FrameError::TooLarge)?;
    let mut prefix = [kind; 5];
    prefix[..4].copy_from_slice(&length.to_be_bytes());
    Ok(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_render_header_rejects_excess_image_placements() {
        let mut header = RenderHeader {
            host_id: "h".into(),
            server_epoch: "e".into(),
            client_id: "c".into(),
            render_generation: 1,
            frame_id: 1,
            ansi_bytes: 0,
            image_placements: vec![Default::default(); crate::TERMINAL_IMAGE_MAX_PLACEMENTS + 1],
            ..Default::default()
        };
        assert!(matches!(
            check_render_header(&header, 0),
            Err(FrameError::RenderHeader)
        ));
        header.image_placements.pop();
        assert!(check_render_header(&header, 0).is_ok());
    }

    #[test]
    fn check_render_header_validates_wrapped_rows() {
        let base_header = || RenderHeader {
            host_id: "h".into(),
            server_epoch: "e".into(),
            client_id: "c".into(),
            render_generation: 1,
            frame_id: 1,
            ansi_bytes: 0,
            ..Default::default()
        };

        let mut valid = base_header();
        valid.wrapped_rows = vec![0, 2, 5];
        assert!(check_render_header(&valid, 0).is_ok());

        for bad in [
            vec![1, 1],
            vec![2, 1],
            vec![u32::from(u16::MAX) + 1],
            (0..=crate::TERMINAL_RENDER_MAX_WRAPPED_ROWS as u32).collect(),
        ] {
            let mut header = base_header();
            header.wrapped_rows = bad;
            assert!(matches!(
                check_render_header(&header, 0),
                Err(FrameError::RenderHeader)
            ));
        }

        let mut preview = base_header();
        preview.preview = Some(crate::wire::PanePreviewFrame {
            pane_id: "pane".into(),
            viewport: Some(crate::wire::Viewport {
                rows: 4,
                cols: 10,
                cell_width_px: None,
                cell_height_px: None,
            }),
        });
        preview.wrapped_rows = vec![0, 3];
        assert!(check_render_header(&preview, 0).is_ok());
        preview.wrapped_rows = vec![4];
        assert!(matches!(
            check_render_header(&preview, 0),
            Err(FrameError::RenderHeader)
        ));
    }
}
