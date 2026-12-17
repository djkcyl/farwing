//! `alacritty_terminal` VT100/xterm-256color emulator and VT input encoder.

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Processor, Rgb};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

pub(crate) const DEFAULT_BG: [u8; 3] = [15, 20, 27];
pub(crate) const DEFAULT_FG: [u8; 3] = [230, 237, 243];
pub(crate) const SELECTION_BG: [u8; 3] = [44, 88, 148];
pub(crate) const CURSOR_COLOR: [u8; 3] = [94, 179, 255];

const ANSI_PALETTE: [[u8; 3]; 16] = [
    [22, 27, 34],    // 0 Black
    [248, 81, 73],   // 1 Red
    [63, 185, 80],   // 2 Green
    [210, 153, 34],  // 3 Yellow
    [88, 166, 255],  // 4 Blue
    [188, 140, 255], // 5 Magenta
    [57, 197, 207],  // 6 Cyan
    [201, 209, 217], // 7 White
    [110, 118, 129], // 8 Bright Black
    [255, 123, 114], // 9 Bright Red
    [86, 211, 100],  // 10 Bright Green
    [227, 179, 65],  // 11 Bright Yellow
    [121, 192, 255], // 12 Bright Blue
    [210, 168, 255], // 13 Bright Magenta
    [86, 212, 221],  // 14 Bright Cyan
    [240, 246, 252], // 15 Bright White
];

#[derive(Clone, Copy)]
struct TermSize {
    columns: usize,
    screen_lines: usize,
}

impl Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.screen_lines
    }
    fn screen_lines(&self) -> usize {
        self.screen_lines
    }
    fn columns(&self) -> usize {
        self.columns
    }
}

#[derive(Default)]
struct ProxyState {
    title: Option<String>,
    pty_writes: VecDeque<Vec<u8>>,
    clipboard_store: Option<String>,
    bell_count: u64,
}

#[derive(Clone, Default)]
struct EventProxy(Arc<Mutex<ProxyState>>);

