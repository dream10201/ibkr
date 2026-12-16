#!/bin/bash
set -euo pipefail
umask 077

fail() {
    echo "$1" >&2
    exit 1
}

# IBC uses Java properties. Preserve backslashes and reject embedded lines.
read_setting() {
    local -a lines
    mapfile -t -n 2 lines < "$1"
    [[ ${#lines[@]} == 1 ]] || fail "配置必须为单行: $1"
    local value=${lines[0]%$'\r'}
    [[ $value =~ ^[[:graph:]]+$ ]] || fail "配置为空或包含空白字符: $1"
    printf '%s' "${value//\\/\\\\}"
}

secrets=/run/secrets
device=${IBKR_2FA_DEVICE:-}
[[ $device != *$'\n'* && $device != *$'\r'* && $device != *\\* ]] || fail "IBKR_2FA_DEVICE 无效"
mkdir -p "$HOME"
cd "$HOME"
runtime=$(mktemp -d /dev/shm/ibkr.XXXXXXXX)
trap 'rm -f "$runtime/login.ini"; rmdir "$runtime"' EXIT

username=
password=
if [[ -e $secrets/ibkr_username || -e $secrets/ibkr_password ]]; then
    username=$(read_setting "$secrets/ibkr_username")
    password=$(read_setting "$secrets/ibkr_password")
elif [[ ! -e $secrets/ibkr_vnc ]]; then
    fail "内置网关需要 ibkr_username 和 ibkr_password，或通过 ibkr_vnc 手动登录"
fi
cat > "$runtime/login.ini" <<EOF_CONFIG
IbLoginId=$username
IbPassword=$password
TradingMode=$1
ReadOnlyApi=$2
SecondFactorDevice=$device
ExistingSessionDetectedAction=manual
AutoRestartTime=11:45 PM
ColdRestartTime=11:00
CommandServerPort=0
EOF_CONFIG
unset username password

if [[ -e $secrets/ibkr_vnc ]]; then
    [[ $(read_setting "$secrets/ibkr_vnc") =~ ^[a-zA-Z0-9]{8}$ ]] || fail "ibkr_vnc 必须为 8 位英文字母或数字"
    x11vnc -localhost -listen 127.0.0.1 -no6 -rfbport 5900 -forever -noremote \
        -noclipboard -passwdfile "$secrets/ibkr_vnc" -quiet &
fi

export JDK_JAVA_OPTIONS="-Duser.home=$HOME"
bash /opt/ibc/scripts/ibcstart.sh standalone --gateway --tws-path=/opt/Jts \
    --tws-settings-path="$HOME" --ibc-path=/opt/ibc --ibc-ini="$runtime/login.ini" \
    --java-path=/opt/Jts/ibgateway/standalone/jre/bin > >(
    # Gateway diagnostics may contain account data.
    while IFS= read -r line; do
        case "$line" in
            "user.home = $HOME") echo "IB Gateway 用户目录 $HOME" ;;
            *'Login dialog WINDOW_OPENED'*) echo "IB Gateway 登录窗口已就绪 ($1)" ;;
            *'Click button: Paper Log In'*) echo 'IB Gateway 已触发模拟盘登录' ;;
            *'Second Factor Authentication'*) echo 'IB Gateway 等待二次验证' ;;
            *'Login failed'*|*'Login has failed'*) echo 'IB Gateway 登录失败，请检查登录窗口' ;;
            *'IBC will restart shortly'*) echo 'IB Gateway 正在重启' ;;
        esac
    done
) 2>&1 &
wait -n
