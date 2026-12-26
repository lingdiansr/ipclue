# ipclue

`ipclue` 是一个用 Rust 编写的 **GeoClue2 兼容的 IP 定位服务**。它占用标准系统总线名称 `org.freedesktop.GeoClue2`，但只实现 IP 定位源，并通过配置化 HTTP provider + 外部 `jq` 表达式（要求 `jq ≥ 1.8.2`）接入任意返回位置信息的 JSON API。

## 状态

当前为 **v0.3.1（已实现）**：`ichnaea` / `gmaps` / 外部 `jq` 解析、任意 JSON API 配置、内置 provider 预设（ipinfo/beacondb/positon/reallyfreegeoip/gmaps/ip-api-com，随包分发）、IP 选择（egress/connection，默认 egress 且本机公网地址优先）、拆分后的 `egress_ip_family`（获取出口 IP 地址）与 `geolocation_family`（获取 IP 地理位置）、HTTP provider 回退与缓存、GeoClue2 `Manager` / `Client` / `Location` D-Bus 服务、`GetClient` 按 peer 复用与 `CreateClient`/`DeleteClient`、peer 断连回收、`AddAgent` 与 `AuthorizeApp`/`MaxAccuracyLevel` 授权、`xdg-desktop-portal` 兼容（Flatpak 应用经 portal 使用位置，直连系统总线时按 cgroup 解析应用 ID）、systemd 与 D-Bus 配置示例。

行为契约以本文和 [设计文档](docs/design.md) 为准。

## 项目目标

- 对普通 GeoClue2 客户端（DMS、xdg-desktop-portal、桌面天气/夜间模式等）提供可用的 IP 定位服务。
- 只做 IP 定位，能力边界明确。
- 支持任意 HTTP API：
  - 可配置方法、URL 模板、请求头、请求体和超时；
  - 支持显式 IP，也支持由 API 根据连接源地址自行识别；
  - Rust 原生支持 Ichnaea URL（GeoClue2 的 `[ip] url` 响应格式）和 Google gmaps 响应格式，无需再写 jq；
  - 其他任意 JSON API 通过 `parser = "jq"` 表达式解析（使用外部 `jq ≥ 1.8.2`）；不维护额外的 JSON/正则解析器；
  - 支持 provider 优先级回退、缓存和负缓存。
- 明确区分两个协议族：**获取出口 IP 地址**（`egress_ip_family`，解析 `{ip}` / egress 探测）与 **获取 IP 地理位置**（`geolocation_family`，访问定位 API 的 HTTP/DNS 连接）；两者可独立配置。
- 安全默认：配置由 root 管理；`jq` 表达式不作为可信代码在核心服务进程中运行；所有响应都做长度、时长和数值校验。
- 不依赖 GeoClue 内部改动，不修改 GeoClue 源码。

## 非目标

- 不在 ipclue 内实现 `org.freedesktop.portal.Location` 接口或 portal 权限存储；portal/Flatpak 兼容通过 GeoClue2 层提供（`xdg-desktop-portal` 作为受信任客户端调用 ipclue，应用授权与 Flatpak 权限由 portal 处理）。
- 不内置脚本语言解释器；复杂逻辑使用 `jq`，filter 由 root 管理。

## 设计概要

```text
org.freedesktop.GeoClue2 D-Bus 服务（Rust + zbus）
├── Manager / Client / Location 对象与生命周期
├── 客户端开始/停止、阈值与 LocationUpdated 推送
├── IP 选择层
│   ├── connection：使用请求连接源地址，支持强制 ipv4/ipv6
│   └── egress（默认）：优先用本机公网接口地址，否则探测本机公网 IPv4/IPv6 出口
├── Provider 流水线
│   ├── HTTP 请求（reqwest + rustls）
│   ├── 解析器：ichnaea / gmaps / jq（外部 jq）
│   ├── 缓存、退避、provider 回退链
│   └── 坐标/精度/时间戳校验
└── 配置 /etc/ipclue/config.toml + 安全的 jq 进程边界
```

### D-Bus 契约

服务名：`org.freedesktop.GeoClue2`（系统总线）。

对象：

- `/org/freedesktop/GeoClue2/Manager` — `org.freedesktop.GeoClue2.Manager`
  - `GetClient() -> o`（对同一 D-Bus peer 返回已有 Client，首次创建）
  - `CreateClient() -> o`（每次创建新 Client）
  - `AddAgent(s) -> ()`（按 `[agent].allowed_ids` 白名单注册该 UID 的 Agent）
  - `DeleteClient(o) -> ()`（受 `allowed_uids` 与 Client owner 双重校验）
  - 属性：`InUse`、`AvailableAccuracyLevel`