impl EventListener for EventProxy {
    fn send_event(&self, event: Event) {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match event {
            Event::Title(title) => s.title = Some(title),
            Event::ResetTitle => s.title = None,
            Event::PtyWrite(text) => {
                if !text.is_empty() {
                    s.pty_writes.push_back(text.into_bytes());
                }
            }
            Event::ClipboardStore(_, text) => s.clipboard_store = Some(text),
            Event::Bell => s.bell_count = s.bell_count.wrapping_add(1),
            _ => {}
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RenderCell {
    pub col: usize,
    pub ch: char,
    pub extra: Option<String>,
    pub fg: [u8; 3],
    pub bg: [u8; 3],
    pub underline: bool,
    pub strikeout: bool,
    pub wide: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RenderCursor {
    pub col: usize,
    pub line: usize,
    pub shape: CursorShape,
    pub visible: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct RenderFrame {
    pub rows: usize,
    pub display_offset: usize,
    pub history_size: usize,
    pub cursor: RenderCursor,
    pub rows_cells: Vec<Vec<RenderCell>>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub title: Option<String>,
}

pub(crate) struct Emulator {
    term: Term<EventProxy>,
    processor: Processor,
    proxy: EventProxy,
    cols: usize,
    rows: usize,
}

impl Emulator {
    pub(crate) fn new(cols: u16, rows: u16) -> Self {
        let cols = (cols as usize).clamp(2, 500);
        let rows = (rows as usize).clamp(1, 200);
        let proxy = EventProxy::default();
        let config = Config {
            scrolling_history: 10_000,
            ..Config::default()
        };
        let term = Term::new(
            config,
            &TermSize {
                columns: cols,
                screen_lines: rows,
            },
            proxy.clone(),
        );
        Self {
            term,
            processor: Processor::new(),
            proxy,
            cols,
            rows,
        }
    }

    pub(crate) fn cols(&self) -> u16 {
        self.cols as u16
    }

    pub(crate) fn rows(&self) -> u16 {
        self.rows as u16
    }

    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.processor.advance(&mut self.term, bytes);
    }

    pub(crate) fn resize(&mut self, cols: u16, rows: u16) -> bool {
        let cols = (cols as usize).clamp(2, 500);
        let rows = (rows as usize).clamp(1, 200);
        if cols == self.cols && rows == self.rows {
            return false;
        }
        self.cols = cols;
        self.rows = rows;
        self.term.resize(TermSize {
            columns: cols,
            screen_lines: rows,
        });
        true
    }

    pub(crate) fn scroll_delta(&mut self, lines: i32) {
        if lines != 0 {
            self.term.scroll_display(Scroll::Delta(lines));
        }
    }

    pub(crate) fn scroll_to_offset(&mut self, target_offset: usize) {
        let history = self.term.grid().history_size();
        let clamped = target_offset.min(history);
        let current = self.term.grid().display_offset();
        let delta = clamped as i32 - current as i32;
        if delta != 0 {
            self.term.scroll_display(Scroll::Delta(delta));
        }
    }

    pub(crate) fn scroll_to_bottom(&mut self) {
        if self.term.grid().display_offset() > 0 {
            self.term.scroll_display(Scroll::Bottom);
        }
    }

    #[cfg(test)]
    pub(crate) fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    pub(crate) fn history_size(&self) -> usize {
        self.term.grid().history_size()
    }

    pub(crate) fn mode(&self) -> TermMode {
        *self.term.mode()
    }

    pub(crate) fn title(&self) -> Option<String> {
        self.proxy
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .title
            .clone()
    }

    pub(crate) fn take_pty_writes(&mut self) -> Vec<Vec<u8>> {
        let mut s = self.proxy.0.lock().unwrap_or_else(|e| e.into_inner());
        s.pty_writes.drain(..).collect()
    }

    pub(crate) fn take_clipboard_store(&mut self) -> Option<String> {
        self.proxy
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clipboard_store
            .take()
    }

    pub(crate) fn start_selection(
        &mut self,
        col: usize,
        viewport_row: usize,
        kind: SelectionType,
        side: Side,
    ) {
        let point = self.viewport_to_grid_point(col, viewport_row);
        self.term.selection = Some(Selection::new(kind, point, side));
    }

    pub(crate) fn update_selection(&mut self, col: usize, viewport_row: usize, side: Side) {
        let point = self.viewport_to_grid_point(col, viewport_row);
        if let Some(sel) = self.term.selection.as_mut() {
            sel.update(point, side);
        }
    }

    pub(crate) fn clear_selection(&mut self) {
        self.term.selection.take();
    }

    pub(crate) fn selected_text(&self) -> Option<String> {
        self.term.selection_to_string().filter(|s| !s.is_empty())
    }

    pub(crate) fn clear_screen(&mut self) {
        // Feed standard clear-screen + home sequence locally so user can clear view.
        self.feed(b"\x1b[2J\x1b[H");
    }

    fn viewport_to_grid_point(&self, col: usize, viewport_row: usize) -> Point {
        let col = col.min(self.cols.saturating_sub(1));
        let row = viewport_row.min(self.rows.saturating_sub(1)) as i32;
        let offset = self.term.grid().display_offset() as i32;
        Point::new(Line(row - offset), Column(col))
    }

    pub(crate) fn render(&self) -> RenderFrame {
        let content = self.term.renderable_content();
        let display_offset = content.display_offset;
        let history_size = self.term.grid().history_size();
        let selection = content.selection;
        let colors = content.colors;
        let mode = content.mode;

        let mut rows_cells: Vec<Vec<RenderCell>> = vec![Vec::new(); self.rows];
        for indexed in content.display_iter {
            let vp_line = indexed.point.line.0 + display_offset as i32;
            if vp_line < 0 || vp_line as usize >= self.rows {
                continue;
            }
            let row_idx = vp_line as usize;
            let col_idx = indexed.point.column.0;
            let cell = indexed.cell;
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER)
                || cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }

            let mut fg = resolve_color(cell.fg, colors, true);
            let mut bg = resolve_color(cell.bg, colors, false);
            if cell.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if cell.flags.contains(Flags::DIM) {
                fg = [
                    ((fg[0] as u16) * 2 / 3) as u8,
                    ((fg[1] as u16) * 2 / 3) as u8,
                    ((fg[2] as u16) * 2 / 3) as u8,
                ];
            }
            if cell.flags.contains(Flags::BOLD) {
                if let Color::Named(named) = cell.fg {
                    if let Some(bright) = brighten_named(named) {
                        fg = resolve_color(Color::Named(bright), colors, true);
                    }
                }
            }
            let selected = selection.is_some_and(|range| range.contains(indexed.point));
            if selected {
                bg = SELECTION_BG;
            }
            let hidden = cell.flags.contains(Flags::HIDDEN);
            let ch = if hidden { ' ' } else { cell.c };
            let extra = if hidden {
                None
            } else {
                cell.zerowidth()
                    .filter(|zw| !zw.is_empty())
                    .map(|zw| zw.iter().collect::<String>())
            };

            // Skip completely empty default cells to keep rendering fast.
            if ch == ' '
                && extra.is_none()
                && bg == DEFAULT_BG
                && !selected
                && !cell.flags.contains(Flags::UNDERLINE)
                && !cell.flags.contains(Flags::STRIKEOUT)
            {
                continue;
            }

            rows_cells[row_idx].push(RenderCell {
                col: col_idx,
                ch,
                extra,
                fg,
                bg,
                underline: cell.flags.intersects(
                    Flags::UNDERLINE
                        | Flags::DOUBLE_UNDERLINE
                        | Flags::UNDERCURL
                        | Flags::DOTTED_UNDERLINE
                        | Flags::DASHED_UNDERLINE,
                ),
                strikeout: cell.flags.contains(Flags::STRIKEOUT),
                wide: cell.flags.contains(Flags::WIDE_CHAR),
            });
        }

        let cursor_vp_line = content.cursor.point.line.0 + display_offset as i32;
        let cursor_visible = mode.contains(TermMode::SHOW_CURSOR)
            && content.cursor.shape != CursorShape::Hidden
            && cursor_vp_line >= 0
            && (cursor_vp_line as usize) < self.rows;
        let cursor = RenderCursor {
            col: content.cursor.point.column.0,
            line: cursor_vp_line.max(0) as usize,
            shape: content.cursor.shape,
            visible: cursor_visible,
        };

        RenderFrame {
            rows: self.rows,
            display_offset,
            history_size,
            cursor,
            rows_cells,
            title: self.title(),
        }
    }
}

fn brighten_named(named: NamedColor) -> Option<NamedColor> {
    Some(match named {
        NamedColor::Black => NamedColor::BrightBlack,
        NamedColor::Red => NamedColor::BrightRed,
        NamedColor::Green => NamedColor::BrightGreen,
        NamedColor::Yellow => NamedColor::BrightYellow,
        NamedColor::Blue => NamedColor::BrightBlue,
        NamedColor::Magenta => NamedColor::BrightMagenta,
        NamedColor::Cyan => NamedColor::BrightCyan,
        NamedColor::White => NamedColor::BrightWhite,
        _ => return None,
    })
}

fn resolve_color(color: Color, colors: &alacritty_terminal::term::color::Colors, is_fg: bool) -> [u8; 3] {
    match color {
        Color::Spec(Rgb { r, g, b }) => [r, g, b],
        Color::Indexed(idx) => {
            if let Some(Rgb { r, g, b }) = colors[idx as usize] {
                return [r, g, b];
            }
            indexed_256(idx)
        }
        Color::Named(named) => {
            if let Some(Rgb { r, g, b }) = colors[named] {
                return [r, g, b];
            }
            match named {
                NamedColor::Black => ANSI_PALETTE[0],
                NamedColor::Red => ANSI_PALETTE[1],
                NamedColor::Green => ANSI_PALETTE[2],
                NamedColor::Yellow => ANSI_PALETTE[3],
                NamedColor::Blue => ANSI_PALETTE[4],
                NamedColor::Magenta => ANSI_PALETTE[5],
                NamedColor::Cyan => ANSI_PALETTE[6],
                NamedColor::White => ANSI_PALETTE[7],
                NamedColor::BrightBlack => ANSI_PALETTE[8],
                NamedColor::BrightRed => ANSI_PALETTE[9],
                NamedColor::BrightGreen => ANSI_PALETTE[10],
                NamedColor::BrightYellow => ANSI_PALETTE[11],
                NamedColor::BrightBlue => ANSI_PALETTE[12],
                NamedColor::BrightMagenta => ANSI_PALETTE[13],
                NamedColor::BrightCyan => ANSI_PALETTE[14],
                NamedColor::BrightWhite => ANSI_PALETTE[15],
                NamedColor::Foreground | NamedColor::BrightForeground => DEFAULT_FG,
                NamedColor::DimForeground => [160, 170, 180],
                NamedColor::Background => DEFAULT_BG,
                NamedColor::Cursor => CURSOR_COLOR,
                NamedColor::DimBlack => [16, 20, 25],
                NamedColor::DimRed => [180, 58, 52],
                NamedColor::DimGreen => [46, 138, 60],
                NamedColor::DimYellow => [160, 115, 25],
                NamedColor::DimBlue => [64, 122, 192],
                NamedColor::DimMagenta => [140, 102, 192],
                NamedColor::DimCyan => [42, 148, 156],
                NamedColor::DimWhite => [150, 158, 166],
            }
            .pipe(|c| {
                let _ = is_fg;
                c
            })
        }
    }
}

trait PipeExt: Sized {
    fn pipe<R>(self, f: impl FnOnce(Self) -> R) -> R {
        f(self)
    }
}
impl<T> PipeExt for T {}

fn indexed_256(idx: u8) -> [u8; 3] {
    if idx < 16 {
        return ANSI_PALETTE[idx as usize];
    }
    if idx < 232 {
        let v = idx - 16;
        let r = v / 36;
        let g = (v % 36) / 6;
        let b = v % 6;
        let map = |c: u8| if c == 0 { 0 } else { 55 + c * 40 };
        return [map(r), map(g), map(b)];
    }
    let gray = 8 + (idx - 232) * 10;
    [gray, gray, gray]
}

fn xterm_modifier(mods: egui::Modifiers) -> u8 {
    1 + u8::from(mods.shift) + 2 * u8::from(mods.alt) + 4 * u8::from(mods.ctrl)
}

pub(crate) fn encode_paste(text: &str, mode: TermMode) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    if mode.contains(TermMode::BRACKETED_PASTE) {
        let mut out = Vec::with_capacity(normalized.len() + 12);
        out.extend_from_slice(b"\x1b[200~");
        out.extend_from_slice(normalized.as_bytes());
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        normalized.into_bytes()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MouseEventKind {
    Press,
    Release,
    Motion,
}

/// Encodes a terminal mouse event (SGR 1006, X10/normal, or alternate-scroll wheel fallback).
pub(crate) fn encode_mouse(
    button: MouseButton,
    kind: MouseEventKind,
    col: usize,
    row: usize,
    mods: egui::Modifiers,
    mode: TermMode,
) -> Option<Vec<u8>> {
    let mouse_active = mode.intersects(TermMode::MOUSE_MODE);

    // Wheel fallback in Alternate Screen when mouse tracking is off.
    if matches!(button, MouseButton::WheelUp | MouseButton::WheelDown) && !mouse_active {
        if mode.contains(TermMode::ALT_SCREEN) && mode.contains(TermMode::ALTERNATE_SCROLL) {
            let code = if button == MouseButton::WheelUp { 'A' } else { 'B' };
            let seq = encode_cursor_key(code, mode.contains(TermMode::APP_CURSOR), 1);
            let mut out = Vec::with_capacity(seq.len() * 3);
            for _ in 0..3 {
                out.extend_from_slice(&seq);
            }
            return Some(out);
        }
        return None;
    }

    if !mouse_active {
        return None;
    }

    match kind {
        MouseEventKind::Motion => {
            let wants_drag = mode.contains(TermMode::MOUSE_DRAG) && button != MouseButton::None;
            let wants_all = mode.contains(TermMode::MOUSE_MOTION);
            if !wants_drag && !wants_all {
                return None;
            }
        }
        MouseEventKind::Press | MouseEventKind::Release => {
            if button == MouseButton::None {
                return None;
            }
        }
    }

    let mut cb: u8 = match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        MouseButton::None => 3,
        MouseButton::WheelUp => 64,
        MouseButton::WheelDown => 65,
    };
    if kind == MouseEventKind::Motion {
        cb |= 32;
    }
    if mods.shift {
        cb |= 4;
    }
    if mods.alt {
        cb |= 8;
    }
    if mods.ctrl {
        cb |= 16;
    }

    if mode.contains(TermMode::SGR_MOUSE) {
        let suffix = if kind == MouseEventKind::Release {
            'm'
        } else {
            'M'
        };
        return Some(format!("\x1b[<{cb};{};{}{suffix}", col + 1, row + 1).into_bytes());
    }

    // X10 / normal encoding (coordinates clamped to 1..=223).
    if col >= 223 || row >= 223 {
        return None;
    }
    let x10_cb = if kind == MouseEventKind::Release {
        (cb & !3) | 3
    } else {
        cb
    };
    Some(vec![
        0x1B,
        b'[',
        b'M',
        x10_cb.saturating_add(32),
        (col as u8).saturating_add(33),
        (row as u8).saturating_add(33),
    ])
}

/// Encodes an egui key press into VT/xterm escape bytes (returns `None` if text
/// event should handle ordinary printable characters instead).
pub(crate) fn encode_key(
    key: egui::Key,
    mods: egui::Modifiers,
    mode: TermMode,
) -> Option<Vec<u8>> {
    use egui::Key;
    let app_cursor = mode.contains(TermMode::APP_CURSOR);
    let m = xterm_modifier(mods);

    // Ctrl+Letter (without Alt) -> C0 control codes 0x01..0x1A.
    if mods.ctrl && !mods.alt && !mods.shift {
        if let Some(ctrl_byte) = ctrl_key_byte(key) {
            return Some(vec![ctrl_byte]);
        }
    }

    // Alt+Letter (without Ctrl) -> ESC + lowercase/uppercase letter.
    if mods.alt && !mods.ctrl {
        if let Some(ch) = key_ascii_letter(key, mods.shift) {
            return Some(vec![0x1B, ch]);
        }
    }

    match key {
        Key::Enter => Some(if mods.alt { b"\x1b\r".to_vec() } else { b"\r".to_vec() }),
        Key::Backspace => {
            if mods.ctrl {
                Some(vec![0x08])
            } else if mods.alt {
                Some(vec![0x1B, 0x7F])
            } else {
                Some(vec![0x7F])
            }
        }
        Key::Tab => {
            if mods.shift {
                Some(b"\x1b[Z".to_vec())
            } else {
                Some(b"\t".to_vec())
            }
        }
        Key::Escape => Some(vec![0x1B]),
        Key::ArrowUp => Some(encode_cursor_key('A', app_cursor, m)),
        Key::ArrowDown => Some(encode_cursor_key('B', app_cursor, m)),
        Key::ArrowRight => Some(encode_cursor_key('C', app_cursor, m)),
        Key::ArrowLeft => Some(encode_cursor_key('D', app_cursor, m)),
        Key::Home => Some(encode_cursor_key('H', app_cursor, m)),
        Key::End => Some(encode_cursor_key('F', app_cursor, m)),
        Key::Insert => Some(encode_tilde_key(2, m)),
        Key::Delete => Some(encode_tilde_key(3, m)),
        Key::PageUp => Some(encode_tilde_key(5, m)),
        Key::PageDown => Some(encode_tilde_key(6, m)),
        Key::F1 => Some(encode_ss3_or_csi('P', m)),
        Key::F2 => Some(encode_ss3_or_csi('Q', m)),
        Key::F3 => Some(encode_ss3_or_csi('R', m)),
        Key::F4 => Some(encode_ss3_or_csi('S', m)),
        Key::F5 => Some(encode_tilde_key(15, m)),
        Key::F6 => Some(encode_tilde_key(17, m)),
        Key::F7 => Some(encode_tilde_key(18, m)),
        Key::F8 => Some(encode_tilde_key(19, m)),
        Key::F9 => Some(encode_tilde_key(20, m)),
        Key::F10 => Some(encode_tilde_key(21, m)),
        Key::F11 => Some(encode_tilde_key(23, m)),
        Key::F12 => Some(encode_tilde_key(24, m)),
        Key::Space if mods.ctrl => Some(vec![0x00]),
        _ => None,
    }
}

fn encode_cursor_key(code: char, app_cursor: bool, m: u8) -> Vec<u8> {
    if m > 1 {
        format!("\x1b[1;{m}{code}").into_bytes()
    } else if app_cursor {
        format!("\x1bO{code}").into_bytes()
    } else {
        format!("\x1b[{code}").into_bytes()
    }
}

fn encode_ss3_or_csi(code: char, m: u8) -> Vec<u8> {
    if m > 1 {
        format!("\x1b[1;{m}{code}").into_bytes()
    } else {
        format!("\x1bO{code}").into_bytes()
    }
}

fn encode_tilde_key(num: u8, m: u8) -> Vec<u8> {
    if m > 1 {
        format!("\x1b[{num};{m}~").into_bytes()
    } else {
        format!("\x1b[{num}~").into_bytes()
    }
}

fn ctrl_key_byte(key: egui::Key) -> Option<u8> {
    use egui::Key;
    Some(match key {
        Key::A => 0x01,
        Key::B => 0x02,
        Key::C => 0x03,
        Key::D => 0x04,
        Key::E => 0x05,
        Key::F => 0x06,
        Key::G => 0x07,
        Key::H => 0x08,
        Key::I => 0x09,
        Key::J => 0x0A,
        Key::K => 0x0B,
        Key::L => 0x0C,
        Key::M => 0x0D,
        Key::N => 0x0E,
        Key::O => 0x0F,
        Key::P => 0x10,
        Key::Q => 0x11,
        Key::R => 0x12,
        Key::S => 0x13,
        Key::T => 0x14,
        Key::U => 0x15,
        Key::V => 0x16,
        Key::W => 0x17,
        Key::X => 0x18,
        Key::Y => 0x19,
        Key::Z => 0x1A,
        Key::OpenBracket => 0x1B,
        Key::Backslash => 0x1C,
        Key::CloseBracket => 0x1D,
        Key::Minus => 0x1F,
        _ => return None,
    })
}

fn key_ascii_letter(key: egui::Key, shift: bool) -> Option<u8> {
    use egui::Key;
    let lower = match key {
        Key::A => b'a',
        Key::B => b'b',
        Key::C => b'c',
        Key::D => b'd',
        Key::E => b'e',
        Key::F => b'f',
        Key::G => b'g',
        Key::H => b'h',
        Key::I => b'i',
        Key::J => b'j',
        Key::K => b'k',
        Key::L => b'l',
        Key::M => b'm',
        Key::N => b'n',
        Key::O => b'o',
        Key::P => b'p',
        Key::Q => b'q',
        Key::R => b'r',
        Key::S => b's',
        Key::T => b't',
        Key::U => b'u',
        Key::V => b'v',
        Key::W => b'w',
        Key::X => b'x',
        Key::Y => b'y',
        Key::Z => b'z',
        _ => return None,
    };
    Some(if shift { lower.to_ascii_uppercase() } else { lower })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emulator_parses_ansi_truecolor_and_title() {
        let mut emu = Emulator::new(80, 24);
        emu.feed(b"\x1b]0;Remote Shell\x07\x1b[38;2;10;20;30mHi\x1b[0m");
        let frame = emu.render();
        assert_eq!(frame.title.as_deref(), Some("Remote Shell"));
        assert_eq!(frame.rows_cells[0].len(), 2);
        assert_eq!(frame.rows_cells[0][0].ch, 'H');
        assert_eq!(frame.rows_cells[0][0].fg, [10, 20, 30]);
        assert_eq!(frame.rows_cells[0][1].ch, 'i');
    }

    #[test]
    fn key_and_bracketed_paste_encoding() {
        assert_eq!(
            encode_key(egui::Key::ArrowUp, egui::Modifiers::NONE, TermMode::NONE),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            encode_key(
                egui::Key::ArrowUp,
                egui::Modifiers::NONE,
                TermMode::APP_CURSOR
            ),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            encode_key(egui::Key::C, egui::Modifiers::CTRL, TermMode::NONE),
            Some(vec![0x03])
        );
        assert_eq!(
            encode_paste("a\r\nb", TermMode::BRACKETED_PASTE),
            b"\x1b[200~a\rb\x1b[201~".to_vec()
        );
    }

    #[test]
    fn mouse_sgr_and_alt_scroll_encoding() {
        let sgr_mode = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        assert_eq!(
            encode_mouse(
                MouseButton::WheelUp,
                MouseEventKind::Press,
                9,
                4,
                egui::Modifiers::NONE,
                sgr_mode
            ),
            Some(b"\x1b[<64;10;5M".to_vec())
        );
        assert_eq!(
            encode_mouse(
                MouseButton::WheelDown,
                MouseEventKind::Press,
                0,
                0,
                egui::Modifiers::NONE,
                sgr_mode
            ),
            Some(b"\x1b[<65;1;1M".to_vec())
        );
        assert_eq!(
            encode_mouse(
                MouseButton::Left,
                MouseEventKind::Press,
                3,
                2,
                egui::Modifiers::NONE,
                sgr_mode
            ),
            Some(b"\x1b[<0;4;3M".to_vec())
        );
        assert_eq!(
            encode_mouse(
                MouseButton::Left,
                MouseEventKind::Release,
                3,
                2,
                egui::Modifiers::NONE,
                sgr_mode
            ),
            Some(b"\x1b[<0;4;3m".to_vec())
        );
        // Alt-screen wheel fallback sends 3x cursor keys.
        let alt_mode = TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL | TermMode::APP_CURSOR;
        assert_eq!(
            encode_mouse(
                MouseButton::WheelUp,
                MouseEventKind::Press,
                0,
                0,
                egui::Modifiers::NONE,
                alt_mode
            ),
            Some(b"\x1bOA\x1bOA\x1bOA".to_vec())
        );
    }

    #[test]
    fn primary_screen_scrollback_and_offset() {
        let mut emu = Emulator::new(40, 10);
        for i in 1..=40 {
            emu.feed(format!("line {i}\r\n").as_bytes());
        }
        assert!(emu.history_size() >= 25);
        assert_eq!(emu.display_offset(), 0);
        emu.scroll_to_offset(15);
        assert_eq!(emu.display_offset(), 15);
        emu.scroll_to_bottom();
        assert_eq!(emu.display_offset(), 0);
    }
}
