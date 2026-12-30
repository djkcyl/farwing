//! Native X11 CLIPBOARD selection. Watching and owning use separate X clients so
//! a slow conversion cannot keep the owner from answering paste requests.

use std::{
    collections::{HashMap, HashSet},
    io,
    os::fd::AsRawFd,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use tokio::sync::watch::Sender;
use x11rb::{
    COPY_DEPTH_FROM_PARENT, COPY_FROM_PARENT, CURRENT_TIME, NONE,
    connection::Connection,
    cookie::VoidCookie,
    errors::ReplyError,
    protocol::{
        Event,
        xfixes::{ConnectionExt as _, SelectionEventMask},
        xproto::{
            Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux,
            EventMask, PropMode, Property, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent,
            SelectionRequestEvent, Timestamp, Window, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

use super::{DesktopChange, MAX_DATA, REMOTE_MIME, SECRET_MIME, wants};

const MAX_TARGETS: usize = 1024;
const MAX_TRANSFERS: usize = 16;
const CHUNK: usize = 256 * 1024;
const IDLE_TIMEOUT: Duration = Duration::from_secs(4);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(20);

x11rb::atom_manager! {
    Atoms: AtomCookies {
        CLIPBOARD,
        TARGETS,
        TIMESTAMP,
        MULTIPLE,
        SAVE_TARGETS,
        INCR,
        UTF8_STRING,
        UTF8_MIME: b"text/plain;charset=utf-8",
        UTF8_MIME_UPPER: b"text/plain;charset=UTF-8",
        TEXT_PLAIN: b"text/plain",
        TEXT,
        REMOTE: REMOTE_MIME.as_bytes(),
        SECRET: SECRET_MIME.as_bytes(),
        FARWING_CLIPBOARD_OWNER,
        FARWING_CLIPBOARD_DATA,
    }
}

struct X11 {
    conn: RustConnection,
    root: Window,
    window: Window,
    atoms: Atoms,
}

impl X11 {
    fn connect() -> Result<Self> {
        let (conn, screen) = x11rb::connect(None).context("connect to X11 clipboard server")?;
        let root = conn.setup().roots[screen].root;
        let atoms = Atoms::new(&conn)?.reply()?;
        let window = Self::create_window(&conn, root)?;
        Ok(Self {
            conn,
            root,
            window,
            atoms,
        })
    }

    fn create_window(conn: &RustConnection, root: Window) -> Result<Window> {
        let window = conn.generate_id()?;
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::COPY_FROM_PARENT,
            COPY_FROM_PARENT,
            &CreateWindowAux::new()
                .event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY),
        )?
        .check()?;
        Ok(window)
    }

    fn owner(&self) -> Result<Window> {
        Ok(self
            .conn
            .get_selection_owner(self.atoms.CLIPBOARD)?
            .reply()?
            .owner)
    }
}

// x11rb's poll drains its own buffered events first. Use the socket only to
// sleep until more data arrives, keeping stalled peers bounded without polling.
fn next_event(conn: &RustConnection, deadline: Instant) -> Result<Option<Event>> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        if let Some(event) = conn.poll_for_event()? {
            return Ok(Some(event));
        }
        let mut fd = libc::pollfd {
            fd: conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout = (left.as_millis() + 1).min(i32::MAX as u128) as i32;
        // SAFETY: `fd` points to one initialized pollfd for the duration of the call.
        if unsafe { libc::poll(&mut fd, 1, timeout) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Selection {
    owner: Window,
    time: Timestamp,
}

struct Watcher {
    x: X11,
    pending: Option<Selection>,
}

pub(super) fn paste_image() -> Result<Option<Vec<u8>>> {
    let x = X11::connect()?;
    if x.owner()? == NONE {
        return Ok(None);
    }
    let mut read = SelectionRead {
        window: x.window,
        watcher: &mut Watcher { x, pending: None },
        time: CURRENT_TIME,
        deadline: Instant::now() + SNAPSHOT_TIMEOUT,
    };
    let targets = read.targets()?;
    if targets.contains(&read.watcher.x.atoms.SECRET) {
        return Ok(None);
    }
    let conn = &read.watcher.x.conn;
    for mime in super::IMAGE_TYPES {
        let target = conn.intern_atom(true, mime.as_bytes())?.reply()?.atom;
        if target != NONE && targets.contains(&target) {
            return read.convert(target, target, 8, MAX_DATA).map(Some);
        }
    }
    Ok(None)
}

pub(super) fn watch(changes: Sender<Arc<DesktopChange>>) -> Result<()> {
    let x = X11::connect()?;
    let version = x.conn.xfixes_query_version(2, 0)?.reply()?;
    ensure!(version.major_version >= 2, "X11 clipboard needs XFixes 2");
    x.conn
        .xfixes_select_selection_input(
            x.window,
            x.atoms.CLIPBOARD,
            SelectionEventMask::SET_SELECTION_OWNER
                | SelectionEventMask::SELECTION_WINDOW_DESTROY
                | SelectionEventMask::SELECTION_CLIENT_CLOSE,
        )?
        .check()?;
    changes.send_replace(Arc::new(DesktopChange::Suppressed));
    let mut watcher = Watcher { x, pending: None };
    while !changes.is_closed() {
        watcher.drain_events()?;
        let Some(selection) = watcher.pending.take() else {
            if let Some(event) =
                next_event(&watcher.x.conn, Instant::now() + Duration::from_secs(1))?
            {
                watcher.note_change(&event);
            }
            continue;
        };
        changes.send_replace(Arc::new(DesktopChange::Suppressed));
        let result = watcher.snapshot(selection);
        let owner = watcher.x.owner()?;
        // The owner query flushes any earlier XFixes events. Check them even
        // when the owner ID is unchanged: applications reassert on each copy.
        watcher.drain_events()?;
        if watcher.pending.is_some() {
            continue;
        }
        if owner != selection.owner {
            watcher.pending = Some(Selection {
                owner,
                time: CURRENT_TIME,
            });
            continue;
        }
        let change =
            result.unwrap_or_else(|error| DesktopChange::Unavailable(format!("{error:#}")));
        if changes.send(Arc::new(change)).is_err() {
            break;
        }
    }
    Ok(())
}

impl Watcher {
    fn note_change(&mut self, event: &Event) {
        if let Event::XfixesSelectionNotify(event) = event
            && event.response_type & 0x80 == 0
            && event.window == self.x.window
            && event.selection == self.x.atoms.CLIPBOARD
        {
            self.pending = Some(Selection {
                owner: event.owner,
                time: event.timestamp,
            });
        }
    }

    fn drain_events(&mut self) -> Result<()> {
        while let Some(event) = self.x.conn.poll_for_event()? {
            self.note_change(&event);
        }
        Ok(())
    }

    fn snapshot(&mut self, selection: Selection) -> Result<DesktopChange> {
        if selection.owner == NONE {
            return Ok(DesktopChange::Local(Vec::new()));
        }
        let own = self
            .x
            .conn
            .get_property(
                false,
                selection.owner,
                self.x.atoms.FARWING_CLIPBOARD_OWNER,
                AtomEnum::CARDINAL,
                0,
                1,
            )?
            .reply()?;
        if own.bytes_after == 0 && own.value32().is_some_and(|value| value.eq([1])) {
            return Ok(DesktopChange::Suppressed);
        }
        // A timed-out sender may still write to our property. Destroy its
        // requestor window before trying another generation.
        let window = X11::create_window(&self.x.conn, self.x.root)?;
        let result = self.read_formats(window, selection);
        self.x.conn.destroy_window(window)?.check()?;
        result
    }

    fn read_formats(&mut self, window: Window, selection: Selection) -> Result<DesktopChange> {
        let atoms = self.x.atoms;
        let deadline = Instant::now() + SNAPSHOT_TIMEOUT;
        let mut read = SelectionRead {
            watcher: self,
            window,
            time: selection.time,
            deadline,
        };
        let targets = read.targets()?;
        // KDE uses `secret`. An advertised but unreadable or unknown hint
        // must also fail closed, so there is no need to read its value.
        if targets.contains(&atoms.REMOTE) || targets.contains(&atoms.SECRET) {
            return Ok(DesktopChange::Suppressed);
        }
        // Some owners advertise equivalent text targets but only answer the
        // canonical UTF8_STRING request. Read it once when offered.
        let utf8 = targets.contains(&atoms.UTF8_STRING);
        let mut seen = HashSet::new();
        let mut formats = Vec::new();
        let mut left = MAX_DATA;
        for target in targets {
            if [
                atoms.TARGETS,
                atoms.TIMESTAMP,
                atoms.MULTIPLE,
                atoms.SAVE_TARGETS,
            ]
            .contains(&target)
                || !seen.insert(target)
            {
                continue;
            }
            if utf8 && [atoms.UTF8_MIME, atoms.UTF8_MIME_UPPER, atoms.TEXT_PLAIN].contains(&target)
            {
                continue;
            }
            let name = read.watcher.x.conn.get_atom_name(target)?.reply()?.name;
            let Ok(name) = String::from_utf8(name) else {
                continue;
            };
            if !wants(&name) {
                continue;
            }
            let bytes = read
                .convert(target, target, 8, left)
                .with_context(|| format!("read X11 clipboard target {name}"))?;
            left -= bytes.len();
            formats.push((name, bytes));
        }
        if formats.is_empty() && !seen.is_empty() {
            return Ok(DesktopChange::Suppressed);
        }
        Ok(DesktopChange::Local(formats))
    }
}

struct SelectionRead<'a> {
    watcher: &'a mut Watcher,
    window: Window,
    time: Timestamp,
    deadline: Instant,
}

impl SelectionRead<'_> {
    fn targets(&mut self) -> Result<Vec<Atom>> {
        let target = self.watcher.x.atoms.TARGETS;
        let bytes = self.convert(target, AtomEnum::ATOM.into(), 32, MAX_TARGETS * 4)?;
        Ok(bytes
            .chunks_exact(4)
            .map(|bytes| Atom::from_ne_bytes(bytes.try_into().expect("four-byte atom")))
            .collect())
    }

    fn wait<T>(&mut self, matches: impl Fn(Event) -> Option<T>) -> Result<T> {
        let deadline = self.deadline.min(Instant::now() + IDLE_TIMEOUT);
        while let Some(event) = next_event(&self.watcher.x.conn, deadline)? {
            self.watcher.note_change(&event);
            ensure!(
                self.watcher.pending.is_none(),
                "X11 clipboard changed during conversion"
            );
            if let Some(value) = matches(event) {
                return Ok(value);
            }
        }
        bail!("X11 clipboard conversion timed out")
    }

    fn convert(&mut self, target: Atom, kind: Atom, format: u8, limit: usize) -> Result<Vec<u8>> {
        let window = self.window;
        let time = self.time;
        let atoms = self.watcher.x.atoms;
        let property = atoms.FARWING_CLIPBOARD_DATA;
        self.watcher
            .x
            .conn
            .convert_selection(window, atoms.CLIPBOARD, target, property, time)?
            .check()?;
        let reply = self.wait(|event| match event {
            Event::SelectionNotify(event)
                if event.requestor == window
                    && event.selection == atoms.CLIPBOARD
                    && event.target == target
                    && event.time == time =>
            {
                Some(event)
            }
            _ => None,
        })?;
        ensure!(
            reply.property != NONE,
            "X11 clipboard owner refused the target"
        );
        ensure!(
            reply.property == property,
            "X11 clipboard conversion returned an unexpected property"
        );
        let head = self
            .watcher
            .x
            .conn
            .get_property(false, window, property, AtomEnum::ANY, 0, 1)?
            .reply()?;
        if head.type_ != atoms.INCR {
            return self.read_property(kind, format, limit);
        }
        ensure!(
            head.bytes_after == 0 && head.value_len == 1,
            "invalid X11 INCR header"
        );
        let minimum = head
            .value32()
            .and_then(|mut value| value.next())
            .context("invalid X11 INCR header")? as usize;
        ensure!(minimum <= limit, "X11 clipboard exceeds the data limit");
        self.watcher
            .x
            .conn
            .delete_property(window, property)?
            .check()?;
        let mut out = Vec::new();
        loop {
            self.wait(|event| {
                matches!(event, Event::PropertyNotify(event)
                if event.window == window && event.atom == property
                    && event.state == Property::NEW_VALUE)
                .then_some(())
            })?;
            let chunk = self.read_property(kind, format, limit - out.len())?;
            if chunk.is_empty() {
                ensure!(out.len() >= minimum, "truncated X11 INCR transfer");
                return Ok(out);
            }
            out.extend_from_slice(&chunk);
        }
    }

    fn read_property(&self, kind: Atom, format: u8, limit: usize) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            ensure!(
                Instant::now() < self.deadline,
                "X11 clipboard conversion timed out"
            );
            let reply = self
                .watcher
                .x
                .conn
                .get_property(
                    true,
                    self.window,
                    self.watcher.x.atoms.FARWING_CLIPBOARD_DATA,
                    AtomEnum::ANY,
                    (out.len() / 4) as u32,
                    (limit - out.len()).min(CHUNK).div_ceil(4) as u32,
                )?
                .reply()?;
            ensure!(
                reply.type_ == kind && reply.format == format,
                "invalid X11 clipboard property"
            );
            let left = limit - out.len();
            ensure!(
                reply.value.len() <= left && reply.bytes_after as usize <= left - reply.value.len(),
                "X11 clipboard exceeds the data limit"
            );
            if out.is_empty() && reply.bytes_after == 0 {
                return Ok(reply.value);
            }
            ensure!(
                !reply.value.is_empty() && (reply.bytes_after == 0 || reply.value.len() % 4 == 0),
                "invalid X11 clipboard property length"
            );
            out.extend_from_slice(&reply.value);
            if reply.bytes_after == 0 {
                return Ok(out);
            }
        }
    }
}

