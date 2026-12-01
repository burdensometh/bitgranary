use crate::{Error, Result};
use std::fs::File;
use std::io::{Read, Write};
use std::ops::RangeInclusive;
use std::path::Path;

/// Original encoding: text dictionaries are stored in first-appearance order.
pub(crate) const VERSION: u16 = 1;
/// Segment encoding whose text dictionaries are stored in ascending UTF-8 byte
/// order. Only segment payloads may use this frame version.
pub(crate) const SORTED_VERSION: u16 = 2;
pub(crate) const MAX_FILE_BYTES: usize = 128 * 1024 * 1024;
pub(crate) const MAX_PAYLOAD_BYTES: usize = MAX_FILE_BYTES - 14;
pub(crate) const MAX_TEXT_BYTES: usize = 16 * 1024;

#[derive(Default)]
pub(crate) struct Encoder {
    bytes: Vec<u8>,
}

impl Encoder {
    pub fn u8(&mut self, value: u8) {
        self.bytes.push(value);
    }

    pub fn u16(&mut self, value: u16) {
        self.bytes.extend(value.to_le_bytes());
    }

    pub fn u32(&mut self, value: u32) {
        self.bytes.extend(value.to_le_bytes());
    }

    pub fn i32(&mut self, value: i32) {
        self.bytes.extend(value.to_le_bytes());
    }

    pub fn u64(&mut self, value: u64) {
        self.bytes.extend(value.to_le_bytes());
    }

    pub fn count(&mut self, value: usize) -> Result<()> {
        self.u32(
            u32::try_from(value).map_err(|_| Error::invalid("payload count exceeds v1 bounds"))?,
        );
        Ok(())
    }

    pub fn text(&mut self, value: &str) -> Result<()> {
        if value.len() > MAX_TEXT_BYTES {
            return Err(Error::invalid("text exceeds v1 length limit"));
        }
        self.count(value.len())?;
        self.bytes.extend(value.as_bytes());
        Ok(())
    }

    pub fn extend(&mut self, bytes: &[u8]) {
        self.bytes.extend(bytes);
    }

    pub fn bytes(self) -> Vec<u8> {
        self.bytes
    }
}

pub(crate) struct Decoder<'a> {
    rest: &'a [u8],
    label: &'static str,
}

impl<'a> Decoder<'a> {
    pub fn new(bytes: &'a [u8], label: &'static str) -> Self {
        Self { rest: bytes, label }
    }

    pub fn remaining(&self) -> usize {
        self.rest.len()
    }

    pub fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let (next, rest) = self
            .rest
            .split_at_checked(len)
            .ok_or_else(|| self.error("truncated field"))?;
        self.rest = rest;
        Ok(next)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into().expect("fixed slice length"))
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    pub fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_le_bytes(self.array()?))
    }

    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    pub fn count(&mut self, maximum: usize, width: usize) -> Result<usize> {
        let count = self.u32()? as usize;
        if count > maximum
            || count
                .checked_mul(width)
                .is_none_or(|len| len > self.remaining())
        {
            return Err(self.error("count exceeds payload bounds"));
        }
        Ok(count)
    }

    pub fn text(&mut self) -> Result<&'a str> {
        let length = self.count(MAX_TEXT_BYTES, 1)?;
        std::str::from_utf8(self.take(length)?).map_err(|_| self.error("invalid UTF-8 text"))
    }

    pub fn finish(self) -> Result<()> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(self.error("trailing bytes"))
        }
    }

    pub fn error(&self, message: &str) -> Error {
        Error::corrupt(format!("{}: {message}", self.label))
    }
}

// CRC-32/ISO-HDLC is an integrity check for accidental damage in local artifacts.
fn crc32(bytes: &[u8]) -> u32 {
    const fn table() -> [u32; 256] {
        let mut lookup = [0; 256];
        let mut byte = 0;
        while byte < 256 {
            let mut code = byte as u32;
            let mut bit = 0;
            while bit < 8 {
                code = (code >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(code & 1));
                bit += 1;
            }
            lookup[byte] = code;
            byte += 1;
        }
        lookup
    }
    const TABLE: [u32; 256] = table();
    let mut code = u32::MAX;
    for byte in bytes {
        code = (code >> 8) ^ TABLE[(code as u8 ^ byte) as usize];
    }
    !code
}

pub(crate) fn frame(magic: [u8; 4], payload: Encoder) -> Result<Vec<u8>> {
    frame_version(VERSION, magic, payload)
}

pub(crate) fn frame_version(version: u16, magic: [u8; 4], payload: Encoder) -> Result<Vec<u8>> {
    let payload = payload.bytes();
    if payload.len() > MAX_PAYLOAD_BYTES {
        return Err(Error::invalid("payload exceeds v1 file limit"));
    }
    let mut record = Encoder::default();
    record.extend(&magic);
    record.u16(version);
    record.count(payload.len())?;
    record.u32(crc32(&payload));
    record.extend(&payload);
    Ok(record.bytes())
}

pub(crate) fn unframe<'a>(
    bytes: &'a [u8],
    magic: [u8; 4],
    label: &'static str,
) -> Result<Decoder<'a>> {
    unframe_version(bytes, magic, label, VERSION..=VERSION).map(|(_, input)| input)
}

/// Unframes a record whose version must lie in `versions`, returning the stored
/// version alongside the payload decoder.
pub(crate) fn unframe_version<'a>(
    bytes: &'a [u8],
    magic: [u8; 4],
    label: &'static str,
    versions: RangeInclusive<u16>,
) -> Result<(u16, Decoder<'a>)> {
    let mut record = Decoder::new(bytes, label);
    if record.array::<4>()? != magic {
        return Err(record.error("wrong signature"));
    }
    let version = record.u16()?;
    if !versions.contains(&version) {
        return Err(Error::Unsupported(format!("{label} version {version}")));
    }
    let length = record.count(MAX_PAYLOAD_BYTES, 1)?;
    let expected_crc = record.u32()?;
    let payload = record.take(length)?;
    record.finish()?;
    if crc32(payload) != expected_crc {
        return Err(Error::corrupt(format!(
            "{label}: payload checksum mismatch"
        )));
    }
    Ok((version, Decoder::new(payload, label)))
}

pub(crate) fn read(path: &Path) -> Result<Vec<u8>> {
    let file = File::open(path)?;
    let length = file.metadata()?.len();
    if length > MAX_FILE_BYTES as u64 {
        return Err(Error::corrupt(format!(
            "{} exceeds v1 file limit",
            path.display()
        )));
    }
    let mut bytes = Vec::with_capacity(length as usize);
    file.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() != length as usize {
        return Err(Error::corrupt(format!(
            "{} changed during read",
            path.display()
        )));
    }
    Ok(bytes)
}

pub(crate) fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = File::options().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

pub(crate) fn sync_directory(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}
