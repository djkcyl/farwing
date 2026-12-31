//! Minimal, strict JSON encoder/decoder for `Manifest`, `ReleaseEnvelope`, and `origin.json`.
//! Keeps the launcher executable free of `serde`/`serde_json` while producing and accepting
//! byte-for-byte identical JSON with strict unknown-field and duplicate-field rejection.
use crate::{Manifest, release::ReleaseEnvelope};
use anyhow::{Result, bail, ensure};

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn expect(&mut self, expected: u8) -> Result<()> {
        self.skip_ws();
        ensure!(
            self.bytes.get(self.pos) == Some(&expected),
            "JSON 格式无效"
        );
        self.pos += 1;
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.skip_ws();
        ensure!(self.pos == self.bytes.len(), "JSON 包含多余尾部内容");
        Ok(())
    }

    fn parse_u64(&mut self) -> Result<u64> {
        self.skip_ws();
        let start = self.pos;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
        ensure!(self.pos > start, "JSON 整数缺失");
        let slice = &self.bytes[start..self.pos];
        ensure!(slice.len() == 1 || slice[0] != b'0', "JSON 整数格式无效");
        std::str::from_utf8(slice)?
            .parse::<u64>()
            .map_err(|_| anyhow::anyhow!("JSON 整数超出范围"))
    }

    fn parse_string(&mut self) -> Result<String> {
        self.expect(b'"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    ensure!(self.pos < self.bytes.len(), "JSON 转义不完整");
                    let esc = self.bytes[self.pos];
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\x08'),
                        b'f' => out.push('\x0c'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            let ch = char::from_u32(u32::from(code))
                                .ok_or_else(|| anyhow::anyhow!("JSON Unicode 转义无效"))?;
                            out.push(ch);
                        }
                        _ => bail!("JSON 转义字符不受支持"),
                    }
                }
                0x00..=0x1F => bail!("JSON 字符串包含未转义控制字符"),
                _ => {
                    let start = self.pos - 1;
                    while self.pos < self.bytes.len()
                        && !matches!(self.bytes[self.pos], b'"' | b'\\' | 0x00..=0x1F)
                    {
                        self.pos += 1;
                    }
                    let text = std::str::from_utf8(&self.bytes[start..self.pos])
                        .map_err(|_| anyhow::anyhow!("JSON 字符串不是有效 UTF-8"))?;
                    out.push_str(text);
                }
            }
        }
        bail!("JSON 字符串未闭合")
    }

    fn parse_hex4(&mut self) -> Result<u16> {
        ensure!(self.pos + 4 <= self.bytes.len(), "JSON Unicode 转义截断");
        let s = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])?;
        self.pos += 4;
        u16::from_str_radix(s, 16).map_err(|_| anyhow::anyhow!("JSON 十六进制转义无效"))
    }

    fn parse_object(&mut self, mut on_field: impl FnMut(&str, &mut Self) -> Result<()>) -> Result<()> {
        self.expect(b'{')?;
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            let key = self.parse_string()?;
            self.expect(b':')?;
            on_field(&key, self)?;
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => bail!("JSON 对象语法错误"),
            }
        }
    }
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn set_once<T>(slot: &mut Option<T>, value: T) -> Result<()> {
    ensure!(slot.is_none(), "JSON 字段重复");
    *slot = Some(value);
    Ok(())
}

impl Manifest {
    pub fn from_json_slice(bytes: &[u8]) -> Result<Self> {
        let mut cursor = Cursor::new(bytes);
        let mut schema = None;
        let mut version = None;
        let mut architecture = None;
        let mut size = None;
        let mut sha256 = None;
        cursor.parse_object(|key, c| match key {
            "schema" => set_once(&mut schema, u32::try_from(c.parse_u64()?)?),
            "version" => set_once(&mut version, c.parse_string()?),
            "architecture" => set_once(&mut architecture, c.parse_string()?),
            "bytes" => set_once(&mut size, c.parse_u64()?),
            "sha256" => set_once(&mut sha256, c.parse_string()?),
            _ => bail!("清单包含未知字段"),
        })?;
        cursor.finish()?;
        Ok(Self {
            schema: schema.ok_or_else(|| anyhow::anyhow!("清单缺少 schema"))?,
            version: version.ok_or_else(|| anyhow::anyhow!("清单缺少 version"))?,
            architecture: architecture.ok_or_else(|| anyhow::anyhow!("清单缺少 architecture"))?,
            bytes: size.ok_or_else(|| anyhow::anyhow!("清单缺少 bytes"))?,
            sha256: sha256.ok_or_else(|| anyhow::anyhow!("清单缺少 sha256"))?,
        })
    }

    pub fn to_json_vec(&self) -> Vec<u8> {
        use std::fmt::Write;
        let mut out = String::with_capacity(192);
        let _ = write!(out, "{{\"schema\":{},\"version\":", self.schema);
        push_json_str(&mut out, &self.version);
        out.push_str(",\"architecture\":");
        push_json_str(&mut out, &self.architecture);
        let _ = write!(out, ",\"bytes\":{},\"sha256\":", self.bytes);
        push_json_str(&mut out, &self.sha256);
        out.push('}');
        out.into_bytes()
    }
}