- `/org/freedesktop/GeoClue2/Client/N` — `org.freedesktop.GeoClue2.Client`
  - 属性：`DesktopId`、`RequestedAccuracyLevel`、`TimeThreshold`、`DistanceThreshold`、`Active`、`Location`
  - 方法：`Start()`、`Stop()`（受 `allowed_uids` 与 Client owner 校验；`Start` 触发 Agent 授权）
  - 信号：`LocationUpdated(old, new)`
- 用户 Agent 对象 `/org/freedesktop/GeoClue2/Agent` — `org.freedesktop.GeoClue2.Agent`
  - `AuthorizeApp(desktop_id, requested_accuracy_level) -> (authorized, allowed_accuracy_level)`
  - 属性：`MaxAccuracyLevel`（ipclue 在 `AddAgent` 校验和每次 `Start` 时读取）
- `/org/freedesktop/GeoClue2/Client/N/Location/M` — `org.freedesktop.GeoClue2.Location`
  - 属性：`Latitude`、`Longitude`、`Accuracy`、`Timestamp`、`Description`，其余标准属性可靠地返回空值/零值

首版以 DMS 与 `xdg-desktop-portal` 实际使用路径为验收对象，同时尽量补齐可安全返回的标准属性与只读语义。

## 快速开始

```text
cargo build --release
./target/release/ipclue --config etc/ipclue/config.toml --validate-only
./target/release/ipclue --config etc/ipclue/config.toml --bus session
cargo test
```

`--bus system`（默认）使用系统总线并占用 `org.freedesktop.GeoClue2`，需先停用原 `geoclue.service`；`--bus session` 用于隔离测试。安装文件位于 `etc/systemd/ipclue.service`、`dbus/org.freedesktop.GeoClue2.conf`、`dbus/org.freedesktop.GeoClue2.service`。

## 配置示例

```toml
# /etc/ipclue/config.toml
[service]
refetch_interval_secs = 600
allowed_desktop_ids = ["dms", "xdg-desktop-portal"]  # 受信任客户端；其他 DesktopId 走 Agent 授权
allowed_uids = []           # 非空时仅允许这些 UID 调用 Start/Stop/DeleteClient/AddAgent；空 = 不限制

[agent]
allowed_ids = ["geoclue-demo-agent"]  # 允许通过 AddAgent 注册的 agent id；空 = 禁止注册 agent
authorize_timeout_secs = 60

[ip]
source = "egress"           # egress（获取出口 IP 地址，默认）| connection
egress_ip_family = "ipv6"   # 获取出口 IP 地址协议族：auto | ipv4 | ipv6
geolocation_family = "ipv4" # 获取 IP 地理位置协议族（HTTP/DNS）：auto | ipv4 | ipv6
allow_private = false

[[providers]]
name = "ipinfo"
url = "https://ipinfo.io/{ip}/json"
method = "GET"
egress_ip_family = "ipv6"
geolocation_family = "ipv4"
timeout_ms = 5000
cache_ttl = 600
parser = "jq"
filter = '''
  .loc | split(",") | {
    lat: .[0] | tonumber,
    lng: .[1] | tonumber,
    accuracy: 5000
  }
'''

[[providers]]
name = "ipinfo-connection"
url = "https://ipinfo.io/json"
method = "GET"
source = "connection"
geolocation_family = "ipv4"
timeout_ms = 5000
cache_ttl = 600
parser = "jq"
filter = '''
  .loc | split(",") | {
    lat: .[0] | tonumber,
    lng: .[1] | tonumber,
    accuracy: 5000
  }
'''

[[providers]]
name = "beacondb"
profile = "ichnaea"          # Rust 原生 POST {"considerIp":true} + parser=ichnaea
url = "https://api.beacondb.net/v1/geolocate"
timeout_ms = 5000
cache_ttl = 600

[[providers]]
name = "gmaps"
profile = "gmaps"            # Rust 原生 POST {"considerIp":true} + parser=gmaps
url = "https://www.googleapis.com/geolocation/v1/geolocate?key={gmaps}"
timeout_ms = 5000
cache_ttl = 600
```

```toml
[secrets]
gmaps = "…"
```

### 预设 provider 配置（随包分发）

发布包在 `etc/ipclue/presets/` 随附以下内置预设，可在 `[[providers]]` 中用 `preset = "<name>"` 直接引用；显式写出的字段优先于预设值，`preset` 在解析时展开成完整 provider：

```toml
[[providers]]
preset = "ipinfo"
priority = 0

[[providers]]
preset = "beacondb"
priority = 1
```

