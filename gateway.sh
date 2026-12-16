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
trap 'rm -rf "$runtime"' EXIT

username=
password=
if [[ -e $secrets/ibkr_username || -e $secrets/ibkr_password ]]; then
    username=$(read_setting "$secrets/ibkr_username")
    password=$(read_setting "$secrets/ibkr_password")
fi

if [[ -e $secrets/ibkr_totp_secret ]]; then
    totp=$(read_setting "$secrets/ibkr_totp_secret")
    totp=${totp^^}
    [[ $totp =~ ^[A-Z2-7]{16,}=*$ ]] || fail "ibkr_totp_secret 不是有效的 Base32 密钥"
    printf '%s' "${totp%%=*}" > "$runtime/totp"
    unset totp
    if [[ -n $username ]]; then
        # Choosing a method from the device list can make the server drop the
        # session. Preset Mobile Authenticator (4) as the last used method.
        user=$(printf '%s' "${username,,}" | sha1sum | cut -c 1-40 | tr 0-9a-f a-p)
        grep -qs '^\[Communication\]' jts.ini || printf '\n[Communication]\n' >> jts.ini
        sed -i -e '/^2ndFactor=/d' -e "/^\[Communication\]/a 2ndFactor=$user,4;" jts.ini
    fi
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

x11vnc -unixsock /dev/shm/ibkr-vnc.sock -rfbport 0 -no6 -nopw \
    -forever -noremote -noclipboard -quiet &

export JDK_JAVA_OPTIONS="-Duser.home=$HOME -javaagent:/opt/agent.jar=$runtime"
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
            *'TOTP submitted'*) echo 'IB Gateway 已自动提交验证码' ;;
            *'TOTP suspended'*) echo 'IB Gateway 连续 3 次自动验证未成功，已暂停提交，请检查密钥和系统时间' ;;
            *'Session conflict'*) echo 'IB Gateway 会话被其他登录占用，5 分钟后抢回' ;;
            *'Session reclaim'*) echo 'IB Gateway 正在抢回会话' ;;
            *'Agent failed'*) echo 'IB Gateway 自动处理登录窗口出错' ;;
            *'Login failed'*|*'Login has failed'*) echo 'IB Gateway 登录失败，请检查登录窗口' ;;
            *'IBC will restart shortly'*) echo 'IB Gateway 正在重启' ;;
        esac
    done
) 2>&1 &
wait -n
