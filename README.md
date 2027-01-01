# OpenUUYC

![OpenUUYC](assets/banner.png)

OpenUUYC 是用 Rust 编写的 UU 远程第三方客户端，支持 Windows 与 Linux，提供主控、被控及远程协助能力。

## 下载与使用

- **下载**：从 [Releases](https://github.com/djkcyl/farwing/releases) 下载对应平台产物（`v<版本>` 统一发布 Windows x64 单文件客户端与 Linux deb / 压缩包；Linux 独立修复版本同时支持 `v<版本>-linux.<n>`，Arch 亦可使用本地 AUR 配方）。支持扫码/短信登录并与官方端互通；无需登录也可在登录页开启“接受远程协助”。
- **最新稳定版**：[v1.0.1](https://github.com/djkcyl/farwing/releases/tag/v1.0.1)
- **最新测试版**：[v1.0.2-beta.27](https://github.com/djkcyl/farwing/releases/tag/v1.0.2-beta.27) — 对齐官方 4.51 协议，大幅缩减可执行文件与单文件分发包体积并提升启动与运行期性能（Windows 原生/分发包分别缩减至 ~19.4 / 8.1 MiB，无头流、字形光栅化与编解码热路径同步提速），新增主控端观看窗口无边框无 UI 模式（Windows / Linux 双端支持，适配 OBS 窗口捕获、悬停顶部展开隐形控制栏）与画面共享输出（Windows：Spout2 零拷贝、NDI 音视频与用户态虚拟摄像头）、原生 MCP 服务端与双端扩展（stdio / 本地 HTTP、GUI 监看、Windows OUMCP01 UIA/OCR 控制、远程协助临时授权与 Agent Skill）、被控端敏感窗口保护与自身窗口防远程篡改（Windows）、内置多标签远程终端及可选管理员权限隔离守护进程（Windows，开启需密码验证、更新不断连、512 KiB 历史回滚、多 Shell 自动发现、中西文基线/光标对齐与终止会话二次确认）、统一本地配置目录与一次性迁移（`settings.json` / `devices/*.json` / `host/*.json`）、签名自更新与手动安装包零 UAC 更新（内嵌秒级构建号防降级，所有 UAC 回退与卸载严格先提权再动服务）、多设备共享窗口与跨机剪贴板按需中继、主被控隐私屏保与关闭显示屏、远端静音与断连锁屏、主控 PC 触摸透传及 DXGI 游戏捕获兼容/编解码传输低延迟优化等。
- **更新设置**：在「关于」中可开启“允许测试版”（默认关闭）以接收测试版更新；Windows 端“静默下载新版本”默认开启，下载并校验签名后提示重启更新（Linux 识别含 Linux 产物的统一发布与 `-linux.<n>` 热修复发布，检查提醒并打开发布页）。
- **兼容性提示**：协议基线已升级至 `4.51.0.7252` / SDK `V5.1.6`。旧构建连接官方端若提示“客户端版本太低”，请更新到新版并完全退出旧进程后重启。从 `alpha.6` 或更早版本升级需重新登录，并手动删除旧设备条目。

## Windows / Linux 功能矩阵

对应本分支（[v1.0.2-beta.27](https://github.com/djkcyl/farwing/releases/tag/v1.0.2-beta.27) + Linux 移植）在各平台与角色下的能力。实际可用功能取决于双方能力、权限与当前账号权益（会员购买与续费仍通过 UU 远程官方客户端办理）。

图例：✅ 支持，⚠️ 部分支持或有前提，❌ 不支持，— 不涉及。Linux 的安装、权限与运行前提见 [构建 → Linux](#linux)。

| 功能 | Windows 主控 | Windows 被控 | Linux 主控 | Linux 被控（Xorg） | Linux 被控（Wayland） |
| --- | --- | --- | --- | --- | --- |
| 登录与同账号连接 | ✅ 扫码/短信；多设备共享或独立窗口 | ✅ 需开“允许被控” | ⚠️ 扫码/短信；每设备独立窗口，无共享窗口 | ✅ 需开“允许被控” | ✅ 需开“允许被控” |
| 远程协助与邀请链接 | ✅ 设备 ID/验证码（含最近/收藏）；可选接管 `uuremote://` | ✅ 账号及游客协助 | ✅ 同左；经 `.desktop` 登记 `uuremote://` | ✅ 账号及游客协助 | ✅ 账号及游客协助 |
| 画面采集 | — | ✅ DXGI 桌面复制 | — | ✅ NvFBC → MIT-SHM → 门户 | ⚠️ wlr-screencopy → 门户（需 XWayland；缩放桌面需 ≥ 23.1） |
| 视频编码 | — | ✅ NVENC / AMF / QSV 硬编；H.264 软编 | — | ✅ NVENC / VA-API H.264 硬编；H.264 软编 | ✅ 同左 |
| 视频解码 | ✅ DXVA11 H.264/H.265/AV1；Rust 软解 H.264/AV1 | — | ⚠️ 仅 VA-API H.264 硬解；软解 H.264 及 8 位 4:2:0 AV1 | — | — |
| 画面共享输出与纯净窗口 | ✅ Spout2 零拷贝 / NDI（需 NDI Runtime，含音频）/ 免测试签名用户态虚拟摄像头（最小化保持推流）；支持无边框无 UI 模式 | — | ⚠️ 支持无边框无 UI 模式（适配窗口捕获）；暂不支持 Spout2 / NDI / 虚拟摄像头 | — | — |
| 显卡选择 / GPU 调度 | ✅ | ✅ | ⚠️ 自动（桌面显卡） | ⚠️ 自动，无 GPU 调度 | ⚠️ 同左 |
| H.265 | ✅ 硬解 | ✅ 硬编 | ❌ | ⚠️ 仅 NVENC | ⚠️ 仅 NVENC |
| AV1 | ✅ 硬解 / 软解 | ✅ 硬编（视显卡） | ⚠️ 软解 8 位 4:2:0（最高 4K） | ⚠️ 仅 NVENC 4:2:0（RTX 40 系+） | ⚠️ 同左 |
| 10 位 / HDR | ✅ | ✅ | ❌ | ❌ | ❌ |
| 4:4:4 真彩 | ✅ | ✅ 硬编 | ⚠️ H.264 软解（最高 4K） | ⚠️ 仅 NVENC | ⚠️ 仅 NVENC |
| 键盘与鼠标 | ✅ 组合键、光标同步、相对/绝对鼠标、可选节流 | ✅ | ✅ 同左 | ✅ XTest（免设置） | ⚠️ uinput 需权限（否则仅 XWayland）；绝对定位需 xdg-output |
| 手柄与震动 | ❌ | ❌ | ✅ 最多 4 个标准手柄（连支持手柄的官方被控） | ❌ | ❌ |
| 触摸（多点） | ✅ Windows 触摸屏原生多点透传（可开关，不支持时回退鼠标） | ✅ 原生多点 | ⚠️ 支持“触摸屏原生透传”开关（当前屏原生多点，其余单指模拟） | ⚠️ 单指模拟 | ⚠️ 单屏未旋转时多点 |
| 移动端输入法文字输入 | — | ✅ | — | ✅ XTest | ⚠️ 虚拟键盘协议（GNOME 回退 XTest） |
| 快捷键与按键拦截 | ✅ 自定义/全局快捷键（含 `Ctrl+Alt+左/右` 切屏、`Ctrl+Alt+Shift+B` 切换无边框无 UI）、拦截本机快捷键 | — | ⚠️ 快捷键（含切屏、无边框无 UI）仅播放窗聚焦时生效；拦截需 Xorg 抓键盘或合成器协议 | — | — |
| 多屏与设备切换 | ✅ 切屏、标签拖出独立窗口、顶栏全屏按钮、播放中切设备 | ✅ 多屏采集 | ⚠️ 切屏、标签拖出独立窗口（仅硬解；Wayland 摆位由合成器定）、顶栏全屏按钮、播放中切设备（未实测） | ✅ | ✅ 门户需共享多屏 |
| 分辨率 / DPI / 1:1 像素 | ✅ 远端调整、本地拉伸、1:1 像素 | ✅ | ⚠️ 远端调整、本地拉伸；无 1:1 像素（置灰） | ⚠️ 仅 RandR 分辨率，无 DPI | ⚠️ 物理屏不可改，虚拟屏经 niri；无 DPI |
| 虚拟屏 / 超级屏 / 无屏兜底 | ✅ 操作远端 | ✅ 需显示驱动；企业版/专业工作站版支持原生显示器专用化接管物理屏 | ✅ 操作远端 | ❌ | ⚠️ 仅 niri（内核 ≥ 6.19 且启用 `openuuyc-vkms`） |
| 敏感窗口保护与防篡改 | ✅ 原生兼容（被控端生效） | ✅ 零注入 GPU 遮罩、输入/剪贴板拦截、悬停提示与自身窗口防远程操作（默认远程协助/遮罩期间生效，可选全连接） | ✅ 原生兼容（被控端生效） | ❌ 暂仅支持 Windows 被控 | ❌ 暂仅支持 Windows 被控 |
| 隐私屏保与关闭显示屏 | ✅ 顶栏切换模式及管理云端屏保 | ✅ 隐私屏保（需后台服务 `TokenUIAccess` 及 Win10 2004+）；关闭显示屏（需虚拟显示驱动，屏蔽本机物理键鼠并保留 `Ctrl+Alt+Shift+P` 紧急退出锁屏） | ✅ 同左（自定义屏保选图需 `zenity` / `kdialog`） | ⚠️ 纯黑防窥（RandR CRTC 全零伽马 + XInput2 屏蔽本机物理键鼠 + `Ctrl+Alt+Shift+P` 退出锁屏 + 崩溃恢复看门狗）；无屏保图与关闭物理屏 | ❌ 无捕获排除遮罩与物理屏隔离 |
| 远端静音与断连自动锁屏 | ✅ 顶栏隐私面板快捷开关 | ✅ WASAPI 会话静音恢复与断连自动锁屏 | ✅ 同左 | ⚠️ 静音需 `pactl` / `wpctl`；断连锁屏经 logind | ⚠️ 同左 |
| 桌面声音与仅音频连接 | ✅ 播放、调音质、仅音频模式 | ✅ | ✅ Pulse / PipeWire / ALSA | ✅ 录监听源 | ✅ 录监听源 |
| 麦克风 / 虚拟声卡 | ✅ 发送麦克风 | ⚠️ 选装测试签名驱动 | ✅ 发送麦克风 | ❌ 无虚拟声卡 | ❌ 无虚拟声卡 |
| 剪贴板 | ✅ 文字/富文本/图片/文件；标题栏开关 | ✅ 同左 | ⚠️ 无富文本，文件经 FUSE；标题栏开关 | ⚠️ 无富文本，文件经 FUSE | ⚠️ 同左，图片可能无法到 XWayland |
| 文件拖放与队列发文件 | ✅ 拖入/拖出/拖回 | ✅ 含队列浮窗发文件 | ⚠️ 拖入/拖出，无拖回 | ⚠️ 拖入/拖出，无拖回；含队列浮窗 | ⚠️ 仅拖出（需 layer-shell）；无队列浮窗 |
| 独立文件传输 | ✅ | ✅ 需已登录桌面 | ✅ | ✅ 根为 `\`（对外反斜杠） | ✅ 同左 |
| 远程终端 | ✅ 内置多标签页终端模拟器（512 KiB 回滚、多 Shell、鼠标透传、中西文基线对齐、终止二次确认、按需请求管理员会话） | ✅ 独立用户会话 ConPTY 守护进程（更新不断连、锁屏验证，可选管理员权限隔离守护进程且会话中开启需密码验证） | ✅ 内置多标签页终端模拟器（同左，连 Windows 被控可请求管理员会话） | ⚠️ 进程内 POSIX pty（多 Shell 自动发现与 512 KiB 回滚；不支持更新不断连、远程密码解锁与管理员提权，root 不可用） | ⚠️ 同左 |
| 端口转发 | ✅ TCP / UDP（UDP 需双端 OpenUUYC） | ✅ 需开许可 | ✅ TCP / UDP | ✅ 需开许可 | ✅ 需开许可 |
| 批注 / 白板 | ✅ 发送 | ✅ 接收 | ❌ | ❌ 拒绝请求 | ❌ 拒绝请求 |
| 远程电源与 WoL | ✅ 关机/重启/开机 | ✅ 含网卡 WoL 配置 | ✅ 同左 | ⚠️ 关机/重启经 logind（受 polkit 约束）；WoL 需手动 `ethtool` | ⚠️ 同左 |
| 息屏点亮与防休眠 | ✅ 观看时防休眠 | ✅ | ✅ 观看时防休眠 | ✅ DPMS 点亮 | ⚠️ 视桌面（Hyprland 等不支持点亮） |
| 开机自启与登录界面被控 | ✅ 登录后进托盘 | ✅ 装服务后开机及锁屏可接入 | ✅ 登录后进托盘 | ⚠️ 登录后被控；GDM X11 装后台服务后支持登录界面（仅画面与键鼠） | ⚠️ 仅登录后被控（登录界面须为 X11） |
| 原生 MCP 服务端与扩展 | ✅ stdio / 本地 HTTP、控制中心命名管道协同、GUI 监看与 Agent Skill | ✅ OUMCP01 扩展（截屏/UIA/OCR/剪贴板/命令/文件/临时虚拟屏与协助临时授权） | ⚠️ stdio（独立无头 / `--mode auto` 回退无头）与控制中心内置本地 HTTP；无命名管道协同 | ⚠️ 标准视频/键鼠/终端/文件通道可用；暂不支持 OUMCP01 扩展 | ⚠️ 同左 |
| 托盘、通知与观看辅助 | ✅ 托盘、性能监控、异常图标、全屏栏 | ✅ 浮窗/系统通知、红角标 | ✅ SNI 托盘（GNOME 需扩展）、监控与全屏栏 | ✅ 浮窗/桌面通知、红角标 | ✅ 同左（浮窗位置由合成器定） |
| 诊断包 / 插件 / 设备资料 | ✅ 脱敏诊断包（含解码检查）、[插件与节点图](plugins/README.md) | ✅ 远端诊断包、资料与壁纸 | ⚠️ 无解码检查页；可管理插件，无节点图 | ⚠️ 壁纸仅部分桌面；支持远端诊断包 | ⚠️ 同左 |
| 配置、凭据、安装与更新 | ✅ 统一本地配置（`settings.json` / `devices/*.json` / `host/*.json`）；原生凭据管理器；一键装服务/驱动/虚拟摄像头；Ed25519 签名零 UAC / 便携自更新（含构建号防降级） | ✅ 同左 | ⚠️ 统一本地配置（同左）；Secret Service（无明文回退）；deb / 压缩包 / AUR；含构建号，仅更新提醒 | ⚠️ 同左 | ⚠️ 同左 |

> 提示：向官方被控端拖入文件需同时开启键鼠控制、剪贴板同步和文件复制；远端获取脱敏诊断包需双方 beta.3+ 并开启被控端文件访问权限；AV1 与 SDR 自动 10 位需双端 OpenUUYC 支持。

## Windows 安装与服务

- **安装与常驻被控**：在主页点击“安装服务”会将程序安装到 `Program Files\OpenUUYC`，同时部署后台服务、输入与虚拟显示驱动并配置开机自启。安装服务并开启被控后，支持锁屏、PIN 界面及重启未登录 Windows 时接入。关闭主窗口默认隐藏到托盘，托盘右键“退出”结束程序。
- **开机自启与协议接管**：可在“连接设置”中独立控制登录后是否启动托盘图标（不影响常驻服务在线被控），以及是否接管本用户的 `uuremote://` 远程协助邀请链接（仅写 HKCU，不动官方 HKLM 登记，取消或卸载时自动恢复）。
- **驱动与组件选装及卸载**：虚拟声卡与虚拟摄像头可在「连接设置 → 服务管理」中按需安装与卸载；整套卸载时可选择保留虚拟显示驱动、虚拟声卡、虚拟摄像头或用户数据。
- **自动更新与命令行静默更新**：官方发布包内置 Ed25519 签名；已安装常驻服务支持零 UAC 无感升级并自动重开控制中心，便携版支持原子自替换；也可直接运行新版 EXE 点击“更新并打开”。无人值守场景支持命令行静默更新（会中断当前连接，不自动打开界面或重启）：
  - `OpenUUYC.exe update --silent`（非管理员运行时弹 UAC）
  - `OpenUUYC.exe update --silent --no-elevate`（在管理员终端执行，无权限返回 `740`）
  - 退出码：`0` 成功、`3010` 需重启、`170` 已有安装操作、`1605` 未安装、`2404` 驱动占用、`1` 其他失败。

### 虚拟音频驱动的使用条件

**虚拟音频驱动当前仅含测试签名，未获 Microsoft 正式签名。** 仅在使用虚拟扬声器或接收远程麦克风时需要开启测试环境（普通画面、键鼠和桌面声音无需此设置）：

- **临时测试**：Shift + 重启 → 疑难解答 → 高级选项 → 启动设置 → 重启 → 按 **7 / F7 禁用驱动程序强制签名**（仅本次有效，见[微软说明](https://support.microsoft.com/en-us/windows/experience/startup-boot/windows-startup-settings)）。
- **持续测试**：管理员执行 `bcdedit /set testsigning on` 后重启；关闭则执行 `bcdedit /set testsigning off` 并重启（受 Secure Boot / BitLocker / 组织策略限制，见[微软说明](https://learn.microsoft.com/en-us/windows-hardware/drivers/install/the-testsigning-boot-configuration-option)）。

测试模式会降低内核驱动校验保护，程序不会自动修改上述系统配置。

## 构建

### Windows

需要 Rust stable（MSVC）、Visual Studio C++ 构建工具、Windows SDK、CMake 和 NASM（均需在 PATH 中）。

```powershell
git clone https://github.com/djkcyl/farwing.git
cd farwing
cargo dist          # 产物在 target/dist/；仅编原生 EXE 可用 cargo dist --native
```

源码已包含签名驱动包与公钥证书，社区本地构建不需要发布签名私钥；驱动修改与验证见 [drivers/README.md](drivers/README.md)。

### Linux

需要 Rust stable（edition 2024）与 C/C++ 工具链。Linux 直接使用 `cargo build`（`cargo dist` 仅用于 Windows）。

#### Arch / EndeavourOS / Omarchy

- **本地 AUR 构建**（[`packaging/aur/`](packaging/aur/README.md)，含 `openuuyc-bin` 与跟踪 `linux-port` 的 `openuuyc-git`）：
  ```bash
  cd packaging/aur/openuuyc-bin && makepkg -si
  ```
- **Omarchy**：运行 `./install-omarchy.sh` 安装程序、桌面入口、uinput 规则及菜单项（`--uninstall` 卸载），或将 [`packaging/omarchy/omarchy-menu.jsonc`](packaging/omarchy/omarchy-menu.jsonc) 加入 `~/.config/omarchy/extensions/omarchy-menu.jsonc`。
- **源码编译**：
  ```bash
  sudo pacman -S --needed base-devel cmake clang nasm pkgconf rust \
      libva libx11 libxcb libxrandr libxi libxcursor libxfixes \
      libxkbcommon libxkbcommon-x11 wayland libglvnd vulkan-icd-loader \
      dbus alsa-lib openssl fuse3 noto-fonts-cjk
  cargo build --release --bin OpenUUYC
  ```

#### Debian / Ubuntu（22.04+）

```bash
sudo apt install build-essential cmake clang nasm pkg-config libva-dev \
    libasound2-dev libdbus-1-dev libxkbcommon-dev libxkbcommon-x11-dev \
    libwayland-dev libx11-dev libxcb1-dev libxrandr-dev libxi-dev libxcursor-dev \
    libgl1-mesa-dev libvulkan-dev libudev-dev libssl-dev fonts-noto-cjk fuse3
cargo build --release --bin OpenUUYC
./target/release/OpenUUYC gui
```

打包为 deb（GitHub Actions 亦会在 Ubuntu 22.04 上原生构建 amd64 与 arm64 deb，其中 arm64 仅通过编译与安装检查）：

```bash
cargo install cargo-deb
cargo deb --no-build
sudo apt install ./target/debian/openuuyc_*.deb
```

#### Wayland 权限与画面采集

- **输入权限（Wayland 必需）**：键鼠经 `/dev/uinput` 注入。安装包自带 [`60-openuuyc-uinput.rules`](packaging/linux/60-openuuyc-uinput.rules)（使用 `TAG+="uaccess"`，由 systemd-logind 自动授权当前会话，**无需加入 `input` 组或重新登录**；源码安装需手动复制到 `/etc/udev/rules.d/`）。启用方式：
  ```bash
  sudo udevadm control --reload-rules && sudo modprobe uinput
  echo uinput | sudo tee /etc/modules-load.d/uinput.conf
  ```
  无权限时会回退至 XTest（仅作用于 XWayland 窗口）。Xorg 会话无需此步骤。
- **画面采集**：Wayland 优先使用 wlroots screencopy（Sway、Hyprland、niri 等免弹窗）；GNOME / KDE 等不支持的合成器自动改走 XDG 屏幕共享门户，需安装对应的 `xdg-desktop-portal-{gnome,kde,hyprland,wlr}`，首次授权后令牌会持久化到 `~/.local/share/OpenUUYC/screencast-restore-token`。

#### 被控端虚拟显示器（可选）

支持主控添加虚拟屏以及无物理显示器时的自动兜底屏，由套接字激活的辅助程序 `openuuyc-vkms` 在按需时拉起。前提：**Linux ≥ 6.19**（含 `CONFIG_DRM_VKMS` configfs）、systemd，且当前合成器为 **niri**。

deb / AUR 包已附带该组件但默认不启用；启用方式：

```bash
sudo systemctl enable --now openuuyc-vkms.socket
```

源码手动安装：

```bash
(cd crates/vkms && CARGO_TARGET_DIR=../../target cargo build --release --locked)
sudo install -Dm755 target/release/openuuyc-vkms /usr/bin/openuuyc-vkms
sudo install -Dm644 packaging/linux/openuuyc-vkms.socket \
    packaging/linux/openuuyc-vkms.service /usr/lib/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now openuuyc-vkms.socket
```

#### 硬件解码 / 编码

- **解码**：H.264 走 VA-API（AMD 用 `mesa`，Intel 用 `intel-media-driver`，NVIDIA 用 `libva-nvidia-driver` / `nvidia-vaapi-driver` 并设 `NVD_BACKEND=direct`，无需手动设 `LIBVA_DRIVER_NAME`）。
- **编码（被控）**：优先 NVENC，其次 VA-API H.264（AMD `mesa`、Intel `intel-media-driver` / `libva-intel-driver`），均不可用时回退软件编码。
- **老 Intel GPU / 虚拟机**：默认放行未通过一致性认证的 Vulkan 驱动（设 `WGPU_ALLOW_UNDERLYING_NONCOMPLIANT_ADAPTER=0` 恢复默认隐藏）；无法向 Wayland surface 呈现时可装 `vulkan-swrast` 并用 `OPENUUYC_BACKEND=gl|vulkan` 切换后端。

#### 运行前提与开关

- **运行环境**：登录态存系统密钥环（Secret Service，无明文回退）；托盘使用 StatusNotifierItem（GNOME 需 AppIndicator 扩展，无托盘时关窗即退出）；粘贴远端文件需 `fuse3`，拖出预览图需 `gio` 与 `rsvg-convert`；Wayland 被控需 XWayland（缩放桌面需 XWayland ≥ 23.1 且具备 `WAYLAND_DISPLAY`）。
- **开机自启**：桌面接入 `graphical-session.target` 时使用 systemd 用户单元 `app-openuuyc.service`（日志见 `journalctl --user -u app-openuuyc`），否则写 `~/.config/autostart/openuuyc.desktop`；无管理的合成器请自行启动 `OpenUUYC gui --background`。
- **登录界面被控**：在「设置 → 启动」经 pkexec 安装后台服务 `openuuyc-host.service`（仅支持 deb / AUR 包与 GDM 的 X11 登录界面；若为 Wayland 需在 `/etc/gdm3/custom.conf` 或 `/etc/gdm/custom.conf` 的 `[daemon]` 设 `WaylandEnable=false` 并重启）。服务以非 root 的 `openuuyc` 用户运行，登录界面仅开放画面与键鼠（没有桌面声音），日志见 `journalctl -u openuuyc-host`。登录后连接要交给桌面里的控制中心，原连接会断开：被控端先发出「系统会话变化」通知，OpenUUYC 主控会等设备重新上线（约 10 秒）后自动重连，官方主控需手动重连。
- **远程终端（主控 / 被控）**：
  - 主控端使用与 Windows 相同的内置多标签页终端模拟器（`alacritty_terminal`），可从设备详情页直接打开，支持 512 KiB 历史回滚、多 Shell 自动发现与 SGR/X10 鼠标透传。
  - 被控端在桌面用户进程内经 POSIX pty 运行（默认开启、可在访问权限中关闭，root 与登录界面服务不可用），暂不支持 Windows 的独立守护进程（更新不断连）与锁屏密码远程解锁。
- **休眠、电源与隐私控制**：经 systemd-logind 监听休眠，恢复后自动作废跨休眠会话；界面跑在 NVIDIA 显卡上时，控制中心唤醒后自动重启一次（NVIDIA 驱动睡眠后会让原进程的绘制变得极慢，表现为只剩一两帧），原来开着的窗口会重新打开；远程关机/重启受 polkit 约束；WoL 需手动执行 `sudo ethtool -s <网卡> wol g`；被控端远端静音依赖 `pactl` 或 `wpctl`，断连自动锁屏经 `systemd-logind` 触发；Xorg 被控端「隐私屏保」通过 RandR CRTC 全零伽马实现纯黑防窥、经 XInput2 仅抓取物理键鼠（不影响 XTest 远控注入），并以独立看门狗进程 `OpenUUYC privacy-recovery` 保证崩溃后自动还原屏幕，按本机 `Ctrl+Alt+Shift+P` 可随时退出并锁屏；主控端隐私面板上传自定义屏保图片需系统安装 `zenity` 或 `kdialog`。
- **邀请链接与更新**：安装包通过 `openuuyc.desktop` 注册 `uuremote://`（可用 `xdg-mime default` 更改）；「关于」页检查本 fork Release，仅提醒并打开发布页，不自动安装。
- **Gamescope 与手柄**：SteamOS 游戏模式将原生程序添加为非 Steam 游戏即可，无需兼容层；Linux 主控通过系统 SDL2（`sdl2-compat` / `libsdl2-2.0-0`，≥ 2.0.6，震动 ≥ 2.0.9）转发标准手柄，焦点位于播放窗口并开启远控输入后生效。
- **环境变量与探测**：`OPENUUYC_CAPTURE` 指定采集顺序（如 `nvfbc`、`wlr`、`x11,portal`）；`OPENUUYC_BACKEND=gl|vulkan` 指定界面后端；`OPENUUYC_ZEROCOPY=1` 开启 VA-API dmabuf 零拷贝（仅 Intel 验证）；`OPENUUYC_CAPTURE_DMABUF=1` 与 `OPENUUYC_GPU_CONVERT=1` 为门户采集实验开关。零拷贝与 GPU 转换探测工具见 [`devtools/probes/`](devtools/probes/README.md)。

## 反馈与许可

问题与建议请提交至 [Issues](https://github.com/djkcyl/farwing/issues)，反馈故障时建议附上双方版本、复现步骤、发生时间及检查后的脱敏诊断包。

OpenUUYC 非网易官方项目。源码公开，但项目整体未采用开源许可证，使用与分发条件见 [LICENSE](LICENSE)；第三方及派生代码许可见 [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES)。

## 鸣谢

感谢以下团队、项目和贡献者提供的参考与支持：

- [网易 UU 远程](https://uuyc.163.com/)：协议兼容目标及交互参考。
- [SudoVDA](https://github.com/SudoMaker/SudoVDA) 与 [Microsoft Windows Driver Samples](https://github.com/microsoft/Windows-driver-samples)：虚拟显示与音频驱动参考。
- [FFmpeg](https://ffmpeg.org/)、[rav1d](https://github.com/memorysafety/rav1d) / dav1d、[Cisco OpenH264](licenses/openh264-algorithms.txt)：视频编解码核心与算法参考。
- [WebRTC](https://webrtc.googlesource.com/src/+/refs/branch-heads/5481/)、[WebRTC-rs](https://github.com/webrtc-rs/webrtc)、[goog_cc](https://github.com/kixelated/goog_cc)：实时传输与拥塞控制基础。
- Opus / [SpeexDSP](src/media/audio/COPYING.SpeexDSP)：音频编解码与重采样算法。
- egui / [egui-directx11](https://github.com/NekomaruQwQ/egui-directx11)：图形界面与渲染基础。
- [OpenAI](https://openai.com/)：Codex 为本项目的开发提供 AI 编程辅助。
- [sisi0318](https://github.com/sisi0318)：提供两个 Codex x20 账号，支持本项目开发。
- ~~[Tibo（Thibault Sottiaux）](https://x.com/thsottiaux)：感谢他与 Codex 团队提供的额外额度重置。~~

也感谢[项目贡献者](https://github.com/djkcyl/farwing/graphs/contributors)及提供测试反馈和改进建议的用户。完整的第三方来源与许可说明见 [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES)。
