<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/horizontal-dark.svg">
    <img alt="Farwing" src="assets/brand/horizontal-light.svg" width="380">
  </picture>
</p>

# Farwing

Farwing 是可自建、可独立部署的远程控制与桌面串流软件，定位类似 Moonlight 与 RustDesk：原生客户端、自建的 **Farwing Server** 和双方共享的 **Farwing Protocol**。

| 组件 | 位置 | 说明 |
| --- | --- | --- |
| Farwing Client | 仓库根目录 | Windows 主控、被控及远程协助 |
| Farwing Linux | [`apps/linux/`](apps/linux/) | Linux 主控预览 |
| Farwing Server | [`server/`](server/README.md) | Rust 服务端：HTTPS 管理面、WSS 在线与会话协调、SQLite、TURN 凭据与可选内置 STUN/TURN；自带网页端（用户中心、管理后台、浏览器里的远程桌面） |
| Farwing Protocol | [`docs/protocol/`](docs/protocol/farwing-protocol.md)、[`crates/protocol`](crates/protocol) | 客户端与服务端共享的协议规范与线上类型 |

媒体通过 WebRTC 端到端传输（DTLS-SRTP），中继使用标准 TURN，服务端不接触、不重编码音视频。

项目的目标与方向见 [docs/vision.md](docs/vision.md)。

当前分支使用 **Farwing Protocol 3**，客户端与服务端须使用同一版本。旧版数据库没有迁移路径。早期迁移记录见 [docs/migration-status.md](docs/migration-status.md)，会话设计见 [docs/protocol/v2-design.md](docs/protocol/v2-design.md)；具体协议版本以 [`crates/protocol`](crates/protocol) 的定义为准。

## 快速开始

1. 部署服务端（详见 [server/README.md](server/README.md)）：运行 `farwing-server`，用浏览器打开 `https://<服务器>:8443/setup`，输入控制台打印的初始化码，创建管理员并完成设置，然后在网页端创建账号或生成邀请码。

   浏览器打开 `https://farwing.example.com:8443/` 即为网页端：管理员可以在“管理”中创建账号、生成邀请码、查看设备与会话、发布客户端更新；所有账号可以管理设备与好友，并在浏览器中连接自己或好友共享的设备（按授权观看与控制）。

2. 在 Windows 上运行 `Farwing.exe`，填写服务器地址（自签名证书需核对并信任指纹），用管理员创建的账号登录。命令行方式：

   ```powershell
   Farwing.exe server set farwing.example.com:8443 --pin <证书 SHA-256 指纹>
   Farwing.exe login --username alice
   Farwing.exe devices
   Farwing.exe connect --device-id <设备ID>
   ```

完整用法（被控、远程协助、多实例 profile）见 [docs/client-usage.md](docs/client-usage.md)。

## 能力

以下是 Windows 客户端与网页端的功能。Linux 主控预览的范围见下方构建说明。

- 账号与设备管理、在线状态、设备改名/移除、壁纸、同账号设备互访、好友与按设备授权、多人同时连接
- 远程协助：9 位设备号 + 验证码 / 本机确认 / 验证码加确认，游客协助，最近与收藏
- 局域网发现、地址直连与配对（不经服务器）
- 音视频串流：H.264 / H.265 / AV1、硬件与软件编解码、HDR、多显示器、显示设置、虚拟屏、本地比例拉伸（不修改远端分辨率）；全屏时悬停顶部展开操作栏；桌面声音与仅音频连接
- 远程输入（键鼠）、麦克风与虚拟声卡、剪贴板、文件传输、拖放、批注
- 端口转发（TCP/UDP）、远程电源操作与网络唤醒、无人值守、后台服务、安装与更新
- 服务端网页端：用户中心、管理后台（账号、邀请码、设备、会话、更新公告、在线设置、审计日志、管理员二次验证），以及浏览器远程桌面（账号设备、好友共享设备、短号 + 访问码的访客；观看，按授权的键鼠、剪贴板、文件与麦克风），见 [docs/web-console.md](docs/web-console.md)

虚拟显示、输入和音频驱动是可选组件。Windows 客户端内嵌签名驱动包，安装时需要单独授权，详见下文“驱动”。

## 构建客户端

### Windows

需要 Windows 10/11 x64、Rust stable（MSVC，开发使用 1.95）、Visual Studio C++ 构建工具、Windows SDK、CMake 和 NASM，命令行工具需加入 PATH。

```powershell
cargo build --release          # 产物 target\release\Farwing.exe
cargo dist                     # 打包单文件 EXE，产物在 target\dist\
cargo dist --native            # 仅构建原生 EXE
cargo fast                     # 本地迭代，产物 target\fast\Farwing.exe
cargo fast-test --lib          # 本地迭代的单元测试
```

