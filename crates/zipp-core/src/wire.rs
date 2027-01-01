//! Framing and a small binary codec.
//!
//! A frame is `type: u8`, `length: u32 LE`, then `length` payload bytes. The reader checks the
//! length against a per-type limit *before* allocating, so a peer can't make us reserve memory
//! by announcing a huge frame. Payload fields are little-endian; strings and byte runs carry a
//! u32 length. Decoding fails on truncation and on leftover bytes.

use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const HEADER_LEN: usize = 5;

#[derive(Debug)]
pub enum WireError {
    Truncated,
    TrailingBytes,
    TooLong { kind: u8, len: u32, max: u32 },
    BadUtf8,
    BadValue(&'static str),
    UnknownType(u8),
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WireError::Truncated => f.write_str("message ended early"),
            WireError::TrailingBytes => f.write_str("message has extra bytes"),
            // Not how long: the other side picks that, and could pick digits that pass for a code.
            WireError::TooLong { kind, max, .. } => write!(f, "message type {kind} is over the {max} byte limit"),
            WireError::BadUtf8 => f.write_str("text is not UTF-8"),
            WireError::BadValue(what) => write!(f, "invalid {what}"),
            WireError::UnknownType(t) => write!(f, "unknown message type {t}"),
        }
    }
}

impl std::error::Error for WireError {}

impl From<WireError> for io::Error {
    fn from(e: WireError) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, e)
    }
}

/// Appends fields to a buffer.
pub struct Enc<'a>(pub &'a mut Vec<u8>);

impl Enc<'_> {
    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn i64(&mut self, v: i64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn raw(&mut self, v: &[u8]) -> &mut Self {
        self.0.extend_from_slice(v);
        self
    }
    pub fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.u32(v.len() as u32);
        self.raw(v)
    }
    pub fn str(&mut self, v: &str) -> &mut Self {
        self.bytes(v.as_bytes())
    }
}

/// Reads fields from a payload, failing on truncation.
pub struct Dec<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Dec<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Dec { buf, pos: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], WireError> {
        let end = self.pos.checked_add(n).ok_or(WireError::Truncated)?;
        let s = self.buf.get(self.pos..end).ok_or(WireError::Truncated)?;
        self.pos = end;
        Ok(s)
    }
    pub fn u8(&mut self) -> Result<u8, WireError> {
        Ok(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> Result<u16, WireError> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub fn u32(&mut self) -> Result<u32, WireError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn u64(&mut self) -> Result<u64, WireError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn i64(&mut self) -> Result<i64, WireError> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn array<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        Ok(self.take(N)?.try_into().unwrap())
    }
    pub fn bytes(&mut self, max: usize) -> Result<&'a [u8], WireError> {
        let n = self.u32()? as usize;
        if n > max {
            return Err(WireError::BadValue("length"));
        }
        self.take(n)
    }
    pub fn str(&mut self, max: usize) -> Result<&'a str, WireError> {
        std::str::from_utf8(self.bytes(max)?).map_err(|_| WireError::BadUtf8)
    }
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }
    pub fn finish(&self) -> Result<(), WireError> {
        if self.pos == self.buf.len() { Ok(()) } else { Err(WireError::TrailingBytes) }
    }
}

pub fn header(kind: u8, len: usize) -> [u8; HEADER_LEN] {
    let mut h = [0u8; HEADER_LEN];
    h[0] = kind;
    h[1..].copy_from_slice(&(len as u32).to_le_bytes());
    h
}

pub async fn read_header<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<(u8, u32)> {
    let mut h = [0u8; HEADER_LEN];
    r.read_exact(&mut h).await?;
    Ok((h[0], u32::from_le_bytes(h[1..].try_into().unwrap())))
}

/// Reads a payload of `len` bytes into `buf`, over what was in it (reusing its capacity).
pub async fn read_payload<R: AsyncRead + Unpin>(r: &mut R, len: u32, buf: &mut Vec<u8>) -> io::Result<()> {
    buf.resize(len as usize, 0);
    r.read_exact(buf).await?;
    Ok(())
}

pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, kind: u8, payload: &[u8]) -> io::Result<()> {
    w.write_all(&header(kind, payload.len())).await?;
    w.write_all(payload).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_round_trip_and_truncation() {
        let mut v = Vec::new();
        Enc(&mut v).u8(7).u16(513).u32(70000).u64(1 << 40).i64(-5).str("héllo").bytes(&[1, 2, 3]);
        let mut d = Dec::new(&v);
        assert_eq!(d.u8().unwrap(), 7);
        assert_eq!(d.u16().unwrap(), 513);
        assert_eq!(d.u32().unwrap(), 70000);
        assert_eq!(d.u64().unwrap(), 1 << 40);
        assert_eq!(d.i64().unwrap(), -5);
        assert_eq!(d.str(64).unwrap(), "héllo");
        assert_eq!(d.bytes(64).unwrap(), &[1, 2, 3]);
        d.finish().unwrap();

        for cut in 0..v.len() {
            let mut d = Dec::new(&v[..cut]);
            let r = (|| -> Result<(), WireError> {
                d.u8()?;
                d.u16()?;
                d.u32()?;
                d.u64()?;
                d.i64()?;
                d.str(64)?;
                d.bytes(64)?;
                Ok(())
            })();
            assert!(r.is_err(), "cut at {cut} should fail");
        }
    }

    #[test]
    fn huge_length_fields_are_refused() {
        let mut v = Vec::new();
        Enc(&mut v).u32(u32::MAX).raw(b"abc");
        assert!(Dec::new(&v).bytes(usize::MAX).is_err());
        assert!(Dec::new(&v).bytes(16).is_err());
        let mut bad = Vec::new();
        Enc(&mut bad).bytes(&[0xff, 0xfe]);
        assert!(matches!(Dec::new(&bad).str(16), Err(WireError::BadUtf8)));
    }
}
