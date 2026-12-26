//! Framing: u32 big-endian length, one type byte, payload.
use anyhow::{bail, Result};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const JSON: u8 = 0x01;
pub const VIDEO: u8 = 0x10;
pub const AUDIO: u8 = 0x11;
pub const INPUT: u8 = 0x20;
pub const ACK: u8 = 0x21;
pub const TERM_INPUT: u8 = 0x31;
pub const DATA: u8 = 0x40;
pub const END: u8 = 0x41;

pub const MAX_FRAME: usize = 4 << 20;
/// Before authentication nobody gets to make us allocate more than this.
pub const MAX_HELLO: usize = 4096;

pub async fn read<R: AsyncRead + Unpin>(r: &mut R, max: usize) -> Result<(u8, Vec<u8>)> {
    let len = r.read_u32().await? as usize;
    if len == 0 || len > max {
        bail!("bad frame length");
    }
    let kind = r.read_u8().await?;
    let mut b = vec![0; len - 1];
    r.read_exact(&mut b).await?;
    Ok((kind, b))
}

pub async fn write<W: AsyncWrite + Unpin>(w: &mut W, kind: u8, parts: &[&[u8]]) -> Result<()> {
    let n: usize = parts.iter().map(|p| p.len()).sum::<usize>() + 1;
    let mut buf = Vec::with_capacity(n + 4);
    buf.extend_from_slice(&(n as u32).to_be_bytes());
    buf.push(kind);
    for p in parts {
        buf.extend_from_slice(p);
    }
    w.write_all(&buf).await?;
    w.flush().await?;
    Ok(())
}

pub async fn send<W: AsyncWrite + Unpin>(w: &mut W, v: &Value) -> Result<()> {
    write(w, JSON, &[&serde_json::to_vec(v)?]).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn round_trip_and_limits() {
        let mut buf = Vec::new();
        write(&mut buf, DATA, &[b"ab", b"c"]).await.unwrap();
        assert_eq!(read(&mut buf.as_slice(), 64).await.unwrap(), (DATA, b"abc".to_vec()));
        assert!(read(&mut buf.as_slice(), 3).await.is_err(), "oversized frame must be refused");
        assert!(read(&mut [0u8, 0, 0, 0].as_slice(), 64).await.is_err());
    }
}
