//! Explicit support bundle with shared local/remote snapshot and progress handling. Collection and compression never run on UI/media threads.
mod redact;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

const CHUNK_BYTES: u64 = 4 * 1024 * 1024; // Working memory, not an inclusion limit.
pub(crate) const ARCHIVE_LIMIT: u64 = 32 * 1024 * 1024;
static REMOTE_EXPORTING: AtomicBool = AtomicBool::new(false);
struct RemotePermit;
impl Drop for RemotePermit {
    fn drop(&mut self) {
        REMOTE_EXPORTING.store(false, Ordering::Release);
    }
}

pub(crate) struct Input {
    pub summary: Value,
    pub private_values: Vec<String>,
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Progress {
    pub stage: String,
    pub completed: u64,
    pub total: u64,
}
impl Default for Progress {
    fn default() -> Self {
        Self {
            stage: "正在收集诊断信息".into(),
            completed: 0,
            total: 0,
        }
    }
}
impl Progress {
    pub fn fraction(&self) -> f32 {
        if self.total == 0 {
            0.0
        } else {
            (self.completed as f64 / self.total as f64).clamp(0.0, 1.0) as f32
        }
    }
}

pub(crate) struct Exported {
    pub path: PathBuf,
    pub logs: usize,
    pub warnings: usize,
    ephemeral: bool,
}
impl Drop for Exported {
    fn drop(&mut self) {
        if self.ephemeral {
            let _ = fs::remove_file(&self.path);
        }
    }
}
pub(crate) struct Task {
    pub receiver: std::sync::mpsc::Receiver<std::result::Result<Exported, String>>,
    cancel: Arc<AtomicBool>,
    progress: Arc<Mutex<Progress>>,
}
impl Drop for Task {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}
impl Task {
    pub fn start(input: Input, ctx: egui::Context) -> Result<Self> {
        Self::spawn(input, Some(ctx), false)
    }
    pub fn start_headless(input: Input) -> Result<Self> {
        Self::spawn(input, None, false)
    }
    pub fn remote(input: Input) -> Result<Self> {
        Self::spawn(input, None, true)
    }
    pub fn progress(&self) -> Progress {
        self.progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    fn spawn(input: Input, ctx: Option<egui::Context>, ephemeral: bool) -> Result<Self> {
        let permit = if ephemeral {
            ensure!(
                REMOTE_EXPORTING
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok(),
                "远端正在生成诊断包，请稍后重试"
            );
            Some(RemotePermit)
        } else {
            None
        };
        let activity = crate::platform::host_service::activity::Work::new();
        let progress = Arc::new(Mutex::new(Progress::default()));
        let worker_progress = progress.clone();
        let snapshot = super::logging::snapshot().context("日志系统尚未初始化")?;
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let (tx, receiver) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("diagnostic-export".into())
            .spawn(move || {
                let _permit = permit;
                let _activity = activity;
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    export(input, snapshot, &worker_cancel, &worker_progress, ephemeral)
                }))
                .map_err(|_| "诊断导出任务异常结束".to_owned())
                .and_then(|r| r.map_err(|e| format!("{e:#}")));
                let _ = tx.send(result);
                if let Some(ctx) = ctx {
                    ctx.request_repaint();
                }
            })?;
        Ok(Self {
            receiver,
            cancel,
            progress,
        })
    }
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }
}
fn cancelled(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Acquire), "已取消导出");
    Ok(())
}
/// Not a link: a reparse point on Windows; `symlink_metadata` already
/// reports a symbolic link as such elsewhere.
fn plain(m: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        m.file_attributes() & 0x400 == 0
    }
    #[cfg(not(windows))]
    {
        !m.file_type().is_symlink()
    }
}
fn regular(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && plain(&m))
}
struct CompressedEntry {
    name: Vec<u8>,
    crc32: u32,
    uncompressed_len: u32,
    compressed: Vec<u8>,
}

