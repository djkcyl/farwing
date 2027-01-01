//! One product installation entry; service and driver backends remain separate.
use super::*;
use crate::platform::windows::components::{self as install, Kind, Operation, Status};
struct ResultState {
    status: Result<Status, String>,
    components: Vec<(Kind, Result<Status, String>)>,
    vcam_backend: Option<crate::platform::windows::output::vcam_install::VcamBackend>,
    is_win11: bool,
    operation: Option<(Kind, Operation, Result<bool, String>)>,
}
#[derive(Default)]
pub(in crate::application::app) struct Manager {
    status: Option<Status>,
    components: Vec<(Kind, Result<Status, String>)>,
    pending: Option<std::sync::mpsc::Receiver<ResultState>>,
    confirm: Option<Operation>,
    audio_confirm: Option<Operation>,
    vcam_confirm: Option<(Kind, Operation)>,
    vcam_backend: Option<crate::platform::windows::output::vcam_install::VcamBackend>,
    is_win11: Option<bool>,
    error: Option<String>,
    reboot: bool,
    allow_sas: bool,
    /// 是否用本程序打开系统里的 `uuremote://` 协助链接（见
    /// `crate::platform::windows::assist_link`）。`None` 表示这次会话里还没选过，
    /// 按注册表里的现状显示。
    takeover_links: Option<bool>,
    removal: install::RemovalOptions,
    offered: bool,
    completed: bool,
    handoff: bool,
}
impl Manager {
    /// 勾选框的状态。第一次用到时按注册表里的现状定，之后以用户的选择为准——
    /// 重装或更新不会把上一次的决定悄悄翻掉。
    fn link_takeover(&mut self) -> bool {
        *self
            .takeover_links
            .get_or_insert_with(crate::platform::windows::assist_link::owned)
    }
    /// 协助链接的接管与交回都不需要提权，也不该拖累服务安装：注册失败只提示，
    /// 服务照装——程序本体还在，链接随时能改。
    fn apply_link_takeover(&mut self, ctx: Option<&egui::Context>) {
        let result = if self.link_takeover() {
            crate::platform::windows::assist_link::enable()
        } else {
            crate::platform::windows::assist_link::disable()
        };
        if let Err(error) = result {
            self.takeover_links = None;
            if let Some(ctx) = ctx {
                crate::ui::controls::clear_notice(ctx, "component-error");
            }
            self.error = Some(format!("注册 uuremote:// 协助链接失败：{error:#}"));
        }
    }
    fn work(&mut self, operation: Option<Operation>, ctx: egui::Context) {
        self.work_kind(Kind::Suite, operation, ctx);
    }
    fn work_kind(&mut self, kind: Kind, operation: Option<Operation>, ctx: egui::Context) {
        if self.pending.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.pending = Some(rx);
        self.error = None;
        let allow_sas = self.allow_sas;
        let removal = self.removal;
        std::thread::spawn(move || {
            let operation = operation.map(|op| {
                (
                    kind,
                    op,
                    install::request(
                        kind,
                        op,
                        kind == Kind::Suite && op == Operation::Install && allow_sas,
                        if kind == Kind::Suite && op == Operation::Uninstall {
                            removal
                        } else {
                            Default::default()
                        },
                    )
                    .map_err(|e| format!("{e:#}")),
                )
            });
            let status = install::status(Kind::Suite).map_err(|e| format!("{e:#}"));
            let components = Kind::ALL
                .into_iter()
                .map(|kind| (kind, install::status(kind).map_err(|e| format!("{e:#}"))))
                .collect();
            let _ = tx.send(ResultState {
                status,
                components,
                vcam_backend: crate::platform::windows::output::vcam_install::installed_backend(),
                is_win11: crate::platform::windows::output::vcam_install::is_windows_11_or_newer(),
                operation,
            });
            ctx.request_repaint();
        });
    }
    fn poll(&mut self) {
        let Some(rx) = &self.pending else { return };
        match rx.try_recv() {
            Ok(result) => {
                self.pending = None;
                self.components = result.components;
                self.vcam_backend = result.vcam_backend;
                self.is_win11 = Some(result.is_win11);
                match result.status {
                    Ok(status) => self.status = Some(status),
                    Err(error) => self.error = Some(error),
                }
                if let Some((kind, operation, result)) = result.operation {
                    match result {
                        Ok(reboot) => {
                            self.reboot |= reboot;
                            self.completed = true;
                            if kind == Kind::Suite && operation == Operation::Install {
                                self.apply_link_takeover(None);
                            }
                            self.handoff = kind == Kind::Suite
                                && operation == Operation::Install
                                && !reboot
                                && self.error.is_none();
                        }
                        Err(error) => self.error = Some(error),
                    }
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => (),
            Err(_) => {
                self.pending = None;
                self.error = Some("安装任务已中断，请重新检查".into());
            }
        }
    }
    pub(in crate::application::app) fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub(super) fn button(&mut self, ui: &mut egui::Ui, active: bool) {
        self.poll();
        if self.status.is_none() && self.error.is_none() && self.pending.is_none() {
            self.work(None, ui.ctx().clone());
        }
        if !self.reboot && self.status.as_ref().is_none_or(|s| s.installed && s.ready) {
            return;
        }
        let installed = self.status.as_ref().is_some_and(|s| s.installed);
        let label = if self.pending.is_some() {
            "正在处理…"
        } else if self.reboot {
            "需要重启 Windows"
        } else if installed {
            "更新服务"
        } else {
            "安装服务"
        };
        let actionable = self
            .status
            .as_ref()
            .is_some_and(|s| !s.installed || !s.ready);
        let response = ui.add_enabled(
            actionable && !active && !self.reboot && self.pending.is_none(),
            crate::ui::controls::centered_primary(label).min_size(vec2(ui.available_width(), 30.0)),
        );
        if response.clicked() {
            self.confirm = Some(Operation::Install);
        }
        let tip = if active {
            "请先结束本机被控会话"
        } else if self.reboot {
            "组件变更将在重启后生效"
        } else if self.pending.is_some() {
            "正在执行服务维护，请稍候"
        } else {
            self.status
                .as_ref()
                .map_or("正在检查服务", |s| s.label.as_str())
        };
        response.on_hover_text(tip).on_disabled_hover_text(tip);
    }
    pub(super) fn management(&mut self, ui: &mut egui::Ui, active: bool) {
        self.poll();
        section(ui, "服务管理");
        if self.status.as_ref().is_some_and(|s| s.installed) {
            let mut takeover = self.link_takeover();
            form_row(
                ui,
                "远程协助邀请链接",
                "使用 OpenUUYC 打开 uuremote:// 邀请链接",
                |ui| {
                    if ui
                        .add_enabled_ui(self.pending.is_none(), |ui| {
                            crate::ui::controls::switch(ui, &mut takeover)
                        })
                        .inner
                        .on_disabled_hover_text("正在执行服务维护，请稍候")
                        .changed()
                    {
                        self.takeover_links = Some(takeover);
                        self.error = None;
                        self.apply_link_takeover(Some(ui.ctx()));
                    }
                },
            );
        }
        let check_failed = self.status.is_none() && self.error.is_some() && self.pending.is_none();
        let label = if check_failed {
            "检查失败"
        } else {
            self.status
                .as_ref()
                .map_or("正在检查…", |s| s.label.as_str())
        };
        let removable = self.status.as_ref().is_some_and(|s| s.removable);
        let service_disabled_hint = if active {
            "请先结束本机被控会话"
        } else if self.reboot {
            "组件变更将在重启 Windows 后生效"
        } else if self.pending.is_some() {
            "正在执行服务维护，请稍候"
        } else if check_failed {
            "无法获取常驻服务状态，请先点击重试"
        } else {
            "常驻服务尚未安装"
        };
        let mut retry_status = false;
        form_row(ui, "常驻服务", label, |ui| {
            if check_failed && ui.add(crate::ui::controls::secondary("重试")).clicked() {
                retry_status = true;
            }
            if ui
                .add_enabled(
                    removable && !active && !self.reboot && self.pending.is_none(),
                    crate::ui::controls::secondary("修复安装"),
                )
                .on_disabled_hover_text(service_disabled_hint)
                .clicked()
            {
                self.confirm = Some(Operation::Install);
            }
            if ui
                .add_enabled(
                    removable && !active && !self.reboot && self.pending.is_none(),
                    crate::ui::controls::secondary("卸载服务"),
                )
                .on_disabled_hover_text(service_disabled_hint)
                .clicked()
            {
                self.removal = Default::default();
                self.confirm = Some(Operation::Uninstall);
            }
        });
        if retry_status {
            self.work(None, ui.ctx().clone());
        }
        self.audio_management(ui, active);
        self.vcam_management(ui);
    }
    fn vcam_management(&mut self, ui: &mut egui::Ui) {
        use crate::platform::windows::output::vcam_install::VcamBackend;
        let vcam_result = self
            .components
            .iter()
            .find(|(kind, _)| *kind == Kind::VirtualCamera)
            .map(|(_, status)| status);
        let vcam = vcam_result.and_then(|status| status.as_ref().ok());
        let installed = vcam.is_some_and(|s| s.installed);
        let removable = vcam.is_some_and(|s| s.removable);
        let ready = vcam.is_some_and(|s| s.ready);
        let label = match vcam_result {
            Some(Ok(status)) => status.label.clone(),
            Some(Err(error)) => format!("检查失败：{error}"),
            None => "正在检查…".into(),
        };
        let disabled_hint = if self.pending.is_some() {
            "正在执行组件维护，请稍候"
        } else {
            "虚拟摄像头尚未安装"
        };
        form_row(ui, "虚拟摄像头", &label, |ui| {
            if !ready
                && ui
                    .add_enabled(
                        self.pending.is_none(),
                        crate::ui::controls::secondary(if installed {
                            "更新组件"
                        } else {
                            "安装组件"
                        }),
                    )
                    .on_disabled_hover_text(disabled_hint)
                    .clicked()
            {
                self.vcam_confirm = Some((Kind::VirtualCamera, Operation::Install));
            }
            if installed && self.is_win11 == Some(true) {
                let (switch_label, switch_kind) = match self.vcam_backend {
                    Some(VcamBackend::MediaFoundation) => {
                        ("切至兼容模式", Kind::VirtualCameraCompat)
                    }
                    _ => ("切回 Win11 原生", Kind::VirtualCamera),
                };
                if ui
                    .add_enabled(
                        self.pending.is_none(),
                        crate::ui::controls::secondary(switch_label),
                    )
                    .on_hover_text("Win11 原生支持系统相机与 UWP；仅当个别老旧 DirectShow 软件不识别时切换兼容模式")
                    .on_disabled_hover_text(disabled_hint)
                    .clicked()
                {
                    self.vcam_confirm = Some((switch_kind, Operation::Install));
                }
            }
            if ui
                .add_enabled(
                    self.pending.is_none() && removable,
                    crate::ui::controls::secondary("卸载组件"),
                )
                .on_disabled_hover_text(disabled_hint)
                .clicked()
            {
                self.vcam_confirm = Some((Kind::VirtualCamera, Operation::Uninstall));
            }
        });
    }
    fn vcam_dialog(&mut self, ctx: &egui::Context) {
        if let Some((kind, operation)) = self.vcam_confirm {
            let title = if operation == Operation::Uninstall {
                "卸载虚拟摄像头"
            } else if kind == Kind::VirtualCameraCompat {
                "切换为 DirectShow 兼容虚拟摄像头"
            } else if self.components.iter().any(|(k, status)| {
                *k == Kind::VirtualCamera && status.as_ref().is_ok_and(|s| s.installed)
            }) {
                "更新虚拟摄像头"
            } else {
                "安装虚拟摄像头"
            };
            let mut accepted = false;
            let mut dismissed = false;
            let result = egui::Modal::new(egui::Id::new("vcam-component-confirm"))
                .frame(crate::ui::controls::dialog_frame())
                .show(ctx, |ui| {
                    ui.set_width(460.0);
                    dismissed = crate::ui::controls::dialog_header(
                        ui,
                        title,
                        crate::ui::controls::DialogIcon::Info,
                        true,
                    );
                    ui.label(if operation == Operation::Uninstall {
                        "注销并移除 OpenUUYC Camera 虚拟摄像头组件。请先关闭正在使用该摄像头的应用。"
                    } else if kind == Kind::VirtualCameraCompat {
                        "将 OpenUUYC Camera 注册为 DirectShow 虚拟摄像头（同时支持 64 位与 32 位程序），并注销 Win11 原生注册以避免重复设备。"
                    } else if crate::platform::windows::output::vcam_install::is_windows_11_or_newer() {
                        "安装纯用户态 OpenUUYC Camera（Windows 11 原生 Media Foundation 方案，无需内核驱动或测试签名），支持系统相机、UWP、浏览器、会议与直播软件。"
                    } else {
                        "安装纯用户态 OpenUUYC Camera（DirectShow 64 位 + 32 位组件，无需内核驱动或测试签名），支持浏览器、会议与直播软件。"
                    });
                    let (yes, close) = crate::ui::controls::dialog_actions(
                        ui,
                        Some(
                            crate::ui::controls::DialogAction::new(title)
                                .enabled(self.pending.is_none())
                                .danger(operation == Operation::Uninstall)
                                .disabled_hint("正在执行组件维护，请稍候"),
                        ),
                        Some("取消"),
                    );
                    accepted = yes;
                    dismissed |= close;
                });
            if accepted {
                self.vcam_confirm = None;
                self.work_kind(kind, Some(operation), ctx.clone());
            } else if dismissed || result.should_close() {
                self.vcam_confirm = None;
            }
        }
    }
    fn audio_management(&mut self, ui: &mut egui::Ui, active: bool) {
        let audio_result = self
            .components
            .iter()
            .find(|(kind, _)| *kind == Kind::AudioDriver)
            .map(|(_, status)| status);
        let audio = audio_result.and_then(|status| status.as_ref().ok());
        let installed = audio.is_some_and(|s| s.installed);
        let removable = audio.is_some_and(|s| s.removable);
        let label = match audio_result {
            Some(Ok(status)) => status.label.clone(),
            Some(Err(error)) => format!("检查失败：{error}"),
            None => "正在检查…".into(),
        };
        let audio_disabled_hint = if active {
            "请先结束本机被控会话"
        } else if self.pending.is_some() {
            "正在执行组件维护，请稍候"
        } else {
            "虚拟声卡尚未安装"
        };
        form_row(ui, "虚拟声卡", &label, |ui| {
            if !audio.is_some_and(|status| status.ready)
                && ui
                    .add_enabled(
                        !active && self.pending.is_none(),
                        crate::ui::controls::secondary(if installed {
                            "更新驱动"
                        } else {
                            "安装驱动"
                        }),
                    )
                    .on_disabled_hover_text(audio_disabled_hint)
                    .clicked()
            {
                self.audio_confirm = Some(Operation::Install);
            }
            if ui
                .add_enabled(
                    !active && self.pending.is_none() && removable,
                    crate::ui::controls::secondary("卸载驱动"),
                )
                .on_disabled_hover_text(audio_disabled_hint)
                .clicked()
            {
                self.audio_confirm = Some(Operation::Uninstall);
            }
        });
        if audio.is_some_and(|status| status.installed && !status.ready) {
            ui.label(
                "虚拟声卡使用测试签名驱动，需要 Windows 允许加载；重新安装不一定能解决加载失败。",
            );
        }
    }
    fn audio_dialog(&mut self, ctx: &egui::Context, active: bool) {
        if let Some(operation) = self.audio_confirm {
            let title = if operation == Operation::Install {
                if self.components.iter().any(|(kind, status)| {
                    *kind == Kind::AudioDriver && status.as_ref().is_ok_and(|s| s.installed)
                }) {
                    "更新虚拟声卡"
                } else {
                    "安装虚拟声卡"
                }
            } else {
                "卸载虚拟声卡"
            };
            let mut accepted = false;
            let mut dismissed = false;
            let result = egui::Modal::new(egui::Id::new("audio-driver-confirm"))
                .frame(crate::ui::controls::dialog_frame()).show(ctx, |ui| {
                    ui.set_width(460.0);
                    dismissed = crate::ui::controls::dialog_header(ui, title, crate::ui::controls::DialogIcon::Warning, true);
                    ui.label(if operation == Operation::Install {
                        "安装 OpenUUYC 虚拟扬声器和虚拟麦克风。此构建使用测试签名驱动，需要在允许测试驱动的启动环境中安装；是否允许加载由 Windows 判断。"
                    } else { "移除 OpenUUYC 虚拟扬声器和虚拟麦克风。请先关闭正在使用它们的应用。" });
                    let (yes, close) = crate::ui::controls::dialog_actions(
                        ui,
                        Some(
                            crate::ui::controls::DialogAction::new(title)
                                .enabled(!active && self.pending.is_none())
                                .danger(operation == Operation::Uninstall)
                                .disabled_hint(if active {
                                    "请先结束本机被控会话"
                                } else {
                                    "正在执行组件维护，请稍候"
                                }),
                        ),
                        Some("取消"),
                    );
                    accepted = yes;
                    dismissed |= close;
                });
            if accepted {
                self.audio_confirm = None;
                self.work_kind(Kind::AudioDriver, Some(operation), ctx.clone());
            } else if dismissed || result.should_close() {
                self.audio_confirm = None;
            }
        }
    }
    fn dialogs(&mut self, ctx: &egui::Context, active: bool, home: bool) {
        self.audio_dialog(ctx, active);
        self.vcam_dialog(ctx);
        if home
            && !self.offered
            && !active
            && self.pending.is_none()
            && self.confirm.is_none()
            && self.audio_confirm.is_none()
            && self.vcam_confirm.is_none()
            && self.error.is_none()
            && self.status.is_some()
            && ctx.memory(|m| m.top_modal_layer().is_none())
        {
            self.offered = true;
            let remember = (|| -> anyhow::Result<bool> {
                #[derive(Default, serde::Serialize, serde::Deserialize)]
                #[serde(default)]
                struct Prompts {
                    resident_install_seen: bool,
                }
                let mut prompts: Prompts = crate::storage::load_section("prompts")?;
                let seen = prompts.resident_install_seen;
                if !seen {
                    prompts.resident_install_seen = true;
                    crate::storage::save_section("prompts", &prompts)?;
                }
                Ok(seen)
            })();
            match remember {
                Ok(false) if self.status.as_ref().is_some_and(|s| !s.installed) => {
                    self.confirm = Some(Operation::Install)
                }
                Err(e) => self.error = Some(e.to_string()),
                _ => (),
            }
        }
        self.poll();
        crate::ui::controls::observe_notice(
            ctx,
            "component-error",
            "服务管理",
            crate::ui::controls::DialogIcon::Error,
            self.error.as_deref(),
        );
        if let Some(operation) = self.confirm {
            let mut accepted = false;
            let mut dismiss = false;
            let result = egui::Modal::new(egui::Id::new("component-confirm")).frame(crate::ui::controls::dialog_frame()).show(ctx, |ui| {
                ui.set_width(480.0);
                let verb = if operation == Operation::Uninstall {
                    "卸载服务"
                } else if self.status.as_ref().is_some_and(|s| s.installed && s.ready) {
                    "修复安装"
                } else if self.status.as_ref().is_some_and(|s| s.installed) {
                    "更新服务"
                } else {
                    "安装服务"
                };
                dismiss = crate::ui::controls::dialog_header(ui,verb,crate::ui::controls::DialogIcon::Warning,true);
                if operation == Operation::Install {
                    ui.label("安装被控服务、输入驱动及虚拟显示驱动，登录后自动启动托盘。允许被控时，重启后无需登录 Windows 即可连接。");
                    ui.label("程序安装到系统目录并创建桌面和开始菜单快捷方式，完成后重新打开控制中心。");
                    ui.label("当前账号授权和本机身份将加密保存在本机，由当前 Windows 用户和系统服务使用。退出账号会撤销授权。");
                    ui.checkbox(&mut self.allow_sas,"允许服务发送 Ctrl+Alt+Del");
                    let mut takeover = self.link_takeover();
                    if ui
                        .checkbox(
                            &mut takeover,
                            "用 OpenUUYC 打开 UU 远程协助邀请链接（uuremote://）",
                        )
                        .changed()
                    {
                        self.takeover_links = Some(takeover);
                    }
                    ui.collapsing("驱动与证书", |ui| {
                        if let Some((subject, thumbprint, _)) = Kind::InputDriver.certificate() { ui.label(subject); ui.label(egui::RichText::new(thumbprint).monospace().small()); }
                        ui.label("两个驱动共用此证书，安装时加入本机受信任根证书及受信任发布者。");
                        ui.hyperlink_to("显示驱动上游与许可证", "https://github.com/SudoMaker/SudoVDA");
                    });
                } else {
                    ui.label("停止开机被控，卸载服务和输入驱动，移除自启动与后台账号授权。");
                    ui.checkbox(&mut self.removal.remove_display_driver, "同时卸载 OpenUUYC 虚拟显示驱动" );
                    ui.checkbox(&mut self.removal.remove_audio_driver, "同时卸载 OpenUUYC 虚拟声卡" );
                    ui.checkbox(&mut self.removal.remove_virtual_camera, "同时卸载 OpenUUYC 虚拟摄像头" );
                    ui.label("保留程序本体、当前账号和设置，仍可在普通桌面以便携模式使用。");
                }
                for (kind, status) in &self.components {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(kind.label());
                        match status {
                            Ok(s) => {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(s.label.as_str()).color(MUTED),
                                    )
                                    .wrap(),
                                );
                            }
                            Err(e) => {
                                ui.add(
                                    egui::Label::new(egui::RichText::new(e.as_str()).color(RED))
                                        .wrap(),
                                );
                            }
                        }
                    });
                }
                let (yes, close) = crate::ui::controls::dialog_actions(
                    ui,
                    Some(
                        crate::ui::controls::DialogAction::new(verb)
                            .enabled(!active && self.pending.is_none())
                            .danger(operation == Operation::Uninstall)
                            .disabled_hint(if active {
                                "请先结束本机被控会话"
                            } else {
                                "正在执行服务维护，请稍候"
                            }),
                    ),
                    Some("取消"),
                );
                accepted = yes;
                dismiss |= close;
            });
            if accepted {
                self.confirm = None;
                self.work(Some(operation), ctx.clone());
            } else if dismiss || result.should_close() {
                self.confirm = None;
            }
        }
        if self.pending.is_some() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
}
impl DeviceCenterApp {
    pub(in crate::application::app) fn component_dialogs(&mut self, ctx: &egui::Context) {
        self.center_ui.components.poll();
        if std::mem::take(&mut self.center_ui.components.handoff) {
            crate::application::schedule_installed_handoff();
            self.exit_requested = true;
            self.exit_ready = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if self.exit_requested {
            return;
        }
        if std::mem::take(&mut self.center_ui.components.completed)
            && self.needs_login()
            && !self.logout_pending
        {
            self.begin_login(ctx);
        }
        if self.needs_login() || self.logout_pending {
            self.center_ui.components.confirm = None;
            self.center_ui.components.audio_confirm = None;
            return;
        }
        let active = self
            .host
            .as_ref()
            .is_some_and(|h| h.status().session_active);
        self.center_ui.components.dialogs(
            ctx,
            active,
            !self.needs_login() && self.center_ui.page == Page::Mine,
        );
    }
}
