//! Voice channel controls, participants and moderation.
use super::{ChatUi, VoiceUi, parts::{self, Glyph}};
use crate::features::chat::ChatService;
use crate::features::chat::service::VoiceModeration;
use crate::features::chat::state::ChatState;
use crate::i18n::t;
use crate::ui::theme::{GREEN, HOVER, LINE, MUTED, SIDEBAR, TEXT};
use egui::{Align, Color32, Rect, RichText, Sense, Stroke, vec2};
use farwing_protocol::chat::Id;

fn control_given(state: &ChatState) -> bool {
    state.control_given.is_some() && state.my_voice.as_ref().is_some_and(|v| v.call.is_none())
}

pub(super) fn strip_height(state: &ChatState) -> f32 {
    if state.my_voice.is_none() { 0.0 } else if control_given(state) { 92.0 } else { 52.0 }
}

pub(super) fn strip(ui: &mut egui::Ui, chat: &ChatService, state: &ChatState, chat_ui: &mut ChatUi, rect: Rect) {
    let Some(voice) = &state.my_voice else { return };
    ui.painter().rect_filled(rect, 0.0, SIDEBAR);
    ui.painter().hline(rect.x_range(), rect.top(), Stroke::new(1.0, LINE));
    let row = Rect::from_min_size(rect.min, vec2(rect.width(), 52.0));
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(row.shrink2(vec2(10.0, 7.0)))
            .layout(egui::Layout::left_to_right(Align::Center)),
        |ui| voice_bar(ui, chat, state, chat_ui, voice),
    );
    if control_given(state) {
        let below = Rect::from_min_max(egui::pos2(rect.left() + 10.0, row.bottom()), egui::pos2(rect.right() - 10.0, rect.bottom() - 8.0));
        ui.scope_builder(egui::UiBuilder::new().max_rect(below), |ui| {
            if ui.add_sized(below.size(), egui::Button::new(t().voice.take_back)).clicked() {
                chat.take_back_control();
            }
        });
    }
}

pub(super) fn mute_controls(ui: &mut egui::Ui, chat: &ChatService, state: &ChatState, chat_ui: &mut VoiceUi) {
    // Mute and deafen hold for the next channel too.
    let v = &t().voice;
    let (muted, deafened) = state.my_voice.as_ref().map_or((chat_ui.muted, chat_ui.deafened), |m| (m.muted, m.deafened));
    if parts::glyph_button(ui, if deafened { Glyph::HeadsetOff } else { Glyph::Headset }, if deafened { v.undeafen } else { v.deafen }, deafened).clicked() {
        chat_ui.deafened = !deafened;
        chat_ui.muted = muted;
        chat.set_voice_self(muted, !deafened);
    }
    if parts::glyph_button(ui, if muted { Glyph::MicOff } else { Glyph::Mic }, if muted { v.unmute } else { v.mute }, muted).clicked() {
        chat_ui.muted = !muted;
        chat_ui.deafened = deafened;
        chat.set_voice_self(!muted, deafened);
    }
}

/// Where this device's voice is, and the way out.
fn voice_bar(ui: &mut egui::Ui, chat: &ChatService, state: &ChatState, chat_ui: &mut ChatUi, voice: &crate::features::chat::state::MyVoice) {
    let v = &t().voice;
    let (title, color) = if voice.connected { (v.connected, GREEN) } else { (v.connecting, crate::ui::theme::AMBER) };
    let place = match &voice.call {
        Some(_) => state
            .snap
            .as_ref()
            .and_then(|s| s.dms.iter().find(|d| d.channel.id == voice.channel))
            .map(|d| d.user.display_name().to_owned())
            .unwrap_or_default(),
        None => state
            .channel(voice.channel)
            .map(|(c, g, _)| match g {
                Some(g) => format!("{} / {}", c.name, g.group.name),
                None => c.name.clone(),
            })
            .unwrap_or_default(),
    };
    let response = ui
        .vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.label(RichText::new(title).size(13.0).strong().color(color));
            let mut line = place;
            if voice.compat {
                line = format!("{line} · {}", v.compat);
            }
            let server_muted = voice.call.is_none()
                && state
                    .snap
                    .as_ref()
                    .and_then(|s| s.voice.iter().find(|c| c.channel_id == voice.channel))
                    .and_then(|c| c.participants.iter().find(|p| p.participant == voice.participant))
                    .is_some_and(|p| p.server_muted || p.cannot_speak);
            if server_muted {
                line = format!("{line} · {}", v.server_muted);
            }
            if chat.voice_settings().mode == crate::features::voice::settings::Mode::PushToTalk
                && crate::features::voice::capture::foreground_elevated()
            {
                ui.add(egui::Label::new(RichText::new(v.elevated).size(12.0).color(crate::ui::theme::AMBER)).wrap());
                ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
            }
            ui.add(egui::Label::new(parts::muted(line)).truncate());
        })
        .response
        .interact(Sense::click());
    if response.clicked() {
        if voice.call.is_none() {
            if let Some((_, g, _)) = state.channel(voice.channel) {
                chat_ui.group = g.map(|g| g.group.id);
            }
        } else {
            chat_ui.group = None;
        }
        chat_ui.select_channel(voice.channel);
    }
    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
        let hint = if voice.call.is_some() { v.hang_up } else { v.disconnect };
        let r = parts::glyph_button(ui, Glyph::PhoneDown, hint, false);
        if r.clicked() {
            chat.leave_voice();
        }
        if voice.call.is_none() && voice.connected {
            let hint = if voice.screen.is_some() { v.share_settings } else { v.share };
            if parts::glyph_button(ui, Glyph::Screen, hint, voice.screen.is_some()).clicked() {
                chat_ui.dialog = Some(super::Dialog::Share(super::ShareDraft::new(voice.screen.as_ref())));
            }
            let (glyph, hint) = if voice.camera { (Glyph::Camera, v.camera_off) } else { (Glyph::CameraOff, v.camera_on) };
            if parts::glyph_button(ui, glyph, hint, voice.camera).clicked() {
                chat.set_camera(!voice.camera);
            }
        }
    });
}

