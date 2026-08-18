//! Tiny zero-copy binary reader/writer for hot-path messages.

use crate::{ProtocolError, Result};
use bytes::{Buf, BufMut, Bytes, BytesMut};

pub struct Reader<'a>(pub &'a [u8]);

impl<'a> Reader<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Self(b)
    }
    pub fn remaining(&self) -> usize {
        self.0.len()
    }
    fn need(&self, n: usize) -> Result<()> {
        if self.0.len() < n {
            Err(ProtocolError::Short)
        } else {
            Ok(())
        }
    }
    pub fn u8(&mut self) -> Result<u8> {
        self.need(1)?;
        Ok(self.0.get_u8())
    }
    pub fn i8(&mut self) -> Result<i8> {
        self.need(1)?;
        Ok(self.0.get_i8())
    }
    pub fn u16(&mut self) -> Result<u16> {
        self.need(2)?;
        Ok(self.0.get_u16_le())
    }
    pub fn i16(&mut self) -> Result<i16> {
        self.need(2)?;
        Ok(self.0.get_i16_le())
    }
    pub fn u32(&mut self) -> Result<u32> {
        self.need(4)?;
        Ok(self.0.get_u32_le())
    }
    pub fn i32(&mut self) -> Result<i32> {
        self.need(4)?;
        Ok(self.0.get_i32_le())
    }
    pub fn u64(&mut self) -> Result<u64> {
        self.need(8)?;
        Ok(self.0.get_u64_le())
    }
    pub fn f32(&mut self) -> Result<f32> {
        self.need(4)?;
        Ok(self.0.get_f32_le())
    }
    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        self.need(n)?;
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    pub fn rest(&mut self) -> &'a [u8] {
        let r = self.0;
        self.0 = &[];
        r
    }
    /// Length-prefixed (u16) byte string.
    pub fn lp16(&mut self) -> Result<&'a [u8]> {
        let n = self.u16()? as usize;
        self.bytes(n)
    }
    pub fn str16(&mut self) -> Result<&'a str> {
        std::str::from_utf8(self.lp16()?).map_err(|_| ProtocolError::Invalid("utf8"))
    }
}

pub struct Writer(pub BytesMut);

impl Default for Writer {
    fn default() -> Self {
        Self::new()
    }
}

impl Writer {
    pub fn new() -> Self {
        Self(BytesMut::with_capacity(64))
    }
    pub fn with_capacity(n: usize) -> Self {
        Self(BytesMut::with_capacity(n))
    }
    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.0.put_u8(v);
        self
    }
    pub fn i8(&mut self, v: i8) -> &mut Self {
        self.0.put_i8(v);
        self
    }
    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.0.put_u16_le(v);
        self
    }
    pub fn i16(&mut self, v: i16) -> &mut Self {
        self.0.put_i16_le(v);
        self
    }
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.0.put_u32_le(v);
        self
    }
    pub fn i32(&mut self, v: i32) -> &mut Self {
        self.0.put_i32_le(v);
        self
    }
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.0.put_u64_le(v);
        self
    }
    pub fn f32(&mut self, v: f32) -> &mut Self {
        self.0.put_f32_le(v);
        self
    }
    pub fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.0.put_slice(b);
        self
    }
    pub fn lp16(&mut self, b: &[u8]) -> &mut Self {
        debug_assert!(b.len() <= u16::MAX as usize);
        self.0.put_u16_le(b.len() as u16);
        self.0.put_slice(b);
        self
    }
    pub fn str16(&mut self, s: &str) -> &mut Self {
        self.lp16(s.as_bytes())
    }
    pub fn finish(self) -> Bytes {
        self.0.freeze()
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
