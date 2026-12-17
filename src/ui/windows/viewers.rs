//! Device windows own their media; a workspace only selects the visible root.
use super::*;
use crate::application::viewer::presenter::{ConnectingWindowsRunConfig, ConnectingWindowsRunner};
use crate::application::viewer::{
    ViewerWindowMode,
    connection_tabs::{ConnectionTabCommand, ConnectionTabs},
};

struct Viewer {
    runner: ConnectingWindowsRunner,
    group: String,
    done: Option<tokio::sync::oneshot::Sender<Result<()>>>,
}
impl Viewer {
    fn live(&self) -> bool {
        !self.runner.closed()
            && !self.runner.cancelled()
            && !self.done.as_ref().is_some_and(|done| done.is_closed())
    }
}

struct Group {
    tabs: ConnectionTabs,
    mode: ViewerWindowMode,
    geometry: Option<Geometry>,
}

#[derive(Clone)]
struct Geometry {
    position: winit::dpi::PhysicalPosition<i32>,
    size: winit::dpi::PhysicalSize<u32>,
    #[cfg(windows)]
    placement: Option<windows::Win32::UI::WindowsAndMessaging::WINDOWPLACEMENT>,
    maximized: bool,
    fullscreen: Option<winit::window::Fullscreen>,
}
impl Geometry {
    fn capture(window: &Window) -> Option<Self> {
        if window.is_minimized().unwrap_or(false) {
            return None;
        }
        #[cfg(windows)]
        let placement = crate::platform::windows::graphics::window_hwnd(window)
            .ok()
            .and_then(|hwnd| {
                let mut wp = windows::Win32::UI::WindowsAndMessaging::WINDOWPLACEMENT {
                    length: std::mem::size_of::<
                        windows::Win32::UI::WindowsAndMessaging::WINDOWPLACEMENT,
                    >() as u32,
                    ..Default::default()
                };
                unsafe {
                    windows::Win32::UI::WindowsAndMessaging::GetWindowPlacement(hwnd, &mut wp)
                }
                .ok()
                .map(|()| wp)
            });
        Some(Self {
            position: window.outer_position().ok()?,
            size: window.inner_size(),
            #[cfg(windows)]
            placement,
            maximized: window.is_maximized(),
            fullscreen: window.fullscreen(),
        })
    }
    fn normal_size(&self) -> winit::dpi::PhysicalSize<u32> {
        #[cfg(windows)]
        if (self.maximized || self.fullscreen.is_some())
            && let Some(wp) = self.placement
        {
            let width = (wp.rcNormalPosition.right - wp.rcNormalPosition.left).max(1) as u32;
            let height = (wp.rcNormalPosition.bottom - wp.rcNormalPosition.top).max(1) as u32;
            return winit::dpi::PhysicalSize::new(width, height);
        }
        self.size
    }
    fn apply(&self, window: &Window) {
        window.set_minimized(false);
        crate::ui::chrome::set_fullscreen(window, self.fullscreen.clone());
        if self.fullscreen.is_none() {
            if self.maximized {
                #[cfg(windows)]
                if let Some(mut wp) = self.placement
                    && let Ok(hwnd) = crate::platform::windows::graphics::window_hwnd(window)
                {
                    if window.is_maximized() && window.outer_position().ok() != Some(self.position)
                    {
                        window.set_maximized(false);
                    }
                    wp.showCmd = windows::Win32::UI::WindowsAndMessaging::SW_SHOWMAXIMIZED.0 as u32;
                    let _ = unsafe {
                        windows::Win32::UI::WindowsAndMessaging::SetWindowPlacement(hwnd, &wp)
                    };
                    return;
                }
                if !window.is_maximized() {
                    window.set_outer_position(self.position);
                    window.set_maximized(true);
                } else if window.outer_position().ok() != Some(self.position) {
                    window.set_maximized(false);
                    window.set_outer_position(self.position);
                    window.set_maximized(true);
                }
            } else {
                window.set_maximized(false);
                window.set_outer_position(self.position);
                let _ = window.request_inner_size(self.size);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Viewers {
    entries: HashMap<String, Viewer>,
    groups: HashMap<String, Group>,
}
impl Viewers {
    pub fn open(
        &mut self,
        event_loop: &ActiveEventLoop,
        proxy: EventLoopProxy<Event>,
        mut config: ConnectingWindowsRunConfig,
        done: tokio::sync::oneshot::Sender<Result<()>>,
    ) {
        if done.is_closed() || config.cancel.is_cancelled() {
            return;
        }
        let key = config.connection_key.clone();
        if self.entries.contains_key(&key) {
            self.focus(&key);
            let _ = done.send(Err(anyhow!("观看窗口已打开")));
            return;
        }
        let account = config.identity.as_ref().map(|id| id.account.as_str());
        let group_id = self
            .entries
            .values()
            .find(|viewer| {
                viewer.live()
                    && !viewer.runner.audio_only()
                    && viewer
                        .runner
                        .identity
                        .as_ref()
                        .map(|id| id.account.as_str())
                        == account
                    && self
                        .groups
                        .get(&viewer.group)
                        .is_some_and(|group| config.window_mode.can_share_with(group.mode))
            })
            .map(|viewer| viewer.group.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let group = self
            .groups
            .entry(group_id.clone())
            .or_insert_with(|| Group {
                tabs: ConnectionTabs::default(),
                mode: config.window_mode,
                geometry: None,
            });
        if let Some(active) = group
            .tabs
            .active_key()
            .and_then(|key| self.entries.get(&key))
            && let Some(geometry) = active.runner.primary_window().and_then(Geometry::capture)
        {
            group.geometry = Some(geometry);
        }
        config.connection_tabs = group.tabs.clone();
        let mut runner = ConnectingWindowsRunner::new(config, true, proxy, true);
        if let Some(geometry) = &group.geometry {
            runner.initial_geometry(geometry.position, geometry.normal_size());
            runner.set_root_visible(false);
        }
        runner.resumed(event_loop);
        let opened = !runner.closed();
        self.entries.insert(
            key.clone(),
            Viewer {
                runner,
                group: group_id,
                done: Some(done),
            },
        );
        if opened {
            self.focus(&key);
        }
        self.retire(event_loop);
    }

    fn select(&mut self, key: &str, focus: bool) -> bool {
        let Some(viewer) = self.entries.get(key).filter(|viewer| viewer.live()) else {
            return false;
        };
        let was_hidden = !viewer.runner.root_visible();
        let group_id = viewer.group.clone();
        let Some(group) = self.groups.get_mut(&group_id) else {
            return false;
        };
        let old = group.tabs.active_key();
        if old.as_deref() != Some(key) {
            if let Some(old) = old.as_ref().and_then(|key| self.entries.get_mut(key)) {
                if let Some(geometry) = old.runner.primary_window().and_then(Geometry::capture) {
                    group.geometry = Some(geometry);
                }
                old.runner.set_root_visible(false);
            }
            group.tabs.select(key);
        }
        if (old.as_deref() != Some(key) || was_hidden)
            && let Some(geometry) = &group.geometry
            && let Some(window) = self.entries[key].runner.primary_window()
        {
            geometry.apply(window);
        }
        let viewer = self.entries.get_mut(key).expect("selected viewer exists");
        viewer.runner.set_root_visible(true);
        if focus {
            viewer.runner.focus();
        }
        true
    }

    pub fn focus(&mut self, key: &str) -> bool {
        self.select(key, true)
    }

    pub fn focus_target(&mut self, account: &str, device: &str) -> bool {
        let key = self
            .entries
            .iter()
            .find(|(_, viewer)| viewer.live() && viewer.runner.matches_target(account, device))
            .map(|(key, _)| key.clone());
        key.is_some_and(|key| self.focus(&key))
    }

    fn detach(&mut self, key: &str, at: Option<PhysicalPosition<i32>>, user_requested: bool) {
        let Some(viewer) = self.entries.get(key).filter(|v| v.live()) else {
            return;
        };
        let old_group = viewer.group.clone();
        let focus = user_requested
            || viewer
                .runner
                .primary_window()
                .is_some_and(Window::has_focus);
        let Some(group) = self.groups.get_mut(&old_group) else {
            return;
        };
        if group.tabs.len() == 1 {
            group.mode = ViewerWindowMode::Separate;
            if at.is_some() {
                viewer.runner.detach_position(at);
            }
            self.select(key, focus);
            return;
        }
        let Some(tab) = group.tabs.snapshot().into_iter().find(|tab| tab.key == key) else {
            return;
        };
        let was_active = group.tabs.active_key().as_deref() == Some(key);
        let geometry = viewer
            .runner
            .primary_window()
            .and_then(Geometry::capture)
            .or_else(|| group.geometry.clone());
        if was_active {
            group.geometry = geometry.clone();
        }
        let next = group.tabs.remove(key);
        let tabs = ConnectionTabs::default();
        tabs.insert(tab);
        let new_group = uuid::Uuid::new_v4().to_string();
        self.groups.insert(
            new_group.clone(),
            Group {
                tabs: tabs.clone(),
                mode: ViewerWindowMode::Separate,
                geometry: geometry.clone(),
            },
        );
        let viewer = self.entries.get_mut(key).unwrap();
        viewer.group = new_group;
        viewer.runner.set_connection_tabs(tabs);
        if let Some(next) = next.filter(|_| was_active) {
            self.select(&next, false);
        }
        let viewer = self.entries.get_mut(key).unwrap();
        if user_requested
            && let Some(geometry) = geometry
            && let Some(window) = viewer.runner.primary_window()
        {
            if geometry.maximized || geometry.fullscreen.is_some() {
                crate::ui::chrome::set_fullscreen(window, None);
                window.set_maximized(false);
                let _ = window.request_inner_size(geometry.normal_size());
            } else {
                geometry.apply(window);
            }
        }
        if user_requested {
            viewer.runner.detach_position(at);
        }
        viewer.runner.set_root_visible(true);
        if focus {
            viewer.runner.focus();
        }
    }

    pub fn retire(&mut self, event_loop: &ActiveEventLoop) {
        let closed: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, viewer)| !viewer.live())
            .map(|(key, _)| key.clone())
            .collect();
        let mut activate = Vec::new();
        for key in closed {
            let mut viewer = self.entries.remove(&key).unwrap();
            let focused = viewer
                .runner
                .primary_window()
                .is_some_and(Window::has_focus);
            let geometry = viewer.runner.primary_window().and_then(Geometry::capture);
            viewer.runner.exiting(event_loop);
            if let Some(done) = viewer.done.take() {
                let _ = done.send(
                    viewer
                        .runner
                        .error()
                        .map_or(Ok(()), |error| Err(anyhow!(error))),
                );
            }
            if let Some(group) = self.groups.get_mut(&viewer.group) {
                let was_active = group.tabs.active_key().as_deref() == Some(key.as_str());
                if was_active && geometry.is_some() {
                    group.geometry = geometry;
                }
                let next = group.tabs.remove(&key);
                if was_active && let Some(next) = next {
                    activate.push((next, focused));
                }
            }
        }
        self.groups.retain(|_, group| !group.tabs.is_empty());
        for (key, focus) in activate {
            self.select(&key, focus);
        }
    }

    pub fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if let Some(viewer) = self
            .entries
            .values_mut()
            .find(|viewer| viewer.runner.owns(id))
        {
            viewer.runner.window_event(event_loop, id, event);
        }
        self.retire(event_loop);
    }
    /// Raw motion has no WindowId. Only the focused viewer may send it;
    /// broadcasting it would move the pointer in several remote sessions.
    #[cfg(target_os = "linux")]
    pub fn device_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        device: winit::event::DeviceId,
        event: winit::event::DeviceEvent,
    ) {
        if let Some(viewer) = self
            .entries
            .values_mut()
            .find(|viewer| viewer.runner.has_focus())
        {
            viewer.runner.device_event(event_loop, device, event);
        }
    }
    pub fn repaint(&mut self, event_loop: &ActiveEventLoop, event: Repaint) {
        if let Some(viewer) = self
            .entries
            .values_mut()
            .find(|viewer| viewer.runner.owns(event.window))
        {
            viewer.runner.user_event(event_loop, Event::Repaint(event));
        }
        self.retire(event_loop);
    }
    pub fn update(&mut self, event_loop: &ActiveEventLoop) -> Option<Instant> {
        let mut commands = Vec::new();
        for (id, group) in &self.groups {
            while let Some(command) = group.tabs.take_command() {
                commands.push((id.clone(), command));
            }
        }
        for (group, command) in commands {
            let key = match &command {
                ConnectionTabCommand::Select(key)
                | ConnectionTabCommand::Close(key)
                | ConnectionTabCommand::Detach(key, _) => key,
            };
            if !self
                .entries
                .get(key)
                .is_some_and(|viewer| viewer.group == group)
            {
                continue;
            }
            match command {
                ConnectionTabCommand::Select(key) => {
                    self.focus(&key);
                }
                ConnectionTabCommand::Close(key) => {
                    self.entries.get_mut(&key).unwrap().runner.exit(event_loop);
                }
                ConnectionTabCommand::Detach(key, at) => self.detach(&key, at, true),
            }
        }
        let mut wake = None::<Instant>;
        for viewer in self.entries.values_mut() {
            event_loop.set_control_flow(ControlFlow::Wait);
            viewer.runner.about_to_wait(event_loop);
            if let ControlFlow::WaitUntil(at) = event_loop.control_flow() {
                wake = Some(wake.map_or(at, |old| old.min(at)));
            }
        }
        let separate: Vec<_> = self
            .entries
            .iter_mut()
            .filter_map(|(key, viewer)| {
                let requested = viewer.runner.take_separate_request() || viewer.runner.audio_only();
                (requested
                    && self
                        .groups
                        .get(&viewer.group)
                        .is_some_and(|group| group.mode == ViewerWindowMode::Shared))
                .then(|| key.clone())
            })
            .collect();
        for key in separate {
            self.detach(&key, None, false);
        }
        self.retire(event_loop);
        for group in self.groups.values_mut() {
            if let Some(viewer) = group
                .tabs
                .active_key()
                .and_then(|key| self.entries.get(&key))
                && let Some(geometry) = viewer.runner.primary_window().and_then(Geometry::capture)
            {
                group.geometry = Some(geometry);
            }
        }
        wake
    }
    pub fn exiting(&mut self, event_loop: &ActiveEventLoop) {
        for viewer in self.entries.values_mut() {
            viewer.runner.exit(event_loop);
        }
        self.retire(event_loop);
    }
}
