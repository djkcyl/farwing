//! Voice preferences and native screen/window sharing choices.
use super::{VoiceUi, parts};
use crate::features::chat::ChatService;
use crate::features::chat::state::ChatState;
use crate::i18n::t;
use crate::ui::controls::{DialogAction, DialogIcon, dialog_actions, dialog_frame, dialog_header};
use crate::ui::theme::TEXT;
use egui::{RichText, vec2};

/// The share picker's choices.
#[derive(Clone, PartialEq)]
pub(super) struct ShareDraft {
    /// The windows tab is open (not the screens).
    windows: bool,
    screens: Vec<crate::media::capture::Screen>,
    list: Vec<crate::platform::window_capture::Window>,
    listed: std::time::Instant,
    /// The chosen screen or window.
    screen: Option<i32>,
    window: Option<crate::platform::window_capture::WindowId>,
    quality: crate::features::voice::uplink::Quality,
    audio: bool,
}

impl ShareDraft {
    /// The picker as the share is now (`current`), or for a new one.
    pub(super) fn new(current: Option<&farwing_protocol::chat::VoiceScreen>) -> Self {
        use crate::features::voice::uplink::Quality;
        let screens = crate::platform::capture::screens().unwrap_or_default();
        let primary = screens.iter().find(|s| s.primary).or(screens.first()).map(|s| s.id);
        Self {
            windows: current.is_some_and(|c| !c.whole),
            screens,
            list: crate::platform::window_capture::list(),
            listed: std::time::Instant::now(),
            screen: primary,
            window: None,
            quality: current
                .and_then(|c| Quality::ALL.into_iter().find(|q| q.name() == c.quality))
                .unwrap_or(Quality::P1080F30),
            audio: current.is_none_or(|c| c.audio),
        }
    }

    pub(super) fn show(&mut self, ctx: &egui::Context, chat: &ChatService, state: &ChatState) -> bool {
        let mut keep = true;
        let v = &t().voice;
        let sharing = state.my_voice.as_ref().and_then(|m| m.screen.clone());
        // Windows come and go: the list follows every few seconds.
        if self.windows && self.listed.elapsed() > std::time::Duration::from_secs(3) {
            self.list = crate::platform::window_capture::list();
            self.listed = std::time::Instant::now();
        }
        if self.windows {
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }
        let response = egui::Modal::new(egui::Id::new("chat-share")).frame(dialog_frame()).show(ctx, |ui| {
            ui.set_width(440.0);
            let title = if sharing.is_some() { v.share_settings } else { v.share };
            if dialog_header(ui, title, DialogIcon::Info, true) {
                keep = false;
            }
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.windows, false, v.screens);
                ui.selectable_value(&mut self.windows, true, v.windows);
            });
            ui.add_space(4.0);
            egui::ScrollArea::vertical().max_height(220.0).min_scrolled_height(220.0).show(ui, |ui| {
                ui.set_width(ui.available_width());
                if self.windows {
                    if self.list.is_empty() {
                        ui.label(parts::muted(v.no_windows));
                    }
                    for w in &self.list {
                        let label = if w.program.is_empty() { w.title.clone() } else { format!("{}  ·  {}", w.title, w.program) };
                        let chosen = self.window == Some(w.id);
                        if ui
                            .add(egui::Button::selectable(chosen, egui::RichText::new(label)).truncate().min_size(vec2(ui.available_width(), 30.0)))
                            .clicked()
                        {
                            self.window = Some(w.id);
                        }
                    }
                } else {
                    for s in &self.screens {
                        let label = format!("{}  ·  {}×{}", s.display_name, s.width, s.height);
                        let chosen = self.screen == Some(s.id);
                        if ui
                            .add(egui::Button::selectable(chosen, label).min_size(vec2(ui.available_width(), 30.0)))
                            .clicked()
                        {
                            self.screen = Some(s.id);
                        }
                    }
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(parts::muted(v.quality));
                for q in crate::features::voice::uplink::Quality::ALL {
                    ui.selectable_value(&mut self.quality, q, q.name());
                }
            });
            ui.horizontal(|ui| {
                crate::ui::controls::switch(ui, &mut self.audio);
                ui.label(v.share_sound);
            });
            if self.audio && self.windows && !crate::platform::voice_video::capture::supports_window_audio() {
                ui.label(parts::muted(v.system_sound));
            }
            let window = self.window.and_then(|h| self.list.iter().find(|w| w.id == h));
            let ready = if self.windows { window.is_some() } else { self.screen.is_some() };
            let start = DialogAction::new(if sharing.is_some() { v.apply } else { v.start_share }).enabled(ready);
            let stop = sharing.is_some().then_some(v.stop_share);
            let (ok, stopped) = dialog_actions(ui, Some(start), stop.or(Some(t().common.cancel)));
            if ok {
                let target = match window {
                    Some(w) if self.windows => crate::features::chat::ShareTarget::Window(w.id),
                    _ => crate::features::chat::ShareTarget::Screen(self.screen),
                };
                chat.share_screen(Some((target, self.quality, self.audio)));
                keep = false;
            }
            if stopped {
                if sharing.is_some() {
                    chat.share_screen(None);
                }
                keep = false;
            }
        });
        keep && !response.should_close()
    }
}

