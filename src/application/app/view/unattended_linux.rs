//! 「启动」一节里的「登录界面被控」：安装后台服务、开关这项功能、看它的状态。
//! 服务是 `platform::linux::unattended`；这里只调它，所有读写都在后台线程里，
//! 界面不等 pkexec 与套接字。
use super::*;
use crate::platform::linux::unattended::client::{self, Installation};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

const REFRESH: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Job {
    Install,
    Uninstall,
    Enable,
    Disable,
}

impl Job {
    fn pending(self) -> &'static str {
        match self {
            Self::Install => "正在安装…",
            Self::Uninstall => "正在卸载…",
            Self::Enable => "正在开启…",
            Self::Disable => "正在关闭…",
        }
    }
}

#[derive(Default)]
pub(super) struct ViewState {
    checked: Option<Instant>,
    installation: Option<Installation>,
    refreshing: Option<Receiver<Installation>>,
    job: Option<(Job, Receiver<Result<(), String>>)>,
    error: Option<String>,
    confirm: bool,
}

impl ViewState {
    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(receiver) = &self.refreshing
            && let Ok(installation) = receiver.try_recv()
        {
            self.installation = Some(installation);
            self.refreshing = None;
            self.checked = Some(Instant::now());
        }
        if let Some((job, receiver)) = &self.job
            && let Ok(result) = receiver.try_recv()
        {
            if let Err(error) = result {
                let verb = match job {
                    Job::Install => "安装",
                    Job::Uninstall => "卸载",
                    Job::Enable => "开启",
                    Job::Disable => "关闭",
                };
                self.error = Some(format!("{verb}登录界面被控失败：{error}"));
            }
            self.job = None;
            self.checked = None;
        }
        if self.refreshing.is_none()
            && self.job.is_none()
            && self.checked.is_none_or(|at| at.elapsed() >= REFRESH)
        {
            let (sender, receiver) = channel();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let _ = sender.send(client::installation());
                ctx.request_repaint();
            });
            self.refreshing = Some(receiver);
        }
        ctx.request_repaint_after(REFRESH);
    }

    fn start(&mut self, ctx: &egui::Context, job: Job) {
        self.error = None;
        let (sender, receiver) = channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = match job {
                Job::Install => client::install(),
                Job::Uninstall => client::uninstall(),
                Job::Enable => client::configure(true),
                Job::Disable => client::configure(false),
            };
            let _ = sender.send(result.map_err(|error| format!("{error:#}")));
            ctx.request_repaint();
        });
        self.job = Some((job, receiver));
    }
}

