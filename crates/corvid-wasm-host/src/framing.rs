//! Bounded length-prefixed JSON framing for the `corvid-wasm-host` control channel.

use anyhow::{Context, Result, ensure};
use compio::BufResult;
use compio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use corvid_wasm_abi::control::MAX_CONTROL_FRAME_BYTES;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Writes a single 4-byte big-endian length-prefixed JSON frame.
pub async fn write_json_frame<W: AsyncWrite, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> Result<()> {
    let payload = serde_json::to_vec(value).context("serializing control frame")?;
    ensure!(
        !payload.is_empty() && payload.len() <= MAX_CONTROL_FRAME_BYTES,
        "control frame size {} exceeds limit {}",
        payload.len(),
        MAX_CONTROL_FRAME_BYTES
    );
    let len_bytes = u32::try_from(payload.len())
        .context("control frame length overflow")?
        .to_be_bytes();
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len_bytes);
    frame.extend_from_slice(&payload);
    let BufResult(res, _) = writer.write_all(frame).await;
    res.context("writing control frame")?;
    writer.flush().await.context("flushing control frame")?;
    Ok(())
}

/// Reads a single 4-byte big-endian length-prefixed JSON frame.
///
/// Returns `Ok(None)` on clean EOF before the frame header begins.
pub async fn read_json_frame<R: AsyncRead, T: DeserializeOwned>(
    reader: &mut R,
) -> Result<Option<T>> {
    let mut header = [0u8; 4];
    let mut read_so_far = 0usize;
    while read_so_far < 4 {
        let BufResult(res, buf) = reader.read(vec![0u8; 4 - read_so_far]).await;
        let n = res.context("reading control frame header")?;
        if n == 0 {
            if read_so_far == 0 {
                return Ok(None);
            }
            anyhow::bail!("truncated control frame header");
        }
        header[read_so_far..read_so_far + n].copy_from_slice(&buf[..n]);
        read_so_far += n;
    }
    let len = u32::from_be_bytes(header) as usize;
    ensure!(
        len > 0 && len <= MAX_CONTROL_FRAME_BYTES,
        "invalid control frame length {len}"
    );
    let BufResult(res, payload) = reader.read_exact(vec![0u8; len]).await;
    res.context("reading control frame payload")?;
    let parsed = serde_json::from_slice(&payload).context("deserializing control frame")?;
    Ok(Some(parsed))
}
