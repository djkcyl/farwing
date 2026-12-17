//! CLI prompts and the login owner's device runtime.
use anyhow::{Context, Result};

use crate::account::auth::{CredentialStores, KeyringSessionStore};
use crate::account::client::ProfileDevice;
use crate::account::server::{ProfileServer, ServerConfig};
use crate::session::device_session::{DeviceHandle, DeviceRuntime};
use farwing_client_core::account::login;

pub use login::{Credentials, LoginOutcome, LoginProgress};
pub(crate) use login::LoginCommitGate;
#[cfg(all(windows, feature = "desktop"))]
pub(crate) use login::error_message;
pub(crate) type PreparedLogin = login::PreparedLogin<KeyringSessionStore>;

/// Command-line login: prompts for anything not given on the command line.
pub async fn interactive_login(
    server: Option<String>,
    username: Option<String>,
    password_stdin: bool,
) -> Result<LoginOutcome> {
    if let Some(address) = server {
        let config = ServerConfig::new(&address, None, None)?;
        config.save()?;
        println!("服务器已设置为 {}", config.origin());
    }
    let server = ServerConfig::require()?;
    #[cfg(target_os = "linux")]
    let password_stdin = {
        use std::io::IsTerminal as _;
        let terminal = std::io::stdin().is_terminal();
        anyhow::ensure!(
            terminal || password_stdin,
            "Use --password-stdin with redirected input"
        );
        !terminal
    };
    let username = match username {
        Some(username) => username,
        None => prompt("用户名：")?,
    };
    let password = if password_stdin {
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .context("读取密码失败")?;
        line.trim_end_matches(['\r', '\n']).to_owned()
    } else {
        crate::platform::credentials::read_hidden("密码：")?
    };
    let credentials = Credentials::new(&username, password)?;
    println!("正在登录 {} ……", server.origin());
    login_with_progress(credentials, |progress| match progress {
        LoginProgress::ValidatingSavedSession => println!("正在验证保存的登录态……"),
        LoginProgress::RegisteringDevice => println!("正在登记本机设备……"),
        LoginProgress::DeviceRegistered => println!("本机设备已登记，凭据保存在系统凭据存储中。"),
        LoginProgress::SubmittingCredentials => println!("正在验证用户名和密码……"),
    })
    .await
}

fn prompt(label: &str) -> Result<String> {
    use std::io::Write as _;
    print!("{label}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).context("读取输入失败")?;
    Ok(line.trim().to_owned())
}

pub async fn login_with_progress<F>(credentials: Credentials, report: F) -> Result<LoginOutcome>
where
    F: FnMut(LoginProgress),
{
    let device = DeviceRuntime::start(CredentialStores::for_profile())?;
    let result = prepare_login_with_gate(
        device.handle(),
        LoginCommitGate::default(),
        credentials,
        report,
    )
    .await
    .and_then(PreparedLogin::commit);
    device.close().await;
    result
}

pub(crate) async fn prepare_login_with_gate<F>(
    device: DeviceHandle,
    gate: LoginCommitGate,
    credentials: Credentials,
    report: F,
) -> Result<PreparedLogin>
where
    F: FnMut(LoginProgress),
{
    let server = ServerConfig::require()?;
    let device = ProfileDevice::new(device);
    login::prepare_login_with_gate(&server, &device, gate, credentials, report).await
}
