# Farwing {version} Linux 主控预览

此包来自提交 `{commit}`，面向 x86_64 桌面 Linux。项目的发布工作流使用 Ubuntu 24.04 构建。解压后在当前目录执行以下命令。

```sh
sha256sum -c SHA256SUMS.txt
./Farwing --version
./Farwing
```

也可以只为当前用户安装，无需 sudo。安装后可从应用菜单启动，解压目录可以删除。升级时退出 Farwing，在新版解压目录重新安装。

```sh
./install.sh              # 安装或升级 / Install or upgrade
./install.sh --uninstall  # 卸载，保留用户数据 / Uninstall, keeping user data
```

程序安装在 `~/.local/bin/Farwing`，菜单项和图标放在 `$XDG_DATA_HOME`（默认 `~/.local/share`）下。卸载时从任一带安装脚本的客户端解压目录运行上述卸载命令。

聊天文件选择使用 XDG Desktop Portal，门户不可用时尝试 Zenity。附件优先保存到系统配置的下载目录。

图形界面需要 X11 或 Wayland 和 OpenGL。声音使用 ALSA，凭据存储使用 Secret Service。中文显示需要 CJK 字体。剪贴板接收文件需要 FUSE。

H.264、H.265 Main 和 AV1 Profile 0 的 8-bit 4:2:0 硬解需要相应的 VA-API 驱动和可访问的 DRM 渲染节点。H.264 和 AV1 也支持软件解码。

首次启动可配置 Farwing 服务端或选择局域网直连。后台消息提醒使用 freedesktop 桌面通知服务。`./Farwing --help` 列出命令行选项。本预览版提供主控功能，暂不支持 Linux 被控。

聊天记录与缩略图缓存使用 Secret Service 保管的独立密钥。退出登录时清除本地聊天缓存。
