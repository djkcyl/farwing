#!/bin/sh
set -eu

case ${HOME-} in
    /*) ;;
    *) echo 'HOME 必须是绝对路径 / HOME must be an absolute path' >&2; exit 1 ;;
esac
case ${XDG_DATA_HOME-} in
    /*) data=$XDG_DATA_HOME ;;
    *) data=$HOME/.local/share ;;
esac

bin=$HOME/.local/bin/Farwing
icon=$data/icons/hicolor/256x256/apps/farwing.png
desktop=$data/applications/farwing.desktop

if [ "$#" -eq 1 ] && [ "$1" = --uninstall ]; then
    rm -f -- "$desktop" "$icon" "$bin"
    echo '已卸载，保留用户数据 / Uninstalled, user data retained'
    exit 0
fi
if [ "$#" -ne 0 ]; then
    echo '用法 / Usage: ./install.sh [--uninstall]' >&2
    exit 2
fi

cd -- "$(dirname -- "$0")"
sha256sum -c SHA256SUMS.txt
mkdir -p "${bin%/*}"
# Stage beside the executable so a failed copy cannot truncate the installed version.
tmp=$(mktemp "$bin.XXXXXX")
trap 'rm -f -- "$tmp"' EXIT
install -m755 Farwing "$tmp"
install -Dm644 farwing.png "$icon"

# Exec quoting is parsed after desktop entry string escapes; %% is a literal %.
exe=$(printf '%s' "$bin" | sed 's/[\\"$`]/\\&/g; s/\\/\\\\/g; s/%/%%/g')
install -Dm644 /dev/stdin "$desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Farwing
Comment=Remote desktop client
Comment[zh_CN]=远程桌面主控端
Exec=env "$exe"
Icon=farwing
Terminal=false
Categories=Network;RemoteAccess;
EOF
mv -fT -- "$tmp" "$bin"
echo '已安装，可从应用菜单启动 Farwing / Installed Farwing in the applications menu'