pub(super) fn publish(formats: Vec<(String, Vec<u8>)>) -> Result<()> {
    let (ready, wait) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("x11-clipboard-owner".into())
        .spawn(move || {
            let result = Publisher::new(formats);
            match result {
                Ok(mut publisher) => {
                    if ready.send(Ok(())).is_ok()
                        && let Err(error) = publisher.serve()
                    {
                        tracing::warn!(%error, "X11 clipboard owner stopped");
                    }
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                }
            }
        })?;
    wait.recv()
        .context("X11 clipboard owner stopped before acquiring selection")?
}

#[derive(Clone)]
struct Payload {
    kind: Atom,
    bytes: Arc<Vec<u8>>,
}

struct Outgoing {
    data: Payload,
    offset: usize,
    deadline: Instant,
}

type RequestProperty = (Window, Atom);

struct Publisher {
    x: X11,
    active: bool,
    timestamp: Timestamp,
    targets: Vec<(Atom, Payload)>,
    chunk: usize,
    transfers: HashMap<RequestProperty, Outgoing>,
}

impl Publisher {
    fn new(formats: Vec<(String, Vec<u8>)>) -> Result<Self> {
        ensure!(
            formats.len() <= MAX_TARGETS,
            "too many X11 clipboard targets"
        );
        let x = X11::connect()?;
        let atoms = x.atoms;
        let mut targets: Vec<(Atom, Payload)> = Vec::new();
        let mut total = 0;
        for (name, bytes) in formats {
            ensure!(
                !name.is_empty() && name.len() <= u16::MAX as usize,
                "invalid X11 clipboard target"
            );
            ensure!(
                bytes.len() <= MAX_DATA - total,
                "X11 clipboard exceeds the data limit"
            );
            let target = x.conn.intern_atom(false, name.as_bytes())?.reply()?.atom;
            ensure!(
                ![
                    atoms.TARGETS,
                    atoms.TIMESTAMP,
                    atoms.MULTIPLE,
                    atoms.SAVE_TARGETS,
                    atoms.INCR
                ]
                .contains(&target)
                    && !targets.iter().any(|(atom, _)| *atom == target),
                "invalid X11 clipboard target"
            );
            total += bytes.len();
            targets.push((
                target,
                Payload {
                    kind: target,
                    bytes: Arc::new(bytes),
                },
            ));
        }
        let utf8_aliases = [
            atoms.UTF8_MIME,
            atoms.UTF8_MIME_UPPER,
            atoms.UTF8_STRING,
            atoms.TEXT_PLAIN,
        ];
        if let Some(bytes) = utf8_aliases.iter().find_map(|alias| {
            targets
                .iter()
                .find(|(atom, data)| atom == alias && std::str::from_utf8(&data.bytes).is_ok())
                .map(|(_, data)| Arc::clone(&data.bytes))
        }) {
            for target in [
                atoms.UTF8_STRING,
                atoms.UTF8_MIME,
                atoms.UTF8_MIME_UPPER,
                atoms.TEXT_PLAIN,
                atoms.TEXT,
            ] {
                if !targets.iter().any(|(atom, _)| *atom == target) {
                    let kind = if target == atoms.TEXT {
                        atoms.UTF8_STRING
                    } else {
                        target
                    };
                    targets.push((
                        target,
                        Payload {
                            kind,
                            bytes: Arc::clone(&bytes),
                        },
                    ));
                }
            }
        }
        ensure!(
            targets.len() + 2 <= MAX_TARGETS,
            "too many X11 clipboard targets"
        );
        // Leave space for ChangeProperty headers under the core X11 limit,
        // even when BIG-REQUESTS is unavailable.
        let max_request = usize::from(x.conn.setup().maximum_request_length) * 4;
        let chunk = max_request.saturating_sub(64).min(CHUNK);
        ensure!(
            chunk >= MAX_TARGETS * 4,
            "X11 request limit too small for clipboard targets"
        );
        x.conn
            .change_property32(
                PropMode::REPLACE,
                x.window,
                atoms.FARWING_CLIPBOARD_OWNER,
                AtomEnum::CARDINAL,
                &[1],
            )?
            .check()?;
        let deadline = Instant::now() + IDLE_TIMEOUT;
        let timestamp = loop {
            match next_event(&x.conn, deadline)? {
                Some(Event::PropertyNotify(event))
                    if event.window == x.window
                        && event.atom == atoms.FARWING_CLIPBOARD_OWNER
                        && event.state == Property::NEW_VALUE =>
                {
                    break event.time;
                }
                Some(_) => {}
                None => bail!("could not obtain an X11 clipboard timestamp"),
            }
        };
        x.conn
            .set_selection_owner(x.window, atoms.CLIPBOARD, timestamp)?
            .check()?;
        ensure!(
            x.owner()? == x.window,
            "could not acquire X11 clipboard selection"
        );
        Ok(Self {
            x,
            active: true,
            timestamp,
            targets,
            chunk,
            transfers: HashMap::new(),
        })
    }

