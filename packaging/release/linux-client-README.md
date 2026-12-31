# Farwing {version} Linux 主控预览

此包来自提交 `{commit}`，面向 x86_64 桌面 Linux，在 Ubuntu 24.04 构建。解压后在当前目录执行以下命令。

```sh
sha256sum -c SHA256SUMS.txt
./Farwing --version
./Farwing
```

聊天文件选择使用 XDG Desktop Portal，门户不可用时尝试 Zenity。附件优先保存到系统配置的下载目录。

图形界面需要 X11 或 Wayland 和 OpenGL。声音使用 ALSA，凭据存储使用 Secret Service。中文显示需要 CJK 字体。剪贴板接收文件需要 FUSE，H.264 硬件解码需要相应的 VA-API 驱动和可访问的 DRM 渲染节点。

首次启动可配置 Farwing 服务端或选择局域网直连。后台消息提醒使用 freedesktop 桌面通知服务。`./Farwing --help` 列出命令行选项。本预览版提供主控功能，暂不支持 Linux 被控。

聊天记录与缩略图缓存使用 Secret Service 保管的独立密钥。退出登录时清除本地聊天缓存。