/// The people in voice channel `channel` (those this device hears speak
/// light up); a click opens their card.
pub(super) fn channel(ui: &mut egui::Ui, chat: &ChatService, state: &ChatState, chat_ui: &mut ChatUi, channel: Id, response: egui::Response) {
    if response.clicked() && state.my_voice.as_ref().is_none_or(|v| v.channel != channel || v.call.is_some()) {
        chat.join_voice(channel);
    }
    let Some(people) = state.snap.as_ref().and_then(|s| s.voice.iter().find(|v| v.channel_id == channel)) else { return };
    let mine = state.my_voice.as_ref().filter(|v| v.channel == channel && v.call.is_none());
    let (speaking, me_speaking, _) = if mine.is_some() { chat.voice_activity() } else { (Vec::new(), false, 0.0) };
    let members = state.snap.as_ref().and_then(|_| chat_ui.group.and_then(|g| state.members.get(&g)));
    for p in &people.participants {
        let user = members
            .and_then(|m| m.iter().find(|m| m.user.user_id == p.user_id))
            .map(|m| (m.user.clone(), m.nickname.clone()))
            .or_else(|| state.me().filter(|u| u.user_id == p.user_id).map(|u| (u.clone(), String::new())))
            .unwrap_or_else(|| {
                (
                    farwing_protocol::chat::ChatUser {
                        user_id: p.user_id.clone(),
                        ..Default::default()
                    },
                    String::new(),
                )
            });
        let talking = if mine.is_some_and(|m| m.participant == p.participant) { me_speaking } else { speaking.contains(&p.participant) };
        let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::click());
        if response.hovered() {
            ui.painter().rect_filled(rect, 5.0, HOVER);
        }
        let avatar = Rect::from_center_size(egui::pos2(rect.left() + 38.0, rect.center().y), vec2(20.0, 20.0));
        parts::paint_avatar(ui, chat, avatar, &user.0, None);
        if talking {
            ui.painter().circle_stroke(avatar.center(), 11.5, Stroke::new(2.0, GREEN));
        }
        let name = parts::display_name(&user.0, &user.1);
        let color = if talking { TEXT } else { Color32::from_rgb(140, 150, 166) };
        let galley = ui.painter().layout_no_wrap(name, egui::FontId::proportional(13.0), color);
        ui.painter().galley(egui::pos2(rect.left() + 54.0, rect.center().y - galley.size().y / 2.0), galley, color);
        let mut x = rect.right() - 12.0;
        if p.tracks.iter().any(|k| k == farwing_protocol::chat::track::SCREEN) {
            x -= parts::paint_live(ui.painter(), egui::pos2(x + 7.0, rect.center().y)) + 4.0;
        }
        if p.tracks.iter().any(|k| k == farwing_protocol::chat::track::CAM_HI || k == farwing_protocol::chat::track::CAM_LO) {
            let r = Rect::from_center_size(egui::pos2(x, rect.center().y), vec2(14.0, 14.0));
            parts::paint_glyph(ui.painter(), r, Glyph::Camera, MUTED);
            x -= 18.0;
        }
        for (on, glyph) in [
            (p.self_deafened || p.server_deafened, Glyph::HeadsetOff),
            (p.self_muted || p.server_muted || p.cannot_speak, Glyph::MicOff),
        ] {
            if on {
                let r = Rect::from_center_size(egui::pos2(x, rect.center().y), vec2(14.0, 14.0));
                let c = if p.server_muted || p.server_deafened || p.cannot_speak { crate::ui::theme::RED } else { MUTED };
                parts::paint_glyph(ui.painter(), r, glyph, c);
                x -= 18.0;
            }
        }
        if response.clicked() && let Some(pos) = response.interact_pointer_pos() {
            chat_ui.voice.voice_card = Some((channel, p.participant, pos));
        }
    }
}

