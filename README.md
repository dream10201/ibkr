# IBKR

用 Rust 编写的美股网格交易程序。行情可选长桥或 IBKR，合约、交易时段、账户、下单和成交由 IB Gateway 提供。用 SQLite 保存持仓阶梯、订单和成交记录。

[容器镜像](https://github.com/dream10201/ibkr/pkgs/container/ibkr) · [构建状态](https://github.com/dream10201/ibkr/actions/workflows/docker.yml) · [配置示例](config.toml)

> 默认使用 `dry_run`，只显示交易信号。策略没有止损，持续下跌时可能补仓至上限。请先在模拟账户验证策略、费用和断线恢复。

## 快速启动

镜像 `ghcr.io/dream10201/ibkr:latest` 支持 Linux AMD64 和 ARM64。下列命令使用宿主机网络。首次部署时准备配置和凭据目录。

```bash
git clone https://github.com/dream10201/ibkr.git
cd ibkr
umask 077
mkdir -p data secrets
test -e data/config.toml || cp config.toml data/config.toml
```

### 选择网关

**内置网关**包含官方 IB Gateway、[IBC](https://github.com/IbcAlpha/IBC) 和虚拟显示器。编辑 `data/config.toml` 的 `[broker]` 段，将示例账户替换为自己的模拟账户编号。保留其余配置段。

```toml
[broker]
embedded = true
address = "127.0.0.1:4002"
client_id = 17
account = "DU0000000"
mode = "dry_run"
quote_source = "longbridge"
```

手动登录时可留空 `secrets/` 目录。自动登录时在目录下创建以下文件，用户名和密码必须同时提供。每个文件只写一行，不能含空白字符。仅允许运行容器的用户读取这些文件。

| 文件 | 用途 |
| --- | --- |
| `ibkr_username` | IBKR 登录用户名，与账户编号分开填写 |
| `ibkr_password` | IBKR 登录密码 |
| `ibkr_totp_secret` | 可选，Mobile Authenticator 密钥，用于自动填写验证码 |

提供 `ibkr_totp_secret` 后，登录固定使用 Mobile Authenticator，由程序计算并填写验证码。密钥是在 Client Portal [启用验证器](https://www.ibkrguides.com/clientportal/sls/activate-mobile-authenticator-app.htm)时二维码下方的字符串。重新启用会使旧密钥失效，需同时更新手机验证器和此文件，然后重启容器。

宿主机需要开启时间同步。连续 3 次提交后仍未登录成功时暂停自动填写，避免账户被锁定。此时可在网关窗口手动输入验证码，或修正密钥后重启容器。

密钥和密码保存在同一台主机，主机被入侵时二次验证不再起保护作用。建议[添加单独的用户](https://www.ibkrguides.com/clientportal/uar/addingauser.htm)供程序登录，只授予所需权限。

未提供密钥时，在手机上确认 IB Key，或在网关窗口输入当次验证码。多种方式并存时，可以用环境变量 `IBKR_2FA_DEVICE` 指定登录窗口中显示的完整选项名称。

同一用户名在其他设备登录时，网关会让出会话，5 分钟后自动抢回，对方随即断开。需要长时间使用手机或 TWS 时，先停止容器或改用单独的用户。

内置网关按纽约时间每天 23:45 自动重启并沿用会话，周日 11:00 重新登录并再次进行二次验证，参见[网关认证说明](https://www.interactivebrokers.com/docs/third-party-integrations/tws-settings/daily-weekly-reauthentication)。

**外部网关**是配置文件的默认选项。保持 `embedded = false`，填入已登录的 IB Gateway 或 TWS 的 API 地址和账户编号，并启用 API 连接。无需向容器提供登录凭据。

### 选择行情源

示例配置使用长桥。升级旧配置时，在 `[broker]` 下添加 `quote_source = "longbridge"` 并重启。省略此项或设为 `"ibkr"` 时使用 IBKR 的 API 实时行情权限。

使用长桥时，在 `data/.env` 中填写[长桥 OpenAPI 的 API Key 凭据](https://open.longbridge.com/zh-CN/docs/getting-started)，文件权限设为 `0600`。标的仍填 IBKR 美股代码和合约编号，程序会将 `AAPL` 映射为 `AAPL.US`。

```dotenv
LONGBRIDGE_APP_KEY=your_app_key
LONGBRIDGE_APP_SECRET=your_app_secret
LONGBRIDGE_ACCESS_TOKEN=your_access_token
```

程序在 Token 到期前 48 小时自动续期，用新 Token 重新订阅行情并原子写回 `data/.env`。续期不依赖 IB Gateway 在线。请保留目录写权限，避免多个程序同时刷新同一 Token。面板显示到期时间和错误。已过期的 Token 需重新获取。

### 启动容器

使用 [Docker Compose](compose.yml) 时，可通过 `IBKR_IMAGE` 覆盖默认镜像。容器用户需要对 `data/` 有读写权限，对 `secrets/` 有读取权限。

```bash
export IBKR_UID="$(id -u)" IBKR_GID="$(id -g)"
docker compose pull
docker compose up -d --no-build
docker compose logs -f ibkr
```

使用无根 Podman 时可直接运行镜像。

```bash
podman run -d --name ibkr --restart unless-stopped \
  --userns=keep-id --network host --cap-drop=all \
  -v "$PWD/data:/data" -v "$PWD/secrets:/run/secrets:ro" \
  ghcr.io/dream10201/ibkr:latest
```

打开 [交易面板](http://127.0.0.1:20017)，确认连接状态、持仓、报价时间和当前决策。使用内置网关时，点击右上角的**网关窗口**即可手动登录和操作 IB Gateway。关闭窗口只会断开浏览器连接。

网关窗口沿用面板的访问权限，无需单独的 VNC 密码。容器内通过 Unix 套接字连接，不监听 5900 端口。使用 OAuth 反向代理时，需保护整个面板和 `/api/vnc` 的 WebSocket 握手，保留原始 `Host`，并限制直接访问面板端口。也可从本地电脑通过 SSH 转发面板端口。

```bash
ssh -N -L 20017:127.0.0.1:20017 user@nas
```

## 交易模式

| `broker.mode` | 行为 | 限制 |
| --- | --- | --- |
| `dry_run` | 计算信号，不提交或撤销订单 | 内置网关的 API 设为只读 |
| `paper` | 向模拟账户下单 | 账户编号须以 `DU` 开头 |
| `live` | 向实盘账户下单 | 账户编号不能以 `DU` 开头，且必须与环境变量 `IBKR_LIVE_ACCOUNT` 完全一致 |

内置网关按账户编号选择登录环境，`DU` 账户使用 `127.0.0.1:4002`，其他账户使用 `127.0.0.1:4001`。同一网关的各个 API 客户端应使用不同的 `client_id`。

修改 `[broker]` 后需要重启程序。更改容器环境变量后需要重新创建容器。每个账户和交易客户端使用独立的 `data/` 目录，升级时保留整个目录。首次记录订单后，数据库将绑定账户和 `client_id`。

## 策略与风控

每只股票对应一个 `[[stocks]]` 配置段。`symbol` 为美股代码，`con_id` 为对应的 IBKR 合约编号。价格和金额使用美元，百分数字段中的 `"2"` 表示 2%。

- **买入**　首次跌至 `initial_price` 后追踪最低价，反弹达到 `trail_percent` 时触发。持仓时参考最近一笔买入价，清仓后参考最近卖出价。
- **补仓**　持有 1、2、3、4 笔时，下一档跌幅分别为 `buy_percent` 的 1、1.5、2.5、4 倍。每次买入 `order_quantity` 股，最多持有 `max_lots` 笔。
- **卖出**　达到 `sell_percent` 且预估净利满足 `min_profit` 后追踪最高价，回撤时按最近一笔的实际股数卖出。净利门槛按股数折算。跳空越过保护范围时放弃本次追踪。
- **资金**　`max_exposure` 限制策略持仓成本与买单预留金额之和。`use_margin = false` 时同时检查美元现金和可用资金。`[fees]` 用于估算费用，实际成交费用取自券商回报。

| `[engine]` 参数 | 默认值 | 作用 |
| --- | --- | --- |
| `evaluation_secs` | 5 | 按最新实时行情计算策略的间隔 |
| `max_quote_age_secs` | 15 | 超过此秒数的报价不触发交易 |
| `order_timeout_secs` | 90 | 对已确认的超时挂单发起撤单 |
| `reconcile_secs` | 60 | 定期核对订单和成交的间隔 |
| `max_exposure` | 5000 | 全部标的共用的投入上限 |
| `outside_rth` | false | 允许在合约的扩展交易时段交易 |
| `include_early` | false | 允许 EARLY 路由，依赖 `outside_rth` 和网关协议支持 |

交易需要所选行情源提供有效的实时报价。行情中断时不切换来源。连接恢复后程序会重新核对账户、持仓和订单。遇到持仓差异、未接管的挂单或下单结果未知时，相关标的暂停下单。已有持仓不会自动转换为本地阶梯。

## 面板与配置

面板监听地址由 `IBKR_LISTEN` 指定。默认禁止通过面板修改策略配置，仍可操作内置网关。设置至少 16 个可见 ASCII 字符的 `IBKR_ADMIN_SECRET` 后，面板要求登录并允许编辑配置，API 使用 `X-Admin-Secret` 请求头。不要将面板直接暴露到公网。

| 接口 | 用途 |
| --- | --- |
| `GET /healthz` | 检查 HTTP 服务 |
| `GET /readyz` | 引擎同步完成后返回 200，尚未就绪时返回 503 |
| `GET /api/status` | 查看行情、策略、资金、挂单和最近成交 |
| `GET /api/config` | 读取当前生效的 TOML 配置，需要管理密钥 |
| `PUT /api/config` | 提交包含原配置 `previous` 和新配置 `raw` 的 JSON 对象，需要管理密钥 |

策略、费用和引擎参数支持热加载。配置校验失败时继续使用上一份有效配置。修改策略参数会重置相应追踪状态，并在交易模式下请求撤销相关旧挂单。有持仓或待确认订单的标的不能停用或移除。

## 构建与更新

[GitHub Actions](.github/workflows/docker.yml) 在构建时获取 [IB Gateway Latest](https://www.interactivebrokers.com/en/trading/ibgateway-latest.php) 和 IBC 最新正式版。两个架构通过容器启动和离线登录窗口检查后发布多架构镜像。可在 Actions 中手动触发构建。运行中的容器不会自行更新。使用 Compose 更新时，保留 `data/` 和 `secrets/`，重新执行 `docker compose pull` 和 `docker compose up -d --no-build`。

```bash
cargo test --locked
docker build --pull -t ibkr:local .
```
