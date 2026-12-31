//! One winit event loop and one OpenGL texture namespace for all desktop viewports.
use super::{DeviceCenter, cli};
use crate::ui::{branding, fonts, remote_input::Capture, theme};
use anyhow::{Context as _, Result};
use egui::{
    Context, DeferredViewportUiCallback, ViewportBuilder, ViewportId, ViewportIdMap, ViewportInfo,
};
use egui_glow::{Painter, glow};
use farwing_ui::window::{FrameSchedule, Repaint, Surface as Activity};
use glutin::{
    config::{Config, ConfigTemplateBuilder},
    context::{ContextApi, ContextAttributesBuilder, PossiblyCurrentContext},
    display::{Display, DisplayApiPreference, GetGlDisplay},
    prelude::*,
    surface::{Surface, SwapInterval, WindowSurface},
};
use glutin_winit::GlWindow;
use std::{collections::hash_map::Entry, num::NonZeroU32, sync::Arc, time::Instant};
use winit::{
    application::ApplicationHandler,
    dpi::PhysicalSize,
    event::{DeviceEvent, DeviceId, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    platform::x11::register_xlib_error_hook,
    raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle},
    window::{Window, WindowId},
};

pub(super) fn run(launch: Option<cli::Launch>) -> Result<()> {
    let event_loop = EventLoop::<Repaint<ViewportId>>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    let ctx = Context::default();
    ctx.set_embed_viewports(false);
    fonts::install(&ctx);
    theme::configure(&ctx);
    ctx.set_request_repaint_callback(move |info| {
        if let Some(when) = Instant::now().checked_add(info.delay) {
            let _ = proxy.send_event(Repaint {
                window: info.viewport_id,
                generation: 0,
                pass: info.current_cumulative_pass_nr,
                when,
            });
        }
    });
    // egui coalesces repaint requests until the next frame. A minimized
    // surface still needs each notification wake to reach the event loop.
    let wake = {
        let proxy = event_loop.create_proxy();
        let ctx = ctx.clone();
        Arc::new(move || {
            let _ = proxy.send_event(Repaint {
                window: ViewportId::ROOT,
                generation: 0,
                pass: ctx.cumulative_pass_nr_for(ViewportId::ROOT),
                when: Instant::now(),
            });
        })
    };
    let mut desktop = Desktop {
        ctx,
        wake,
        launch,
        running: None,
        error: None,
    };
    event_loop.run_app(&mut desktop)?;
    desktop.error.map_or(Ok(()), Err)
}

struct Desktop {
    ctx: Context,
    wake: Arc<dyn Fn() + Send + Sync>,
    launch: Option<cli::Launch>,
    running: Option<(Graphics, DeviceCenter)>,
    error: Option<anyhow::Error>,
}

