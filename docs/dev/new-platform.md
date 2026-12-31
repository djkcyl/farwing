# 新平台接入说明

Farwing 的 Windows 客户端在仓库根目录，Linux 主控在 [`apps/linux/`](../../apps/linux)。两端依赖同一套协议、网络、会话、声音和界面库，共用的桌面应用代码放在 [`apps/desktop/`](../../apps/desktop)。新平台使用独立的 Cargo 工程和锁文件。

先选要交付的客户端角色，再进入对应章节。

| 目标 | 首先要跑通的路径 | 第一个可观察的结果 |
| --- | --- | --- |
| 新增主控端 | [独立工程](#3-建立工程) → [主控回环](#最小主控从连接到出画面) → [观看窗口](#接入观看窗口) | 先收到并解码 H.264 首帧，再在本机窗口呈现 |
| 在通话中发画面 | [角色特性](#选择角色和设备库) → [语音频道和私信通话](#语音频道和私信通话) | 保持本机被控关闭，通话对端能收到已授权的音视频 |
| 新增桌面被控端 | [设备登记](#设备注册和资料发布) → [会话](#接入被控会话) → [媒体后端](#接入被控媒体后端) → [功能通道](#被控端声音输入与功能通道) | 两名观看者复用一条管线，单独撤销一人的控制权不影响另一人 |
| 需要后台常驻 | [连接归属](#常驻进程协助与系统操作) → [直连](#网络配置和直连) | 前台观察后台状态，维护暂停保留登录，退出登录后旧身份不再自动恢复 |

开发前先看[仓库开发约束](../../AGENT.md)。涉及非 Windows 被控端上线时，先核对[协议限制](#7-协议上要注意的)。

Farwing 尚未发布，共享库的接口和线上协议都还会变，不保证兼容旧版本。按本文接入的代码需要跟着 `next` 分支走。

## 1. 现在能接入什么

| 范围 | 状态 |
| --- | --- |
| 主控：登录、连接、观看 | 共享库已覆盖，有可运行的参考（第 4 节） |
| 观看窗口 | 解码切换、画面队列、追帧和尺寸计算已共享。使用 egui 时还可直接复用观看控件与紧凑性能面板 |
| 设备在线状态与列表 | 共享库负责实时连接、断线恢复、推送合并、设备分组和详情缓存。应用负责账号存储、进程协调和界面 |
| 主控：键鼠、触控、笔与观看快捷键 | 输入归属、坐标映射、快捷键匹配和窗口焦点策略已共享。应用采集原生事件并执行系统操作 |
| 主控：声音与麦克风、文件、端口转发 | 状态机、处理和传输在共享库，应用接上采集、设备选择和界面（第 4、5 节） |
| 主控：远程诊断、被控端升级后的重连 | 诊断下载、完整性校验和重连在共享库，应用负责选择保存目录和展示进度（第 4 节） |
| 主控：剪贴板 | 请求、传输、流量控制和内存后端已共享。应用负责本机格式与系统剪贴板（第 4 节） |
| 主控：拖放 | 握手、双向拖放、文件交换、原手势交还和取消已共享。应用接入本机拖放、文件对象和指针操作（第 4 节） |
| 文字聊天 | 连接、消息、历史、附件和通知状态在共享库里，应用负责显示、下载位置和本机缓存保护 |
| 语音频道与私信通话 | 语音会话、轨道、音频处理和视频收发已共享。应用接入本机采集、呈现和设备回调 |
| 被控：会话与权限 | 已共享准入、会话编排、参与者生命周期和授权策略，见第 4 节 |
| 被控：屏幕采集、编码与显示器 | 共享采集接口、编码器选择、多观看者管线与布局恢复策略，平台接入设备和系统操作，见第 4 节 |
| 被控端输入与批注 | 共享输入授权、按键释放、触笔与触点状态、批注模型。应用提供输入注入和绘制窗口 |
| 被控端文件、拖放、端口与诊断 | 共享通道、流量控制、任务与撤权处理。应用提供用户会话、本机文件操作和脱敏归档 |
| 本机服务与远程协助 | 共享身份选择、常驻状态同步、授权流程及电源和唤醒请求调度。应用提供进程通信、确认界面和设备操作 |

Linux 主控可参考[设备同步](../../apps/linux/src/session/controller/devices.rs)、[多窗口切换](../../apps/linux/src/application/linux/viewers.rs)和[原生解码](../../apps/linux/src/media/decoder/linux.rs)。第 8 节列出共享库、主控回环和本机验收的命令与范围。

## 2. 分层

```text
你的应用（apps/<平台>/）
  ├── 原生窗口、解码与呈现、输入、凭据存储、系统集成
  ├── apps/desktop          可选的桌面应用组装、通道和窗口内容
  ├── farwing-ui            可选的 egui 主题、观看控件和性能面板
  ├── farwing-audio         声音处理、播放与麦克风（依赖 farwing-client-core）
  └── farwing-client-core   账号、会话、功能状态、媒体策略
        ├── farwing-protocol   线上类型、身份算法、版本与能力名
        └── farwing-net        信令、NAT、RTC 连接、数据通道、收发
              ├── farwing-protocol
              └── farwing-rtc-wire 与 vendor/ 下的 WebRTC
```

| 位置 | 负责 | 不负责 |
| --- | --- | --- |
| [`crates/protocol`](../../crates/protocol) | 双方共用的消息、身份算法、帧格式、版本 | 本机探测、界面、网络任务 |
| [`crates/net`](../../crates/net) | 建连、分帧、消息路由、传输恢复、拥塞控制、重传与纠错 | 登录、授权、配置文件、文案 |
| [`crates/client-core`](../../crates/client-core) | 设备与账号、控制面接口、会话编排、权限、功能状态 | 窗口、系统接口、硬件 |
| [`crates/audio`](../../crates/audio) | Opus 编解码、抖动缓冲、混音、重采样、回声消除，以及用它们的播放和麦克风；经 `cpal` 打开声音设备 | 设备选择的界面与保存；某个系统特有的音频接口，由应用通过挂钩加入（第 5 节） |
| [`crates/ui`](../../crates/ui) | 内置字体、主题、基本控件、连接进度、设备菜单、画面标签、标题按钮、紧凑性能面板 | 窗口事件、解码、网络、系统字体和设备操作 |
| [`apps/desktop`](../../apps/desktop) | 桌面账号、连接池、主控通道、解码和呈现队列、文件和转发窗口 | 独立入口、操作系统资源所有权 |
| 应用 | 生命周期、界面、本机资源、系统权限、安装与更新 | 另一套握手、重连、文件协议或码率算法 |

规则：

1. 应用依赖库，库不依赖应用。库需要本机信息时，由应用传入值、事件，或实现库里定义的接口（第 5 节）。
2. 不在 Windows 根包（仓库根目录的 `src/`）里加其他平台的条件编译。根包顶部的 `compile_error!` 是有意保留的。
3. `farwing-net` 和 `farwing-client-core` 只依赖平台无关的类型和接口。系统 API、原生窗口和设备句柄由应用封装。`farwing-client-core` 设了 `#![forbid(unsafe_code)]`。`farwing-audio` 的抖动缓冲使用 C++，`unsafe` 限于这处绑定。
4. 不改 `vendor/`。Windows 客户端和服务端共用这套 WebRTC 补丁，确有问题请先开 issue。
5. 不另写握手、重连、保活、码率或文件协议。共享实现不够用时，改共享实现。

### 复用桌面应用

接入自有界面时，可以直接使用下文的共享库和会话接口。希望复用 Farwing 桌面界面时，从 [Windows 入口](../../src/lib.rs) 和 [Linux 入口](../../apps/linux/src/lib.rs) 对照接入。`apps/desktop` 是随应用编译的 Rust 模块，使用应用提供的凭据、网络监听、媒体设备和窗口类型。它没有独立的 Cargo 清单。

| 接入位置 | 共享实现 | 本机需要提供 |
| --- | --- | --- |
| [桌面入口](../../apps/desktop/mod.rs) | 账号、注册生命周期、信令、连接池、观看流程、更新和通用控件 | 独立的应用清单、原生后端和角色选择。先对照 [Linux 主控](../../apps/linux/Cargo.toml) 逐项接入 |
| [文件后端](../../apps/desktop/file_transfer/storage.rs) | 两个桌面端的目录扫描、文件计划、写入和续传，内部装配 `LocalFiles` | 本机路径和目录操作。保留在文件模块内，避免目录句柄和接收中的文件对其他模块可见。也可直接实现 [`LocalFiles`](../../crates/client-core/src/features/file_transfer/storage.rs) |
| [快捷键编辑器](../../apps/desktop/shortcut_editor.rs) | 编辑、冲突校验和保存 | 窗口持有按键录制状态和文件锁。结束、失焦或取消时释放本机捕获 |
| [聊天页面](../../apps/desktop/chat/mod.rs) | 消息、会话、文件选择交互和设置 | 由窗口提供 `Media`、文件选择器及原生通话状态。纯文字端可以不提供通话和粘贴图片的能力 |

文件、快捷键和聊天分别在对应的原生模块内接入，其余共享代码由桌面入口组织。新增通用逻辑时，优先扩展现有共享库或入口下的模块，避免在两个应用目录里分别增加指向同一源码的路径。

`controller` 决定是否接入观看和控制能力，`device-center` 只选择桌面控件和窗口内容。Windows 的 `desktop` 和 Linux 的 `controller` 已选中它。Windows 单独启用 `device-center` 可检查控件是否意外依赖被控功能。这个组合不包含完整的设备中心可执行程序。

[内置字体](../../crates/ui/src/fonts.rs) 由 `farwing-ui` 的[构建脚本](../../crates/ui/build.rs) 处理。原生端负责寻找系统中文字体。不同窗口可以共享字节，各自保留字体回退顺序。

## 3. 建立工程

下面在 `apps/platform-probe/` 新建示例工程，验证依赖和平台识别。示例只打印本机平台和应用版本。已有的 Linux 工程可直接按第 8 节构建和验证。

把这段内容保存到 `apps/platform-probe/Cargo.toml`。

```toml
[package]
name = "farwing-platform-probe"
version = "0.1.0"
edition = "2024"
publish = false
license = "AGPL-3.0-only"

[workspace]

[features]
default = ["controller"]
controller = ["farwing-client-core/controller"]
publish = ["farwing-client-core/publish"]
host = ["farwing-client-core/host", "publish"]

[dependencies]
farwing-client-core = { path = "../../crates/client-core", default-features = false }
farwing-net = { path = "../../crates/net" }
farwing-protocol = { path = "../../crates/protocol" }

# 路径依赖里的补丁不会被继承，每个 Cargo 根都要自己声明。
[patch.crates-io]
dtls = { path = "../../vendor/dtls" }
interceptor = { path = "../../vendor/interceptor" }
rtcp = { path = "../../vendor/rtcp" }
turn = { path = "../../vendor/turn" }
webrtc-ice = { path = "../../vendor/webrtc-ice" }
webrtc-sctp = { path = "../../vendor/webrtc-sctp" }
webrtc-srtp = { path = "../../vendor/webrtc-srtp" }
webrtc-util = { path = "../../vendor/webrtc-util" }
```

把下面的入口保存到 `apps/platform-probe/src/main.rs`。

```rust
use farwing_client_core::{account::DeviceProfile, i18n, product};

fn main() {
    product::set_version(env!("CARGO_PKG_VERSION"));
    i18n::set(i18n::Language::ZhCn);

    let profile = DeviceProfile {
        platform: product::platform(),
        name: "Farwing test".to_owned(),
        os: std::env::consts::OS.to_owned(),
        hardware: None,
    };
    println!("{} {} {}", profile.name, profile.platform.as_str(), product::version());
}
```

在仓库根目录运行以下命令。第一次检查会生成应用自己的 `Cargo.lock`，后续检查带上 `--locked`，把锁文件随应用一起提交。

```sh
cargo check --manifest-path apps/platform-probe/Cargo.toml
cargo run --locked --manifest-path apps/platform-probe/Cargo.toml
cargo check --locked --manifest-path apps/platform-probe/Cargo.toml --no-default-features --features host
cargo tree --locked --manifest-path apps/platform-probe/Cargo.toml --edges normal,build --prefix none
```

在 Linux 上运行时应打印 `Farwing test linux 0.1.0`，在 Windows 上则为 `Farwing test windows 0.1.0`。目录名不会影响平台识别。[`product::platform()`](../../crates/client-core/src/product.rs) 按编译目标返回平台枚举，未识别时返回 `Unknown`。登记时应用要显式填写 [`DeviceProfile.platform`](../../crates/client-core/src/account/mod.rs)。在首次登记或建连前调用 `set_version`，线上报告的应用版本取自可执行程序。

### 选择角色和设备库

示例清单的三个特性把应用的角色传给核心库。按下表给 `cargo check --locked --manifest-path apps/platform-probe/Cargo.toml` 追加参数。声音库是独立的可选依赖，表中最后一列需要在添加它时单独设置。

| 接入范围 | 追加参数 | 使用 `farwing-audio` 时开启 |
| --- | --- | --- |
| 仅账号和设备列表 | `--no-default-features` | 无需声音库 |
| 主控、文字聊天 | 默认启用 `controller` | 播放声音时启用 `controller` |
| 主控加通话发布 | `--features publish` | `controller,publish` |
| 仅被控 | `--no-default-features --features host` | `publish` |
| 主控与被控 | `--features host` | `controller,publish` |

`farwing-client-core/host` 会启用该库的 `publish`，不会自动启用声音库的发布能力。若要在本机实现完整的被控后端，按实际引用在上面的 `[dependencies]` 里增加相应依赖。例如，采用现有音频发送器并实现 `peer::Platform` 的仅被控应用可加入以下内容。

```toml
farwing-audio = { path = "../../crates/audio", default-features = false, features = ["publish"] }
webrtc = { path = "../../vendor/webrtc" }
anyhow = "1.0"
tokio = { version = "1.49", features = ["rt-multi-thread", "macros", "sync", "time"] }
tokio-util = { version = "0.7", features = ["rt"] }
```

- **工具链。** 使用 Rust stable，本仓库开发时使用 1.95。x86 和 x86_64 的 AV1 软件解码需要 NASM。声音库会编译 [NetEq](../../vendor/webrtc_neteq)，需要 C++ 编译器。Linux 上使用 `cpal` 访问声音设备时需安装 ALSA 开发文件。若采用 egui，添加 [`farwing-ui`](../../crates/ui/Cargo.toml) 并与它使用同一版 egui。
- **核对来源。** 检查上面 `cargo tree` 的输出，`webrtc` 和补丁表中的八个包都应指向本仓库的 `vendor/`。版本号一致无法证明源码相同。应用直接使用 WebRTC 类型时也要使用同一份路径依赖。
- **仓库外的工程。** 将依赖路径改成实际位置。从首次解析依赖起，每次 Cargo 调用都带上 `--config <farwing>/.cargo/farwing-rtc.toml`。参考[独立工作区测试](../../xtask/tests/rtc_sources.rs)。

## 4. 组装主控与被控

### 最小主控从连接到出画面

先运行 [主控回环测试](../../crates/client-core/tests/portable_controller.rs)。两条用例都用真实 RTC 连接、FCT 握手和 H.264 软解，不需要窗口或音频设备。

- [共享连接示例](../../crates/client-core/tests/support/viewer.rs) 用 `ControllerConnection::establish_on` 接管已认证的信令，刻意不绑定端口隧道，等待文件通道就绪后请求采集、解码首帧。随后用同一条连接传输测试数据，验证诊断权限、数据先于就绪消息到达、校验失败和取消时的清理。
- [通道示例](../../crates/client-core/tests/support/control.rs) 和 [模拟被控端](../../crates/client-core/tests/support/host.rs) 展示底层消息交换。另一条用例还会触发 ICE 重启。

登录与取票、直连 TLS、真实网络的候选和最终窗口呈现仍要在目标平台验证。

### 先接入在线状态和设备列表

这一层不依赖播放器或被控实现。仅验证账号和设备同步时，`farwing-client-core` 可以关闭全部角色特性。

1. 通过 [`AccountDevice`](../../crates/client-core/src/account/client/mod.rs) 提供设备身份和凭据存储。直接使用 `Arc<AccountSession<D>>` 即可。应用另有账号对象时，让它实现 `AccountClient`，通过 `account()` 借出同一份会话。
2. 建立 [`session::presence::Profile`](../../crates/client-core/src/session/presence/online.rs)。`server` 用 [`ServerUpdates`](../../crates/client-core/src/account/server_changed.rs) 提供当前服务器设置的读写方法和临时覆盖标记。`start_network` 在收到首个 HELLO 后启动本机网络监视，没有监视任务时可以传入 `|| {}`。主控的 `connect_signal` 也可以复用 `Profile::connect`。
3. **先检查网络模式和连接归属。** `ActivePresence::start_account` 会主动连接服务器，不读取应用的网络偏好。启用仅直连模式时，应用显示离线并跳过该调用。存在多个进程时，先协调同一设备的连接归属，已有后台服务持有连接时可用 `ActivePresence::spawn` 观察它。见 [Windows 实现](../../src/session/presence.rs)。
4. 若由当前进程维护在线状态，在 Tokio 运行时内调用 [`ActivePresence::start_account(client, profile)`](../../crates/client-core/src/session/presence/active.rs)。持续读取 `events`。开启 `controller` 后，观看连接可复用同一设备和账号的在线连接。
5. 每次登录创建一份 [`DeviceSync`](../../crates/client-core/src/account/device_sync.rs)。定期调用 `poll(&client, emit)`，窗口隐藏时也要继续。收到 `DeviceChanged` 时调用 `change`，切回在线或收到 `DevicesResync` 时调用 `resynchronize`。通过 `detail` 请求设备详情。应用给结果附上本次登录的标识，见 [设备中心事件转换](../../src/application/app/device_sync.rs)。
6. 退出时等待 `DeviceSync::reset` 和 `ActivePresence::close`。单独关闭在线连接会保留登录。账号失效时，在线任务只清除匹配的登录凭据并发出 `AccountEnded`。独立观看窗口可用 `run_viewer` 跟随账号退出。

### 设备注册和资料发布

每个配置档在 Tokio 运行时内调用一次 [`registration::runtime::Runtime::start`](../../crates/client-core/src/account/registration/runtime.rs)。提供 `IdentityStore` 与 `Backend`，保留运行时，通过 `handle()` 获取可克隆句柄。首次登记调用 `ensure(false).await`。常驻进程代办时通过 `delegate_initialization` 和 `delegate_change` 转交命令。停止该配置档时等待 `Runtime::close`。参见 [Windows 设备会话](../../src/session/device_session.rs)。

要区分下面三种信息。它们分别影响设备列表、授权和本次连接上能使用的功能。

| 阶段 | 决策入口 | 接入注意事项 |
| --- | --- | --- |
| 设备登记 | [`Request::send(profile, supports_host, report)`](../../crates/client-core/src/account/registration.rs) | 当前只有一个布尔开关。传 `true` 会公布[整套被控能力](../../crates/client-core/src/account/feature_ability.rs)，含被控、文件、端口、电源、唤醒和协助。传 `false` 会发送空能力表并关闭本次上报的文件策略，保留已保存的策略 |
| 设备授权 | [`DevicePolicy` 的登记处理](../../crates/client-core/src/account/auth/mod.rs) | 反映机主允许的操作。实际请求仍受参与者授权、当前租约和本机权限限制 |
| 会话协商 | [`HELLO` 功能表](../../crates/client-core/src/protocol/peer.rs) | 只公布该实现已支持的会话功能。握手成功不能代替授权 |

主控端和未完成全套被控能力的原型先传 `supports_host = false`。不要仅根据 Cargo 的 `host` 开关宣布设备可被控。若需在设备列表里逐项公布部分被控能力，需先单独评审注册接口与兼容性。

桌面端通过 [`DeviceRuntime`](../../apps/desktop/account/device.rs) 持有注册任务。在应用的账号模块里选择 `PUBLISH`。[Linux 主控](../../apps/linux/src/account/mod.rs) 只在注册时上报设备信息。[Windows 客户端](../../src/account/mod.rs) 启用后台上报，并检查当前进程是否持有发布权。启用后，登录生效时由账号持有者调用 [`client::publication::Publisher::schedule`](../../crates/client-core/src/account/client/publication.rs)。应用提供已保存的登录身份、设备资料、壁纸来源与刷新通知。共享库安排发布和重试，并在登录身份变更后停止旧任务。参见 [Windows 资料采集](../../src/account/publication.rs)。

### 接入完整主控

以下会话接口都在 [`session::controller`](../../crates/client-core/src/session/controller) 下，启用 `controller` 特性即可使用。接入完整客户端时，先接好应用的设备和窗口，再调用共享的编排入口。

1. **绑定连接。** 用本机连接类型包装 `SessionPeer` 并实现 `AsRef<SessionPeer>` 和 `connection::ConnectionPeer`。在 `create` 里用 `SessionPeer::with_channels` 建立连接，在回调中打开通道、创建 `StreamControlHandle` 并调用 `channels::bind`。应用报告网络变化和本机显示信息，用 `MediaSupport` 提供解码器列表和 HDR 支持。共享库从当前网络配置读取加密策略，组装会话请求。先开文件或端口服务时也要提供可用的解码能力，之后观看能接着用这条连接。
2. **复用账号和配置。** 在 `AccountClient` 基础上实现 `connection::ServiceClient`，指定主控的 `Peer` 类型。`ConnectionPeer::sessions()` 返回应用内同一份长驻的 `Connections<Self>`，按主控与目标设备配对复用连接。`ConnectionPeer::network()` 返回该配置的 `NetworkProfile`。观看偏好、文件历史和转发规则也使用它的 `data_dir()`。
   [`media::preferences::load_from`](../../crates/client-core/src/media/preferences.rs) 在配置文件缺失时返回 `None`，应用选择首次连接的默认值。Windows 和 Linux 初始帧率都跟随显示器。Linux 通过 [RandR 或 Wayland 输出信息](../../apps/linux/src/platform/linux/display.rs)选择主屏尺寸，自动帧率使用活动屏幕的最高刷新率。`ConnectionMediaOptions::quality` 提供初始画质，已保存的设备设置优先。
3. **接入观看。** 由 `viewing::ViewerClient` 提供登录、访客和在线状态，由 `Presentation` 和 `VideoPlayer` 接管窗口、解码和呈现。把目标、显示资源和取消信号交给 `viewing::run_viewer_connection_owner`，由它处理账号连接、远程协助、直连、重连与切换设备。要自己管理生命周期时，可调用 `resolve::resolve_connection_with_client` 或 `resolve::resolve_assist`，再调用 `ResolvedConnection::connect`。无窗口直连用 `direct::connect_headless`。
4. **接入数据服务。** [文件服务](../../crates/client-core/src/features/file_transfer/service.rs) 的 `start::<C, F>` 需要账号类型和 `LocalFiles` 实现，[端口服务](../../crates/client-core/src/features/port_mapping/service.rs) 的 `start::<C>` 只需要账号类型。界面通过返回的句柄发命令和读取快照。HELLO 完成后，文件等待 `SESSION` 和 `BULK`，端口转发等待 `TUNNEL`。通道可用后仍要遵守对端声明的能力与权限。
5. **释放连接。** 观看独占媒体，数据服务各自保留连接租约。关掉观看窗口时释放本地输入和音频，仍有数据任务时只停止画面采集。手动持有的连接应调用 `close`，最后一个使用者负责关闭信令。应用退出时先对各服务调用 `shutdown_all`，再关闭连接池，见 [Windows 退出顺序](../../src/session/controller/mod.rs)。

### 接入观看窗口

复用桌面观看模块时，实现 [`DecoderBackend`](../../crates/client-core/src/media/decoder/pool.rs) 的候选枚举、格式支持、打开和状态读取。共享的 `DecoderPool` 负责首帧候选选择、关键帧重配和失败回退。受容量限制的解码器可以通过 `Lease` 在重建期间保留占用。参考 [Windows 软件解码名额](../../src/media/decoder/mod.rs) 和 [Linux VA-API 与软件解码](../../apps/linux/src/media/decoder/linux.rs)。

[帧通知接口](../../apps/desktop/viewer/decode_pipeline.rs) 将是否入队和如何唤醒呈现线程交给窗口。Windows 隐藏标签页时继续处理解码反馈，Linux 在视口挂接前允许首帧入队。[菜单选项](../../apps/desktop/viewer/stream_menu.rs) 由应用提供，包括支持的编码偏好、鼠标模式和麦克风入口。

1. **解码切换。** 每路视频维护一份 [`DecoderCutoverState`](../../crates/client-core/src/media/decoder/stream.rs)。首次打开解码器时，`initial_geometry` 依次尝试可见尺寸、编码尺寸和启动提示尺寸。后续帧交给 `evaluate`，按返回值丢帧、请求关键帧或重置解码器。用 `token` 关联异步输出，更换解码实例时调用 `replace_instance`。参考 [桌面解码流程](../../apps/desktop/viewer/decode_pipeline.rs)。
2. **排队和呈现。** 为本地解码帧实现 [`Picture`](../../crates/client-core/src/media/present_queue.rs)，返回 90 kHz 的 RTP 时间戳。创建 `PresentQueue::new(catch_up)`，通过 `set_refresh` 传入所在显示器的刷新率。低延迟模式启用追帧，影院模式调用 `set_catch_up(false)`。解码线程 `push` 后处理被替换的帧，呈现线程用 `take` 取帧。暂时不能显示时用 `restore` 还帧，实际显示成功后调用 `shown`。应用负责线程同步和纹理所有权。
3. **画面与输入对齐。** 将宽高比和旋转应用到画面尺寸，再把画面尺寸、客户区尺寸和标题栏高度交给 [`video_rect`](../../crates/client-core/src/media/geometry/viewer.rs)。渲染、鼠标映射与覆盖层使用同一矩形。窗口尺寸调整使用 `WindowAspect`，工作区和标题栏均按物理像素传入。平台决定何时响应窗口事件和提交尺寸请求。
4. **绘制界面。** 在创建 egui 上下文后设置字体并调用 [`theme::configure`](../../crates/ui/src/theme.rs)。[`viewer`](../../crates/ui/src/viewer.rs) 接收标签与当前状态，调用方处理返回的交互结果。`screen_tab` 的关闭提示传 `None` 时，图标区域也用于选择标签。[`hud::compact`](../../crates/ui/src/hud.rs) 接收双声道线性电平、静音状态和文本绘制回调。性能快照、告警与本地化仍由应用提供，参考 [桌面适配](../../apps/desktop/viewer/hud.rs)。

多屏观看可直接使用 [`session::controller::screens::Playback<P, D>`](../../crates/client-core/src/session/controller/screens.rs)。让解码实例实现 `Decoder`，窗口把可见屏幕和焦点交给 `set_visible`、`focus`，用 `open` 取得对应的解码器。共享库跟踪轨道变化并复用解码器。窗口关闭时调用 `close_decoders`。参考 [Windows 多屏播放](../../src/application/viewer/screens.rs)。

### 观看窗口的输入与重绘

启用 `controller`。窗口输入策略放在 `farwing_client_core::features::remote_input`，可直接用于其他窗口框架。使用 egui 的应用还可复用 `farwing-ui` 的重绘调度和全屏工具栏。

| 接入点 | 应用传入 | 共享实现负责 |
| --- | --- | --- |
| [`key_route::KeyRoute`](../../crates/client-core/src/features/remote_input/key_route.rs) | 稳定的本地按键和鼠标按钮槽位、窗口标识、事件时间、可选的物理键码 | 区分当前窗口与上次取得控制时按住的键，关联采集与窗口两路事件，按顺序取出就绪事件 |
| [`pointer`](../../crates/client-core/src/features/remote_input/pointer.rs) | 客户区物理坐标、画面矩形、缩放比例、界面遮挡判断和屏幕尺寸 | 判断画面命中、限制拖动范围、映射绝对和相对鼠标、处理滚轮、触点编号与笔事件 |
| [`window::WindowInput`](../../crates/client-core/src/features/remote_input/window.rs) | 每个窗口各一份状态，输入修饰键、按下、失焦和遮挡事件 | 决定是否取消拖放、执行一次快捷键、消费重复按键或释放输入。应用根据 `Dispatch` 执行操作 |
| [`viewer_shortcuts::Runtime`](../../crates/client-core/src/features/viewer_shortcuts.rs) | 每份配置一个实例，提供系统保留组合检查、文件路径和跨进程锁 | 读取、校验和匹配 `shortcuts.json`，保存时比较旧内容，刷新失败时保留上次有效的绑定 |

**按键先分用途。** 快捷键沿用本机配置格式第 1 版的键号和四个修饰位，用 `key_code`、`modifiers` 和 `Runtime::match_key` 匹配。发送远程按键时需要单独映射为协议的 HID 用法码。本地槽位、配置键号和 HID 用法码不能互换。原生键盘布局、输入法和全局快捷键冲突由平台处理。参考 [Windows 键盘采集](../../src/application/viewer/windows_keyboard.rs)和[快捷键配置](../../src/application/viewer_shortcuts.rs)。

**焦点决定输入归属。** 每次取得控制时只采样有对应抬起事件的物理按键和按钮，键盘与鼠标使用互不冲突的槽位。输入法组合事件和合成文本消息不能参与按键归零判断，否则会一直等待并不存在的抬起事件。失去控制时调用 `KeyRoute::deactivate`，并通过 `RemoteInput` 暂停原窗口的输入。只提供窗口事件的平台可以从 `KeyRoute::window` 开始。拖放期间 Esc 优先取消拖放。窗口失焦和被遮挡都会释放输入，只有失焦才清除本地修饰键、拖放和文本输入归属。鼠标移动和按键边沿交给 `MouseTarget::report`，中途移出画面也要交付原窗口的抬起事件。参考 [Windows 指针采集](../../src/application/viewer/windows_mouse.rs)和[观看窗口](../../src/application/viewer/windows_presenter/player.rs)。

**每个窗口单独调度重绘。** [`FrameSchedule`](../../crates/ui/src/window.rs) 使用显示器刷新率（毫赫兹）和单调时钟。用 `request` 传入当前会话代次及 egui 绘制轮次，窗口移动或 DPI 变化时更新刷新率。等待动画限制在约 60 Hz，播放窗口的交互重绘跟随显示器。视频帧仍由呈现线程单独调度。全屏时可用 [`FullscreenChrome`](../../crates/ui/src/viewer/fullscreen.rs) 管理工具栏的展开、自动收起与鼠标命中，应用提供按钮和本地化提示。

### 网络配置和直连

采用桌面入口时，复用 [连接池和关闭顺序](../../apps/desktop/controller/mod.rs)、[信令配置](../../apps/desktop/transport/signal.rs) 和[主控通道](../../apps/desktop/controller/channels.rs)。原生端提供网络路径标识、变化通知、局域网地址和设备信息。文件、转发、诊断服务都释放后，再关闭连接池。

每份应用配置建立一个 [`NetworkProfile`](../../crates/client-core/src/transport/nat.rs)。`ConnectionPeer::network()` 返回 `&'static NetworkProfile`，可以用 `static LazyLock` 让同一配置下的会话和后台监视任务复用它。[桌面创建入口](../../apps/desktop/transport/nat/mod.rs) 由 Windows 和 Linux 复用。Windows 用户进程与后台服务各持有自己的实例，后台服务的设置仍通过原有管道管理。

构造时传入配置目录读取函数和 IPv4 默认路由读取函数。后者是 `fn() -> Option<farwing_net::nat::Network>`，不能捕获局部变量。还没有路由探测实现时可以传 `|| None`，共享库会跳过 NAT 行为探测。

| 功能 | 共享库负责 | 应用负责 |
| --- | --- | --- |
| 网络设置 | `load()` 重读 `network.json`，`current()` 读取缓存，`save()` 校验并保存，`subscribe()` 观察变化 | 在设置页使用缓存。后台进程修改文件后主动重读，订阅本身不监视磁盘 |
| NAT 发现 | `config()` 重读开关并提供 RTC 配置。`run_monitor` 按需获取服务器探测地址，合并短时间内的路由变化 | 从 `discovery.monitor()` 取得唯一的监视器，传入服务器配置读取函数和网络变化通知，保持平台监听器存活。见 [桌面接线](../../apps/desktop/transport/nat/mod.rs) |
| 局域网发现 | [`direct::lan`](../../crates/client-core/src/transport/direct/lan.rs) 负责查询、应答、签名核验和去重，优先采用物理局域网网卡收到的地址 | 主控给 `discover` 传入等待时间和 IPv4 地址列表。被控端给 `Responder::start` 提供公告内容和可重复调用的网卡枚举函数 |
| 直连记录 | [`NetworkProfile::records`](../../crates/client-core/src/transport/direct/store.rs) 保存已知主机和账号设备列表。`host` 特性还提供信任设备与好友授权记录 | 账号退出时清理账号缓存。应用自行保管密钥，后台服务保留自己的配置目录 |
| 服务器地址变化 | [`ServerUpdates`](../../crates/client-core/src/account/server_changed.rs) 处理 `server.changed` 和票据中的新地址。确认可访问且原配置仍有效后才保存 | 提供当前服务器的读取、保存和临时覆盖状态。见 [桌面服务器配置](../../apps/desktop/account/server.rs) |
| 局域网唤醒 | [`features::wol`](../../crates/client-core/src/features/wol.rs) 解析目标、选择同网段网卡、构造唤醒包和广播目的地址 | 枚举物理网卡、提供网络变化通知，实际发送时遵守许可回调 |

新平台主控可以直接连接现有 Windows 被控端。接入被控直连时实现 [`transport::direct::host::Client`](../../crates/client-core/src/transport/direct/host.rs)，提供设备身份、协助入口和网卡枚举。每份配置复用一个 `Listener`，在 `start_direct` 中调用 `start(client, router, network)` 并返回 `Supervisor`。共享库负责监听、局域网公告、准入及 [TLS 与 ICE 端口配置](../../crates/client-core/src/transport/direct/listener.rs)。

设置界面与后台分进程时，用 [`managed::HostDirect` 与 `apply`](../../crates/client-core/src/transport/direct/managed.rs) 同步设置。收到 `Applied` 后，断开 `end_sessions_of` 指定设备的现有会话，按 `restart_presence` 决定是否重建在线连接。撤销信任时需要同步结束目标设备的活动会话。参见 [Windows 服务处理](../../src/platform/windows/host_service/resident/runtime.rs)。

### 接入被控会话

在 `farwing-client-core` 开启 `host` 可单独编译被控逻辑。要让它真正接受连接，还需提供身份、授权、设备接口及会话入口。建议先用内存设备验证，再连接本机资源。

1. **建立身份和授权。** 每个账号或访客身份创建一份 [`access::runtime::Handle<W>`](../../crates/client-core/src/features/host/access/runtime.rs)，`W` 类型用于本机唤醒设置状态。注入 `Hooks` 和协助句柄，用 `restore` 载入设置，向 `persist_settings` 提供保存函数。用 [`Identity::signed_in`、`guest` 或 `local`](../../crates/client-core/src/session/host/identity.rs) 绑定同一份授权状态。访客凭据只在内存中保存。
2. **选择上线方式。** 实现 [`session::host::Backend` 与 `Access`](../../crates/client-core/src/session/host/backend.rs)。需要账号、协助、直连、电源和唤醒的完整应用再实现 [`hosting::Backend`](../../crates/client-core/src/session/host/hosting.rs)，调用 `hosting::run`。它会调用应用的 `start_direct` 并创建会话，让服务器与直连共用一个 `Router`。同一配置只保留一个上线驱动和直连监听，参与者各自持有连接。退出时它先关闭会话，再释放直连监听。参见 [Windows 上线入口](../../src/session/presence/hosting.rs)。
3. **准备参与者。** 在 `Backend::prepare` 中调用 [`preparation::prepare`](../../crates/client-core/src/session/host/preparation.rs)。`reserve` 用 [`Lease::peer_lease`](../../crates/client-core/src/features/host/access/runtime/lease.rs) 同步占位，取得唯一的 `SessionLease`。随后绑定资料、会话和取消令牌，附着已有布局或创建新布局。异步任务按用途准备媒体，协商前复核许可。准备失败要归还本次名额和布局引用。禁控时释放输入，保留该参与者的观看能力。
4. **交付连接。** 通用 [`peer::Peer<P>`](../../crates/client-core/src/session/host/peer/runtime.rs) 已实现 `MediaPeer`。在 `preparation::Backend::start` 里直接返回 `Peer::new(start).await`。它负责 [RTC 协商和重启](../../crates/client-core/src/session/host/peer/rtc.rs)、[通道绑定](../../crates/client-core/src/session/host/peer/channels.rs)、[CONTROL 分发](../../crates/client-core/src/session/host/peer/ingress.rs)、媒体任务和退出清理。自行提供连接实现时才需要实现 `MediaPeer`。

#### 对齐通用被控后端的类型

下表使用与 Windows 相同的组装方式。`H` 表示持有身份的宿主，`P` 表示本机设备实现，`L` 表示可克隆的租约，`G` 表示一位参与者独占的守卫，`D` 表示共享布局的本机实现。

| 在谁上实现 | 关联类型要对应 | Windows 参考 |
| --- | --- | --- |
| `H` 实现 `session::host::Backend` | `Access = L`、`Peer = peer::Peer<P>`、`Layout = Arc<D>` | [会话入口](../../src/session/host.rs) |
| `H` 实现 `preparation::Backend` | `Screens = P`、`Owner = G` | [占位与绑定](../../src/session/host.rs) |
| `P` 实现 `peer::Platform` | `Forwarder = H`、`Owner = G`。守卫实现 `Deref<Target = L>`，另提供声音后端和本机任务存活凭据 | [平台组装](../../src/features/host/peer/mod.rs) |
| `P` 实现 `screens::Backend` | `Lease = L`、`Layout = D`，再提供显示目标与侦听类型 | [屏幕适配](../../src/features/host/peer/screens.rs) |

同一个 `L` 贯穿 [`screens::Access`](../../crates/client-core/src/features/host/screens/backend.rs) 和 `peer::Lease` 以及它们要求的功能接口。回调可以克隆租约，只有守卫持有名额。数据会话也会初始化屏幕池、输入会话和麦克风接收端。真实设备按授权和请求打开。正常退出和析构补清理合计只归还一次布局引用。准备任务可能被取消，本机布局后端还需在最后一个所有者销毁时恢复未归还的本机改动。

#### 精简服务入口

只接入部分服务时，可用 [`Session::new(backend, router, events)`](../../crates/client-core/src/session/host/driver.rs) 自行驱动会话。没有本机事件就传入 `()`。使用服务器时实现 [`presence::Endpoint`](../../crates/client-core/src/session/presence/online.rs) 并调用 `Profile::serve`，仅直连时调用 `serve_offline`。信令重连复用同一份会话，退出时等待 `close`。实现 `LocalEvents` 时，只有确认要结束全部会话才等待 `disconnect`。单人离开或撤权时只处理所属连接。参见[无设备驱动测试](../../crates/client-core/src/session/host/driver/tests.rs)。

### 常驻进程、协助与系统操作

应用持有配置档的服务权限期间，由定时器或本机命令驱动 `Resident`。先调用 `poll_probe().await` 回收准备结果，再用 `IdentitySelector::select` 选择当前身份，调用 `maintain(...).await` 推进上线。维护暂停用 `pause().await` 保留登录，仅直连模式变化时用 `restart_presence().await` 重建连接，退出账号用 `retire()` 阻止旧身份再次启动。`Identity::close` 会调用应用提供的账号关闭回调，应将关闭资源与主动退出登录分开。参见 [Windows 常驻循环](../../src/platform/windows/host_service/resident/runtime.rs)。

| 场景 | 可复用流程 | 本机接入点 |
| --- | --- | --- |
| 常驻被控 | [`resident::IdentitySelector` 与 `Resident`](../../crates/client-core/src/session/host/resident.rs) 选择登录、访客或仅直连身份，维护在线任务与[启动探测](../../crates/client-core/src/session/host/startup.rs) | 实现 `resident::Host`，提供本机身份、启动、暂停和退出所需的操作。应用协调单实例与服务生命周期 |
| 前台观察 | [`observer::observe`](../../crates/client-core/src/session/host/observer.rs) 跟踪登录代次、快照版本、设备变化与用户操作 | 实现 `Observer`，经本机授权的通信通道读取快照并提交操作。见 [Windows 观察端](../../src/session/presence/resident.rs) |
| 远程协助 | [`features::host::assist`](../../crates/client-core/src/features/host/assist/service.rs) 维护请求、确认、密码轮换和准入 | 用 `Handle::new(network.records.clone(), session_locked)` 复用直连记录。只有本机界面确实能应答时才持续调用 `touch_ui()`。直接确认要求最近 3 秒内见过界面，且锁屏查询明确返回 `Some(false)` |
| 远程电源 | [`operations::power`](../../crates/client-core/src/features/host/operations/power.rs) 只接收已认证在线连接的命令，检查授权并协调断开与应答 | 实现 `power::Backend` 提供能力探测、本机许可与系统执行。不要从对端数据通道直接调用系统电源操作 |
| 局域网唤醒 | [`operations::wol`](../../crates/client-core/src/features/host/operations/wol.rs) 分别决定能否登记本机和代唤醒其他设备 | 实现 `wol::Backend` 和 [`setup::Backend`](../../crates/client-core/src/features/host/operations/wol/setup.rs)，提供网卡、驱动属性和启动设置。每次实际发送及重试都调用 `valid` 核实权限 |

### 接入被控媒体后端

启用 `host`，它包含 `publish`。可以从[内存屏幕示例](../../crates/client-core/src/media/publish/pipeline/tests.rs)开始，先打通一条软件编码流，再接入硬件和显示器写操作。下面的接口都在 `farwing-client-core`。

1. **枚举屏幕并打开采集源。** 把系统枚举结果转换成 [`media::capture::Screen`](../../crates/client-core/src/media/capture.rs)，为每个输出提供稳定的 `identity`。用 [`inventory::Refresh`](../../crates/client-core/src/media/capture/inventory.rs) 在后台刷新清单。`Screen::refreshed` 优先按身份找回原屏幕，没有身份时才匹配适配器和设备名。`needs_reopen` 允许仅更新名称。实现 `FrameSource`，返回持有原生纹理或缓冲区的 `Frame<T>`，共享缓冲区在缓存帧释放之前要保持有效。重开采集源后更新 `generation`，管线会丢弃旧帧和跨设备传输状态，重建编码器并请求关键帧。重试节奏见 [`recovery::Recovery`](../../crates/client-core/src/media/capture/recovery.rs)。
2. **探测和选择编码器。** 为 [`encoder::Cache`](../../crates/client-core/src/media/publish/encoder/cache.rs) 实现 `Provider`，提供适配器、版本、可选缓存路径和探测入口。通过 [`Probe` 和 `probe`](../../crates/client-core/src/media/publish/encoder/probe.rs) 实际编码样帧，验证可见尺寸、色度和位深。先试采集适配器，再试其余硬件，最后试软件 AVC。内存复用取决于采集与渲染适配器、HDR 和设备清单。磁盘恢复还核对版本、驱动和 GPU 兼容模式，按当前清单重映射设备编号。Windows 的子进程隔离见[探测入口](../../src/features/host/desktop.rs)。用 [`Prepared::new` 和 `select`](../../crates/client-core/src/media/publish/encoder/stream.rs) 协商解码能力和每条轨道的候选。遇到 `End::Candidate` 时，记录这条轨道失败的候选再选。
3. **为观看者共享管线。** 实现 [`pipeline::Backend` 和 `Encoder`](../../crates/client-core/src/media/publish/pipeline/backend.rs)。采集线程创建后端，先释放传输、编码器和采集源，最后释放后端。单条管线调参期间适配器、编码后端和格式保持不变。跨设备传输槽全忙时返回 `Ok(None)` 跳过当前帧，成功时让 `Delivery` 持有帧到编码完成。参见 [Windows 实现](../../src/media/publish/pipeline.rs)。
4. **让每条轨道加入同一个注册表。** 用 [`encode_group::Registry::new`](../../crates/client-core/src/media/publish/encode_group/runtime.rs) 注册 `pipeline::spawn::<B>`，其中 `B` 是本机后端。启动回调在持锁期间执行，启动线程后立即返回。`Joining` 提供各自的时钟和发送队列，持有 `Membership` 并通过 `vote` 更新传输预算。共享库负责匹配、投票、背压、关键帧和时间戳换算。最后一名成员释放后，管线停止。
5. **管理布局与恢复。** [`features::host::displays`](../../crates/client-core/src/features/host/displays.rs) 提供初选、复用、容量检查和请求校验。用 `LayoutUsers` 跟踪实际参与者。修改布局或 DPI 前持久化 [`Journal`](../../crates/client-core/src/features/host/displays/recovery.rs)，操作后回报实际快照。最后一人离开时按恢复计划只归还仍由 Farwing 管理的改动，保留用户在会话期间的手动调整。平台负责串行执行系统调用、创建和移除虚拟屏幕、持久化恢复记录及检测异常退出。平台把输出的稳定标识、激活状态、可用性与用途（`Role`）交给 [`Maintenance::observe`](../../crates/client-core/src/features/host/displays/fallback.rs)，按 `Keep`、`Ensure`、`Retire` 决定兜底屏的去留。用 [`Journal::cleanup_plan`](../../crates/client-core/src/features/host/displays/lifecycle.rs) 确认退出时是否要先补兜底屏或保留恢复记录。`Preference::reopen` 只恢复手动添加的虚拟屏。参见 [Windows 显示器管理](../../src/features/host/displays/mod.rs)。
6. **管理多屏与摄像头。** 实现 [`screens::Backend`、`Access`、`Layout`、`Target`](../../crates/client-core/src/features/host/screens/backend.rs)，用 [`Monitor`](../../crates/client-core/src/features/host/screens/inventory.rs) 给同一桌面的参与者共享枚举结果。`Screens<B>` 负责选轨、暂停与恢复、切屏和[会话请求分发](../../crates/client-core/src/features/host/screens/messages.rs)。`Layout::fallback_screen` 分别返回驱动中不存在（`Absent`）、仍在驱动中但不在采集列表（`Detached`）和正在桌面上显示（`Active`）。`Target::fallback_role` 区分物理屏、自有虚拟屏、可借用的其他虚拟屏和应忽略的第三方虚拟屏。借用前通过 `probe` 验证实际画面，仍按外部屏上报。只有物理屏能触发回收。[恢复逻辑](../../crates/client-core/src/features/host/screens/headless.rs) 核对显示器身份，正在观看时等替代屏交付画面后才撤回回退屏。将 [`cameras::Devices`](../../crates/client-core/src/features/host/cameras.rs) 交给同一批观看者复用。首位观看者选定的采集参数保留到最后一个 `Use` 释放。本机负责枚举、画面调整和隐私提示。
7. **接入多人转发。** 在 [`forwarding::Backend`](../../crates/client-core/src/features/host/forwarding.rs) 中提供服务器房间接口、网络配置、同一份编码组注册表和可选的声音发送入口。由 `Rooms` 决定是否转发，[上行](../../crates/client-core/src/features/host/forwarding/uplink.rs) 为每个转发中的编码组发送一次。收到观看者确认后才暂停其原有媒体，转发失败时恢复直发。

验收时先让两名观看者请求相同配置，确认只打开一个编码器，关闭其中一个窗口后另一个仍能收帧。再在有独立测试显示器的设备上验证改名、热插拔、跨显卡传输、硬编回退和原布局恢复。

### 被控端声音、输入与功能通道

以下入口由 `Peer` 统一组装。实现对应的本机接口即可，接收端应使用同一参与者的租约。表中的 `host` 指 `features::host`。

| 功能 | 共享入口 | 应用提供 |
| --- | --- | --- |
| 桌面声音 | [`host::audio::Audio<B>`](../../crates/client-core/src/features/host/audio.rs) 跟踪授权、设备与应用选择、声音质量和转发状态，同一参与者的多个屏幕共用声音 | 实现 `AudioOwner::audio_selection_changes` 和 `Backend::route`。按 `Selection::endpoint` 和 `Selection::app_filter` 选择设备或应用。可比较的 `Route` 包含生效的模式、名单和通话策略，进程启停在共享采集后端跟踪。`Backend::source_name` 为诊断页提供实际音源，跨设备采集时显示模式。多路采集可以复用 [desktop_mix](../../crates/audio/src/desktop_mix.rs) 对齐和限幅。无按应用采集能力时，应用列表返回 `None`，已保存的过滤策略应报告不可用，禁止回退整机声音 |
| 麦克风 | [`host::microphone::Session`](../../crates/client-core/src/features/host/microphone.rs) 通过同一 `Registry` 混合获准的主控音频。主控收听被控端麦克风可用 [`farwing_audio::listen::Listen`](../../crates/audio/src/listen.rs)，开启音频库的 `publish` 特性 | 向 `Session::new` 提供 `Access` 与 `Backend`，用 `Bridge` 写入本机音频设备，`Routing` 管理默认设备 |
| 键鼠、触摸与笔 | [`host::input::Registry`](../../crates/client-core/src/features/host/input.rs) 统一控制令牌、通道绑定和撤权清理。[`engine::State`](../../crates/client-core/src/features/host/input/engine.rs) 维护按键、锁定键、超时和触点状态 | 为同一桌面共享一个注册表。用 `Backend` 选择本地或服务执行，接入 `input::engine::Injector` 和 `input::pointers::Inject`。每次物理输入前检查许可，桌面切换前释放按住的键和按钮 |
| 批注 | [`host::annotation::Receiver`](../../crates/client-core/src/features/host/annotation.rs) 按会话处理绘制、撤销恢复和失效重置。桌面主控在[本地提取线条和颜色](../../apps/desktop/viewer/annotation/artwork/mod.rs)，所有逐笔模式都使用普通批注消息 | 实现 `Overlay`，在绘制线程检查用户与桌面可用性并绘制模型。会话关闭时销毁本地覆盖窗口 |
| 原图贴图 | [`Model::pictures`](../../crates/client-core/src/features/host/annotation/model.rs) 按屏幕和 ID 保存已解码的预乘 BGRA。[`channels::Access::annotation_images_allowed`](../../crates/client-core/src/session/host/peer/channels.rs) 读取机主开关和参与者租约，权限变化由会话同步 | 能在白板与笔迹之间显示图片时，才在被控 HELLO 声明 `annotation.image`。机主许可默认关闭。不支持时不声明该特性，访问接口返回 `false`。参见[消息定义](../protocol/peer-messages.md) |
| 剪贴板与拖放 | [`host::clipboard`](../../crates/client-core/src/features/host/clipboard.rs) 绑定 `SESSION` 和 `BULK` 通道。`Policy` 区分自动同步、手动拉取和独立的拖放令牌 | 实现 `Access` 与 `Backend`，在交互用户的上下文运行 [`Local`](../../crates/client-core/src/features/host/clipboard/local.rs)。通过 [`Queue` 和 `Worker`](../../crates/client-core/src/features/host/clipboard/worker.rs) 传递授权版本、处理背压和取消。系统剪贴板和原生拖放接口见下文 |
| 文件 | [`file_transfer::host`](../../crates/client-core/src/features/file_transfer/host.rs) 的 `Engine<S>` 处理文件操作、取消与续传，[`Executor`](../../crates/client-core/src/features/file_transfer/host/channels.rs) 承接通道授权版本和收发队列 | 在用户权限下实现 `Store` 和 `LocalFiles`，提供路径规则、目标占用、断点记录和落盘。用 [`Local::exchange`](../../crates/client-core/src/features/file_transfer/host/local.rs) 在本机工作线程上切换授权并批量交换数据，跨进程时输入和输出都要携带授权版本 |
| 端口转发 | [`port_mapping::host`](../../crates/client-core/src/features/port_mapping/host.rs) 管理 TCP、UDP 和撤权关闭 | 实现 `Access`。权限每变更一次就更新策略版本，即使关闭后立即重开也要让旧连接失效 |
| 诊断 | [`diagnostics::remote::host::Host`](../../crates/client-core/src/diagnostics/remote/host.rs) 处理许可、请求进度和按接收额度发送归档 | 用 `Backend` 提供当前权限及本机脱敏导出。实现 [`Export`](../../crates/client-core/src/diagnostics/bundle/export.rs)，仅对临时归档标记 `ephemeral`，释放时共享库会清理该文件 |

**归还默认音频设备。** 最后一个获准的发送者离开和工作线程正常停止时，共享库会调用 `Routing::reset`。让 `reset` 能重复调用，只归还本次接管的默认扬声器和麦克风，保留用户自行切换的设备。具体后端还应在 `Drop` 中处理异常退出时未归还的设备。委托给服务时也要撤销托管请求。参见 [Windows 路由](../../src/features/host/microphone/routing.rs) 和[本地恢复实现](../../src/platform/windows/virtual_audio/defaults.rs)。

### 文字聊天

[聊天服务](../../crates/client-core/src/features/chat/service.rs) 与 [WebSocket 传输](../../crates/net/src/chat.rs) 分开。应用只通过聊天服务发起请求，不必自己处理连接票据、心跳、重连和服务端推送。

1. 为桌面或移动端实现 `chat::service::Frontend`。提供已登录的 `ServiceClient` 类型、重绘通知、图片解码与下载文件的本地目标路径。图片类型由应用决定，核心库不持有窗口句柄。
2. 调用 `ChatService::start(client, runtime, frontend)`。窗口通过 `view()` 读取共享快照，通过 `set_focus`、`set_hidden` 和 `activity` 更新焦点、可见性与活跃状态。收到连接由另一端接管的通知后，等用户主动选择 `take_over()` 再恢复。退出账号时调用 `stop()`。
3. [历史缓存](../../crates/client-core/src/features/chat/cache.rs) 可选。按服务器和账号隔离，每个频道保留最近 200 条。接入时提供保护和解保护字节的函数，无法安全保存时让 `cache()` 返回 `None`。应用在退出时清理缓存。参见 [Windows 的 DPAPI 适配](../../src/features/chat/cache.rs)。
4. [消息列表](../../crates/client-core/src/features/chat/list.rs) 的 `Heights` 可以计算可见行范围。控件绘制、字体和纹理生命周期仍由应用管理。

桌面聊天使用 [`Media`](../../apps/desktop/chat/mod.rs) 分别接入语音和图片粘贴。[Windows](../../src/application/app/view/chat/mod.rs) 提供两项能力，[Linux](../../apps/linux/src/application/linux/chat.rs) 提供图片粘贴和语音频道提示。图片读取可以立即完成，也可以返回一个待完成的本机选择器。聊天输入框会先检查当前频道的附件权限，异步选择完成时再核对目标频道。

### 语音频道和私信通话

[语音连接](../../crates/client-core/src/features/chat/voice_link.rs) 在聊天服务上管理加入、退出、通话、静音、共享和控制申请。文字聊天不需要实现语音接口。

- **连接聊天与媒体。** 实现 `VoiceFrontend`，每份账号上下文持有一个 `VoiceLink::new(media, settings)`。在 `Frontend::voice_push` 中调用 `handle_voice_push`，在 `stopped` 中调用 `stop_voice`。语音推送在聊天快照刷新前处理，加入中的消息会等本机拿到参与者编号再处理。
- **接入语音。** [`voice::session::Backend`](../../crates/client-core/src/features/voice/session.rs) 提供本机媒体资源。标准实现可以使用 [`farwing_audio::voice::engine::Engine`](../../crates/audio/src/voice/engine.rs) 和 `share::sender`。共享音频库负责分块、降噪、回声处理、混音以及 Opus 收发。
- **接入系统音频和按键。** 启动时通过 [`set_device_hooks`](../../crates/audio/src/voice/mod.rs) 注册本机实现。未提供 `key_down` 时请使用语音激活模式，按键说话和全局静音快捷键都无法生效。未提供 `echo_reference` 时，采集端拿不到设备播放的回声参考。
- **发送共享声音。** 在 Tokio 运行时中创建 [`share::sender`](../../crates/audio/src/voice/share.rs)，把返回的回调交给独立的音频采集线程。回调内部使用 `block_on` 写入音频包，在异步任务中直接调用会触发 panic。
- **接入画面。** 摄像头和屏幕采集通过 [`media::publish::video`](../../crates/client-core/src/media/publish/video.rs) 的 `Capture`、`Frame`、`Encoder` 接口提供。应用决定怎样打开设备、选择共享窗口、采集共享声音以及解码和显示画面。轨道布局和 ICE 收集由 [网络库](../../crates/net/src/rtc/voice/publish.rs) 处理。参见 [Windows 语音后端](../../src/features/voice/session.rs)。
- **保留用户设置。** 使用 [`VoiceSettings`](../../crates/client-core/src/features/voice/settings.rs) 读写当前配置下的 `voice-settings.json`。设置页的麦克风试录、图片纹理和设备选择见 [Windows 聊天入口](../../src/features/chat/service.rs)。

### 接入剪贴板

[`features::clipboard`](../../crates/client-core/src/features/clipboard/transport.rs) 管理每条连接的剪贴板请求、分片、流量额度和取消。应用实现 `Backend`，用 `Clipboard::new(backend, transfer::kind::CLIPBOARD, None)` 创建交换对象并放入 `ControlEndpoints::clipboard`。共享的 `Clipboard` 已实现观看控制的设备接口。若应用需要自己的包装类型，须在 `endpoints::Clipboard::exchange()` 返回同一交换对象的克隆，默认的 `None` 会跳过收发。主控的 `channels::bind` 会启动发送任务并自动分发消息。普通请求和格式列表走 `SESSION`，大内容和额度走 `BULK`，同一连接只启动一次发送任务。

1. **先验证传输。** 用 [`MemoryClipboard`](../../crates/client-core/src/features/clipboard/memory.rs) 代替系统剪贴板，参考[通道路由测试](../../crates/client-core/src/session/controller/channels.rs)。它能在同一进程中的两个对象间传送格式、内容和文件，适合在没有桌面的环境中测试。真实设备只声明已经接入的格式与能力。
2. **接入系统剪贴板。** 在 `activate` 和 `remove` 中管理本机监听。用户复制时通过 `Session::offer` 发布可用格式。对端的 `offer` 回调安装延迟读取对象，实际粘贴时再调用 `Session::data`、`descriptors` 或 `read_file`。收到 `request` 时，用 `respond`、`respond_data` 或 `refuse` 回应。不自动同步时，用户仍可在获准后主动调用 `pull`。这些读取方法和 `pull` 都会阻塞，连续 30 秒没有进展才超时。请从专用线程或 `spawn_blocking` 中调用，让负责接收远端响应的异步任务能继续运行。
3. **处理线程和权限。** 需要切换到系统线程的命令使用弱引用，执行时用 `Session::valid(epoch)` 核对原会话。同步粘贴等待期间，平台可实现 `pump` 处理系统消息。暂停时共享库取消等待并使旧数据失效，仍允许发送终止和释放消息。Windows 的 [OLE 适配](../../src/features/clipboard/mod.rs) 与[系统线程](../../src/features/clipboard/native.rs)可以作为参考。

4. **保留混合格式。** 截图工具可能同时提供像素和文件。按文件策略过滤清单和文件流，保留独立的图片格式。系统格式中的本机路径和剪贴板来源标记留在本机。
5. **接入多设备转发。** 同一主控进程内，自动收到的内容成功写入系统剪贴板后，调用共享的 [`Relay::publish`](../../crates/client-core/src/features/clipboard/relay.rs)。用 `RelaySource` 绑定原始内容，按目标会话和 offer 编号将请求交给 `serve`，收到 `Release` 时调用 `release`。来源被替换或会话结束时释放对应的转发对象。手动获取、被控端和拖放不触发转发。参考[三端回环测试](../../crates/client-core/src/features/clipboard/relay/tests.rs)和 [Windows 实测](../../src/features/clipboard/relay_test.rs)。

Windows 的[用户会话代理](../../src/features/host/clipboard/agent.rs) 在普通用户权限下执行剪贴板操作。拖放使用自己的授权和文件交换，关闭普通剪贴板自动同步后仍需单独检查拖放许可。

### 接入文件拖放

[`features::drag_drop`](../../crates/client-core/src/features/drag_drop/mod.rs) 管理握手、连接标识、指针归属、拖放阶段、超时和取消。新平台实现 [`Backend`](../../crates/client-core/src/features/drag_drop/backend.rs)，每条连接可传入不同实例。后端的克隆应指向同一个本机桌面或窗口调度器。还未提供原生拖放时，保留 `ControlEndpoints::watching()` 的空设备，通道使用 `()` 即可。

**只接入主控时**，本机向远端拖入文件要提供选区图像和私有文件交换。从被控端拖出文件时，用 `start(None, …)` 交给本机物理指针。`portal`、`OriginalDrag` 和带远端坐标的 `start(Some(position), …)` 只由被控端使用。主控实现仍要满足接口签名，未支持的被控入口可直接返回错误。

1. **主控接线。** 用 `drag_drop::controller::Controller::new(backend)` 创建一次主控对象，把同一个对象的克隆分别交给 `ControlEndpoints::drag_drop` 和 `channels::bind` 的最后一个参数。前者接收输入和权限状态，后者收发拖放消息。见 [桌面通道绑定](../../apps/desktop/controller/channels.rs)。
2. **拖入文件。** 本机窗口把路径和归一化坐标传给 `begin`，用返回的 `Ticket` 更新位置。等对端反馈 `Stage::Dragging` 且效果为 `COPY` 后才能提交。松开鼠标后，对端可能仍在读取文件，应等文件提供方报告完成。取消或失去授权时，停止原生操作并释放指针。
3. **拖出并交还。** `probe` 接管当前按住的鼠标。被控端的后端用 `Portal` 获取原拖动的选区，释放 `Portal` 时结束捕获。只有相同连接、拖放标识和窗口的手势可以交还。鼠标移回原窗口时用 `return_enter` 提供最新位置，等接收端拖动结束和原手势恢复两件事都完成后再恢复输入。不要合成第二次按下。
4. **传递文件。** 每次拖放用 `isolated_files` 建一个独立的文件交换，使用 `transfer::kind::DRAG`，只接受文件操作，并保留传入的许可检查。拖放命令和文件请求经 `SESSION`，文件块和流量额度经 `BULK`。不向系统剪贴板发布文件。平台在拥有手势的线程上创建本机文件对象并发送事件，不能在网络收包任务里等待本机粘贴。
5. **被控接线。** `Endpoint::new(Role::Host, backend)` 返回端点和发送队列。用户会话代理通过 `host_policy` 传入当前连接标识、授权和屏幕布局。共享库负责屏幕坐标换算和过期消息处理，平台在发布文件和落点前仍需核对桌面可用性与许可。Windows 的 OLE 对象在[平台适配层](../../src/features/drag_drop/mod.rs)创建。

**线程约定。** 共享库从异步拖放任务调用后端，在阻塞线程上执行 `selection` 和 `FileOffer::prepare`。本机文件对象必须在拥有手势的线程上创建。清理时会同步调用 `OriginalDrag::cancel`、`FileOffer::cancel` 和 `DragSession::cancel`，这些方法应发出取消通知并尽快返回，不能等待窗口线程退出。

[无窗口回环测试](../../crates/client-core/src/features/drag_drop/tests.rs) 使用两端真实状态机和内存文件交换，覆盖文件内容、权限撤回、连接替换、目标屏幕变化和原手势交还。[主控通道测试](../../crates/client-core/src/features/drag_drop/controller.rs) 还检查重绑后忽略旧通道、关闭时立即释放指针。原生窗口间的拖入、拖出、拖回和取消还需在两台设备上用鼠标验证。

### 远程诊断与升级后的重连

- **下载诊断包。** 用户主动发起时调用 [`diagnostics::remote::service::start`](../../crates/client-core/src/diagnostics/remote/service.rs)，传入账号、设备、连接选项和返回本地目录的函数。共享库会刷新设备列表，目前只接受具备诊断能力、在线且可控的 Windows 被控端。检查通过后取得数据租约。收到被控端的许可后才调用目录函数。界面按主控和目标设备 ID 调用 `snapshot` 和 `cancel`，退出时调用 `shutdown_all`。见 [桌面目录适配](../../apps/desktop/diagnostics/remote.rs)。
- **收取数据。** `channels::bind` 会自动路由诊断帧。`SESSION` 传请求和就绪信息，`BULK` 传数据和流量控制消息，两条通道之间没有先后保证。共享库限制归档最大为 32 MiB，核对长度和 SHA-256 后再把临时文件改成正式文件。下载失败或取消只释放本任务的租约。
- **显示升级状态。** 当前仅在经账号连接到 Windows 被控端时观察本地发起的升级。直连和远程协助不启用此流程。应用通过 `StreamControlHandle::remote_upgrade()` 取得[观察对象](../../crates/client-core/src/features/remote_upgrade.rs)，根据 `started_at()` 显示进度并暂停输入。收到 `HOST_EVENT{UPDATING}` 后，原连接一旦断开就开始检查目标是否恢复。若迟迟未断开，首次通知 21 秒后进入检查，重复通知不会延长等待。主控无法通过这条消息发起安装。

本地唤醒通过 `connection::deliver_local_wake` 接入，服务端回执确认同网段后才调用本机广播。

### 底层接口对照

`SessionPeer` 已经安装轨道、连接状态回调和网络统计。使用完整主控时，这些步骤由共享库执行。自行组装轻量主控时可以按下表逐项接入。

| 阶段 | 共享库提供 | 应用提供 |
| --- | --- | --- |
| 身份与登记 | `account::auth::NativeIdentity`、`account::registration::Registration` | 身份的存储（`IdentityStore`）；登记用的 `DeviceProfile`：设备名、系统版本等可以登记的事实 |
| 服务器与登录 | `account::server::ServerConfig`、`account::compat::check`、`account::login`、`account::client::AccountSession` | 配置目录；登录信息的存储（`SessionStore`）；把这些接到账号会话上（`AccountDevice`） |
| 取得信令连接 | 经服务器：`AccountSession::join_device` 得到票据，`SignalSession::connect` 建立连接。直连：`SignalSession::direct` 接管一条已完成认证的流 | 要连接的设备；取消信号 |
| 开始会话 | `negotiation::build_session_start`、`SignalSession::start_controller`，返回 `ControlSessionInfo` | 本机能解码的格式（`ConnectOptions::decoders`）和用途 |
| 建立连接 | `farwing_net::rtc::controller::ControllerPeer`；`receive::add_tracks` 按约定的顺序加入音视频段；`open_channels` 打开数据通道 | ICE 策略：先用 `ControlSessionInfo::transport` 把服务器的限制和用户的偏好合并；NAT 配置 |
| 接收媒体 | 多轨用 `receive::attach`，只看一条视频用 `receive::video_only` | 实现 `TrackOutput`，或直接从 `video_only` 返回的队列取帧 |
| 协商 | `SignalSession::negotiate`：应答与连接的时限、代次、身份校验、候选交换、错误分类 | 实现 `ControllerEndpoint` |
| 观看 | `ViewerControl`：HELLO、显示列表、选屏、采集请求；`preferred_track` 选轨 | 把 CONTROL 和 SESSION 两条通道的消息交给它 |
| 完整的观看控制 | `controller::handle::StreamControlHandle`：在上一行之上再管画质与帧率、显示设置、控制权、批注、摄像头、麦克风协商、偏好保存 | 本机设备的接口（第 5 节）；没有的设备用 `NoDevice` |
| 键鼠输入 | `features::remote_input` 提供按键归属、指针映射、窗口策略和 `RemoteInput` 发送队列 | 采集本地事件、读取键盘布局、执行输入捕获和释放（第 4 节） |
| 声音与麦克风 | `farwing_audio::playback::AudioPlayback`：收包、抖动缓冲、解码、混音、输出到设备。`farwing_audio::microphone::Microphone`：采集、编码、发送。两者实现了下面两行要用的 `Playback` 和 `Microphone` 接口 | 把它们放进 `ControlEndpoints`；设备选择、音量和电平的界面 |
| 连接对象 | `session::controller::peer::SessionPeer`：RTC 连接、桌面会话的轨道、麦克风发送、统计和关闭顺序都在里面，并且实现了 `ControllerEndpoint`。`install_rtp_forwarder` 给出收到的轨道，声音直接交给播放 | 在 `bind` 回调里打开并绑定通道；NAT 设置（`farwing_net::nat::Config`） |
| 经服务器转发 | `SessionPeer::start_forwarding`：跟随被控的转发指示，加入和离开转发房间、选层、更换帧密钥，画面和声音在关键帧处无缝切换 | 服务器接口（`ServerApi`）、会话号，以及读取“积极打洞”设置的函数 |
| 通道绑定与路由 | `session::controller::channels::bind`：把打开的数据通道接到观看控制、剪贴板、拖放、文件传输、端口转发和远程诊断上，按帧类型分发收到的消息，并启动下面的发送循环 | 应用自己的通道功能（`ChannelFeatures`，可以不提供） |
| 发送 | `session::controller::senders`：会话通道的请求、控制通道的握手、键鼠输入的可靠发送 | 由上一行启动，不需要另外接线 |
| 连接统计 | `session::controller::statistics::sample_network_performance`：每秒取一次选中的路径和往返时延，供统计显示和重传计时，并驱动观看控制的超时 | 使用 `SessionPeer` 时自动启动，手动组装时在连接建立后启动一次 |
| 保存的选择 | `features::viewing_settings::store::ViewingSettingsStore`：每个账号、每台设备的画质、音量、麦克风质量、摄像头参数和设备偏好，`bind` 和 `bind_local_preferences` 在用户改动后自动保存。`features::port_mapping::store::Store`：端口转发规则 | 本配置的数据目录 |
| 运行与退出 | `SignalSession::run_controller`：服务器推送、中继更新、网络变化后的 ICE 恢复、关闭顺序 | 实现 `NetworkEvents`；一个结束信号 |

几个容易出错的地方：

- **先装接收，再装应答。** `receive::attach` 或 `receive::video_only` 要在安装远端描述之前调用；`ControllerPeer::on_state` 要在发出第一个 Offer 之前注册，只注册一次。
- **及时取帧并回报。** `video_only` 的队列没有上限，消费方要及时取走。每一帧解码后用 `completion.complete(...)` 报告结果：成功、需要关键帧或出错。接收端靠这个结果做恢复。
- **收到、解码、呈现是三件事。** 库只知道前两件，画面是否真的显示出来由应用确认。
- **关闭由 `run_controller` 统一执行。** 它依次停止网络控制、让应用收回本地输入、关闭信令、调用 `ControllerEndpoint::close`。你的 `close` 里先结束自己的任务，再关闭连接，参考测试里的 `Viewer` 就是这样做的。
- **不要自己计时。** 等待应答 40 秒、应答后连通 12 秒都在共享的协商里，应用只需要显示进度（`NegotiationReporter`）。

本机能解码什么，由应用如实声明。[`farwing-codec`](../../crates/codec) 自带的软解：

| 格式 | 软解 |
| --- | --- |
| H.264 | 所有架构 |
| AV1 | 仅 x86 和 x86_64 |
| H.265 | 没有，需要平台的硬件解码 |

Windows 的探测逻辑在 [`src/media/decoder/mod.rs`](../../src/media/decoder/mod.rs)，可以对照它决定声明哪些格式、尺寸和位深。

## 5. 应用要实现的接口

| 接口 | 定义在 | 用途 | 桌面实现 |
| --- | --- | --- | --- |
| `IdentityStore` | [`account/registration.rs`](../../crates/client-core/src/account/registration.rs) | 保存本机的安装身份，包括设备密钥 | [`apps/desktop/account/auth/mod.rs`](../../apps/desktop/account/auth/mod.rs) |
| `SessionStore` | [`account/auth/mod.rs`](../../crates/client-core/src/account/auth/mod.rs) | 保存登录 | 同上 |
| `AccountDevice`、`AccountClient` | [`account/client/mod.rs`](../../crates/client-core/src/account/client/mod.rs) | 把登记流程和两种存储交给账号会话 | [`apps/desktop/account/client.rs`](../../apps/desktop/account/client.rs) |
| `AssistCodes` | [`account/assist.rs`](../../crates/client-core/src/account/assist.rs) | 保存远程协助用过的访问码 | [`apps/desktop/account/auth/assist.rs`](../../apps/desktop/account/auth/assist.rs) |
| `ConnectionPeer`、`ServiceClient` | [`connection.rs`](../../crates/client-core/src/session/controller/connection.rs) | 连接池、账号、信令、设备能力和本机通道 | [主控适配](../../apps/desktop/controller/peer.rs)、[通道绑定](../../apps/desktop/controller/channels.rs) |
| `ViewerClient`、`Presentation`、`VideoPlayer` | [`viewing.rs`](../../crates/client-core/src/session/controller/viewing.rs) | 登录和在线状态、窗口与播放器 | [账号和在线状态](../../src/session/controller/viewing.rs)、[观看窗口](../../src/application/viewer/window.rs) |
| `LocalFiles` | [`file_transfer/storage.rs`](../../crates/client-core/src/features/file_transfer/storage.rs) | 本地路径规则、目录与文件操作、临时文件和写入完成后的落盘 | [`NativeFiles`](../../apps/desktop/file_transfer/local.rs)、[Windows](../../src/features/file_transfer/native.rs)、[Linux](../../apps/linux/src/features/file_transfer/native.rs) |
| `HostHistory` | [`transport/direct/client.rs`](../../crates/client-core/src/transport/direct/client.rs) | 低层直连和配对使用的历史接口。`NetworkProfile::records` 已经实现 | [配对接线](../../apps/desktop/transport/direct/client.rs) |
| `ControllerEndpoint`、`NetworkEvents` | [`session/signal/driver.rs`](../../crates/client-core/src/session/signal/driver.rs) | 协商和保活访问连接的入口；本机网络变化。用 `SessionPeer` 时前者已经实现 | [`apps/desktop/transport/controller.rs`](../../apps/desktop/transport/controller.rs) |
| `TrackOutput`、`ReceiveStats` | [`rtc/receive/`](../../crates/net/src/rtc/receive) | 多轨接收时把视频帧和音频交给播放器。用 `SessionPeer` 时前者已经实现 | [`session/controller/tracks.rs`](../../crates/client-core/src/session/controller/tracks.rs) |
| `Playback`、`Clipboard`、`Microphone`、`DragDrop`、`Local` | [`controller/handle/endpoints.rs`](../../crates/client-core/src/features/stream_control/controller/handle/endpoints.rs) | 观看控制和连接对象驱动本机设备时调用的那一部分：声音播放、剪贴板、麦克风、拖放，以及只有应用知道的本机信息。`Playback` 和 `Microphone` 已由 `farwing-audio` 实现 | [`src/features/stream_control/controller.rs`](../../src/features/stream_control/controller.rs) |
| `OutputHooks` | [`crates/audio/src/playback.rs`](../../crates/audio/src/playback.rs) | 可选。平台给声音输出加的东西：系统音量合成器里的会话，以及把通话的声音交给本机的采集去消除。进程启动时用 `set_output_hooks` 登记一次 | [`src/media/audio/mod.rs`](../../src/media/audio/mod.rs) |
| `DeadlineTimer` | [`features/remote_input.rs`](../../crates/client-core/src/features/remote_input.rs) | 可选。鼠标节流用的定时器，不提供时用运行时自带的 | [`src/features/remote_input.rs`](../../src/features/remote_input.rs) |
| `clipboard::Backend` | [`clipboard/transport.rs`](../../crates/client-core/src/features/clipboard/transport.rs) | 本机格式、复制通知、按需读取及系统线程调度 | [`src/features/clipboard/mod.rs`](../../src/features/clipboard/mod.rs) |
| `drag_drop::Backend`、`FileOffer`、`DragSession`、`Portal`、`OriginalDrag` | [`drag_drop/backend.rs`](../../crates/client-core/src/features/drag_drop/backend.rs) | 本机文件对象、指针与原手势的接管和恢复 | [Windows 适配](../../src/features/drag_drop/mod.rs) |
| `ChannelFeatures` | [`session/controller/channels.rs`](../../crates/client-core/src/session/controller/channels.rs) | 可选。共享的 `drag_drop::controller::Controller` 已实现通道绑定、拖放帧分发和关闭处理。未接入时丢弃拖放帧 | [`apps/desktop/controller/channels.rs`](../../apps/desktop/controller/channels.rs) |

`Presentation::open_switch_window` 默认在原窗口切换。Linux 使用新的观看窗口接管目标，等新画面可呈现后再关闭原窗口；连接失败或取消时保留原窗口。两种方式都由共享会话校验目标和权限。

主控下载和被控接收上传共用 `LocalFiles::DownloadRoot`。它表示一次传输持有的本机目录。历史记录只保存路径，续传和清理通过 `resume_root` 重新打开它。使用 [`resume_child`](../../crates/client-core/src/features/file_transfer/storage.rs) 检查规范化后的目标。只接受原目录或最初选中的直接子目录，包括自动重命名的目录。已删除时返回 `Ok(None)`，清理跳过，续传报错，不另建目录。Linux 保留目录文件描述符，Windows 使用路径并在写入期间持有目录锁。远端文件服务建连期间可浏览本地目录。[文件窗口](../../apps/desktop/file_transfer/window/mod.rs) 通过 `BrowserOptions` 获取本机默认目录、快捷入口、根目录编辑规则和标签布局。

存储类接口有两点要照做：

- 密钥和令牌放进系统的安全存储，不写进普通配置文件。其余设置用 [`storage`](../../crates/client-core/src/storage.rs) 写到应用选定的配置目录。
- `clear_if_matches`、`save_if_matches`、`replace_if_matches` 是“比较后更新”。只要同一份配置可能被多个进程使用，例如界面进程和后台进程，比较和写入就必须在同一把锁里完成。

观看控制通过 `ControlEndpoints` 使用本机设备。可先用 `ControlEndpoints::watching()` 接入无声观看，再按需替换其中的 `NoDevice`。仅听声音的模式需要接入真实的 `Playback`。接收统计用 [`diagnostics::performance::PerformanceMonitor`](../../crates/client-core/src/diagnostics/performance.rs)，它实现了 `ReceiveStats`，并给出延迟、卡顿和健康度的快照。

保存服务器地址之前，先调用 `account::compat::check` 和 `account::compat::admit`。它们判断服务器和本客户端的协议版本是否兼容、服务器是否关闭了客户端会用到的功能，并给出可以直接显示的文案。

## 6. 仍在 Windows 程序里的部分

接入新平台时，从第 4 节的共享入口开始。Windows 根包负责把这些入口连接到下列本机资源。

- 协调同一设备的进程归属，启动与停止系统服务，验证本机通信对端身份并传递服务快照。

- Win32 原始输入、钩子、焦点和按键采样、扫描码转换、输入法、光标捕获、快捷键录制及保存时的进程间锁。网页端的映射在 [`server/web/src/lib/input.ts`](../../server/web/src/lib/input.ts)，消息定义见 [对端消息定义](../protocol/peer-messages.md)。
- 剪贴板格式注册、系统通知、OLE 延迟读取与消息泵，以及拖放窗口、文件对象、选区图像、鼠标状态和原手势的系统操作。
- 文件路径和目录句柄、临时文件提交、文件与转发窗口的创建和焦点管理。
- 本机解码能力和显示器探测、窗口呈现、网络变化通知、本地唤醒、升级提示与输入拦截、诊断日志脱敏与打包、保存目录选择。
- 系统音频设备接线、按键状态、回声参考、本机摄像头与窗口采集、解码呈现。
- 通话与共享选择界面、聊天文件选择、图片纹理、DPAPI 缓存保护、下载路径选择和麦克风试录。
- 系统字体查找、任务栏图标、托盘和原生窗口循环，见 [`src/ui`](../../src/ui)。
- 被控端的原生采集、显卡和编码器驱动、系统显示配置读写、虚拟屏幕驱动及恢复记录存储。输入注入、参与者提示和系统操作也由应用接入。

### 桌面窗口有哪些可以复用

设备中心可以先用 [`account::device_status::resolve`](../../crates/client-core/src/account/device_status.rs) 合并连接、播放和转发状态，用 [`recents::merge`](../../crates/client-core/src/account/recents.rs) 合并本机历史与账号最近设备。这两项需要 `controller`。协助目标与访问码使用 [`account::assist`](../../crates/client-core/src/account/assist.rs)，电源请求的回执和进度使用 [`account::power`](../../crates/client-core/src/account/power.rs)。聊天搜索、群组列表、邀请码和邀请链接见 [`chat::service`](../../crates/client-core/src/features/chat/service/actions.rs)。

启用 `host` 后，用 [`features::host::notifications::Tickets`](../../crates/client-core/src/features/host/notifications.rs) 建立通知与目标的对应关系。切换登录时调用 `set_generation`，刷新通知时调用 `refresh`，点击后通过 `route` 取得当前仍有效的动作。应用负责显示通知、打开窗口及执行本机操作。

| 现有实现 | 新桌面端如何复用 |
| --- | --- |
| [观看会话](../../crates/client-core/src/session/controller/viewing.rs)与[远程输入](../../crates/client-core/src/features/remote_input.rs) | 已可使用。实现 `Presentation` 和 `VideoPlayer`，把本地输入事件交给共享的输入状态机 |
| [桌面界面库](../../crates/ui/src) | 可复用主题、菜单行、输入控件、连接进度、画面标签、标题栏按钮和紧凑性能面板。应用提供本地化标签，参考 [桌面文案接线](../../apps/desktop/ui/controls/viewer_caption.rs) |
| [解码切换](../../crates/client-core/src/media/decoder/stream.rs)、[画面队列](../../crates/client-core/src/media/present_queue.rs)与[画面几何](../../crates/client-core/src/media/geometry/viewer.rs) | 可直接使用，平台只需适配解码帧、显示参数和渲染资源。可独立于 egui 使用 |
| [窗口循环](../../src/ui/windows.rs)与[画面呈现](../../src/application/viewer/windows_presenter/renderer.rs) | 已可复用窗口输入策略、重绘调度和全屏工具栏。平台仍负责原生事件循环、窗口创建与销毁、焦点与尺寸操作、设备和呈现 |

需要复用的逻辑若仍在根包里，先单独提取到共享库并验证 Windows 行为，再提交平台适配。

## 7. 协议上要注意的

- **版本必须相同。** 客户端和服务端、客户端和客户端之间都要求协议版本一致，见 [Farwing Protocol 规范](../protocol/farwing-protocol.md) 第 1.1 节。协议升级时所有端一起升级。
- **登记能力与会话能力分开处理。** 设备登记目前只有完整被控开关，握手功能可以逐项协商。详见[设备注册和资料发布](#设备注册和资料发布)。
- **桌面被控的目标限制。** [`Platform::is_desktop`](../../crates/protocol/src/lib.rs) 只接受 Windows、macOS、Linux。[账号连接的目标筛选](../../crates/client-core/src/session/controller/target.rs) 会拒绝把 Android 或 iOS 设备当成桌面被控端。
- **被控方向有已知缺口。** 例如直连记录（`DirectRecord`）只带主控的平台，被控会被当成 Windows。接入非 Windows 被控之前要先改协议，这需要单独讨论。
- **共享文案有两种语言。** [`crates/client-core/src/i18n`](../../crates/client-core/src/i18n) 里每条文字都有简体中文和 English，新增时两种都要写，规则见 [界面语言](../i18n.md)。

## 8. 验证

共享入口、原生职责和验收场景汇总见[解耦收尾审计](decoupling-closeout.md)。

在仓库根目录运行下列命令。在目标平台运行已接入的库，未接入的声音和界面库可跳过。最后一条单独检查 WebRTC 的实际依赖来源，内部会离线运行 `cargo tree`。新环境先为根包、`apps/linux`、`server`、`crates/net`、`crates/client-core`、`crates/audio` 和 `xtask` 备齐依赖缓存，可按工程执行 `cargo fetch --locked --manifest-path <清单路径>`。

```sh
cargo test --locked --manifest-path crates/net/Cargo.toml --lib
cargo test --locked --manifest-path crates/client-core/Cargo.toml --no-default-features --features host --lib
cargo test --locked --manifest-path crates/client-core/Cargo.toml --all-features --lib
cargo test --locked --manifest-path crates/client-core/Cargo.toml --features controller --test portable_controller
cargo test --locked --manifest-path crates/audio/Cargo.toml --features controller,publish --lib
cargo test --locked --manifest-path crates/ui/Cargo.toml --lib --test viewer
cargo test --locked --manifest-path xtask/Cargo.toml --test rtc_sources
```

在 Windows 上检查完整客户端以及精简角色。修改桌面控件时，单独检查 `device-center`，确认组件没有引入后台服务或驱动依赖。

```sh
cargo check --locked --lib --bins --tests
cargo check --locked --lib --no-default-features --features controller
cargo check --locked --lib --no-default-features --features device-center
cargo check --locked --lib --no-default-features --features host
cargo check --locked --lib --no-default-features --features publish
cargo check --locked --lib --no-default-features --features controller,publish
cargo fast-test --locked --lib --bin Farwing
```

在 Linux 上验证独立主控。

```sh
cargo build --locked --manifest-path apps/linux/Cargo.toml --bin Farwing
cargo test --locked --manifest-path apps/linux/Cargo.toml --lib
```

有 DRM render node 访问权限时，按 `vainfo` 中实际支持的解码格式运行 VA-API 设备测试。例如 H.264 使用 `cargo test --locked --manifest-path apps/linux/Cargo.toml --lib vaapi_h264 -- --ignored`，H.265 和 AV1 分别用 `vaapi_hevc` 和 `vaapi_av1` 筛选。设备支持三种格式时可在上面的测试命令后追加 `-- --include-ignored`。桌面验收还需在 X11、Wayland 下连接真实被控端，检查全屏工具栏的输入归属、多屏切换和断线恢复。

仅被控测试用来发现对主控代码的意外依赖。全特性套件才包含[直连配对回环](../../crates/client-core/src/transport/direct/host/tests.rs)和[双端 RTC 回环](../../crates/client-core/src/session/host/peer/rtc/tests.rs)。单独排查 ICE 重启时可以运行以下命令。

```sh
cargo test --locked --manifest-path crates/client-core/Cargo.toml --all-features --lib host_answers_early_ice_and_keeps_control_across_restart
```

回环测试覆盖真实连接协商、CONTROL 握手、提前到达的候选、ICE 重启和关闭。完整的 `Peer`、原生设备和窗口呈现仍需应用验收。主控至少验证登录、设备列表、首帧呈现、断网恢复和关窗退出。被控增加双人观看、单人撤权、重连、最后一人离开时归还布局和设备。报告中分开记录编译、回环、实机与尚未验证的场景。

## 9. 提交 PR

- 基于 `next` 分支，一个 PR 只做一件事。
- 共享库的改动和平台代码分开提交。对 `next` 的推送和 PR 会运行 [Linux 主控构建与测试](../../.github/workflows/linux.yml)。共享代码还要按改动范围在 Windows 上复核。
- 平台 PR 不改 `vendor/`、`server/` 和 `crates/protocol` 里的线上类型。
- 说明里写清楚：目标平台与架构、第 8 节的命令各自的结果、手动验证了哪些场景、哪些没有验证。
- 提交信息用英文：一行标题，正文用完整的句子说明改了什么、为什么。