impl CompressedEntry {
    fn archive_overhead(&self) -> u64 {
        // Local header (30 + name) + data + central directory header (46 + name).
        76 + (self.name.len() as u64) * 2 + self.compressed.len() as u64
    }
}

fn compressed_entry(name: &str, data: &[u8]) -> Result<CompressedEntry> {
    let uncompressed_len = u32::try_from(data.len()).context("诊断条目超过 ZIP 32 位长度限制")?;
    let mut crc = flate2::Crc::new();
    crc.update(data);
    let crc32 = crc.sum();
    let mut encoder =
        flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data)?;
    let compressed = encoder.finish()?;
    ensure!(
        u32::try_from(compressed.len()).is_ok(),
        "诊断压缩条目超过 ZIP 32 位长度限制"
    );
    Ok(CompressedEntry {
        name: name.as_bytes().to_vec(),
        crc32,
        uncompressed_len,
        compressed,
    })
}

fn dos_datetime_utc() -> (u16, u16) {
    use chrono::{Datelike, Timelike};
    let now = chrono::Utc::now();
    let year = (now.year().clamp(1980, 2107) - 1980) as u16;
    let date = (year << 9) | ((now.month() as u16) << 5) | (now.day() as u16);
    let time =
        ((now.hour() as u16) << 11) | ((now.minute() as u16) << 5) | ((now.second() as u16) / 2);
    (time, date)
}

struct CentralRecord {
    name: Vec<u8>,
    crc32: u32,
    compressed_len: u32,
    uncompressed_len: u32,
    local_offset: u32,
}

struct Archive<W: Write> {
    writer: W,
    written: u64,
    central_bytes: u64,
    records: Vec<CentralRecord>,
    limit: u64,
    dos_time: u16,
    dos_date: u16,
}

impl<W: Write> Archive<W> {
    fn new(writer: W, limit: u64) -> Self {
        let (dos_time, dos_date) = dos_datetime_utc();
        Self {
            writer,
            written: 0,
            central_bytes: 0,
            records: Vec::new(),
            limit,
            dos_time,
            dos_date,
        }
    }

    fn append(&mut self, entry: CompressedEntry, reserve: u64) -> Result<bool> {
        // Exact final archive size = local data + central directory + 22-byte EOCD.
        const EOCD_LEN: u64 = 22;
        if self.records.len() >= u16::MAX as usize
            || self.written + self.central_bytes + EOCD_LEN + entry.archive_overhead() + reserve
                > self.limit
        {
            return Ok(false);
        }
        let local_offset = u32::try_from(self.written).context("诊断包偏移超过 ZIP32 限制")?;
        let name_len = u16::try_from(entry.name.len()).context("诊断条目名过长")?;
        let compressed_len = entry.compressed.len() as u32;
        // Local file header (PK\x03\x04): version 2.0, UTF-8 flag 0x0800, method 8 (Deflate).
        let mut header = [0u8; 30];
        header[0..4].copy_from_slice(&0x0403_4b50u32.to_le_bytes());
        header[4..6].copy_from_slice(&20u16.to_le_bytes());
        header[6..8].copy_from_slice(&0x0800u16.to_le_bytes());
        header[8..10].copy_from_slice(&8u16.to_le_bytes());
        header[10..12].copy_from_slice(&self.dos_time.to_le_bytes());
        header[12..14].copy_from_slice(&self.dos_date.to_le_bytes());
        header[14..18].copy_from_slice(&entry.crc32.to_le_bytes());
        header[18..22].copy_from_slice(&compressed_len.to_le_bytes());
        header[22..26].copy_from_slice(&entry.uncompressed_len.to_le_bytes());
        header[26..28].copy_from_slice(&name_len.to_le_bytes());
        self.writer.write_all(&header)?;
        self.writer.write_all(&entry.name)?;
        self.writer.write_all(&entry.compressed)?;
        self.written += 30 + entry.name.len() as u64 + entry.compressed.len() as u64;
        self.central_bytes += 46 + entry.name.len() as u64;
        self.records.push(CentralRecord {
            name: entry.name,
            crc32: entry.crc32,
            compressed_len,
            uncompressed_len: entry.uncompressed_len,
            local_offset,
        });
        Ok(true)
    }

