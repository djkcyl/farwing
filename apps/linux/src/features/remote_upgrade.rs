//! Windows presentation of the host's upgrade announcement.
use crate::i18n::t;
use crate::ui::{controls, theme};
use farwing_client_core::features::remote_upgrade::RemoteUpgrade;
use std::time::{Duration, Instant};

pub(crate) fn show(ctx: &egui::Context, upgrade: &RemoteUpgrade) {
    if let Some(started) = upgrade.started_at() {
        if progress_prompt(ctx, started) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint_after(Duration::from_millis(200));
    }
}

pub(crate) fn progress_prompt(ctx: &egui::Context, started: Instant) -> bool {
    let mut close = false;
    egui::Modal::new(egui::Id::new("remote-upgrade-progress"))
        .frame(controls::dialog_frame())
        .show(ctx, |ui| {
            ui.set_width(
                theme::REMOTE_UPGRADE_WIDTH.min((ctx.content_rect().width() - 80.0).max(260.0)),
            );
            controls::dialog_header(
                ui,
                t().features.upgrade_host_updating,
                controls::DialogIcon::Waiting,
                false,
            );
            ui.add_space(16.0);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label((t().features.upgrade_waited_seconds)(
                    started.elapsed().as_secs(),
                ));
            });
            close =
                controls::update_actions(ui, None, Some((t().features.upgrade_close_viewer, ""))).1;
        });
    close
}