| preset | API | 说明 / test-host 实测 |
|---|---|---|
| `ipinfo` | `https://ipinfo.io/{ip}/json` | 默认 `egress_ip_family="ipv6"` + `geolocation_family="ipv4"`，返回 `23.4567,89.0123`（示例城市，正确） |
| `beacondb` | `https://api.beacondb.net/v1/geolocate` | `ichnaea`，固定 IPv4；IPv4 返回 `12.3456,78.9012` 正确，IPv6 会误判示例城市 |
| `positon` | `https://api.positon.xyz/v1/geolocate?key=…` | `ichnaea`，使用发行版公开 key；test-host 上 IPv4/IPv6 均误判示例城市 |
| `reallyfreegeoip` | `https://reallyfreegeoip.org/json/` | jq 解析 `.latitude/.longitude/.city`；test-host 上连接超时 |
| `gmaps` | `https://www.googleapis.com/geolocation/v1/geolocate?key={gmaps}` | `gmaps` profile；必须先在 `[secrets]` 配置有效 `gmaps` key |
| `ip-api-com` | `http://ip-api.com/json/` | DMS IpClient 使用的 API；IPv4 connection 正确，显式 IPv6 会误判示例城市 |

预设文件直接包含在二进制中（`include_str!` 编译），不依赖运行时文件路径；发布 tarball 同时复制到 `/etc/ipclue/presets/` 供查看和复制/覆盖。未知 preset 会使配置校验返回 `CONFIG_INVALID`。

说明：

- `{ip}` 只能由 IP 选择层解析后填入，不把任意未经校验的内容拼进 URL。
- **egress 探测策略**：默认端点 `https://api.ipify.org`（v4）/ `https://api6.ipify.org`（v6），单 endpoint 超时 5000ms，成功结果按协议族缓存 3600s（失败不缓存、按 provider 刷新重试，并发 single-flight）。仅当 provider 使用 `{ip}`、`source = "egress"` 且本机没有可用公网地址时才访问 endpoint；本机公网地址可用时直接使用、不产生外部探测。默认端点会看到本机公网 IP 与探测时间；可用 `source = "connection"`、把 endpoint 换成自建回显服务，或设置空 endpoint 列表来完全避免第三方探测。
- `profile = "ichnaea"` / `parser = "ichnaea"`：Rust 原生处理 Ichnaea geolocate 响应 `{"location":{"lat","lng"},"accuracy"}`；`profile` 同时预填 `POST`、`{"considerIp":true}` 和 `Content-Type: application/json`。
- `profile = "gmaps"` / `parser = "gmaps"`：Rust 原生处理 Google Geolocation 响应 `{"location":{"lat","lng"},"accuracy"}` 及 `{"error":{...}}` 错误对象；`profile` 同样预填 POST JSON 请求。
- 其他任意 JSON API 必须使用 `parser = "jq"`；使用外部 `jq`（要求 ≥ 1.8.2）。过滤器读取响应 JSON，输出统一为 `{lat, lng, accuracy?, timestamp?, description?}`。非 JSON 响应 API 不在支持范围。
- provider 按顺序尝试；失败、超时、非法坐标或空响应会回退到下一个 provider。
- API key 等 secrets 由服务在 URL/body/header 模板中替换，不进入 `jq` 子进程环境；URL 插值做百分号编码，JSON body 插值做 JSON 字符串转义；secret 不能为空且不得包含 CR/LF/NUL 控制字符。

## 安全边界

`jq` 过滤器本身没有 shell 执行或文件写入能力，但仍可能造成资源耗尽或读取环境/模块路径中的信息。实现必须遵守：

- 配置文件和 jq filter 文件由 root 持有；服务使用静态低权限账户 `ipclue`（systemd `User=ipclue`/`Group=ipclue`）运行。`filter_file` 必须是绝对路径、root 所有、不可被 group/other 写且 world-readable（0644 风格）。
- 外部 `jq` 必须为 ≥ 1.8.2（启动时检查版本，包含 1.8.2 的安全修复）；以参数数组直接启动，不经过 shell；响应 JSON 先按单个 JSON 文档校验（限制深度，拒绝尾部拼接 JSON）再通过 stdin 传入；`env_clear()`，用每次调用新建的私有空临时目录（`mkdtemp`，0500 权限）作为 `-L` 模块路径，替代默认模块搜索路径。
- 输入响应体、输出体、CPU/内存和执行时间均有上限；超时后杀掉整个子进程组。
- filter 只从 stdin 读取经过预校验的单个 JSON 文档；禁止将 API 响应、URL、IP 或 secret 拼入 filter 源码，filter 内不注入额外输入。模板变量仅用于 HTTP URL/body/headers，并在发送前替换。
- 输出坐标必须通过有限数值与范围校验：lat ∈ [-90, 90]，lng ∈ [-180, 180]，accuracy 非负；过滤器必须恰好输出一个对象。

## 部署与共存