    fn required(&mut self, name: &str, data: &[u8]) -> Result<()> {
        ensure!(
            self.append(compressed_entry(name, data)?, 0)?,
            "诊断元数据超过压缩包容量"
        );
        Ok(())
    }

    fn finish(mut self) -> Result<W> {
        let central_offset =
            u32::try_from(self.written).context("诊断包目录偏移超过 ZIP32 限制")?;
        let central_size =
            u32::try_from(self.central_bytes).context("诊断包目录大小超过 ZIP32 限制")?;
        let count = u16::try_from(self.records.len()).context("诊断条目数量超过 ZIP32 限制")?;
        for rec in &self.records {
            let mut hdr = [0u8; 46];
            hdr[0..4].copy_from_slice(&0x0201_4b50u32.to_le_bytes());
            hdr[4..6].copy_from_slice(&20u16.to_le_bytes());
            hdr[6..8].copy_from_slice(&20u16.to_le_bytes());
            hdr[8..10].copy_from_slice(&0x0800u16.to_le_bytes());
            hdr[10..12].copy_from_slice(&8u16.to_le_bytes());
            hdr[12..14].copy_from_slice(&self.dos_time.to_le_bytes());
            hdr[14..16].copy_from_slice(&self.dos_date.to_le_bytes());
            hdr[16..20].copy_from_slice(&rec.crc32.to_le_bytes());
            hdr[20..24].copy_from_slice(&rec.compressed_len.to_le_bytes());
            hdr[24..28].copy_from_slice(&rec.uncompressed_len.to_le_bytes());
            hdr[28..30].copy_from_slice(&(rec.name.len() as u16).to_le_bytes());
            hdr[42..46].copy_from_slice(&rec.local_offset.to_le_bytes());
            self.writer.write_all(&hdr)?;
            self.writer.write_all(&rec.name)?;
        }
        let mut eocd = [0u8; 22];
        eocd[0..4].copy_from_slice(&0x0605_4b50u32.to_le_bytes());
        eocd[8..10].copy_from_slice(&count.to_le_bytes());
        eocd[10..12].copy_from_slice(&count.to_le_bytes());
        eocd[12..16].copy_from_slice(&central_size.to_le_bytes());
        eocd[16..20].copy_from_slice(&central_offset.to_le_bytes());
        self.writer.write_all(&eocd)?;
        self.writer.flush()?;
        Ok(self.writer)
    }
}
fn export(
    mut input: Input,
    snapshot: super::logging::Snapshot,
    cancel: &AtomicBool,
    progress: &Mutex<Progress>,
    ephemeral: bool,
) -> Result<Exported> {
    cancelled(cancel)?;
    super::logging::sync_written();
    let mut roots = vec![snapshot.directory.clone()];
    if let Some(local) = crate::platform::paths::local_app_data() {
        let path = local.join("OpenUUYC/logs");
        if path != snapshot.directory {
            roots.push(path);
        }
    }
    if crate::platform::host_service::vault::applies().unwrap_or(false) {
        if let Ok(root) = crate::platform::host_service::vault::root() {
            roots.push(root.join("logs"));
        }
    }
    roots.sort();
    roots.dedup();
    let mut warnings = Vec::new();
    let mut candidates = Vec::new();
    for root in roots {
        cancelled(cancel)?;
        if !fs::symlink_metadata(&root).is_ok_and(|m| m.is_dir() && plain(&m)) {
            continue;
        }
        let entries = match fs::read_dir(root) {
            Ok(v) => v,
            Err(_) => {
                warnings.push("一个日志目录无法读取".to_owned());
                continue;
            }
        };
        for entry in entries.flatten() {
            cancelled(cancel)?;
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !(name.starts_with("openuuyc-") && name.ends_with(".log") || path == snapshot.file)
                || !regular(&path)
            {
                continue;
            }
            // Directory enumeration can retain a stale (even zero) length while
            // the logger keeps its write handle open. Capture length and identity
            // from a shared read handle, and keep it through rotation/deletion.
            let mut options = OpenOptions::new();
            options.read(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                options.share_mode(1 | 2 | 4).custom_flags(0x00200000);
            }
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
            match options.open(&path) {
                Ok(file) => match file.metadata() {
                    Ok(m) if m.is_file() && plain(&m) => {
                        let stamp = m.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                        candidates.push((stamp, path, m.len(), file));
                    }
                    _ => warnings.push("一个日志快照不可读取或是重解析目标".into()),
                },
                Err(_) => warnings.push("一个日志文件无法读取或已轮转删除".into()),
            }
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates.dedup_by(|a, b| a.1 == b.1);
    progress.lock().unwrap_or_else(|e| e.into_inner()).stage = "正在读取硬件摘要".into();
    // Hardware collection is read-only and does not enumerate windows or capture content.
    if let Ok(h) = crate::platform::device_profile::Hardware::read() {
        input.private_values.push(h.name);
        input.summary["hardware"] =
            json!({"os":h.os,"cpu":h.cpu,"base_board":h.base_board,"memory_mib":h.memory});
    } else {
        warnings.push("硬件摘要读取失败".into());
    }
    cancelled(cancel)?;
    #[cfg(windows)]
    {
        use crate::platform::windows::components::{self, Kind};
        let mut components = serde_json::Map::new();
        for (label, kind) in [
            ("service", Kind::HostService),
            ("input", Kind::InputDriver),
            ("display", Kind::DisplayDriver),
            ("audio", Kind::AudioDriver),
            ("virtual_camera", Kind::VirtualCamera),
        ] {
            cancelled(cancel)?;
            *progress.lock().unwrap_or_else(|e| e.into_inner()) = Progress {
                stage: "正在检查组件状态".into(),
                completed: components.len() as u64,
                total: 5,
            };
            components.insert(
                label.into(),
                match components::status(kind) {
                    Ok(s) => json!({"installed":s.installed,"ready":s.ready,"status":s.label}),
                    Err(_) => json!({"status":"unavailable"}),
                },
            );
        }
        input.summary["components"] = components.into();
    }
    use crate::protocol::official_version;
    input.summary["application"] = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "architecture": std::env::consts::ARCH,
        "logging": snapshot.settings,
        "dropped_logs": snapshot.dropped,
        "official_reference": {"client": official_version::REFERENCE_CLIENT, "streamer": official_version::REFERENCE_SDK},
        "advertised_protocol": {"client": official_version::CLIENT, "streamer": official_version::SDK}
    });
    for key in ["USERNAME", "USERPROFILE", "USER", "HOME"] {
        if let Ok(value) = std::env::var(key) {
            input.private_values.push(value);
        }
    }
    let redactor = redact::Redactor::new(input.private_values)?;
    redactor.json(&mut input.summary);
    let output = output_directory()?;
    fs::create_dir_all(&output)?;
    let name = format!(
        "OpenUUYC-diagnostics-{}-{}.zip",
        chrono::Utc::now().format("%Y%m%dT%H%M%SZ"),
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let path = output.join(name);
    let temporary = path.with_extension("zip.partial");
    let result = (|| -> Result<Exported> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        struct Partial(PathBuf);
        impl Drop for Partial {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let _partial = Partial(temporary.clone());
        let mut archive = Archive::new(file, ARCHIVE_LIMIT);
        archive.required("summary.json", &serde_json::to_vec_pretty(&input.summary)?)?;
        archive.required("README.txt","本诊断包在日志所在设备生成，ZIP条目使用标准 Deflate 压缩，可用系统自带解压工具直接打开。\n日志按源文件编号与原始字节偏移分段，按段名从小到大拼接恢复顺序。最新日志优先，最终包不超过32MiB；没有压缩前总量、文件数或时间范围限制。\n不含配置文件、凭据、剪贴板、截图、壁纸或转储；脱敏与容量省略见manifest.json。分享前可自行查看。\n".as_bytes())?;
        let mut logs = 0;
        let mut segments = Vec::new();
        let mut coverage = Vec::new();
        let mut full = false;
        let source_count = candidates.len();
        let total = candidates.iter().map(|c| c.2).sum::<u64>();
        let mut completed = 0u64;
        for (index, (stamp, _source, size, mut file)) in candidates.into_iter().enumerate() {
            cancelled(cancel)?;
            *progress.lock().unwrap_or_else(|e| e.into_inner()) = Progress {
                stage: format!("正在打包日志 {}/{}", index + 1, source_count),
                completed,
                total,
            };
            let before = completed;
            completed = completed.saturating_add(size);
            let mut end = size;
            let mut chunk = CHUNK_BYTES;
            let mut included = false;
            while end > 0 {
                cancelled(cancel)?;
                let start = end.saturating_sub(chunk);
                file.seek(SeekFrom::Start(start))?;
                let mut bytes = Vec::with_capacity((end - start) as usize);
                (&mut file).take(end - start).read_to_end(&mut bytes)?;
                if bytes.len() as u64 != end - start {
                    warnings.push(format!("日志{}导出期间缩短", index + 1));
                    break;
                }
                let skip = if start > 0 {
                    bytes.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1)
                } else {
                    0
                };
                let actual_start = start + skip as u64;
                // An all-newline final piece must still make backward progress.
                if actual_start >= end {
                    end = start;
                    continue;
                }
                let mut sanitized = String::new();
                let mut processed = skip as u64;
                let mut report_at = 0;
                for line in String::from_utf8_lossy(&bytes[skip..]).lines() {
                    cancelled(cancel)?;
                    processed += line.len() as u64 + 1;
                    if processed.saturating_sub(report_at) >= 64 * 1024 {
                        let mut p = progress.lock().unwrap_or_else(|e| e.into_inner());
                        p.completed = p
                            .completed
                            .max(before + size - end + processed.min(end - start));
                        report_at = processed;
                    }
                    if line.len() > 32768 {
                        sanitized.push_str("[已移除超长日志行]\n");
                    } else {
                        sanitized.push_str(&redactor.line(line));
                    }
                }
                let entry = format!("logs/{:04}/{actual_start:020}.log", index + 1);
                let encoded = compressed_entry(&entry, sanitized.as_bytes())?;
                let reserve = 64 * 1024 + (coverage.len() + segments.len() + 1) as u64 * 512;
                if !archive.append(encoded, reserve)? {
                    // Keep the smallest window above two maximum retained log lines.
                    if chunk > 64 * 1024 {
                        chunk /= 2;
                        continue;
                    }
                    full = true;
                    break;
                }
                included = true;
                segments.push(json!({"entry":entry,"begin":actual_start,"end":end}));
                end = actual_start;
                let mut p = progress.lock().unwrap_or_else(|e| e.into_inner());
                p.completed = p.completed.max(before + size - end);
                drop(p);
                chunk = CHUNK_BYTES;
            }
            if included {
                logs += 1;
            }
            coverage.push(json!({"source":index+1,"modified_utc":chrono::DateTime::<chrono::Utc>::from(stamp).to_rfc3339(),"source_bytes":size,"included_begin":end,"included_end":size,"complete":end==0}));
            if full {
                warnings.push(format!(
                    "达到压缩后32MiB预算：当前日志保留末尾，后续{}个较早日志未包含",
                    source_count - index - 1
                ));
                break;
            }
        }
        if logs == 0 {
            warnings.push("未找到可读取的非空日志".into());
        }
        cancelled(cancel)?;
        *progress.lock().unwrap_or_else(|e| e.into_inner()) = Progress {
            stage: "正在完成诊断包".into(),
            completed: 0,
            total: 0,
        };
        archive.required("manifest.json",&serde_json::to_vec_pretty(&json!({"created_utc":chrono::Utc::now().to_rfc3339(),"sources":coverage,"segments":segments,"warnings":warnings,"compression":"deflate","compressed_limit":ARCHIVE_LIMIT,"snapshot":"导出开始时的文件长度与界面状态；其他进程仍可能继续写入。","redaction":"脱敏别名仅本包关联；原始协议/认证与非结构化或超长内容不包含。"}))?)?;
        let file = archive.finish()?;
        ensure!(
            file.metadata()?.len() <= ARCHIVE_LIMIT,
            "诊断包超过压缩后容量限制"
        );

        file.sync_all()?;
        drop(file);
        cancelled(cancel)?;
        fs::rename(&temporary, &path)?;
        Ok(Exported {
            path: path.clone(),
            logs,
            warnings: warnings.len(),
            ephemeral,
        })
    })();
    result
}
pub(crate) fn open_folder(path: &Path) -> Result<()> {
    let parent = path.parent().context("诊断包路径无效")?;
    super::logging::open_folder(parent)
}

