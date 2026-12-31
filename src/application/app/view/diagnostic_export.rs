use super::*;
use crate::diagnostics::bundle::Input;

pub(super) use crate::diagnostics::bundle::ExportUi;

impl DeviceCenterApp {
    pub(super) fn diagnostic_export_button(&mut self, ui: &mut egui::Ui) {
        if self.center_ui.logs.export.button(ui) {
            let input = self.diagnostic_bundle_input();
            self.center_ui.logs.export.start(ui, input);
        }
    }

    fn diagnostic_bundle_input(&self) -> Input {
        use serde_json::json;
        let mut private_values = vec![self.account_name.clone()];
        if let Some(devices) = &self.devices {
            for device in std::iter::once(&devices.current_device).chain(&devices.devices)
            {
                private_values.extend([device.device_id.clone(), display_alias(device).to_owned()]);
            }
        }
        for (row, value) in &self.diagnostics.rows {
            if *row == super::super::diagnostics::Row::DeviceName {
                private_values.push(value.clone());
            }
        }
        let viewers:Vec<_>=self.viewers.active.iter().filter_map(|entry|entry.handle.info()).map(|v|{
            if let Some(target)=&v.target{private_values.extend([target.device_id.clone(),target.alias.clone()]);}
            json!({"connection":v.connection,"decoder":v.decoder,"video_format":v.video_format,"remote_encoder":v.remote_encoder,"remote_capture":v.remote_capture,"playing":v.playing})
        }).collect();
        let host = self.host.as_ref().map(|h| h.status());
        let decoding=self.diagnostics.probe.as_ref().map(|r|json!({"message":r.message,"backends":r.backends.iter().map(|b|json!({"backend":b.name,"device":b.device,"sizes":b.sizes,"formats":b.rows.iter().map(|r|json!({"format":r.format,"results":r.cells.iter().map(|c|json!({"status":c.status.label(),"detail":c.detail})).collect::<Vec<_>>()})).collect::<Vec<_>>()})).collect::<Vec<_>>()}));
        Input {
            private_values,
            summary: json!({"graphics":self.diagnostics.graphics,"local_display":{"width":self.local_display.width,"height":self.local_display.height,"refresh_hz":self.local_display.refresh_hz},"viewers":viewers,"host":host,"decoder_checks":decoding}),
        }
    }
}
