//! Text chat in the Linux device center.
#[path = "chat/file_picker.rs"]
mod file_picker;
#[path = "../../../../desktop/chat/mod.rs"]
mod page;

use crate::account::api::{DeviceInfo, DeviceList};
use crate::account::client::AuthenticatedClient;
use crate::features::chat::{ChatService, LinuxChatFrontend};
use crate::features::chat::state::{ChatState, Connection, Notice};
use crate::i18n::t;
use crate::platform::notifications::{Notifications, Target};
use crate::ui::theme::{AMBER, SURFACE, TEXT};
use farwing_protocol::chat::{Id, perm};
use std::sync::Arc;
use tokio::runtime::Handle;

use crate::ui::ADAPTIVE_LAYOUT;

type VoiceUi = ();
type ShareDraft = std::convert::Infallible;

const MEDIA: page::Media = page::Media {
    paste_image: Some(file_picker::FilePicker::paste),
    voice_channel: |_, _, _, _, _, response| {
        response.on_hover_text(voice_hint());
    },
    calls: None,
};

fn connection_banner(ui: &mut egui::Ui, banner: egui::Rect, chat: &ChatService, connection: Connection) {
    ui.scope_builder(
        egui::UiBuilder::new().max_rect(banner.shrink2(egui::vec2(14.0, 0.0))).layout(egui::Layout::left_to_right(egui::Align::Center)),
        |ui| {
            let elsewhere = connection == Connection::Elsewhere;
            ui.colored_label(AMBER, if elsewhere { t().chat.elsewhere } else { t().chat.offline });
            if elsewhere && ui.small_button(t().chat.use_here).clicked() {
                chat.take_over();
            }
        },
    );
}

fn voice_hint() -> &'static str {
    match crate::i18n::language() {
        crate::i18n::Language::ZhCn => "可查看文字消息；Linux 暂不支持加入语音。",
        crate::i18n::Language::En => "Text messages are available; joining voice is not yet supported on Linux.",
    }
}

impl page::ChatUi {
    fn drop_target(&self, state: &ChatState) -> Option<Id> {
        self.channel.filter(|&id| {
            state.channel(id).is_some_and(|(channel, _, _)| {
                channel.permissions & perm::ATTACH != 0 && channel.permissions & perm::SEND != 0
            })
        })
    }
}

pub(super) struct LinuxChat {
    service: ChatService,
    page: page::ChatUi,
    status: Option<(String, egui::Color32)>,
    notice: Option<Notice>,
}

impl LinuxChat {
    pub(super) fn new(
        client: Arc<AuthenticatedClient>,
        runtime: Handle,
        ctx: egui::Context,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let chat = Self {
            service: ChatService::start(client, runtime, LinuxChatFrontend { ctx, wake }),
            page: page::ChatUi::default(),
            status: None,
            notice: None,
        };
        chat.set_visibility(false, false);
        chat
    }

    /// Keep listening when the center switches pages, but don't mark the old channel read.
    pub(super) fn set_visibility(&self, on_page: bool, focused: bool) {
        self.service.set_hidden(!on_page || !focused);
        if !on_page {
            self.service.set_focus(None);
        }
    }

    pub(super) fn poll_notices(&mut self, desktop: Option<&Notifications>) {
        let notices = self.service.take_notices();
        if notices.is_empty() {
            return;
        }
        let state = self.service.view();
        if let Some(desktop) = desktop && !state.do_not_disturb() {
            let private = state.snap.as_ref().is_none_or(|s| s.prefs.hide_content);
            for notice in &notices {
                let target = Target::Chat(notice.channel.0);
                if private && notice.message {
                    desktop.show(target, t().chat.page, t().chat.new_message);
                } else {
                    desktop.show(target, &notice.title, &notice.body);
                }
            }
        }
        self.notice = notices.into_iter().last();
    }

    pub(super) fn open(&mut self, channel: i64) {
        if self.notice.as_ref().is_some_and(|n| n.channel.0 == channel) {
            self.notice = None;
        }
        if channel != 0 {
            self.page.open = Some(Id(channel));
        }
    }

    pub(super) fn unread_count(&self) -> usize {
        let (count, any) = self.service.view().totals();
        (count as usize).max(usize::from(any))
    }

    /// Returns true when the user asks to open the notified conversation.
    pub(super) fn show_notice(&mut self, ui: &mut egui::Ui) -> bool {
        let Some(notice) = &self.notice else {
            return false;
        };
        let (open, dismiss) = egui::Frame::new()
            .fill(SURFACE)
            .inner_margin(8)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let dismiss = ui.small_button(t().common.close).clicked();
                    let open = ui.button(notice.title.as_str()).clicked();
                    ui.add(egui::Label::new(notice.body.as_str()).wrap());
                    (open, dismiss)
                })
                .inner
            })
            .inner;
        if open || dismiss {
            let channel = notice.channel;
            self.notice = None;
            if open {
                self.open(channel.0);
            }
        }
        open
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui) {
        self.show_with_devices(ui, None);
    }

    pub(super) fn show_with_devices(
        &mut self,
        ui: &mut egui::Ui,
        devices: Option<&DeviceList>,
    ) -> Option<DeviceInfo> {
        if let Some(error) = self.service.take_errors().into_iter().last() {
            self.status = Some((error, AMBER));
        } else if let Some(notice) = self.notice.take() {
            self.status = Some((format!("{} · {}", notice.title, notice.body), TEXT));
        }
        if let Some((text, color)) = &self.status {
            let close = egui::Frame::new()
                .fill(SURFACE)
                .inner_margin(8)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let close = ui.small_button(t().common.close).clicked();
                        ui.add(egui::Label::new(egui::RichText::new(text).color(*color)).wrap());
                        close
                    })
                    .inner
                })
                .inner;
            if close {
                self.status = None;
            }
        }
        let rect = ui.available_rect_before_wrap();
        ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
            self.page.show(ui, &self.service, devices)
        })
        .inner
    }
}

impl Drop for LinuxChat {
    fn drop(&mut self) {
        self.service.stop();
    }
}