pub(crate) fn output_directory() -> Result<PathBuf> {
    let snapshot = super::logging::snapshot().context("日志系统尚未初始化")?;
    Ok(snapshot
        .directory
        .parent()
        .context("诊断输出目录无效")?
        .join("diagnostics"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_deflate_zip_roundtrip_and_budget() {
        let mut archive = Archive::new(Vec::<u8>::new(), 4096);
        archive.required("summary.json", br#"{"ok":true}"#).unwrap();
        archive
            .required(
                "logs/0001/00000000000000000000.log",
                "你好 OpenUUYC\n".as_bytes(),
            )
            .unwrap();
        let big = compressed_entry("too_big.bin", &vec![0x5Au8; 4096]).unwrap();
        assert!(archive.append(big, 4096).unwrap() == false);
        let bytes = archive.finish().unwrap();
        assert!(bytes.starts_with(b"PK\x03\x04"));
        let eocd = &bytes[bytes.len() - 22..];
        assert_eq!(&eocd[0..4], b"PK\x05\x06");
        let count = u16::from_le_bytes([eocd[8], eocd[9]]);
        assert_eq!(count, 2);

        // Verify local entries decompress bit-exact with matching CRC-32.
        let mut pos = 0usize;
        let expected = [
            ("summary.json", br#"{"ok":true}"#.as_slice()),
            (
                "logs/0001/00000000000000000000.log",
                "你好 OpenUUYC\n".as_bytes(),
            ),
        ];
        for (exp_name, exp_data) in expected {
            assert_eq!(&bytes[pos..pos + 4], b"PK\x03\x04");
            let method = u16::from_le_bytes([bytes[pos + 8], bytes[pos + 9]]);
            let crc = u32::from_le_bytes(bytes[pos + 14..pos + 18].try_into().unwrap());
            let clen = u32::from_le_bytes(bytes[pos + 18..pos + 22].try_into().unwrap()) as usize;
            let ulen = u32::from_le_bytes(bytes[pos + 22..pos + 26].try_into().unwrap()) as usize;
            let nlen = u16::from_le_bytes([bytes[pos + 26], bytes[pos + 27]]) as usize;
            let name = std::str::from_utf8(&bytes[pos + 30..pos + 30 + nlen]).unwrap();
            assert_eq!(method, 8);
            assert_eq!(name, exp_name);
            let mut dec =
                flate2::read::DeflateDecoder::new(&bytes[pos + 30 + nlen..pos + 30 + nlen + clen]);
            let mut out = Vec::new();
            dec.read_to_end(&mut out).unwrap();
            assert_eq!(out.len(), ulen);
            assert_eq!(out.as_slice(), exp_data);
            let mut check = flate2::Crc::new();
            check.update(&out);
            assert_eq!(check.sum(), crc);
            pos += 30 + nlen + clen;
        }
    }
}
