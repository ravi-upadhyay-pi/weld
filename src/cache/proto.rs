use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

/// Wire value yielded by `ProtoReader::next_field`.
pub(crate) enum WireValue<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Skipped,
}

/// Zero-copy sequential protobuf wire reader.
pub(crate) struct ProtoReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> ProtoReader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    pub(crate) fn next_field(&mut self) -> Result<Option<(u32, WireValue<'a>)>> {
        let Some(tag) = self.read_varint_opt()? else {
            return Ok(None);
        };
        let field_num = tag >> 3;
        if field_num == 0 || field_num > 536_870_911 {
            bail!("invalid protobuf field number {field_num}");
        }
        let field = u32::try_from(field_num).expect("validated protobuf field number");
        let wire_type = tag & 0x07;
        let value = match wire_type {
            0 => WireValue::Varint(self.read_varint()?),
            1 => {
                self.advance(8)?;
                WireValue::Skipped
            }
            2 => {
                let len = usize::try_from(self.read_varint()?)
                    .context("protobuf field length overflow")?;
                let end = self
                    .pos
                    .checked_add(len)
                    .filter(|end| *end <= self.bytes.len())
                    .ok_or_else(|| anyhow!("truncated protobuf length-delimited field"))?;
                let slice = &self.bytes[self.pos..end];
                self.pos = end;
                WireValue::Bytes(slice)
            }
            5 => {
                self.advance(4)?;
                WireValue::Skipped
            }
            other => bail!("unsupported protobuf wire type {other}"),
        };
        Ok(Some((field, value)))
    }

    pub(crate) fn read_varint_opt(&mut self) -> Result<Option<u64>> {
        if self.pos >= self.bytes.len() {
            return Ok(None);
        }
        self.read_varint().map(Some)
    }

    fn read_varint(&mut self) -> Result<u64> {
        let mut value = 0u64;
        let mut shift = 0u32;
        loop {
            let Some(&byte) = self.bytes.get(self.pos) else {
                bail!("truncated protobuf varint");
            };
            self.pos += 1;
            if shift >= u64::BITS || (shift == 63 && byte > 1) {
                bail!("protobuf varint overflow");
            }
            value |= ((byte & 0x7f) as u64) << shift;
            if (byte & 0x80) == 0 {
                return Ok(value);
            }
            shift += 7;
        }
    }

    fn advance(&mut self, len: usize) -> Result<()> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| anyhow!("truncated protobuf fixed field"))?;
        self.pos = end;
        Ok(())
    }
}

pub(crate) fn encode_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

pub(crate) fn encode_varint_field(out: &mut Vec<u8>, field: u32, value: u64) {
    if value == 0 {
        return;
    }
    encode_varint(out, (field as u64) << 3);
    encode_varint(out, value);
}

pub(crate) fn encode_bool_field(out: &mut Vec<u8>, field: u32, value: bool) {
    if value {
        encode_varint_field(out, field, 1);
    }
}

pub(crate) fn encode_bytes_field(out: &mut Vec<u8>, field: u32, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    encode_varint(out, ((field as u64) << 3) | 2);
    encode_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

pub(crate) fn encode_string_field(out: &mut Vec<u8>, field: u32, text: &str) {
    encode_bytes_field(out, field, text.as_bytes());
}

pub(crate) fn encode_message_field(out: &mut Vec<u8>, field: u32, msg: &[u8]) {
    encode_varint(out, ((field as u64) << 3) | 2);
    encode_varint(out, msg.len() as u64);
    out.extend_from_slice(msg);
}
