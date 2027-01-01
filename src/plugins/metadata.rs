//! Read descriptor data from a native library without executing its entry point.
use super::*;
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
};

const MAX_PE_SECTIONS: usize = 96;
const MAX_SECTION_BYTES: u64 = 128 * 1024;
const SECTION_HEADER_BYTES: usize = 40;

fn read_pe_section(reader: &mut (impl Read + Seek), target: &[u8]) -> Result<Option<Vec<u8>>> {
    let file_len = reader.seek(SeekFrom::End(0))?;
    ensure!(file_len >= 64, "无法读取动态库结构");
    reader.seek(SeekFrom::Start(0))?;
    let mut dos = [0u8; 64];
    reader.read_exact(&mut dos).context("无法读取动态库结构")?;
    ensure!(&dos[0..2] == b"MZ", "无法读取动态库结构");
    let pe_offset = u64::from(u32::from_le_bytes(dos[60..64].try_into().unwrap()));
    ensure!(
        pe_offset.checked_add(24).is_some_and(|end| end <= file_len),
        "无法读取动态库结构"
    );
    reader.seek(SeekFrom::Start(pe_offset))?;
    let mut coff = [0u8; 24];
    reader.read_exact(&mut coff).context("无法读取动态库结构")?;
    ensure!(&coff[0..4] == b"PE\0\0", "无法读取动态库结构");
    let section_count = usize::from(u16::from_le_bytes([coff[6], coff[7]]));
    let optional_size = u64::from(u16::from_le_bytes([coff[20], coff[21]]));
    ensure!(section_count <= MAX_PE_SECTIONS, "无法读取动态库结构");
    let table_offset = pe_offset
        .checked_add(24)
        .and_then(|v| v.checked_add(optional_size))
        .context("无法读取动态库结构")?;
    let table_bytes = (section_count as u64)
        .checked_mul(SECTION_HEADER_BYTES as u64)
        .context("无法读取动态库结构")?;
    ensure!(
        table_offset
            .checked_add(table_bytes)
            .is_some_and(|end| end <= file_len),
        "无法读取动态库结构"
    );
    reader.seek(SeekFrom::Start(table_offset))?;
    let mut table = vec![0u8; table_bytes as usize];
    reader
        .read_exact(&mut table)
        .context("无法读取动态库结构")?;

    for header in table.chunks_exact(SECTION_HEADER_BYTES) {
        let raw_name = &header[0..8];
        let name_end = raw_name.iter().position(|&b| b == 0).unwrap_or(8);
        if &raw_name[..name_end] != target {
            continue;
        }
        let virtual_size = u64::from(u32::from_le_bytes(header[8..12].try_into().unwrap()));
        let raw_size = u64::from(u32::from_le_bytes(header[16..20].try_into().unwrap()));
        let raw_offset = u64::from(u32::from_le_bytes(header[20..24].try_into().unwrap()));
        // Match `object` crate PE section semantics: min(VirtualSize, SizeOfRawData) when VirtualSize > 0.
        let effective_size = if virtual_size > 0 {
            virtual_size.min(raw_size)
        } else {
            raw_size
        };
        ensure!(effective_size <= MAX_SECTION_BYTES, "插件内嵌清单段过大");
        ensure!(
            raw_offset
                .checked_add(effective_size)
                .is_some_and(|end| end <= file_len),
            "无法读取插件内嵌清单"
        );
        reader.seek(SeekFrom::Start(raw_offset))?;
        let mut data = vec![0u8; effective_size as usize];
        reader
            .read_exact(&mut data)
            .context("无法读取插件内嵌清单")?;
        return Ok(Some(data));
    }
    Ok(None)
}

pub fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    let mut file = File::open(path)?;
    let Some(data) = read_pe_section(&mut file, b".oumeta")? else {
        return Ok(None);
    };
    ensure!(
        data.len() >= sdk::MANIFEST_HEADER && &data[..8] == sdk::MANIFEST_MAGIC,
        "插件内嵌清单头无效"
    );
    ensure!(
        u32::from_le_bytes(data[8..12].try_into()?) == 1,
        "插件内嵌清单版本不受支持"
    );
    let len = u32::from_le_bytes(data[12..16].try_into()?) as usize;
    ensure!(
        len <= sdk::MAX_MANIFEST_BYTES && len <= data.len() - sdk::MANIFEST_HEADER,
        "插件内嵌清单长度无效"
    );
    Ok(Some(
        data[sdk::MANIFEST_HEADER..sdk::MANIFEST_HEADER + len].to_vec(),
    ))
}

pub fn candidates(root: &Path) -> Result<Vec<PathBuf>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut paths = BTreeSet::new();
    for entry in std::fs::read_dir(root)?.take(128) {
        let directory = entry?.path();
        if !directory.is_dir() {
            continue;
        }
        for file in std::fs::read_dir(&directory)?.take(256) {
            let path = file?.path();
            if !path.is_file()
                || !path.extension().is_some_and(|e| {
                    let e = e.to_string_lossy();
                    e.eq_ignore_ascii_case("dll")
                })
            {
                continue;
            }
            if !matches!(read(&path), Ok(None)) {
                paths.insert(path);
            }
        }
    }
    Ok(paths.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn build_synthetic_pe(section_name: &[u8; 8], payload: &[u8]) -> Vec<u8> {
        let pe_off = 0x80u32;
        let opt_sz = 0u16;
        let raw_off = 0x200u32;
        let mut buf = vec![0u8; raw_off as usize + payload.len()];
        buf[0..2].copy_from_slice(b"MZ");
        buf[60..64].copy_from_slice(&pe_off.to_le_bytes());
        let p = pe_off as usize;
        buf[p..p + 4].copy_from_slice(b"PE\0\0");
        buf[p + 6..p + 8].copy_from_slice(&1u16.to_le_bytes()); // 1 section
        buf[p + 20..p + 22].copy_from_slice(&opt_sz.to_le_bytes());
        let s = p + 24;
        buf[s..s + 8].copy_from_slice(section_name);
        buf[s + 8..s + 12].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        buf[s + 16..s + 20].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        buf[s + 20..s + 24].copy_from_slice(&raw_off.to_le_bytes());
        buf[raw_off as usize..].copy_from_slice(payload);
        buf
    }

    #[test]
    fn reads_oumeta_section_and_rejects_invalid_pe() {
        let pe = build_synthetic_pe(b".oumeta\0", b"hello-meta");
        let found = read_pe_section(&mut Cursor::new(pe), b".oumeta").unwrap();
        assert_eq!(found.as_deref(), Some(b"hello-meta".as_slice()));

        let other = build_synthetic_pe(b".rdata\0\0", b"nope");
        assert!(
            read_pe_section(&mut Cursor::new(other), b".oumeta")
                .unwrap()
                .is_none()
        );

        assert!(read_pe_section(&mut Cursor::new(b"not a pe".to_vec()), b".oumeta").is_err());
    }
}
