//! Remote absolute paths are protocol strings, not local Windows paths.
//! A leading slash selects POSIX syntax; a backslash in such a name is literal.
use anyhow::{Result, ensure};

pub(crate) fn is_posix(path: &str) -> bool {
    path.starts_with('/')
}

pub(crate) fn is_separator(path: &str, ch: char) -> bool {
    ch == '/' || (!is_posix(path) && ch == '\\')
}

pub(crate) fn trim_end(path: &str) -> &str {
    path.trim_end_matches(|ch| is_separator(path, ch))
}

fn windows_root_len(path: &str) -> usize {
    // A Linux host hands out its POSIX paths in wire shape (`\\home\\u`, see
    // `storage::wire_path`): a single leading backslash is that host's root.
    if path.starts_with('\\') && !path.starts_with("\\\\") {
        return 1;
    }
    if path.as_bytes().get(1) == Some(&b':') {
        return if path
            .as_bytes()
            .get(2)
            .is_some_and(|c| matches!(c, b'/' | b'\\'))
        {
            3
        } else {
            2
        };
    }
    if let Some(rest) = path.strip_prefix("\\\\") {
        if let Some(server_end) = rest.find(['\\', '/']) {
            let share_start = 2 + server_end + 1;
            return path[share_start..]
                .find(['\\', '/'])
                .map_or(path.len(), |end| share_start + end);
        }
        return path.len();
    }
    0
}

/// Returns a real parent and a single leaf, never a drive/share/virtual root.
pub(crate) fn split(path: &str) -> Option<(&str, &str)> {
    if path == ":/" {
        return None;
    }
    let trimmed = trim_end(path);
    if trimmed.is_empty() {
        return None;
    }
    let at = trimmed.rfind(|ch| is_separator(path, ch))?;
    if is_posix(path) {
        return Some((
            if at == 0 { "/" } else { &trimmed[..at] },
            &trimmed[at + 1..],
        ));
    }
    let root = windows_root_len(path);
    if trimmed.len() <= root {
        return None;
    }
    let end = at.max(root);
    Some((&path[..end], &trimmed[at + 1..]))
}

pub(crate) fn name(path: &str) -> Option<&str> {
    split(path).map(|(_, name)| name)
}

pub(crate) fn join(parent: &str, name: &str) -> String {
    let separator = if is_posix(parent) {
        '/'
    } else if parent.contains('\\') || parent.as_bytes().get(1) == Some(&b':') {
        '\\'
    } else {
        '/'
    };
    format!("{}{separator}{name}", trim_end(parent))
}

pub(crate) fn same_directory(expected: &str, actual: &str) -> bool {
    if is_posix(expected) || is_posix(actual) {
        fn key(path: &str) -> &str {
            let trimmed = trim_end(path);
            if trimmed.is_empty() { path } else { trimmed }
        }
        return is_posix(expected) == is_posix(actual) && key(expected) == key(actual);
    }
    fn key(path: &str) -> String {
        let mut key = trim_end(path).replace('/', "\\");
        if key.len() == 2 && windows_root_len(path) == 3 {
            key.push('\\');
        }
        key
    }
    key(expected).eq_ignore_ascii_case(&key(actual))
}

pub(crate) fn validate_name(parent: &str, name: &str) -> Result<()> {
    if is_posix(parent) {
        ensure!(
            !name.is_empty()
                && name.encode_utf16().count() < 30_000
                && !matches!(name, "." | "..")
                && !name.contains(['/', '\0']),
            "请输入有效的单个文件名"
        );
    } else {
        ensure!(
            super::storage::safe_relative(name)?.components().count() == 1,
            "请输入单个文件名"
        );
    }
    Ok(())
}
