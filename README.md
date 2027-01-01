# OpenUUYC

![OpenUUYC](assets/banner.png)

OpenUUYC 是用 Rust 编写的 UU 远程第三方 Windows 客户端，支持主控、被控和远程协助。

后续计划支持 Linux 等其他平台，移植工作请先通过 [Issue](https://github.com/djkcyl/farwing/issues) 沟通。

## 下载与使用

从 [Releases](https://github.com/djkcyl/farwing/releases) 下载 Windows x64 单文件客户端，扫码或短信登录后即可连接设备，与 UU 官方客户端互通；无需登录也可在登录页开启“接受远程协助”。

- **最新稳定版**：[v1.0.1](https://github.com/djkcyl/farwing/releases/tag/v1.0.1)
- **最新测试版**：[v1.0.2-beta.27](https://github.com/djkcyl/farwing/releases/tag/v1.0.2-beta.27) — 对齐官方 4.51 协议，大幅缩减可执行文件与单文件分发包体积并提升启动与运行期性能（原生/分发包分别缩减至 ~19.4 / 8.1 MiB，无头流、字形光栅化与编解码热路径同步提速），新增主控端观看窗口无边框无 UI 模式（适配 OBS 窗口捕获、悬停顶部展开隐形控制栏）与画面共享输出（Spout2 零拷贝、NDI 音视频与用户态虚拟摄像头）、原生 MCP 服务端与双端扩展（GUI 监看、UIA/OCR 控制、远程协助临时授权与 Agent Skill）、被控端敏感窗口保护与自身窗口防远程篡改、远程终端及可选管理员权限隔离守护进程（开启需密码验证、更新不断连、512 KiB 历史回滚、多 Shell 自动发现、中西文基线/光标对齐与终止会话二次确认）、统一本地配置目录与一次性迁移、签名自更新与手动安装包零 UAC 更新（内嵌秒级构建号防降级，所有 UAC 回退与卸载严格先提权再动服务）、多设备共享窗口与跨机剪贴板按需中继、主被控隐私屏保与关闭显示屏、远端静音与断连锁屏、主控 PC 触摸透传及 DXGI 游戏捕获兼容/编解码传输低延迟优化等。

在“关于”中可开启“允许测试版”（默认关闭）以接收测试版更新；“静默下载新版本”默认开启，下载并校验签名后提示重启更新。

## 能力表

可用功能取决于双方能力、权限与当前账号权益（会员购买与续费仍通过 UU 远程官方客户端办理）。

| 功能 | 主控端 | 被控端 | 说明 |
| --- | --- | --- | --- |
| 同账号远程连接 | 多设备共享窗口 / 独立窗口 | 支持 | 在连接设置中开启“允许被控” |
| 远程协助 | 主动连接 / 直接打开邀请链接 | 账号及游客协助 | 支持随机或自定义验证码、本机确认、最近连接与收藏，可接管 `uuremote://` 邀请链接 |
| 画面传输 | 接收与播放 | 采集与编码 | H.264 / H.265 / AV1、真彩及 HDR，可调画质、码率与帧率；AV1 与 SDR 自动 10 位需双方 OpenUUYC 支持 |
| 画面共享输出 | Spout2 / NDI / 虚拟摄像头 | — | 观看窗口按屏独立开关；Spout2 零拷贝共享、NDI 需本机安装 NDI Runtime 并附带 48 kHz 立体声音频、虚拟摄像头为免测试签名用户态组件（Win11 原生 / DirectShow 兼容），开启期间最小化保持推流 |
| 编解码 | DXVA11 硬解 / Rust 软解 | NVENC、AMF、QSV 硬编 / Rust H.264 软编 | 可选格式与显卡首选；软解支持 H.264 / AV1、多窗口并行及最高 4K 协商 |
| 键鼠与触摸 | 键鼠控制与 Windows 触摸屏透传 | 键鼠及原生触摸接收 | 相对/绝对鼠标、组合键、光标同步、多点触控；可选 125 / 500 / 1000 Hz 鼠标节流 |
| 多显示器与观看控制 | 切屏、多窗口、全屏、比例拉伸、分辨率及 DPI 调整 | 多屏采集与设置接收 | 屏幕标签可拖出独立窗口；支持顶栏全屏按钮与 `Ctrl+Alt+左/右` 切屏（可自定义） |
| 虚拟屏、超级屏与无屏接管 | 操作远端 | 支持 | 需虚拟显示驱动；无物理屏时自动建立兜底屏并在可用屏幕恢复后回收；Windows 企业版 / 专业工作站版在超级屏与关闭显示屏期间支持原生显示器专用化接管 |
| 隐私屏保与关闭显示屏 | 模式切换与云端屏保管理 | 防窥遮罩 / 屏保与关闭物理屏 | 开启期间屏蔽本机物理键鼠并隐藏光标，保留 `Ctrl+Alt+Shift+P` 紧急退出并锁屏；隐私屏保需后台服务与 Windows 10 2004+，关闭显示屏需虚拟显示驱动 |
| 敏感窗口保护 | 原生兼容（被控端生效） | 零注入 GPU 遮罩与输入/剪贴板拦截 | 默认仅远程协助生效，可选扩展至非远程协助连接；支持深色隐私块、马赛克、纯黑遮罩热切换、任务栏/Alt+Tab 预览遮罩及远端悬停禁止提示，不影响本机操作 |
| 远端静音与断连锁屏 | 顶栏快捷开关 | 会话静音恢复与断连自动锁屏 | 可一键静音被控端并在断开后恢复，或设置断开连接后自动锁屏 |
| 桌面声音 | 播放与远程音质调整 | 采集与发送 | 支持 64 / 128 / 192 / 256 kbps 与音频设备自动恢复；远程调音质需双方 OpenUUYC |
| 仅音频连接 | 支持 | 支持 | 默认 256 kbps，支持波形、电平、RTT、精简模式，可随时恢复画面 |
| 麦克风与虚拟声卡 | 选择麦克风、调音质并发送 | 虚拟扬声器及远程麦克风接收 | 被控端需选装虚拟音频驱动，可配置默认设备切换策略 |
| 剪贴板与文件拖放 | 支持 | 支持 | 顶栏可直接开关剪贴板同步；支持文字、富文本、图片与文件复制；OpenUUYC 双端支持双向拖放，向官方被控端拖入文件需开启控制、剪贴板同步与文件复制 |
| 独立文件传输 | 支持 | 支持官方多端收发 | 目录浏览、收发、文件管理及暂停续传；被控端需已登录 Windows |
| 端口转发 | 支持 | 支持 | TCP 与官方互通；UDP 需双方 OpenUUYC（复用可靠通道）；被控端需开启许可 |
| 远程终端 | 多标签页终端模拟器 | 独立用户会话 ConPTY 守护进程 | 与官方 4.51 互通，支持更新/重启 OpenUUYC 不中断任务、后台会话保持、锁屏验证与 SGR/X10 滚轮鼠标透传；OpenUUYC 互通额外支持 512 KiB 历史回滚、PowerShell 7 / CMD / Git Bash / WSL 自动发现与标题同步；被控端默认开启（可在访问权限中关闭） |
| 批注与指示工具 | 发送 | 接收 | 画笔、形状、撤销重做、白板、激光笔与鼠标指示；被控端需已登录 Windows |
| 远程电源操作 | 开机、关机与重启 | 关机、重启、远程开机设置与局域网唤醒协助 | WoL 需 BIOS 开启及同网协助设备或已配置的 UU 路由器 |

- **通知与监控**：支持浮窗或 Windows 系统通知（连接确认、断开及文件收发）、被控托盘红标提示、设备管理、性能监控、本机编解码诊断，以及本机/远端脱敏诊断包导出（ZIP / zstd，最多 32 MiB）。
- **扩展能力**：支持原生 MCP 服务端、[插件与节点图](plugins/README.md)及自定义快捷键。

## 安装、服务与更新

- **安装与常驻被控**：在主页点击“安装服务”会将程序安装到 `Program Files\OpenUUYC`，同时部署后台服务、输入与虚拟显示驱动并配置开机自启。安装服务并开启被控后，支持锁屏、PIN 界面及重启未登录 Windows 时接入。关闭主窗口默认隐藏到托盘，托盘右键“退出”结束程序。
- **开机自启与协议接管**：可在“连接设置”中独立控制登录后是否启动托盘图标（不影响常驻服务在线被控），以及是否接管本用户的 `uuremote://` 远程协助邀请链接（取消或卸载时自动恢复原有注册）。
- **自动更新与手动更新**：官方发布包内置 Ed25519 签名；已安装常驻服务支持零 UAC 无感升级并自动重开控制中心，便携版支持原子自替换。也可直接运行新版 EXE 点击“更新并打开”。
- **驱动与组件选装及卸载**：虚拟声卡与虚拟摄像头可在“连接设置 → 服务管理”中按需安装与卸载；整套卸载时可选择保留虚拟显示驱动、虚拟声卡、虚拟摄像头或用户数据。

### 虚拟音频驱动的使用条件

**虚拟音频驱动使用测试签名，尚未取得 Microsoft 正式签名。** 仅使用虚拟扬声器或接收远程麦克风时需要启用测试启动环境（普通画面、键鼠和桌面声音不需要）：

- **临时启用**：Shift + 重启 → 疑难解答 → 高级选项 → 启动设置 → 重启 → **7 / F7 禁用驱动程序强制签名**（仅本次启动有效，详见 [Windows 说明](https://support.microsoft.com/en-us/windows/experience/startup-boot/windows-startup-settings)）。
- **持续启用**：管理员终端执行 `bcdedit /set testsigning on` 后重启；恢复时执行 `bcdedit /set testsigning off` 并重启（受 Secure Boot / BitLocker / 组织策略限制，详见 [微软说明](https://learn.microsoft.com/en-us/windows-hardware/drivers/install/the-testsigning-boot-configuration-option)）。

### 命令行静默更新

从新版 EXE 运行 `OpenUUYC.exe update --silent` 可静默更新已有安装（会中断当前连接，不自动打开控制中心或重启；非管理员运行需确认 UAC）。

无人值守脚本可在管理员终端执行 `OpenUUYC.exe update --silent --no-elevate`（权限不足返回 `740` 而不弹 UAC）。退出码：`0` 成功、`3010` 需重启、`170` 已有安装操作、`1605` 未安装、`2404` 驱动占用，其他失败为 `1`。

## 构建

环境要求：Rust stable（MSVC）、Visual Studio C++ 构建工具、Windows SDK、CMake 与 NASM（均需在 `PATH` 中）。

```powershell
git clone https://github.com/djkcyl/farwing.git
cd farwing
cargo dist
```

产物位于 `target/dist/`；仅构建原生 EXE 可执行 `cargo dist --native`（更多参数见 `--help`）。源码已包含签名驱动包与公钥证书，社区本地构建不需要发布签名私钥；驱动修改与验证见 [drivers/README.md](drivers/README.md)。

## 反馈与许可

问题与建议请提交至 [Issues](https://github.com/djkcyl/farwing/issues)，反馈故障时建议附上双方版本、复现步骤、发生时间及检查后的脱敏诊断包。

OpenUUYC 非网易官方项目。源码公开，但项目整体未采用开源许可证，使用与分发条件见 [LICENSE](LICENSE)；第三方及派生代码许可见 [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES)。

## 鸣谢

感谢以下团队、项目和贡献者为 OpenUUYC 提供的参考、技术基础与开发支持：

- [网易 UU 远程](https://uuyc.163.com/)：本项目的协议兼容目标，也是远程连接功能与交互行为的参考。
- [SudoVDA](https://github.com/SudoMaker/SudoVDA) 与 [Microsoft Windows Driver Samples](https://github.com/microsoft/Windows-driver-samples)：虚拟显示驱动的源码基础，以及虚拟音频驱动的示例参考。
- [FFmpeg](https://ffmpeg.org/)：视频编解码基础算法及硬件解码适配的重要来源。
- [rav1d](https://github.com/memorysafety/rav1d) / dav1d：AV1 软件解码核心及 SIMD 实现。
- [Cisco OpenH264](licenses/openh264-algorithms.txt)：软件编码器的码率控制、屏幕变化检测与运动搜索等算法参考。
- [WebRTC](https://webrtc.googlesource.com/src/+/refs/branch-heads/5481/)、[WebRTC-rs](https://github.com/webrtc-rs/webrtc) 与 [goog_cc](https://github.com/kixelated/goog_cc)：实时传输、音频接收处理与拥塞控制基础。
- Opus / [SpeexDSP](src/media/audio/COPYING.SpeexDSP)：音频编解码与重采样算法。
- egui / [egui-directx11](https://github.com/NekomaruQwQ/egui-directx11)：图形界面与渲染基础。
- [OpenAI](https://openai.com/)：Codex 为本项目的开发提供 AI 编程辅助。
- [sisi0318](https://github.com/sisi0318)：提供两个 Codex x20 账号，支持本项目开发。
- ~~[Tibo（Thibault Sottiaux）](https://x.com/thsottiaux)：感谢他与 Codex 团队提供的额外额度重置。~~

也感谢[项目贡献者](https://github.com/djkcyl/farwing/graphs/contributors)及提供测试反馈和改进建议的用户。完整的第三方来源与许可说明见 [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES)。
