//! CLIPBOARD and DRAG messages shared by native and in-memory exchanges.
use super::MAX_FILES;
use super::wire::{self, Body, FileItem, Format, reason};
use crate::i18n::t;
use crate::transport::transfer::{Chunk, Window};
use anyhow::{Result, bail, ensure};
use farwing_protocol::peer::error_code;

pub const FILE_BLOCK: usize = 1024 * 1024;
pub const MAX_DATA: usize = 128 * 1024 * 1024;
pub const MAX_PENDING: usize = 64;

/// Clipboard file paths follow the wire descriptor rules even on a different OS.
pub fn safe_name(s: &str) -> bool {
    !s.is_empty()
        && s.encode_utf16().count() < 260
        && !s.contains(['\0', ':'])
        && !s.starts_with(['\\', '/'])
        && s.split(['\\', '/']).all(|p| {
            !p.is_empty()
                && p != "."
                && p != ".."
                && !p.ends_with(['.', ' '])
                && !p.chars().any(|c| c < ' ' || "<>\"|?*".contains(c))
                && !matches!(
                    p.split('.')
                        .next()
                        .unwrap_or("")
                        .to_ascii_uppercase()
                        .as_str(),
                    "CON"
                        | "PRN"
                        | "AUX"
                        | "NUL"
                        | "COM1"
                        | "COM2"
                        | "COM3"
                        | "COM4"
                        | "COM5"
                        | "COM6"
                        | "COM7"
                        | "COM8"
                        | "COM9"
                        | "LPT1"
                        | "LPT2"
                        | "LPT3"
                        | "LPT4"
                        | "LPT5"
                        | "LPT6"
                        | "LPT7"
                        | "LPT8"
                        | "LPT9"
                )
        })
}

fn valid_formats(formats: &[Format]) -> bool {
    formats.len() <= 256 && formats.iter().all(|f| f.name.len() <= 1024)
}

pub enum Push {
    Offer(wire::Offer),
    Release(u32),
    Abort(u32),
}

/// Suspension stops new offers, but never suppresses the peer's cleanup.
pub fn push(body: Body, accept_offer: impl FnOnce() -> bool) -> Result<Option<Push>> {
    match body {
        Body::Offer(offer) => {
            ensure!(
                valid_formats(&offer.formats),
                "{}",
                t().features.clipboard_invalid_formats
            );
            Ok(accept_offer().then_some(Push::Offer(offer)))
        }
        Body::Release(release) => Ok(Some(Push::Release(release.offer))),
        Body::Abort(abort) => Ok(Some(Push::Abort(abort.stream))),
        _ => bail!("{}", t().features.clipboard_invalid_push),
    }
}

pub struct Access {
    pub active: bool,
    pub host: bool,
    pub files: bool,
    pub files_only: bool,
}

impl Access {
    pub fn admit(&self, body: &Body) -> Result<(), (&'static str, &'static str)> {
        if !self.active {
            return Err((error_code::UNAVAILABLE, reason::PAUSED));
        }
        let files = match body {
            Body::ListFiles(_) | Body::ReadFile(_) => true,
            Body::Pull(_) if !self.host => {
                return Err((error_code::FORBIDDEN, reason::PULL_NOT_SERVED));
            }
            Body::Fetch(_) | Body::Pull(_) => false,
            _ => return Err((error_code::BAD_REQUEST, reason::INVALID_REQUEST)),
        };
        if (files && !self.files) || (self.files_only && !files) {
            return Err((error_code::FORBIDDEN, reason::FILES_OFF));
        }
        Ok(())
    }
}

pub enum Value {
    Data(Vec<u8>),
    Files(Vec<FileItem>),
    Offer(u32, Vec<Format>),
}

pub enum Expect {
    Data { stream: u32, incoming: Incoming },
    Files,
    Offer,
}

impl Expect {
    pub fn data(stream: u32, maximum: usize) -> Self {
        Self::Data {
            stream,
            incoming: Incoming {
                maximum,
                size: None,
                buffer: Vec::new(),
                window: Window::new(),
                last: false,
            },
        }
    }

    /// None means that the control reply arrived before the final bulk chunk.
    pub fn response(&mut self, body: Body) -> Option<Result<Value, String>> {
        let text = &t().features;
        Some(match (self, body) {
            (Self::Data { incoming, .. }, Body::Data(data)) => {
                let inline = data.size <= wire::INLINE as u64;
                if data.size > incoming.maximum as u64
                    || (inline && data.inline.len() as u64 != data.size)
                    || (!inline && !data.inline.is_empty())
                {
                    Err(text.clipboard_invalid_length.into())
                } else if inline {
                    Ok(Value::Data(data.inline))
                } else {
                    incoming.size = Some(data.size);
                    return incoming.complete();
                }
            }
            (Self::Offer, Body::Offer(offer)) if valid_formats(&offer.formats) => {
                Ok(Value::Offer(offer.offer, offer.formats))
            }
            (Self::Offer, Body::Offer(_)) => Err(text.clipboard_invalid_formats.into()),
            (Self::Files, Body::Files(files))
                if files.items.len() <= MAX_FILES
                    && files.items.iter().all(|f| safe_name(&f.path)) =>
            {
                Ok(Value::Files(files.items))
            }
            (Self::Files, Body::Files(_)) => Err(text.clipboard_invalid_file_list.into()),
            _ => Err(text.clipboard_wrong_response.into()),
        })
    }
}