- 安装 systemd 服务 `ipclue.service`，以及 `/usr/share/dbus-1/system.d/org.freedesktop.GeoClue2.conf` 和 D-Bus activation 文件；部署前创建静态系统用户/组 `ipclue`（例如 `useradd --system --no-create-home --shell /usr/sbin/nologin ipclue`）。
- `[service].allowed_uids` 为空时不再限制调用者 UID；建议填入允许调用 `Start`/`Stop`/`DeleteClient`/`AddAgent` 的桌面用户 UID。`Start`/`Stop`/`DeleteClient` 还要求调用者就是创建该 Client 的同一 D-Bus peer。
- 受信任客户端（`allowed_desktop_ids` 或 `allow_all_desktop_ids = true`）跳过 `AuthorizeApp`，但仍受该 UID 已注册 Agent 的 `MaxAccuracyLevel` 约束；非受信任客户端需要同 UID 已注册且被 `[agent].allowed_ids` 允许的 Agent 同意，`AuthorizeApp` 受 `[agent].authorize_timeout_secs` 限制。Agent 的 `MaxAccuracyLevel` 在 `AddAgent` 与每次 `Start` 采样，运行中变更不影响已 active 客户端。
- Flatpak 应用通过 `xdg-desktop-portal` 使用位置（portal 负责应用权限与提示）；Flatpak 应用直连系统总线时，从 `/proc/<pid>/cgroup` 解析应用 ID，优先于客户端设置的 `DesktopId`。
- 安装的 `dbus/org.freedesktop.GeoClue2.conf` 已包含 ipclue 向 `/org/freedesktop/GeoClue2/Agent` 发送 `AuthorizeApp`/`Properties` 调用的权限。
- 替换系统 `geoclue.service` 时二者不能同时占用 `org.freedesktop.GeoClue2`，必须明确只启用其中一个。
- 本服务只处理 IP 定位，因此高精度定位请求会退化到城市级；`AvailableAccuracyLevel` 按 IP 能力报告。
- 若需要完整 GeoClue 行为，更推荐先用 GeoClue + 本地 Ichnaea 适配层；`ipclue` 面向希望完全控制 IP 定位链路、且接受该能力边界的场景。

## 目录规划

```text
ipclue/
├── Cargo.toml / Cargo.lock
├── src/
│   ├── main.rs            # CLI 入口、validate-only、systemd 信号
│   ├── lib.rs
│   ├── config.rs          # TOML 配置、profile、模板校验、订阅优先级
│   ├── template.rs        # {ip}/{egress_ip_family}/{geolocation_family}/secrets 模板
│   ├── ip_source.rs       # egress 本机公网地址选择与接口过滤
│   ├── net.rs             # 强制协议族的 HTTP client/DNS resolver
│   ├── types.rs / error.rs
│   ├── dbus/mod.rs        # Manager/Client/Location 对象与生命周期、Agent 授权
│   ├── dbus/agent.rs      # Agent D-Bus 调用（AuthorizeApp/MaxAccuracyLevel）
│   ├── dbus/identity.rs   # Flatpak cgroup 应用 ID 解析
│   ├── provider/mod.rs    # HTTP、缓存、负缓存、回退链、single-flight
│   └── parser/
│       ├── mod.rs         # 响应分发、运行时校验
│       ├── ichnaea.rs     # Ichnaea 原生解析
│       ├── gmaps.rs       # Google gmaps 原生解析
│       └── jq.rs          # 外部 jq 子进程、版本/超时/资源约束
├── tests/
│   ├── provider.rs        # mock HTTP：回退、缓存、jq、超时、响应上限
│   └── dbus.rs            # dbus-run-session 隔离的 D-Bus 集成测试
├── docs/
│   └── design.md          # 接口、配置、安全与验收细则
├── etc/
│   ├── ipclue/config.toml
│   ├── ipclue/presets/    # 随包分发的 provider 预设（ipinfo/beacondb/…）
│   └── systemd/ipclue.service
└── dbus/
    ├── org.freedesktop.GeoClue2.conf
    └── org.freedesktop.GeoClue2.service
```

## 路线图

1. **MVP**：最小 GeoClue2 对象、DMS 客户端可用、单 HTTP provider、原生 `ichnaea`/`gmaps` 解析、`jq` 解析（`jq` 引擎）、缓存与超时。
2. **可用性**：多 provider 回退、IPv4/IPv6 选择、配置校验、systemd 打包、D-Bus 集成测试。
3. **兼容性**：`AvailableAccuracyLevel`/`InUse`/完整属性、客户端生命周期、阈值语义。
4. **完整接入（已实现）**：`CreateClient`/按 peer Client 生命周期、Agent 授权、`xdg-desktop-portal`/Flatpak 兼容。

详见 [设计文档](docs/design.md)。

## 许可证

GPL-3.0-or-later，见 [LICENSE](LICENSE)。