impl VoiceUi {
    pub(super) fn settings_tab(&mut self, ui: &mut egui::Ui, chat: &ChatService) -> bool {
        ui.horizontal(|ui| {
            for (tab, label) in [(0u8, t().chat.settings), (1, t().voice.settings)] {
                if ui.selectable_label(self.me_tab == tab, label).clicked() {
                    self.me_tab = tab;
                }
            }
        });
        ui.separator();
        if self.me_tab == 1 {
            voice_settings(ui, chat, self);
        }
        self.me_tab == 1
    }
}

/// The voice settings: devices, processing, how speaking starts, volume.
fn voice_settings(ui: &mut egui::Ui, chat: &ChatService, chat_ui: &mut VoiceUi) {
    use crate::features::voice::capture::{Noise, endpoints};
    use crate::features::voice::settings::{Key, Mode};
    let v = &t().voice;
    let mut s = chat.voice_settings();
    let before = s.clone();
    let (inputs, outputs) = chat_ui.endpoints.get_or_insert_with(|| (endpoints(true), endpoints(false))).clone();
    let device = |ui: &mut egui::Ui, salt: &str, label: &str, value: &mut Option<String>, list: &[crate::features::voice::capture::Endpoint]| {
        ui.label(parts::muted(label));
        let shown = value
            .as_ref()
            .and_then(|id| list.iter().find(|e| &e.id == id))
            .map_or(v.default_device.to_owned(), |e| e.name.clone());
        egui::ComboBox::from_id_salt(salt).width(340.0).selected_text(shown).show_ui(ui, |ui| {
            ui.selectable_value(value, None, v.default_device);
            for e in list {
                ui.selectable_value(value, Some(e.id.clone()), &e.name);
            }
        });
    };
    // Two columns: the whole page fits a small window.
    ui.horizontal_top(|ui| {
        ui.vertical(|ui| {
            ui.set_width(360.0);
            device(ui, "voice-input", v.input, &mut s.input, &inputs);
            device(ui, "voice-output", v.output, &mut s.output, &outputs);
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(parts::muted(v.input_volume));
                let mut volume = u32::from(s.input_volume);
                if ui.add(egui::Slider::new(&mut volume, 0..=200).suffix("%")).changed() {
                    s.input_volume = volume as u8;
                }
            });
            // The microphone's level, in voice or not.
            let level = chat.input_meter();
            let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), egui::Sense::hover());
            ui.painter().rect_filled(rect, 3.0, crate::ui::theme::SURFACE);
            let db = if level > 0.0 { 20.0 * level.log10() } else { -90.0 };
            let fill = ((db + 70.0) / 70.0).clamp(0.0, 1.0);
            let bar = egui::Rect::from_min_size(rect.min, vec2(rect.width() * fill, rect.height()));
            let open = s.mode == Mode::Activity && s.threshold_db.is_none_or(|t| db > t);
            ui.painter().rect_filled(bar, 3.0, if open && db > -60.0 { crate::ui::theme::GREEN } else { crate::ui::theme::MUTED });
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
            {
                use crate::features::chat::MicTest;
                let state = chat.mic_test_state();
                let label = match state {
                    MicTest::Idle => v.mic_test.to_owned(),
                    MicTest::Recording(left) => (v.mic_recording)(left),
                    MicTest::Playing => v.mic_playing.to_owned(),
                };
                let in_voice = chat.view().my_voice.is_some();
                if ui
                    .add_enabled(state == MicTest::Idle && !in_voice, egui::Button::new(label))
                    .clicked()
                {
                    chat.mic_test();
                }
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                crate::ui::controls::switch(ui, &mut s.echo);
                ui.label(v.echo);
            });
            ui.horizontal(|ui| {
                crate::ui::controls::switch(ui, &mut s.gain);
                ui.label(v.agc);
            });
            ui.horizontal(|ui| {
                ui.label(parts::muted(v.noise));
                for (n, label) in [(Noise::Off, v.noise_off), (Noise::Standard, v.noise_standard), (Noise::Ai, v.noise_ai)] {
                    ui.selectable_value(&mut s.noise, n, label);
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(parts::muted(v.mode));
                ui.selectable_value(&mut s.mode, Mode::Activity, v.activity);
                ui.selectable_value(&mut s.mode, Mode::PushToTalk, v.push_to_talk);
            });
            match s.mode {
                Mode::Activity => {
                    ui.horizontal(|ui| {
                        ui.label(parts::muted(v.threshold));
                        let mut auto = s.threshold_db.is_none();
                        if ui.checkbox(&mut auto, v.auto).changed() {
                            s.threshold_db = if auto { None } else { Some(-45.0) };
                        }
                        if let Some(db) = &mut s.threshold_db {
                            ui.add(egui::Slider::new(db, -70.0..=-20.0).suffix(" dB"));
                        }
                    });
                }
                Mode::PushToTalk => {
                    ui.horizontal(|ui| {
                        ui.label(parts::muted(v.key));
                        let label = if chat_ui.capturing_key {
                            v.press_key.to_owned()
                        } else {
                            s.key.map_or(v.no_key.to_owned(), |k| {
                                crate::ui::shortcuts::label(k.vk, 0)
                            })
                        };
                        if ui.button(label).clicked() {
                            chat_ui.capturing_key = !chat_ui.capturing_key;
                        }
                    });
                    if chat_ui.capturing_key {
                        let pressed = ui.input(|i| {
                            i.events.iter().find_map(|e| match e {
                                egui::Event::Key { key, pressed: true, .. } => crate::ui::shortcuts::key_code(*key),
                                egui::Event::PointerButton { button: egui::PointerButton::Extra1, pressed: true, .. } => Some(5),
                                egui::Event::PointerButton { button: egui::PointerButton::Extra2, pressed: true, .. } => Some(6),
                                egui::Event::PointerButton { button: egui::PointerButton::Middle, pressed: true, .. } => Some(4),
                                _ => None,
                            })
                        });
                        if let Some(vk) = pressed {
                            s.key = Some(Key { vk });
                            chat_ui.capturing_key = false;
                        }
                    }
                }
            }
        });
        ui.add_space(20.0);
        ui.vertical(|ui| {
            ui.set_width(330.0);
            // Keys that toggle mute and deafen, wherever the focus is.
            for (which, label) in [(1u8, v.mute), (2u8, v.deafen)] {
                let slot = if which == 1 { &mut s.mute_key } else { &mut s.deafen_key };
                ui.horizontal(|ui| {
                    ui.label(parts::muted(format!("{label} · {}", v.key)));
                    let waiting = chat_ui.capturing_toggle == which;
                    let text = if waiting {
                        v.press_key.to_owned()
                    } else {
                        slot.map_or(v.no_key.to_owned(), |k| {
                            crate::ui::shortcuts::label(k.vk, 0)
                        })
                    };
                    if ui.button(text).clicked() {
                        chat_ui.capturing_toggle = if waiting { 0 } else { which };
                    }
                    if slot.is_some() && ui.small_button("×").clicked() {
                        *slot = None;
                    }
                });
                if chat_ui.capturing_toggle == which
                    && let Some(vk) = ui.input(|i| {
                        i.events.iter().find_map(|e| match e {
                            egui::Event::Key { key, pressed: true, .. } => crate::ui::shortcuts::key_code(*key),
                            _ => None,
                        })
                    })
                {
                    *slot = Some(Key { vk });
                    chat_ui.capturing_toggle = 0;
                }
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(parts::muted(v.volume));
                let mut volume = u32::from(s.volume);
                if ui.add(egui::Slider::new(&mut volume, 0..=200).suffix("%")).changed() {
                    s.volume = volume as u8;
                }
            });
            ui.add_space(6.0);
            ui.label(RichText::new(v.sounds).strong().color(TEXT));
            ui.horizontal(|ui| {
                ui.label(parts::muted(v.sound_volume));
                let mut volume = u32::from(s.sound_volume);
                if ui.add(egui::Slider::new(&mut volume, 0..=100).suffix("%")).changed() {
                    s.sound_volume = volume as u8;
                }
            });
            use crate::features::voice::sounds::SoundGroup;
            for (group, label) in SoundGroup::ALL.into_iter().zip(v.sound_groups) {
                ui.horizontal(|ui| {
                    let mut on = !s.sounds_off.contains(&group);
                    if crate::ui::controls::switch(ui, &mut on).changed() {
                        if on {
                            s.sounds_off.remove(&group);
                        } else {
                            s.sounds_off.insert(group);
                        }
                    }
                    ui.label(label);
                });
            }
        });
    });
    if s != before {
        chat.set_voice_settings(s);
    }
}