impl DeviceCenterApp {
    pub(super) fn login_screen_settings(&mut self, ui: &mut egui::Ui) {
        let allowed = self.host.as_ref().is_some_and(|host| host.allowed());
        let signed_in = self.host.as_ref().is_some_and(|host| !host.is_guest());
        let state = &mut self.center_ui.login_screen;
        state.poll(ui.ctx());
        let busy = state.job.as_ref().map(|(job, _)| *job);
        let installation = state.installation.clone();
        let mut request = None;
        match &installation {
            None => {
                form_row(ui, "登录界面被控", "正在检查…", |_| {});
            }
            Some(Installation::Unsupported(reason)) => {
                form_row(ui, "登录界面被控", reason, |ui| {
                    let mut off = false;
                    ui.add_enabled_ui(false, |ui| crate::ui::controls::switch(ui, &mut off));
                });
            }
            Some(Installation::NotInstalled) => {
                form_row(
                    ui,
                    "登录界面被控",
                    "开机后停在登录界面时也能被控；需要安装后台服务（管理员授权）",
                    |ui| {
                        let label = busy.map_or("安装后台服务", Job::pending);
                        if ui
                            .add_enabled(busy.is_none() && signed_in, egui::Button::new(label))
                            .on_disabled_hover_text(if signed_in {
                                "正在处理"
                            } else {
                                "请先登录账号"
                            })
                            .clicked()
                        {
                            request = Some(Job::Install);
                        }
                    },
                );
            }
            Some(Installation::OtherOwner(uid)) => {
                form_row(
                    ui,
                    "登录界面被控",
                    &format!("后台服务已为另一个用户（uid {uid}）安装"),
                    |_| {},
                );
            }
            Some(Installation::Mine(status)) => {
                let mut enabled = status.as_ref().is_ok_and(|status| status.login_screen);
                let before = enabled;
                let description = match status {
                    Ok(status) => describe(status),
                    Err(error) => format!("后台服务没有响应：{error}"),
                };
                form_row(ui, "登录界面被控", &description, |ui| {
                    let changed = ui
                        .add_enabled_ui(busy.is_none() && status.is_ok(), |ui| {
                            crate::ui::controls::switch(ui, &mut enabled)
                        })
                        .inner
                        .changed();
                    if changed && enabled != before {
                        if enabled {
                            state.confirm = true;
                        } else {
                            request = Some(Job::Disable);
                        }
                    }
                });
                ui.horizontal(|ui| {
                    if status.is_err()
                        && ui
                            .add_enabled(busy.is_none(), egui::Button::new("修复安装"))
                            .clicked()
                    {
                        request = Some(Job::Install);
                    }
                    let label = match busy {
                        Some(Job::Uninstall) => Job::Uninstall.pending(),
                        _ => "卸载后台服务",
                    };
                    if ui
                        .add_enabled(busy.is_none(), egui::Button::new(label))
                        .on_hover_text("停用服务并删除它保存的账号副本")
                        .clicked()
                    {
                        request = Some(Job::Uninstall);
                    }
                });
                if status.as_ref().is_ok_and(|status| status.login_screen) && !allowed {
                    ui.colored_label(
                        AMBER,
                        "被控设置里没有开启「允许被控」，登录界面上同样不能被控。",
                    );
                }
            }
        }
        if state.confirm {
            match confirmation(ui.ctx()) {
                Some(true) => {
                    state.confirm = false;
                    request = Some(Job::Enable);
                }
                Some(false) => state.confirm = false,
                None => {}
            }
        }
        if let Some(job) = request {
            state.start(ui.ctx(), job);
        }
        if let Some(error) = &state.error {
            ui.colored_label(RED, error);
        }
    }
}

fn describe(status: &crate::platform::linux::unattended::Status) -> String {
    if !status.login_screen {
        return "后台服务已安装；开启后，停在登录界面时也能被你的账号控制".into();
    }
    if !status.synced {
        return "后台服务还没有账号副本，登录后会自动同步".into();
    }
    if status.hosting {
        return "登录界面正在被控".into();
    }
    if status.wayland_greeter {
        return format!(
            "已开启，但{}",
            crate::platform::linux::unattended::WAYLAND_GREETER
        );
    }
    if status.held {
        return "已开启；现在由本机控制中心被控，回到登录界面时由后台服务接手".into();
    }
    if status.greeter {
        return "已开启；登录界面已就绪".into();
    }
    "已开启；下次回到登录界面时生效".into()
}

/// 开启前说清楚：登录界面上能被看见、能被操作。
fn confirmation(ctx: &egui::Context) -> Option<bool> {
    let mut decision = None;
    let response = egui::Modal::new(egui::Id::new("login-screen-host-confirm"))
        .frame(crate::ui::controls::dialog_frame())
        .show(ctx, |ui| {
            ui.set_width(410.0);
            if crate::ui::controls::dialog_header(
                ui,
                "允许在登录界面被控？",
                crate::ui::controls::DialogIcon::Warning,
                true,
            ) {
                decision = Some(false);
            }
            ui.label(
                "开机后、注销后停在登录界面时，你的账号可以远程看到登录界面，并输入用户名\
                 和密码登录。后台服务会保存一份账号登录态，只有它自己能读。登录界面上不提供\
                 终端、文件传输、剪贴板、协助码与远程电源。",
            );
            let (accept, dismiss) = crate::ui::controls::dialog_actions(
                ui,
                Some(crate::ui::controls::DialogAction::new("开启").danger(true)),
                Some("取消"),
            );
            if accept {
                decision = Some(true);
            } else if dismiss {
                decision = Some(false);
            }
        });
    if decision.is_none() && response.should_close() {
        decision = Some(false);
    }
    decision
}
