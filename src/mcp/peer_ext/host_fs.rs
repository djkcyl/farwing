//! Host-side lightweight UTF-8 file reading, atomic writing, search, and stat (`OUMCP01`).

use super::protocol::{FileReadResult, FileSearchMatch, FileStatResult};
use anyhow::{Context, Result, ensure};
use regex_lite::Regex;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::{Instant, UNIX_EPOCH};

const DEFAULT_READ_MAX_BYTES: usize = 512 * 1024;
const HARD_READ_MAX_BYTES: usize = 4 * 1024 * 1024;
const HARD_WRITE_MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_HASH_BYTES: u64 = 128 * 1024 * 1024;
const MAX_SEARCH_FILE_BYTES: u64 = 2 * 1024 * 1024;

pub(crate) async fn handle_read_text(
    path: String,
    start_line: Option<usize>,
    max_lines: Option<usize>,
    tail_lines: Option<usize>,
    max_bytes: Option<usize>,
) -> Result<FileReadResult> {
    crate::spawn_blocking_erased(move || {
        let p = Path::new(&path);
        ensure!(p.exists(), "远端文件不存在：{path}");
        let meta = fs::metadata(p).with_context(|| format!("读取文件属性失败：{path}"))?;
        ensure!(meta.is_file(), "目标路径不是普通文件：{path}");
        let total_bytes = meta.len();
        ensure!(
            total_bytes <= 32 * 1024 * 1024,
            "文件过大 ({total_bytes} 字节)，请使用 fs_download 下载"
        );

        let raw = fs::read(p).with_context(|| format!("读取文件失败：{path}"))?;
        let sha256 = hex_sha256(&raw);
        let text = String::from_utf8_lossy(&raw);
        let lines: Vec<&str> = text.lines().collect();
        let total_lines = lines.len();

        let (slice_start, slice_end) = if let Some(tail) = tail_lines {
            let take = tail.clamp(1, 20_000);
            let s = total_lines.saturating_sub(take);
            (s, total_lines)
        } else {
            let s = start_line.unwrap_or(1).saturating_sub(1).min(total_lines);
            let limit = max_lines.unwrap_or(500).clamp(1, 20_000);
            (s, (s + limit).min(total_lines))
        };

        let byte_cap = max_bytes
            .unwrap_or(DEFAULT_READ_MAX_BYTES)
            .clamp(1024, HARD_READ_MAX_BYTES);
        let mut out = String::new();
        let mut returned_lines = 0usize;
        let mut truncated = slice_end < total_lines;
        for line in &lines[slice_start..slice_end] {
            if !out.is_empty() && out.len() + line.len() + 1 > byte_cap {
                truncated = true;
                break;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(line);
            returned_lines += 1;
        }

        Ok(FileReadResult {
            path,
            total_bytes,
            total_lines,
            start_line: slice_start + 1,
            returned_lines,
            truncated,
            sha256,
            content: out,
        })
    })
    .await
    .context("读取远端文本文件任务中断")?
}

pub(crate) async fn handle_write_text(
    path: String,
    content: String,
    append: bool,
    create_dirs: bool,
) -> Result<serde_json::Value> {
    crate::spawn_blocking_erased(move || {
        ensure!(
            content.len() <= HARD_WRITE_MAX_BYTES,
            "写入内容过大 ({} 字节)，请使用 fs_upload",
            content.len()
        );
        let p = Path::new(&path);
        if create_dirs
            && let Some(parent) = p.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .with_context(|| format!("创建父目录失败：{}", parent.display()))?;
        }
        let written_bytes = content.len();
        let sha256 = hex_sha256(content.as_bytes());
        if append {
            use std::io::Write;
            let mut f = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .with_context(|| format!("打开追加目标失败：{path}"))?;
            f.write_all(content.as_bytes())?;
            f.flush()?;
        } else {
            // Atomic temp-file write in same directory when possible, falling back to direct write.
            let tmp = p.with_extension(format!(
                "ouy_tmp_{}",
                &uuid::Uuid::new_v4().simple().to_string()[..8]
            ));
            if fs::write(&tmp, content.as_bytes()).is_ok() {
                if fs::rename(&tmp, p).is_err() {
                    let _ = fs::remove_file(&tmp);
                    fs::write(p, content.as_bytes())
                        .with_context(|| format!("写入文件失败：{path}"))?;
                }
            } else {
                fs::write(p, content.as_bytes())
                    .with_context(|| format!("写入文件失败：{path}"))?;
            }
        }
        let total_size = fs::metadata(p)
            .map(|m| m.len())
            .unwrap_or(written_bytes as u64);
        Ok(serde_json::json!({
            "path": path,
            "written_bytes": written_bytes,
            "total_bytes": total_size,
            "append": append,
            "sha256": sha256,
        }))
    })
    .await
    .context("写入远端文本文件任务中断")?
}