impl ReleaseEnvelope {
    pub fn from_json_slice(bytes: &[u8]) -> Result<Self> {
        let mut cursor = Cursor::new(bytes);
        let mut schema = None;
        let mut version = None;
        let mut architecture = None;
        let mut launcher_bytes = None;
        let mut launcher_sha256 = None;
        let mut payload_bytes = None;
        let mut payload_sha256 = None;
        cursor.parse_object(|key, c| match key {
            "schema" => set_once(&mut schema, u32::try_from(c.parse_u64()?)?),
            "version" => set_once(&mut version, c.parse_string()?),
            "architecture" => set_once(&mut architecture, c.parse_string()?),
            "launcher_bytes" => set_once(&mut launcher_bytes, c.parse_u64()?),
            "launcher_sha256" => set_once(&mut launcher_sha256, c.parse_string()?),
            "payload_bytes" => set_once(&mut payload_bytes, c.parse_u64()?),
            "payload_sha256" => set_once(&mut payload_sha256, c.parse_string()?),
            _ => bail!("签名信封包含未知字段"),
        })?;
        cursor.finish()?;
        Ok(Self {
            schema: schema.ok_or_else(|| anyhow::anyhow!("签名信封缺少 schema"))?,
            version: version.ok_or_else(|| anyhow::anyhow!("签名信封缺少 version"))?,
            architecture: architecture
                .ok_or_else(|| anyhow::anyhow!("签名信封缺少 architecture"))?,
            launcher_bytes: launcher_bytes
                .ok_or_else(|| anyhow::anyhow!("签名信封缺少 launcher_bytes"))?,
            launcher_sha256: launcher_sha256
                .ok_or_else(|| anyhow::anyhow!("签名信封缺少 launcher_sha256"))?,
            payload_bytes: payload_bytes
                .ok_or_else(|| anyhow::anyhow!("签名信封缺少 payload_bytes"))?,
            payload_sha256: payload_sha256
                .ok_or_else(|| anyhow::anyhow!("签名信封缺少 payload_sha256"))?,
        })
    }

    pub fn to_json_vec(&self) -> Vec<u8> {
        use std::fmt::Write;
        let mut out = String::with_capacity(320);
        let _ = write!(out, "{{\"schema\":{},\"version\":", self.schema);
        push_json_str(&mut out, &self.version);
        out.push_str(",\"architecture\":");
        push_json_str(&mut out, &self.architecture);
        let _ = write!(
            out,
            ",\"launcher_bytes\":{},\"launcher_sha256\":",
            self.launcher_bytes
        );
        push_json_str(&mut out, &self.launcher_sha256);
        let _ = write!(
            out,
            ",\"payload_bytes\":{},\"payload_sha256\":",
            self.payload_bytes
        );
        push_json_str(&mut out, &self.payload_sha256);
        out.push('}');
        out.into_bytes()
    }
}

pub(crate) fn parse_u16_array(bytes: &[u8]) -> Result<Vec<u16>> {
    let mut cursor = Cursor::new(bytes);
    cursor.expect(b'[')?;
    let mut out = Vec::new();
    if cursor.peek() == Some(b']') {
        cursor.pos += 1;
        cursor.finish()?;
        return Ok(out);
    }
    loop {
        let v = u16::try_from(cursor.parse_u64()?)?;
        out.push(v);
        match cursor.peek() {
            Some(b',') => cursor.pos += 1,
            Some(b']') => {
                cursor.pos += 1;
                cursor.finish()?;
                return Ok(out);
            }
            _ => bail!("JSON 数组语法错误"),
        }
    }
}

pub(crate) fn encode_u16_array(values: &[u16]) -> Vec<u8> {
    use std::fmt::Write;
    let mut out = String::with_capacity(values.len() * 6 + 2);
    out.push('[');
    for (i, v) in values.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{v}");
    }
    out.push(']');
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_and_envelope_json_roundtrip_and_strict_reject() {
        let hash = "a".repeat(64);
        let manifest = Manifest {
            schema: 1,
            version: "1.0.2-beta.24".into(),
            architecture: "x86_64".into(),
            bytes: 22_186_496,
            sha256: hash.clone(),
        };
        let encoded = manifest.to_json_vec();
        assert_eq!(Manifest::from_json_slice(&encoded).unwrap(), manifest);
        // Reject unknown fields just like #[serde(deny_unknown_fields)].
        let extra = format!(
            "{{\"schema\":1,\"version\":\"1.0\",\"architecture\":\"x86_64\",\"bytes\":2048,\"sha256\":\"{hash}\",\"extra\":1}}"
        );
        assert!(Manifest::from_json_slice(extra.as_bytes()).is_err());

        let env = ReleaseEnvelope {
            schema: 1,
            version: "1.0.2-beta.24".into(),
            architecture: "x86_64".into(),
            launcher_bytes: 9_249_280,
            launcher_sha256: hash.clone(),
            payload_bytes: 22_186_496,
            payload_sha256: hash,
        };
        let env_bytes = env.to_json_vec();
        assert_eq!(ReleaseEnvelope::from_json_slice(&env_bytes).unwrap(), env);

        let wide = [67u16, 58, 92, 0x4E2D];
        assert_eq!(parse_u16_array(&encode_u16_array(&wide)).unwrap(), wide);
    }
}
