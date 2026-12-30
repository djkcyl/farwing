//! Windows device-center integration for chat, calls and screen sharing.
use super::*;
use crate::features::chat::ChatService;
use crate::features::chat::state::{ChatState, Connection};
use farwing_protocol::chat::Id;

use crate::application::file_picker;
#[path = "../../../../../apps/desktop/chat/mod.rs"]
mod page;
mod popout;
mod stage;
mod voice_dialogs;
mod voice_sidebar;

pub(crate) use page::ChatUi;
use page::{Dialog, parts};
use voice_dialogs::ShareDraft;

use crate::ui::ADAPTIVE_LAYOUT;

const MEDIA: page::Media = page::Media {
    clipboard_png: Some(file_picker::clipboard_png),
    voice_channel: voice_sidebar::channel,
    calls: Some(page::CallControls {
        start: |chat, channel| chat.start_call(channel),
        strip_height: voice_sidebar::strip_height,
        strip: voice_sidebar::strip,
        mute_controls: voice_sidebar::mute_controls,
        card: voice_sidebar::voice_card,
        theater: |ctx, chat, state, voice| {
            if voice.stage.theater {
                stage::theater(ctx, chat, state, voice);
            }
        },
        stage: ChatUi::call_and_stage,
        share: ShareDraft::show,
        settings_width: |voice| if voice.me_tab == 1 { 710.0 } else { 420.0 },
        settings_tab: VoiceUi::settings_tab,
    }),
};

#[derive(Default)]
struct VoiceUi {
    /// The ringing call whose dialog was answered here.
    dismissed_call: Option<String>,
    /// Mute and deafen chosen outside a channel (they hold when joining).
    muted: bool,
    deafened: bool,
    /// A voice participant's card: (channel, participant, where).
    voice_card: Option<(Id, u32, egui::Pos2)>,
    /// The settings dialog's page: chat (0) or voice (1).
    me_tab: u8,
    /// Audio endpoints for the voice settings (inputs, outputs).
    endpoints: Option<(Vec<crate::features::voice::capture::Endpoint>, Vec<crate::features::voice::capture::Endpoint>)>,
    /// The voice settings wait for a push-to-talk key.
    capturing_key: bool,
    /// ...or a mute (1) or deafen (2) key.
    capturing_toggle: u8,
    /// The voice channel's pictures.
    stage: stage::StageUi,
}

impl DeviceCenterApp {
    /// Every frame: chat's notifications, and no focused channel while
    /// another page is shown.
    pub(crate) fn tick_chat(&mut self) {
        let Some(chat) = &self.chat else {
            crate::ui::tray::set_voice(false, false, false, false);
            return;
        };
        let view = chat.view();
        let voice = view.my_voice.clone();
        crate::ui::tray::set_voice(
            voice.is_some(),
            voice.as_ref().is_some_and(|v| v.muted),
            voice.as_ref().is_some_and(|v| v.deafened),
            voice.as_ref().is_some_and(|v| v.call.is_some()),
        );
        if let Some(v) = &voice {
            match crate::ui::tray::take_voice_action() {
                1 => chat.set_voice_self(!v.muted, v.deafened),
                2 => chat.set_voice_self(v.muted, !v.deafened),
                3 => chat.leave_voice(),
                _ => {}
            }
        }
        chat.tick_sounds(&view);
        if self.center_ui.page != super::Page::Chat {
            chat.set_focus(None);
        }
        for notice in chat.take_notices() {
            if notice.message {
                chat.play_sound(crate::features::voice::sounds::Sound::Message);
            }
            self.notifications.show_chat(notice.channel.0, notice.title, notice.body);
        }
    }

    /// Show a channel (a chat notification's "view").
    pub(crate) fn open_chat(&mut self, channel: Id) {
        self.center_ui.page = super::Page::Chat;
        self.chat_ui.open = Some(channel);
    }

    pub(super) fn chat_page(&mut self, ui: &mut egui::Ui) {
        let Some(chat) = self.chat.as_ref() else {
            ui.centered_and_justified(|ui| ui.label(parts::muted(t().chat.connecting)));
            return;
        };
        for error in chat.take_errors() {
            self.status = StatusMessage::warning(error);
        }
        if let Some(device) = self.chat_ui.show(ui, chat, self.devices.as_ref()) {
            self.selected_device_id = Some(device.device_id);
            self.start_viewer();
        }
    }