pub(crate) async fn handle_search(
    root: String,
    name_pattern: Option<String>,
    content_regex: Option<String>,
    max_depth: usize,
    max_results: usize,
) -> Result<(Vec<FileSearchMatch>, bool)> {
    crate::spawn_blocking_erased(move || {
        let root_path = Path::new(&root);
        ensure!(root_path.exists(), "搜索根目录不存在：{root}");
        let name_needle = name_pattern
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let content_re = match content_regex.as_deref().filter(|s| !s.is_empty()) {
            Some(pat) => Some(Regex::new(pat).context("无效 content_regex 正则表达式")?),
            None => None,
        };
        let depth_limit = if max_depth == 0 { 6 } else { max_depth.min(16) };
        let result_limit = if max_results == 0 {
            100
        } else {
            max_results.clamp(1, 500)
        };

        let deadline = Instant::now() + std::time::Duration::from_secs(12);
        let mut stack: Vec<(std::path::PathBuf, usize)> = vec![(root_path.to_path_buf(), 0)];
        let mut matches = Vec::new();
        let mut truncated = false;

        while let Some((dir, depth)) = stack.pop() {
            if Instant::now() >= deadline || matches.len() >= result_limit {
                truncated = true;
                break;
            }
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if Instant::now() >= deadline || matches.len() >= result_limit {
                    truncated = true;
                    break;
                }
                let path = entry.path();
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                let is_dir = meta.is_dir();
                let file_name = entry.file_name().to_string_lossy().to_ascii_lowercase();

                if is_dir && depth < depth_limit {
                    // Skip notoriously huge system/build folders by default unless explicitly targeted.
                    if !matches!(
                        file_name.as_str(),
                        ".git" | "node_modules" | "$recycle.bin" | "system volume information"
                    ) {
                        stack.push((path.clone(), depth + 1));
                    }
                }

                let name_ok = match &name_needle {
                    Some(pat) => glob_matches(pat, &file_name),
                    None => true,
                };
                if !name_ok {
                    continue;
                }

                if let Some(re) = &content_re {
                    if is_dir || meta.len() > MAX_SEARCH_FILE_BYTES {
                        continue;
                    }
                    let Ok(bytes) = fs::read(&path) else {
                        continue;
                    };
                    if bytes.iter().take(512).any(|&b| b == 0) {
                        continue; // skip binary files
                    }
                    let text = String::from_utf8_lossy(&bytes);
                    for (idx, line) in text.lines().enumerate() {
                        if re.is_match(line) {
                            let preview: String = line.chars().take(240).collect();
                            matches.push(FileSearchMatch {
                                path: path.display().to_string(),
                                is_dir: false,
                                size_bytes: meta.len(),
                                line_number: Some(idx + 1),
                                line_preview: Some(preview),
                            });
                            if matches.len() >= result_limit {
                                truncated = true;
                                break;
                            }
                        }
                    }
                } else {
                    matches.push(FileSearchMatch {
                        path: path.display().to_string(),
                        is_dir,
                        size_bytes: if is_dir { 0 } else { meta.len() },
                        line_number: None,
                        line_preview: None,
                    });
                }
            }
        }

        Ok((matches, truncated))
    })
    .await
    .context("远端文件搜索任务中断")?
}

pub(crate) async fn handle_stat(path: String, compute_sha256: bool) -> Result<FileStatResult> {
    crate::spawn_blocking_erased(move || {
        let p = Path::new(&path);
        let Ok(meta) = fs::metadata(p) else {
            return Ok(FileStatResult {
                path,
                exists: false,
                is_file: false,
                is_dir: false,
                size_bytes: 0,
                readonly: false,
                modified_unix: None,
                sha256: None,
            });
        };
        let modified_unix = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        let sha256 = if compute_sha256 && meta.is_file() && meta.len() <= MAX_HASH_BYTES {
            let mut file = fs::File::open(p)?;
            let mut hasher = Sha256::new();
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            Some(format!("{:x}", hasher.finalize()))
        } else {
            None
        };
        Ok(FileStatResult {
            path,
            exists: true,
            is_file: meta.is_file(),
            is_dir: meta.is_dir(),
            size_bytes: meta.len(),
            readonly: meta.permissions().readonly(),
            modified_unix,
            sha256,
        })
    })
    .await
    .context("读取远端文件状态任务中断")?
}

fn hex_sha256(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn glob_matches(pattern: &str, text: &str) -> bool {
    if !pattern.contains('*') && !pattern.contains('?') {
        return text.contains(pattern);
    }
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}