    fn serve(&mut self) -> Result<()> {
        while self.active || !self.transfers.is_empty() {
            let event =
                if let Some(deadline) = self.transfers.values().map(|item| item.deadline).min() {
                    next_event(&self.x.conn, deadline)?
                } else {
                    Some(self.x.conn.wait_for_event()?)
                };
            match event {
                Some(Event::SelectionRequest(event)) => self.request(event)?,
                Some(Event::SelectionClear(event))
                    if event.owner == self.x.window
                        && event.selection == self.x.atoms.CLIPBOARD =>
                {
                    self.active = false
                }
                Some(Event::DestroyNotify(event)) if event.window == self.x.window => {
                    self.active = false
                }
                Some(Event::DestroyNotify(event)) => self
                    .transfers
                    .retain(|(window, _), _| *window != event.window),
                Some(Event::PropertyNotify(event)) if event.state == Property::DELETE => {
                    self.advance((event.window, event.atom))?;
                }
                None => {
                    let now = Instant::now();
                    let expired: Vec<_> = self
                        .transfers
                        .iter()
                        .filter_map(|(key, item)| (item.deadline <= now).then_some(*key))
                        .collect();
                    for key in expired {
                        self.remove(key)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn request(&mut self, event: SelectionRequestEvent) -> Result<()> {
        let atoms = self.x.atoms;
        let property = if event.property == NONE {
            event.target
        } else {
            event.property
        };
        let key = (event.requestor, property);
        let valid = self.active
            && event.owner == self.x.window
            && event.selection == atoms.CLIPBOARD
            && (event.time == CURRENT_TIME || event.time.wrapping_sub(self.timestamp) as i32 >= 0)
            && !self.transfers.contains_key(&key);
        let success = if !valid {
            false
        } else if event.target == atoms.TARGETS {
            let targets: Vec<_> = [atoms.TARGETS, atoms.TIMESTAMP]
                .into_iter()
                .chain(self.targets.iter().map(|(atom, _)| *atom))
                .collect();
            checked(self.x.conn.change_property32(
                PropMode::REPLACE,
                event.requestor,
                property,
                AtomEnum::ATOM,
                &targets,
            )?)?
        } else if event.target == atoms.TIMESTAMP {
            checked(self.x.conn.change_property32(
                PropMode::REPLACE,
                event.requestor,
                property,
                AtomEnum::INTEGER,
                &[self.timestamp],
            )?)?
        } else if let Some((_, data)) = self.targets.iter().find(|(atom, _)| *atom == event.target)
        {
            if data.bytes.len() <= self.chunk {
                checked(self.x.conn.change_property8(
                    PropMode::REPLACE,
                    event.requestor,
                    property,
                    data.kind,
                    &data.bytes,
                )?)?
            } else {
                self.start(key, data.clone())?
            }
        } else {
            false
        };
        let notify = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: event.time,
            requestor: event.requestor,
            selection: event.selection,
            target: event.target,
            property: if success { property } else { NONE },
        };
        if !checked(
            self.x
                .conn
                .send_event(false, event.requestor, EventMask::NO_EVENT, notify)?,
        )? && success
        {
            self.remove(key)?;
        }
        Ok(())
    }

    fn start(&mut self, (window, property): RequestProperty, data: Payload) -> Result<bool> {
        if self.transfers.len() == MAX_TRANSFERS {
            return Ok(false);
        }
        if !checked(
            self.x.conn.change_window_attributes(
                window,
                &ChangeWindowAttributesAux::new()
                    .event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY),
            )?,
        )? {
            return Ok(false);
        }
        if !checked(self.x.conn.change_property32(
            PropMode::REPLACE,
            window,
            property,
            self.x.atoms.INCR,
            &[data.bytes.len() as u32],
        )?)? {
            self.unwatch(window)?;
            return Ok(false);
        }
        self.transfers.insert(
            (window, property),
            Outgoing {
                data,
                offset: 0,
                deadline: Instant::now() + IDLE_TIMEOUT,
            },
        );
        Ok(true)
    }

    fn advance(&mut self, key: RequestProperty) -> Result<()> {
        let Some(transfer) = self.transfers.get_mut(&key) else {
            return Ok(());
        };
        let end = (transfer.offset + self.chunk).min(transfer.data.bytes.len());
        let bytes = &transfer.data.bytes[transfer.offset..end];
        let written = checked(self.x.conn.change_property8(
            PropMode::REPLACE,
            key.0,
            key.1,
            transfer.data.kind,
            bytes,
        )?)?;
        if bytes.is_empty() || !written {
            self.remove(key)?;
        } else {
            transfer.offset = end;
            transfer.deadline = Instant::now() + IDLE_TIMEOUT;
        }
        Ok(())
    }

    fn remove(&mut self, key: RequestProperty) -> Result<()> {
        if self.transfers.remove(&key).is_some() {
            self.unwatch(key.0)?;
        }
        Ok(())
    }

    fn unwatch(&self, window: Window) -> Result<()> {
        if window != self.x.window && !self.transfers.keys().any(|(other, _)| *other == window) {
            checked(self.x.conn.change_window_attributes(
                window,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
            )?)?;
        }
        Ok(())
    }
}

// Requestors can disconnect or destroy their window mid-request. That does
// not end ownership; only a failure on our own connection does.
fn checked(cookie: VoidCookie<'_, RustConnection>) -> Result<bool> {
    match cookie.check() {
        Ok(()) => Ok(true),
        Err(ReplyError::X11Error(_)) => Ok(false),
        Err(error) => Err(error.into()),
    }
}
