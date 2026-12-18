//! The model/view contract is independent of platform and renderer.
pub(crate) trait App {
    fn title_bar_alert(&self) -> Option<super::chrome::TitleBarAlert> {
        None
    }
    /// 这台机器正在被远程访问。托盘角标与标题栏提示共用这一个判定，免得出现
    /// 窗口说被控、托盘却没反应。
    fn controlled(&self) -> bool {
        self.title_bar_alert().is_some()
    }
    fn uses_tray(&self) -> bool {
        true
    }
    fn ui(&mut self, ui: &mut egui::Ui);
    fn on_focus_changed(&mut self, _focused: bool) {}
    /// Return false to keep the window alive (for example, while confirming exit).
    fn on_close_requested(&mut self) -> bool {
        true
    }
    fn exit_ready(&self) -> bool {
        false
    }
    fn on_exit(&mut self) {}
}

pub(crate) struct WindowConfig {
    pub viewport: egui::ViewportBuilder,
    pub centered: bool,
    pub notification: bool,
    /// No caption and no placement of its own: the app positions and shows
    /// the window itself (a drop zone that appears during a drag).
    pub floating: bool,
    /// For a tray-capable control center, false defers the icon until activation.
    pub tray_on_start: bool,
}

pub(crate) type AppFactory = Box<dyn FnOnce(&egui::Context, Option<String>) -> Box<dyn App> + Send>;

pub(super) struct AppSession(pub(super) Box<dyn App>);

impl Drop for AppSession {
    fn drop(&mut self) {
        self.0.on_exit();
    }
}