/// A voice participant's card: their volume here, and a moderator's mute
/// and disconnect.
pub(super) fn voice_card(ui: &mut egui::Ui, chat: &ChatService, state: &ChatState, chat_ui: &mut VoiceUi) {
    let Some((channel, participant, at)) = chat_ui.voice_card else { return };
    let Some(p) = state
        .snap
        .as_ref()
        .and_then(|s| s.voice.iter().find(|v| v.channel_id == channel))
        .and_then(|v| v.participants.iter().find(|p| p.participant == participant))
        .cloned()
    else {
        chat_ui.voice_card = None;
        return;
    };
    let v = &t().voice;
    let me = state.me().is_some_and(|u| u.user_id == p.user_id);
    let moderate = state
        .channel(channel)
        .is_some_and(|(c, _, _)| c.permissions & farwing_protocol::chat::perm::VOICE_MODERATE != 0);
    let area = egui::Area::new(ui.id().with("chat-voice-card"))
        .order(egui::Order::Foreground)
        .fixed_pos(at + vec2(8.0, 0.0))
        .show(ui.ctx(), |ui| {
            parts::card_frame().show(ui, |ui| {
                ui.set_width(220.0);
                let name = state
                    .members
                    .values()
                    .flat_map(|m| m.iter())
                    .find(|m| m.user.user_id == p.user_id)
                    .map(|m| parts::display_name(&m.user, &m.nickname))
                    .or_else(|| state.me().filter(|u| u.user_id == p.user_id).map(|u| u.display_name().to_owned()))
                    .unwrap_or_default();
                ui.label(RichText::new(name).strong().color(TEXT));
                if !me {
                    let mut settings = chat.voice_settings();
                    let mut volume = u32::from(*settings.volumes.get(&p.user_id).unwrap_or(&100));
                    ui.label(parts::muted(v.user_volume));
                    if ui.add(egui::Slider::new(&mut volume, 0..=200).suffix("%")).changed() {
                        settings.volumes.insert(p.user_id.clone(), volume as u8);
                        chat.set_voice_settings(settings.clone());
                    }
                    let muted = settings.muted.contains(&p.user_id);
                    if ui.button(if muted { v.unmute_user } else { v.mute_user }).clicked() {
                        if muted {
                            settings.muted.remove(&p.user_id);
                        } else {
                            settings.muted.insert(p.user_id.clone());
                        }
                        chat.set_voice_settings(settings);
                    }
                }
                if moderate {
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        let label = if p.server_muted { v.server_unmute } else { v.server_mute };
                        if ui.button(label).clicked() {
                            chat.moderate_voice(channel, participant, VoiceModeration::Mute(!p.server_muted));
                        }
                        let label = if p.server_deafened { v.server_undeafen } else { v.server_deafen };
                        if ui.button(label).clicked() {
                            chat.moderate_voice(channel, participant, VoiceModeration::Deafen(!p.server_deafened));
                        }
                        if !me && ui.button(RichText::new(v.kick).color(crate::ui::theme::RED)).clicked() {
                            chat.disconnect_voice(channel, participant);
                            chat_ui.voice_card = None;
                        }
                    });
                    // Another voice channel of the group.
                    let others: Vec<(Id, String)> = state
                        .channel(channel)
                        .and_then(|(_, g, _)| g)
                        .map(|g| {
                            g.channels
                                .iter()
                                .filter(|c| c.kind == farwing_protocol::chat::ChannelKind::Voice && c.id != channel)
                                .map(|c| (c.id, c.name.clone()))
                                .collect()
                        })
                        .unwrap_or_default();
                    if !others.is_empty() {
                        ui.menu_button(v.move_to, |ui| {
                            for (id, name) in others {
                                if ui.button(name).clicked() {
                                    chat.moderate_voice(channel, participant, VoiceModeration::Move(id));
                                    chat_ui.voice_card = None;
                                    ui.close();
                                }
                            }
                        });
                    }
                }
            });
        });
    if ui.input(|i| i.pointer.any_pressed())
        && let Some(pos) = ui.input(|i| i.pointer.interact_pos())
        && !area.response.rect.contains(pos)
        && pos.distance(at) > 4.0
    {
        chat_ui.voice_card = None;
    }
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        chat_ui.voice_card = None;
    }
}