pub struct Incoming {
    maximum: usize,
    size: Option<u64>,
    buffer: Vec<u8>,
    window: Window,
    last: bool,
}

pub enum Progress {
    Grant(Option<u64>),
    Complete(Result<Value, String>),
    Abort(String),
}

impl Incoming {
    pub fn chunk(&mut self, chunk: &Chunk) -> Progress {
        let credit = match self.append(chunk) {
            Ok(credit) => credit,
            Err(error) => return Progress::Abort(error.to_string()),
        };
        match self.complete() {
            Some(done) => Progress::Complete(done),
            None => Progress::Grant(credit.filter(|_| !self.last)),
        }
    }

    fn append(&mut self, chunk: &Chunk) -> Result<Option<u64>> {
        ensure!(
            !self.last && chunk.entry == 0,
            "{}",
            t().features.clipboard_stream_ended
        );
        self.window.receive(chunk.offset, chunk.data.len())?;
        let length = self.buffer.len() + chunk.data.len();
        ensure!(
            length <= self.maximum && self.size.is_none_or(|size| length as u64 <= size),
            "{}",
            t().features.clipboard_data_too_long
        );
        self.buffer.extend_from_slice(&chunk.data);
        self.last = chunk.last;
        Ok(self.window.deliver(chunk.data.len()))
    }

    fn complete(&mut self) -> Option<Result<Value, String>> {
        let size = self.size?;
        if !self.last {
            return None;
        }
        Some(if self.buffer.len() as u64 == size {
            Ok(Value::Data(std::mem::take(&mut self.buffer)))
        } else {
            Err(t().features.clipboard_length_mismatch.into())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suspension_still_allows_cleanup_and_drag_only_serves_files() -> Result<()> {
        let mut access = Access {
            active: false,
            host: true,
            files: true,
            files_only: true,
        };
        let files = Body::ListFiles(wire::ListFiles { offer: 7 });
        assert_eq!(
            access.admit(&files),
            Err((error_code::UNAVAILABLE, reason::PAUSED))
        );
        assert!(push(Body::Offer(wire::Offer::default()), || false)?.is_none());
        assert!(matches!(
            push(Body::Release(wire::Release { offer: 7 }), || false)?,
            Some(Push::Release(7))
        ));
        assert!(matches!(
            push(Body::Abort(wire::Abort { stream: 3 }), || false)?,
            Some(Push::Abort(3))
        ));
        access.active = true;
        assert!(access.admit(&files).is_ok());
        assert_eq!(
            access.admit(&Body::Fetch(wire::Fetch::default())),
            Err((error_code::FORBIDDEN, reason::FILES_OFF))
        );
        Ok(())
    }

    #[test]
    fn data_and_chunks_can_arrive_in_either_order() {
        let len = wire::INLINE + 1;
        let chunk = Chunk {
            stream: 5,
            data: vec![42; len].into(),
            last: true,
            ..Default::default()
        };
        for data_first in [false, true] {
            let mut expected = Expect::data(5, len);
            let data = Body::Data(wire::Data {
                size: len as u64,
                inline: Vec::new(),
            });
            let result = if data_first {
                assert!(expected.response(data).is_none());
                let Expect::Data { incoming, .. } = &mut expected else {
                    unreachable!()
                };
                let Progress::Complete(value) = incoming.chunk(&chunk) else {
                    panic!()
                };
                value
            } else {
                let Expect::Data { incoming, .. } = &mut expected else {
                    unreachable!()
                };
                assert!(matches!(incoming.chunk(&chunk), Progress::Grant(None)));
                expected.response(data).unwrap()
            };
            assert!(
                matches!(result, Ok(Value::Data(bytes)) if bytes.as_slice() == chunk.data.as_ref())
            );
        }
    }

    #[test]
    fn file_names_use_clipboard_descriptor_rules() {
        for (path, allowed) in [
            (r"dir\file.txt", true),
            ("dir/../x", false),
            ("COM1.txt", false),
        ] {
            let files = wire::Files {
                items: vec![FileItem {
                    path: path.into(),
                    ..Default::default()
                }],
            };
            let result = Expect::Files.response(Body::Files(files)).unwrap();
            assert_eq!(result.is_ok(), allowed);
        }
    }
}