`release` 为了保持验证过的代码生成，主 crate 只用一个代码生成单元，改动一处也要重新优化整个 crate（约 9 分钟）。`cargo fast` 使用继承 `release` 的 `fast` 配置：并行代码生成、增量编译，并用 Rust 自带的 `rust-lld` 链接，改动一处后重编约 20 秒；测试与自查用它，发布包仍用 `cargo dist`。（mold 只支持 Linux；时间主要花在编译主 crate，链接只占 2 秒左右。）服务端同样提供 `cargo fast`（不做 LTO，改动一处约 5 秒）。

### Linux 主控预览

在 [Package Farwing](https://github.com/djkcyl/farwing/actions/workflows/package.yml) 中选 `linux-client` 可直接下载 Linux x86_64 主控压缩包。解压后进入目录，运行 `sha256sum -c SHA256SUMS.txt` 校验文件，再运行 `./Farwing`。发布包在 Ubuntu 24.04 构建。

在 x86-64 Linux 上使用 Rust stable、C/C++ 工具链、CMake、NASM、`pkg-config`、libclang、libva 头文件和 ALSA 开发库构建。Ubuntu 24.04 对应的开发包见 [Linux 构建工作流](.github/workflows/linux.yml)。

```sh
cd apps/linux
cargo build --locked --release --bin Farwing
./target/release/Farwing
```

桌面界面需要 X11 或 Wayland、OpenGL；账号和设备身份使用系统的 Secret Service（如 GNOME Keyring 或启用 Secret Service 的 KWallet）。中文设备名需要系统安装 CJK 字体。账号连接使用同版本的 Farwing Server，自签证书需核对 SHA-256 指纹。也可以从未登录的设备中心使用短号协助、地址直连或局域网配对。

近期聊天消息和图片缩略图按账号和频道加密缓存，密钥由 Secret Service 保管。退出登录时清除本地聊天缓存。

命令行用 `./target/release/Farwing --help` 查看。`server probe <地址>` 查看服务器证书，`server set <地址> --pin <指纹>` 保存自签服务器，`login --username <用户名>` 登录，`devices` 列出设备，`connect --device-id <设备ID>` 打开观看窗口。

在设备详情中确认唤醒离线设备后，主控可通过同一局域网的网卡发送 Wake-on-LAN 广播。

Linux 主控支持桌面和声音、键鼠、串流设置及多屏观看。登录后可在设备详情打开「文件传输」，浏览本机和被控端目录，上传、下载并管理传输队列。VA-API 支持 H.264、H.265 Main 和 AV1 Profile 0 的 8-bit 4:2:0 硬解，需要可访问的 DRM render node 和对应显卡驱动。x86-64 还提供 H.264 / AV1 的 8-bit 4:2:0 或 4:4:4 软件解码，软解协商上限为 1080p。Linux 被控和 HDR 待移植。

设备中心会同步在线状态、设备分组和详情。全屏工具栏悬浮在画面上方，移到顶部手柄可展开。切换设备时，原窗口保留到新窗口开始显示画面；切换失败或取消时可以继续使用原设备。首次使用默认按活动屏幕的最高刷新率自动选择帧率。

设备中心在后台时，新的账号和聊天通知可通过桌面通知服务显示。点击操作、勿扰和隐藏内容设置见[通知说明](docs/notifications.md)。

开启键鼠控制后，将鼠标放在远端画面内，`Ctrl+C`、`Ctrl+X` 和 `Ctrl+V` 使用远端设备的剪贴板。本地输入框仍使用 Linux 剪贴板。游戏和 3D 软件可在「高级设置 → 鼠标模式」选择「使用被控端鼠标」发送相对位移。默认按 `Ctrl+Shift+Alt+Z` 退出控制。

Linux 主控的剪贴板支持纯文本、HTML、RTF、图片和文件。自动同步默认开启，按远端设备保存；「高级设置 → 获取被控剪贴板」可在仅观看时取回当前内容。支持 X11 和提供剪贴板数据控制协议的 Wayland。接收文件需要可用的 FUSE，实际粘贴时读取文件内容。跨桌面文件拖放待适配。

排查 Linux 主控问题时，在「设置 → 日志 → 导出诊断包」保存本机的脱敏日志和诊断摘要。

聊天支持粘贴图片和多选附件，文件选择使用桌面门户（XDG Desktop Portal），门户不可用时尝试 Zenity。下载附件优先使用系统的 XDG 下载目录。

服务端是独立的 Cargo 工作区，构建方法见 [server/README.md](server/README.md)。

## 用 GitHub Actions 打包

打开 [Package Farwing](https://github.com/djkcyl/farwing/actions/workflows/package.yml)，点击 **Run workflow**，选择 `next` 分支，再从 **打包内容 / Package** 下拉框选择目标。

| 选项 | 下载内容 |
| --- | --- |
| `all`（默认） | 以下全部五项产物 |
| `bundle` | 沿用原目录结构的完整 ZIP，内含 Windows 客户端、Windows 服务端、双架构 Linux 服务端包、文档和校验清单 |
| `windows-client` | Windows x64 单文件客户端 |
| `linux-client` | Linux x86_64 主控预览包，含程序、使用说明、许可证和 SHA-256 清单 |
| `windows-server` | 内嵌 Web 控制台的 Windows x64 服务端 |
| `linux-server` | Linux x86_64 与 ARM64 静态服务端、内嵌 Web 控制台和安装脚本 |

选择单项只构建该项所需的组件。Linux 主控独立下载，完整 ZIP 保持原布局。需要服务端时，所有服务端共用同一次 Web 构建。下载任务摘要中的文件，产物保留 14 天。`build-` 开头的中间文件保留 1 天。工作流不创建标签或发布 Release。

本地已有编译产物时可运行 `python packaging/release/build.py` 生成完整 ZIP 和 Linux 服务端包。加 `--target linux-client` 或 `--target linux-server` 可单独生成对应的压缩包。五种产物都可以用 `python packaging/release/verify.py <文件路径>` 单独校验。完整 ZIP 会校验内含的 Linux 服务端包。同目录下还有同版本的 Linux 服务端包时，脚本也会检查两份文件是否完全一致。

## 驱动

虚拟显示、输入与虚拟声卡驱动的源码在 [`drivers/`](drivers/README.md)，其硬件 ID、设备名与接口 GUID 见 [docs/dev/identity.md](docs/dev/identity.md)。`next` 分支的 [assets/drivers/](assets/drivers/) 提供项目自签名驱动包和公钥证书。Actions 使用这些文件构建 Windows 客户端。自行修改驱动时，按驱动说明用 WDK 构建并重新签名。未嵌入驱动包的构建中，相关安装入口会提示该构建未包含驱动，其余功能不受影响。

## 文档

- [客户端使用说明](docs/client-usage.md)
- [服务端部署与管理](server/README.md)；[网页端](docs/web-console.md)
- [Farwing Protocol 规范](docs/protocol/farwing-protocol.md) 与 [对端消息定义](docs/protocol/peer-messages.md)；[v2 设计与决策记录](docs/protocol/v2-design.md)
- [迁移状态与验证结果](docs/migration-status.md)
- [系统组件身份](docs/dev/identity.md)
- [新平台接入说明](docs/dev/new-platform.md) · [解耦收尾审计](docs/dev/decoupling-closeout.md) · [仓库开发约束](AGENT.md)

## 许可与来源

Farwing 以 [AGPL-3.0-only](LICENSE) 发布。

第三方代码及其派生部分保留各自的许可（FFmpeg 派生部分为 LGPL-2.1-or-later，rav1d/dav1d 为 BSD-2-Clause 等），详见 [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES) 与各目录下的许可文件。


## 鸣谢

- [SudoVDA](https://github.com/SudoMaker/SudoVDA) 与 [Microsoft Windows Driver Samples](https://github.com/microsoft/Windows-driver-samples)：虚拟显示驱动的源码基础，以及虚拟音频驱动的示例参考。
- [FFmpeg](https://ffmpeg.org/)：视频编解码基础算法及硬件解码适配。
- [rav1d](https://github.com/memorysafety/rav1d) / dav1d：AV1 软件解码核心及 SIMD 实现。
- [Cisco OpenH264](licenses/openh264-algorithms.txt)：软件编码器的码率控制、屏幕变化检测与运动搜索等算法参考。
- [WebRTC](https://webrtc.googlesource.com/src/+/refs/branch-heads/5481/)、[WebRTC-rs](https://github.com/webrtc-rs/webrtc) 与 [goog_cc](https://github.com/kixelated/goog_cc)：实时传输、音频接收处理与拥塞控制基础。
- Opus / [SpeexDSP](crates/audio/src/COPYING.SpeexDSP)：音频编解码与重采样算法。
- egui / [egui-directx11](https://github.com/NekomaruQwQ/egui-directx11)：图形界面与渲染基础。
- [coturn](https://github.com/coturn/coturn) 与 [webrtc-rs turn](https://github.com/webrtc-rs/webrtc)：TURN 中继（外部部署或服务端内置）。

完整的第三方来源与许可说明见 [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES)。