impl ApplicationHandler<Repaint<ViewportId>> for Desktop {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.running.is_some() {
            return;
        }
        match Graphics::new(event_loop, &self.ctx) {
            Ok(graphics) => {
                let center = DeviceCenter::new(
                    tokio::runtime::Handle::current(),
                    self.ctx.clone(),
                    self.wake.clone(),
                    self.launch.take(),
                );
                self.running = Some((graphics, center));
            }
            Err(error) => {
                self.error = Some(error);
                event_loop.exit();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some((graphics, center)) = &mut self.running else {
            return;
        };
        let Some((&id, view)) = graphics
            .windows
            .iter_mut()
            .find(|(_, v)| v.window.id() == window_id)
        else {
            return;
        };
        match event {
            WindowEvent::CloseRequested | WindowEvent::Destroyed if id == ViewportId::ROOT => {
                event_loop.exit();
            }
            WindowEvent::CloseRequested | WindowEvent::Destroyed => {
                view.capture.release(&view.window);
                view.info.events.push(egui::ViewportEvent::Close);
                view.window.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                if let Err(error) = graphics.render(event_loop, id, center) {
                    self.error = Some(error);
                    event_loop.exit();
                }
            }
            _ => {
                if id == ViewportId::ROOT && matches!(event, WindowEvent::Focused(false)) {
                    center.poll_chat_notices(false);
                }
                if matches!(
                    event,
                    WindowEvent::Moved(_)
                        | WindowEvent::Resized(_)
                        | WindowEvent::ScaleFactorChanged { .. }
                        | WindowEvent::Focused(true)
                ) {
                    view.frames.set_refresh(refresh_rate(&view.window));
                }
                if view
                    .capture
                    .on_event(&mut view.input, id, &view.window, &event)
                {
                    view.window.request_redraw();
                }
            }
        }
    }

    fn device_event(&mut self, _: &ActiveEventLoop, _: DeviceId, event: DeviceEvent) {
        // XI_RawMotion and Wayland zwp_relative_pointer both arrive without a window id.
        if matches!(
            event,
            DeviceEvent::MouseMotion { .. }
                | DeviceEvent::Button { .. }
                | DeviceEvent::MouseWheel { .. }
        ) && let Some((graphics, _)) = &mut self.running
            && let Some(view) = graphics
                .windows
                .values_mut()
                .find(|v| v.capture.locked() && v.window.has_focus())
        {
            view.capture.device_event(event);
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, repaint: Repaint<ViewportId>) {
        let Some((graphics, center)) = &mut self.running else {
            return;
        };
        if let Some(view) = graphics.windows.get_mut(&repaint.window) {
            // A minimized Wayland surface may not get another frame until restored.
            if repaint.window == ViewportId::ROOT && !view.window.has_focus() {
                center.process_events(&view.window);
            }
            let pass = self.ctx.cumulative_pass_nr_for(repaint.window);
            view.frames.request(repaint, 0, pass, Activity::Playing);
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some((graphics, center)) = &mut self.running else {
            return;
        };
        let targets = center
            .file_viewports()
            .filter_map(|id| {
                let view = graphics.windows.get(&id)?;
                let winit::raw_window_handle::RawWindowHandle::Wayland(handle) =
                    view.window.window_handle().ok()?.as_raw()
                else {
                    return None;
                };
                Some((handle.surface.as_ptr() as usize, id))
            })
            .collect();
        if let Some(root) = graphics.windows.get_mut(&ViewportId::ROOT)
            && let Some((id, paths)) = root.capture.file_drop(&root.window, targets)
            && let Some(view) = graphics.windows.get_mut(&id)
        {
            for path in paths {
                let _ = view
                    .input
                    .on_window_event(&view.window, &WindowEvent::DroppedFile(path));
            }
            view.window.request_redraw();
        }
        let now = Instant::now();
        for view in graphics.windows.values_mut() {
            view.capture.dispatch_wayland(&view.window);
            if view.frames.take_due(now) {
                view.window.request_redraw();
            }
        }
        let next = graphics
            .windows
            .values()
            .filter_map(|view| view.frames.deadline())
            .min();
        event_loop.set_control_flow(next.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }

    fn exiting(&mut self, _: &ActiveEventLoop) {
        // The display borrowed by glutin and shortcut inhibitors is still live here.
        self.running.take();
    }
}

fn refresh_rate(window: &Window) -> Option<u32> {
    window.current_monitor()?.refresh_rate_millihertz()
}

struct Viewport {
    builder: ViewportBuilder,
    callback: Option<Arc<DeferredViewportUiCallback>>,
    frames: FrameSchedule,
    info: ViewportInfo,
    input: egui_winit::State,
    capture: Capture,
    size: PhysicalSize<u32>,
    presented: bool,
    // The surface and input bindings must be dropped before the native window.
    surface: Surface<WindowSurface>,
    window: Window,
}

impl Drop for Viewport {
    fn drop(&mut self) {
        self.capture.release(&self.window);
    }
}

impl Viewport {
    fn new(
        event_loop: &ActiveEventLoop,
        ctx: &Context,
        config: &Config,
        id: ViewportId,
        builder: ViewportBuilder,
    ) -> Result<Self> {
        let attributes =
            egui_winit::create_winit_window_attributes(ctx, builder.clone()).with_visible(false);
        let window = glutin_winit::finalize_window(event_loop, attributes, config)?;
        egui_winit::apply_viewport_builder_to_window(ctx, &window, &builder);
        let attributes = window.build_surface_attributes(Default::default())?;
        // SAFETY: this viewport owns the window until after its surface is destroyed.
        let surface = unsafe {
            config
                .display()
                .create_window_surface(config, &attributes)?
        };
        let mut info = ViewportInfo::default();
        egui_winit::update_viewport_info(&mut info, ctx, &window, true);
        let input = egui_winit::State::new(
            ctx.clone(),
            id,
            &window,
            Some(window.scale_factor() as f32),
            window.theme(),
            None,
        );
        window.request_redraw();
        Ok(Self {
            builder,
            callback: None,
            frames: FrameSchedule::new(refresh_rate(&window), None),
            info,
            input,
            capture: Capture::default(),
            size: window.inner_size(),
            presented: false,
            surface,
            window,
        })
    }
}

struct Graphics {
    painter: Painter,
    context: PossiblyCurrentContext,
    config: Config,
    windows: ViewportIdMap<Viewport>,
    start: Instant,
}

impl Graphics {
    fn new(event_loop: &ActiveEventLoop, ctx: &Context) -> Result<Self> {
        let handle = event_loop.display_handle()?.as_raw();
        let api = match handle {
            RawDisplayHandle::Wayland(_) => DisplayApiPreference::Egl,
            _ => DisplayApiPreference::GlxThenEgl(Box::new(register_xlib_error_hook)),
        };
        // SAFETY: the event loop owns the display until `exiting`. The template
        // has no borrowed native window and all surfaces use the selected config.
        let display = unsafe { Display::new(handle, api)? };
        let template = ConfigTemplateBuilder::new().build();
        let config = unsafe { display.find_configs(template)? }
            .next()
            .context("no windowed OpenGL configuration")?;
        let root = ViewportBuilder::default()
            .with_title(crate::product::display_name())
            .with_inner_size([1000.0, 680.0])
            .with_min_inner_size([720.0, 560.0])
            .with_icon(branding::icon())
            .with_app_id("farwing");
        let view = Viewport::new(event_loop, ctx, &config, ViewportId::ROOT, root)?;
        let raw = Some(view.window.window_handle()?.as_raw());
        let attributes = ContextAttributesBuilder::new().build(raw);
        let gles = ContextAttributesBuilder::new()
            .with_context_api(ContextApi::Gles(None))
            .build(raw);
        // SAFETY: the root window and its GL display stay alive for the whole context.
        let context = unsafe {
            display
                .create_context(&config, &attributes)
                .or_else(|_| display.create_context(&config, &gles))?
        }
        .make_current(&view.surface)?;
        // SAFETY: resolve entry points on the current context's own display.
        let gl = unsafe {
            glow::Context::from_loader_function_cstr(|name| display.get_proc_address(name))
        };
        let painter = Painter::new(Arc::new(gl), "", None, true)?;
        let mut windows = ViewportIdMap::default();
        windows.insert(ViewportId::ROOT, view);
        Ok(Self {
            painter,
            context,
            config,
            windows,
            start: Instant::now(),
        })
    }

    fn render(
        &mut self,
        event_loop: &ActiveEventLoop,
        id: ViewportId,
        center: &mut DeviceCenter,
    ) -> Result<()> {
        let ctx = center.ctx.clone();
        let view = self.windows.get_mut(&id).unwrap();
        view.frames.frame_started(Instant::now());
        if id == ViewportId::ROOT {
            center.logic(&view.window);
        }
        let size = view.window.inner_size();
        if size.width == 0 || size.height == 0 {
            view.capture.release(&view.window);
            return Ok(());
        }
        if !view.surface.is_current(&self.context) {
            self.context.make_current(&view.surface)?;
        }
        if !view.presented {
            view.input
                .set_max_texture_side(self.painter.max_texture_side());
            if let Err(error) = view
                .surface
                .set_swap_interval(&self.context, SwapInterval::Wait(NonZeroU32::MIN))
            {
                tracing::warn!(%error, "cannot enable OpenGL vsync");
            }
        }
        if size != view.size {
            view.window.resize_surface(&view.surface, &self.context);
            view.size = size;
        }
        egui_winit::update_viewport_info(&mut view.info, &ctx, &view.window, !view.presented);
        let mut input = view.input.take_egui_input(&view.window);
        input.time = Some(self.start.elapsed().as_secs_f64());
        input.viewports.extend(
            self.windows
                .iter()
                .map(|(&id, view)| (id, view.info.clone())),
        );
        let view = self.windows.get_mut(&id).unwrap();
        view.info.events.clear();
        view.capture.before_frame();
        let mut output = ctx.run_ui(input, |ui| match &view.callback {
            Some(draw) => draw(ui),
            None => center.ui(ui),
        });
        view.capture.sync(&view.input, id, &view.window);
        if view.capture.locked() {
            output.platform_output.cursor_icon = egui::CursorIcon::None;
        }
        view.input.handle_platform_output_with_event_loop(
            &view.window,
            event_loop,
            output.platform_output,
        );
        let shapes = ctx.tessellate(output.shapes, output.pixels_per_point);
        self.painter.clear(size.into(), [0.0, 0.0, 0.0, 1.0]);
        self.painter.paint_and_update_textures(
            size.into(),
            output.pixels_per_point,
            &shapes,
            &mut output.textures_delta,
        );
        view.window.pre_present_notify();
        view.surface.swap_buffers(&self.context)?;
        if !view.presented {
            view.presented = true;
            view.window.set_visible(true);
        }

        self.update_windows(event_loop, &ctx, output.viewport_output)
    }

    fn update_windows(
        &mut self,
        event_loop: &ActiveEventLoop,
        ctx: &Context,
        live: egui::OrderedViewportIdMap<egui::ViewportOutput>,
    ) -> Result<()> {
        self.windows.retain(|id, _| live.contains_key(id));
        for (id, output) in live {
            // A repaint can reserve an id before a viewer is ready. Child screens
            // can also outlive their closing parent in egui's output for one pass.
            if id != ViewportId::ROOT
                && (output.viewport_ui_cb.is_none() || !self.windows.contains_key(&output.parent))
            {
                self.windows.remove(&id);
                continue;
            }
            let (view, changes) = match self.windows.entry(id) {
                Entry::Vacant(entry) => {
                    let mut child =
                        Viewport::new(event_loop, ctx, &self.config, id, output.builder)?;
                    child.info.parent = Some(output.parent);
                    (entry.insert(child), Vec::new())
                }
                Entry::Occupied(entry) => {
                    let view = entry.into_mut();
                    let (changes, _) = view.builder.patch(output.builder);
                    (view, changes)
                }
            };
            view.callback = output.viewport_ui_cb;
            if !changes.is_empty() || !output.commands.is_empty() {
                egui_winit::process_viewport_commands(
                    ctx,
                    &mut view.info,
                    changes.into_iter().chain(output.commands),
                    &view.window,
                    &mut Vec::new(),
                );
                view.window.request_redraw();
            }
        }
        Ok(())
    }
}

impl Drop for Graphics {
    fn drop(&mut self) {
        self.painter.destroy();
        let _ = self.context.make_not_current_in_place();
    }
}