    /// Over every page: a call ringing for this account.
    pub(crate) fn chat_overlays(&mut self, ctx: &egui::Context) {
        let Some(chat) = self.chat.clone() else { return };
        let state = chat.view();
        let me = state.me().map(|u| u.user_id.clone()).unwrap_or_default();
        self.control_overlays(ctx, &chat, &state);
        if state.do_not_disturb() {
            return;
        }
        let ringing = state
            .snap
            .as_ref()
            .and_then(|s| s.calls.iter().find(|c| c.state == "ringing" && c.callee.user_id == me).cloned());
        let Some(call) = ringing else { return };
        if self.chat_ui.voice.dismissed_call.as_deref() == Some(call.id.as_str()) {
            return;
        }
        let v = &t().voice;
        let mut open_chat = false;
        egui::Modal::new(egui::Id::new("chat-incoming-call")).frame(crate::ui::controls::dialog_frame()).show(ctx, |ui| {
            ui.set_width(320.0);
            ui.vertical_centered(|ui| {
                ui.add_space(8.0);
                parts::avatar(ui, &chat, &call.caller, 64.0, None);
                ui.add_space(8.0);
                ui.label(RichText::new((v.incoming)(call.caller.display_name())).size(16.0).strong().color(TEXT));
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    let width = (ui.available_width() - 8.0) / 2.0;
                    if ui.add_sized([width, 32.0], egui::Button::new(v.decline)).clicked() {
                        chat.decline_call(&call.id);
                    }
                    if ui.add_sized([width, 32.0], crate::ui::controls::primary(v.answer)).clicked() {
                        chat.answer_call(&call.id, false);
                        open_chat = true;
                    }
                });
            });
        });
        ctx.request_repaint_after(std::time::Duration::from_millis(500));
        if open_chat {
            self.chat_ui.voice.dismissed_call = Some(call.id.clone());
            self.open_chat(call.channel_id);
        }
    }

    /// A request to control this device's share, and a session the share's
    /// sharer allowed.
    fn control_overlays(&mut self, ctx: &egui::Context, chat: &ChatService, state: &ChatState) {
        if let Some(device) = chat.take_open_device() {
            let name = state
                .snap
                .as_ref()
                .and_then(|s| s.voice.iter().flat_map(|v| &v.participants).find(|p| p.device_id == device))
                .and_then(|p| state.members.values().flatten().find(|m| m.user.user_id == p.user_id))
                .map(|m| parts::display_name(&m.user, &m.nickname))
                .unwrap_or_else(|| crate::account::api::device_id_text(&device));
            self.spawn_viewer(name, Some(device), None, false);
        }
        let Some(request) = state.control_asks.first().cloned() else { return };
        let v = &t().voice;
        let host_off = self.host.is_none();
        let mut clipboard = ctx.data(|d| d.get_temp::<bool>(egui::Id::new("chat-control-clipboard"))).unwrap_or(false);
        egui::Modal::new(egui::Id::new("chat-control-request")).frame(crate::ui::controls::dialog_frame()).show(ctx, |ui| {
            ui.set_width(340.0);
            ui.vertical_centered(|ui| {
                ui.add_space(8.0);
                parts::avatar(ui, chat, &request.from, 56.0, None);
                ui.add_space(8.0);
                ui.label(RichText::new((v.control_ask)(request.from.display_name())).size(15.0).strong().color(TEXT));
                ui.add_space(8.0);
            });
            ui.horizontal(|ui| {
                crate::ui::controls::switch(ui, &mut clipboard);
                ui.label(v.allow_clipboard);
            });
            if host_off {
                ui.label(parts::muted(v.host_off));
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 8.0) / 2.0;
                if ui.add_sized([width, 32.0], egui::Button::new(v.deny)).clicked() {
                    chat.answer_control(&request.id, false, false);
                }
                if ui
                    .add_enabled_ui(!host_off, |ui| ui.add_sized([width, 32.0], crate::ui::controls::primary(v.allow)))
                    .inner
                    .clicked()
                {
                    chat.answer_control(&request.id, true, clipboard);
                }
            });
        });
        ctx.data_mut(|d| d.insert_temp(egui::Id::new("chat-control-clipboard"), clipboard));
    }
}

fn connection_banner(ui: &mut egui::Ui, banner: egui::Rect, _chat: &ChatService, connection: Connection) {
    ui.painter().text(
        banner.left_center() + vec2(16.0, 0.0),
        egui::Align2::LEFT_CENTER,
        if connection == Connection::Elsewhere { t().chat.elsewhere } else { t().chat.offline },
        egui::FontId::proportional(12.5),
        AMBER,
    );
}

impl ChatUi {
    fn drop_target(&self, _state: &ChatState) -> Option<Id> {
        self.channel
    }

