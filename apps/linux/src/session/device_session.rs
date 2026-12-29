//! Linux credentials and hardware sampling for the shared registration runtime.
pub(crate) use crate::desktop::account::device::{DeviceHandle, DeviceRuntime};
use crate::account::reporting;
use crate::account::server::{ProfileServer, ServerConfig};
use anyhow::Result;
use farwing_client_core::account::registration::{Reply, Request, runtime};

#[derive(Clone, Copy)]
pub(crate) struct Registration;

impl runtime::Backend for Registration {
    fn server(&self) -> Result<ServerConfig> {
        ServerConfig::require()
    }

    async fn register(&self, request: Request) -> Result<Reply> {
        reporting::update(|s| s.registration = "正在读取本机信息".into());
        let hardware =
            tokio::task::spawn_blocking(crate::platform::device_profile::Hardware::read).await??;
        request
            .send(hardware.profile(), crate::product::SUPPORTS_HOST, |body| {
                reporting::update(|s| {
                    s.hardware = Some(hardware);
                    s.reported_name = body.name.clone();
                    s.client_id = body.installation_id.clone();
                    s.reported_controllable = body.policy.control;
                    s.registration = "正在上报设备信息".into();
                });
            })
            .await
    }

    fn report(&self, result: Result<&str, &anyhow::Error>) {
        reporting::update(|s| match result {
            Ok(device_id) => {
                s.device_id = device_id.to_owned();
                s.registration = "上报成功".into();
                s.registered_at = Some(chrono::Utc::now().timestamp());
            }
            Err(error) => s.registration = format!("上报失败：{error:#}"),
        });
    }
}