    fn call_and_stage(&mut self, ui: &mut egui::Ui, chat: &ChatService, state: &ChatState, channel_id: Id, is_dm: bool, body: &mut egui::Rect) {
        // A call in this direct message: its bar over the messages.
        if is_dm
            && let Some(call) = state.snap.as_ref().and_then(|s| s.calls.iter().find(|c| c.channel_id == channel_id))
        {
            let strip = egui::Rect::from_min_size(body.min, vec2(body.width(), 44.0));
            ui.painter().rect_filled(strip, 0.0, Color32::from_rgb(28, 45, 40));
            ui.scope_builder(
                egui::UiBuilder::new().max_rect(strip.shrink2(vec2(16.0, 6.0))).layout(egui::Layout::left_to_right(Align::Center)),
                |ui| self.call_bar(ui, chat, state, call),
            );
            body.min.y = strip.bottom();
        }
        // The voice channel's or call's pictures over its messages.
        let (sources, call) = stage::sources(chat, state, channel_id);
        let stage_h = stage::height(&self.voice, &sources, body.width(), body.height());
        if stage_h > 0.0 {
            let area = egui::Rect::from_min_size(body.min, vec2(body.width(), stage_h));
            ui.scope_builder(egui::UiBuilder::new().max_rect(area).id_salt("chat-stage"), |ui| {
                stage::stage(ui, chat, state, &mut self.voice, &sources, call);
            });
            body.min.y = area.bottom();
        }
    }

    /// A call's state in its direct message, and what can be done.
    fn call_bar(&mut self, ui: &mut egui::Ui, chat: &ChatService, state: &ChatState, call: &farwing_protocol::chat::Call) {
        use parts::{Glyph, glyph_button};
        let v = &t().voice;
        let me = state.me().map(|u| u.user_id.clone()).unwrap_or_default();
        let here = state.my_voice.as_ref().is_some_and(|m| m.call.as_deref() == Some(call.id.as_str()));
        let (text, color) = if call.state == "ringing" {
            if call.caller.user_id == me {
                (v.calling.to_owned(), crate::ui::theme::AMBER)
            } else {
                ((v.incoming)(call.caller.display_name()), crate::ui::theme::AMBER)
            }
        } else if here {
            let seconds = call.answered_at.map_or(0, |at| ((chrono::Utc::now().timestamp_millis() - at).max(0) / 1000) as u64);
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(500));
            (format!("{} · {:02}:{:02}", v.in_call, seconds / 60, seconds % 60), crate::ui::theme::GREEN)
        } else {
            (v.in_call_elsewhere.to_owned(), MUTED)
        };
        let (rect, _) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
        parts::paint_glyph(ui.painter(), rect, Glyph::Phone, color);
        ui.add_space(6.0);
        ui.label(RichText::new(text).strong().color(color));
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            if here || (call.state == "ringing" && call.caller.user_id == me) {
                if glyph_button(ui, Glyph::PhoneDown, v.hang_up, false).clicked() {
                    chat.leave_voice();
                }
                if let Some(mine) = state.my_voice.as_ref().filter(|_| here) {
                    if mine.connected {
                        let hint = if mine.screen.is_some() { v.share_settings } else { v.share };
                        if glyph_button(ui, Glyph::Screen, hint, mine.screen.is_some()).clicked() {
                            self.dialog = Some(Dialog::Share(ShareDraft::new(mine.screen.as_ref())));
                        }
                        let (glyph, hint) = if mine.camera { (Glyph::Camera, v.camera_off) } else { (Glyph::CameraOff, v.camera_on) };
                        if glyph_button(ui, glyph, hint, mine.camera).clicked() {
                            chat.set_camera(!mine.camera);
                        }
                    }
                    let (muted, deafened) = (mine.muted, mine.deafened);
                    let (glyph, hint) = if deafened { (Glyph::HeadsetOff, v.undeafen) } else { (Glyph::Headset, v.deafen) };
                    if glyph_button(ui, glyph, hint, deafened).clicked() {
                        chat.set_voice_self(muted, !deafened);
                    }
                    let (glyph, hint) = if muted { (Glyph::MicOff, v.unmute) } else { (Glyph::Mic, v.mute) };
                    if glyph_button(ui, glyph, hint, muted).clicked() {
                        chat.set_voice_self(!muted, deafened);
                    }
                }
            } else if call.state == "ringing" {
                if ui.button(v.decline).clicked() {
                    chat.decline_call(&call.id);
                }
                if ui.add(crate::ui::controls::primary(v.answer)).clicked() {
                    chat.answer_call(&call.id, false);
                }
            } else if ui.button(v.take_here).clicked() {
                chat.answer_call(&call.id, true);
            }
        });
    }
}
