# ipclue 设计文档

本文定义 `ipclue` 当前实现的契约。README 给出概览；这里记录接口、配置、算法、错误处理和验收标准，避免实现阶段临时决定行为。

## 1. 范围与兼容性定义

`ipclue` 在系统总线上占用 `org.freedesktop.GeoClue2`，向客户端提供 GeoClue2 兼容的 `Manager`、`Client`、`Location` 对象。定位数据仅来自 IP。

兼容性分两级：

- **DMS 兼容（v0.1 验收目标）**：DMS 的 GeoClue2 客户端可以创建客户端、启动定位、接收 `LocationUpdated`，读取经纬度与精度。
- **GeoClue2 客户端生命周期/Agent/portal 兼容（已实现）**：`CreateClient`、按 peer 复用的 `GetClient`、peer 断连回收、`org.freedesktop.GeoClue2.Agent` 授权、Flatpak cgroup 应用 ID，以及 `xdg-desktop-portal` 的 Location 后端兼容。ipclue 仍是 IP-only 服务，不实现 portal 的 D-Bus 接口或权限存储；`DeleteClient` 与基于 `allowed_uids` 的调用者 UID 校验已在 v0.1 实现。

## 2. D-Bus 对象模型

服务名：`org.freedesktop.GeoClue2`（系统总线）。对象路径和成员签名必须与 GeoClue2 规范一致。

### 2.1 Manager

对象路径：`/org/freedesktop/GeoClue2/Manager`  
接口：`org.freedesktop.GeoClue2.Manager`

| 成员 | 类型 | 行为 |
|---|---|---|
| `GetClient` | method `() -> o` | 对同一 D-Bus peer 返回已有 Client；该 peer 尚无 Client 时创建新对象并记录 owner |
| `CreateClient` | method `() -> o` | 每次调用都创建新的 Client 对象并记录 owner |
| `AddAgent` | method `(s) -> ()` | 注册 `id` 对应用户会话的 Agent；`id` 必须在 `[agent].allowed_ids` 中，Flatpak 应用不能注册 |
| `DeleteClient` | method `(o)` | 停止并销毁客户端；校验 `allowed_uids`、Client owner；从注册表移除对象 |
| `AvailableAccuracyLevel` | property `u`（只读） | IP 定位报告城市级，值 `2` |
| `InUse` | property `b`（只读） | 存在至少一个活动客户端时 `true` |

所有 Client 绑定创建它的 D-Bus peer unique name；peer 断开时由 `NameOwnerChanged` 监听回收其全部 Client 与 Location 对象。非 flatpak 客户端也按 peer 清理。`GetClient`/`CreateClient` 本身不等待 Agent；授权在 `Start()` 执行。

### 2.2 Client

对象路径：`/org/freedesktop/GeoClue2/Client/N`  
接口：`org.freedesktop.GeoClue2.Client`

| 成员 | 类型 | 行为 |
|---|---|---|
| `DesktopId` | property `s`（读写） | 客户端标识，用于 `allowed_desktop_ids` 检查 |
| `RequestedAccuracyLevel` | property `u`（读写） | 接受但 IP 源最高只满足城市级；不因请求 exact 报错 |
| `TimeThreshold` | property `u`（读写） | 刷新最小间隔秒数；刷新周期同时受 `refetch_interval_secs` 与 provider `cache_ttl_secs` 下限约束 |
| `DistanceThreshold` | property `u`（读写） | 非零时，新位置与旧位置距离小于阈值则抑制 `LocationUpdated` |
| `Active` | property `b`（只读） | `Start()` 后为 `true`，`Stop()` 后为 `false` |
| `Location` | property `o`（只读） | 最近一次 Location 对象路径；尚无结果时为空对象路径 `/` |
| `Start` | method `() -> ()` | 校验 UID/owner/被信任状态后按 Agent 规则授权并启动定位循环；已 active 时为幂等成功 |
| `Stop` | method `() -> ()` | 校验 UID/owner 后停止定位循环并取消等待中的刷新/授权 |
| `LocationUpdated` | signal `(o, o)` | `oldLocationPath, newLocationPath`；首次定位的 old 为空对象路径 `/` |

`Start()` 的授权规则：

- 若 `[service].allowed_uids` 非空，调用者 UID 必须位于列表中；`Start`/`Stop`/`DeleteClient`/`AddAgent` 均检查，空列表表示不限制调用者 UID。`Start`/`Stop`/`DeleteClient` 还要求调用者就是该 Client 的创建 peer。
- 客户端有效 desktop 标识：优先使用从调用进程 `/proc/<pid>/cgroup` 解析的 Flatpak 应用 ID，否则使用客户端设置的 `DesktopId`；为空时拒绝 `Start`。
- 有效 desktop id 在 `[service].allowed_desktop_ids` 中，或 `allow_all_desktop_ids = true` 时为受信任客户端：跳过 `AuthorizeApp`，但仍受该 UID 已注册 Agent 的 `MaxAccuracyLevel` 约束。
- 非受信任客户端：若该调用者 UID 没有已注册 Agent，返回 `AccessDenied`；若存在 Agent，则先读取 `MaxAccuracyLevel`（0 拒绝），再将请求精度按 1..=min(MaxAccuracyLevel,2) 截断后调用 `AuthorizeApp(desktop_id, requested_accuracy_level)`；要求返回 `(true, level)` 且 `min(level, MaxAccuracyLevel, 2) > 0`。`AuthorizeApp` 受 `[agent].authorize_timeout_secs` 限制（默认 60）。
- Agent 注册对象路径为 `/org/freedesktop/GeoClue2/Agent`，接口 `org.freedesktop.GeoClue2.Agent`，方法 `AuthorizeApp(s,u)->(b,u)`，属性 `MaxAccuracyLevel`（`u`）。`AddAgent` 校验方法存在并读取该属性；Agent peer 断开时从 UID 注册表移除。`MaxAccuracyLevel` 在 `AddAgent` 与每次 `Start` 采样，运行中变更不主动停止已 active 客户端。
- `Start()` 授权进行中再次 `Start()` 返回“authorization request already pending”；`Stop`/`DeleteClient` 通过 generation 递增取消未完成的授权结果。授权失败路径必须清除 pending 标记以允许重试。
- `DesktopId` 检查本身不是调用者身份边界；受信任列表用于 DMS/portal 等已知客户端，其他客户端需 Agent 同意。

### 2.3 Location

对象路径：`/org/freedesktop/GeoClue2/Client/N/Location/M`  
接口：`org.freedesktop.GeoClue2.Location`

| property | 类型 | 行为 |
|---|---|---|
| `Latitude` | `d` | 必填，来自 provider 输出并已校验 |
| `Longitude` | `d` | 必填，来自 provider 输出并已校验 |
| `Accuracy` | `d` | 米；provider 未提供时使用 `[service].default_accuracy`（默认 `25000`） |
| `Timestamp` | `t` | Unix 秒；provider 未提供时取本次刷新完成时间；要求非负且 ≤ `253402300799`（9999-12-31T23:59:59Z），否则 `OUTPUT_INVALID` |
| `Description` | `s` | 可选；未提供时为空字符串 |
| `Altitude` | `d` | 始终 `0` |
| `Speed` | `d` | 始终 `0` |
| `Heading` | `d` | 始终 `0` |

每次成功更新创建新的 Location 对象路径，`LocationUpdated` 先发旧路径再发新路径；旧 Location 对象在客户端停止后回收。路径编号只增不重置，避免客户端缓存旧对象时复用同一路径。

## 3. 配置模型

配置路径：`/etc/ipclue/config.toml`，root 拥有、服务只读。未知字段和非法值在启动时直接拒绝（fail closed），并指出字段路径。

### 3.1 服务与授权

```toml
[service]
allowed_desktop_ids = ["dms", "xdg-desktop-portal"]  # 受信任客户端；其他桌面 ID 走 Agent 授权
allow_all_desktop_ids = false
allowed_uids = []          # 可选；非空时仅允许这些 UID 调用 Start/Stop/DeleteClient/AddAgent
default_accuracy = 25000
max_stale_secs = 3600
refetch_interval_secs = 600

[agent]
allowed_ids = ["geoclue-demo-agent"]  # 允许通过 Manager.AddAgent 注册的 agent id；空 = 禁止 agent
authorize_timeout_secs = 60           # > 0；约束 AuthorizeApp 调用等待时间
```

`allowed_uids` 为空表示不限制调用者 UID；配置后 `Start`/`Stop`/`DeleteClient`/`AddAgent` 通过 D-Bus `GetConnectionUnixUser` 校验调用者。`default_accuracy` 必须为有限非负数，并作为所有 parser 在 provider 未提供 `accuracy` 时的默认值。`[agent].allowed_ids` 每项不得为空；`authorize_timeout_secs` 必须大于 0；`allowed_desktop_ids`、`allow_all_desktop_ids=false` 与 `agent.allowed_ids` 三者同时为空（没有客户端可启动）时配置无效。`Start()` 的完整授权矩阵见 §2.2。

**Portal / Flatpak 兼容**：`xdg-desktop-portal` 的 Location 后端调用 `GetClient`、设置 `DesktopId = "xdg-desktop-portal"`、`RequestedAccuracyLevel = 5`、`TimeThreshold = 0`、`DistanceThreshold = 0` 后调用 `Start()`，并读取 `LocationUpdated` 与新 Location 的 `Properties.GetAll`。示例配置默认将 `xdg-desktop-portal` 列入受信任列表；portal 自己负责应用权限、Access 提示与 Flatpak 权限存储。ipclue 不导出 `org.freedesktop.portal.Location`，也不实现 portal 权限存储。

### 3.2 IP 选择

```toml
[ip]
source = "egress"                   # egress（获取出口 IP 地址，默认）| connection
egress_ip_family = "ipv6"           # 获取出口 IP 地址协议族：auto | ipv4 | ipv6
geolocation_family = "ipv4"         # 获取 IP 地理位置协议族（HTTP/DNS）：auto | ipv4 | ipv6
allow_private = false
ignored_interfaces = ["lo", "tailscale*", "tun*", "docker*", "veth*"]

[ip.egress]
timeout_ms = 5000
cache_ttl = 3600
endpoints_v4 = ["https://api.ipify.org"]
endpoints_v6 = ["https://api6.ipify.org"]
```

`source` 决定 provider 的 `{ip}` 如何解析；两个协议族字段分别控制不同步骤：

- `egress`（默认，**获取出口 IP 地址**）：解析 `{ip}` 时优先按 provider `egress_ip_family`（默认继承 `[ip].egress_ip_family`）与 `ignored_interfaces` 从本机接口选择符合条件的公网地址（私网、CGNAT、ULA、link-local、loopback、多播及文档/特殊保留段均排除；`allow_private` 不影响本机公网快捷路径）；找到即直接使用，不访问 egress endpoint、不写探测缓存。找不到时再按 `egress_ip_family` 请求对应 endpoint（IPv4 endpoint 必须只能经 IPv4，IPv6 endpoint 必须只能经 IPv6；`auto` 先 IPv4 后 IPv6），从响应文本或 JSON 中解析 IP，按 `allow_private` 校验后缓存 `cache_ttl` 秒；端点顺序尝试与失败回退、single-flight 保持现有行为。探测失败按 provider 失败处理，不返回除 `IP_SOURCE_UNAVAILABLE` 外的任意内容。
- `connection`：不解析 `{ip}`；请求 URL 中不得出现 `{ip}`，定位结果由目标 API 根据连接源地址推断。
- **获取 IP 地理位置**：无论 `egress` 或 `connection`，provider 的 HTTP 请求/DNS 解析与 URL 字面量协议族检查始终使用 provider `geolocation_family`（默认继承 `[ip].geolocation_family`），不借用 `egress_ip_family`。因此可用 `egress_ip_family="ipv6"` 获取 IPv6 出口地址，同时用 `geolocation_family="ipv4"` 通过 IPv4 访问只有 A 记录的定位 API。

**egress 探测最终策略**（已定案）：

- 默认端点保持 `https://api.ipify.org`（IPv4）与 `https://api6.ipify.org`（IPv6），HTTPS；可逐 family 覆盖 endpoints 列表，列表内按顺序回退，每个 endpoint 独立超时。
- 默认 `timeout_ms = 5000`（单次 endpoint 探测；provider 的 HTTP 超时独立，建议 provider `timeout_ms` ≥ egress `timeout_ms`）；`cache_ttl = 3600` 秒。
- 仅按 family 缓存**成功**的探测结果（`HashMap<family, (Instant, IpAddr)>`），命中缓存不再发起 endpoint 请求；**失败不写负缓存**，下一次 provider 刷新会重试（刷新频率受 provider/refetch 间隔约束）。并发探测由按 family 的 single-flight 锁合并。
- 本机存在可用公网地址时直接使用、不探测 endpoint；`source = "connection"` 或不含 `{ip}` 的 provider 永不触发探测。`allow_private` 默认 `false`，仅影响 endpoint 返回地址校验，不影响本机公网快捷路径。
- 隐私影响已明确：默认 ipify 端点会看到本机公网 IP 和探测时间；缓存成功后每 family 每小时最多一次请求，失败重试受 provider 刷新周期限制。希望完全避免第三方探测时使用 `source = "connection"`/本机公网地址，或把 `[ip.egress]` endpoints 指向自建回显服务（可设置空列表以在无本机公网地址时直接失败）。

### 3.3 Provider 定义

```toml
[[providers]]
name = "<name>"
# 请求
url = "https://ipinfo.io/{ip}/json"   # 支持 {ip} 与 [secrets] 引用
method = "GET"                        # GET | POST
headers = { "Accept" = "application/json" }
body = ""                             # POST body 模板，支持 {ip} 与 secrets
egress_ip_family = "ipv6"             # auto | ipv4 | ipv6；获取出口 IP 地址协议族，覆盖 [ip].egress_ip_family
geolocation_family = "ipv4"           # auto | ipv4 | ipv6；获取 IP 地理位置协议族，覆盖 [ip].geolocation_family
source = "egress"                     # 覆盖 [ip].source（egress | connection）；connection 时 URL 不得含 {ip}
timeout_ms = 5000
max_body_bytes = 262144
max_redirects = 2

# 调度
cache_ttl_secs = 600                  # 别名 cache_ttl
negative_cache_ttl_secs = 60
priority = 10                         # 升序尝试，同优先级按配置顺序；默认 0

# 预设与解析（二选一：用 profile 预填，或显式写 parser）
# profile = "ichnaea"                 # ichnaea | gmaps；预填请求默认值和 parser
parser = "jq"                         # ichnaea | gmaps | jq（使用 profile 时可省略）
filter = '''...'''                    # 内联表达式，或使用 filter_file = "/etc/ipclue/filters/xxx.jq"
```

`profile` 仅提供默认值，不改变 provider 身份：

- `profile = "ichnaea"`：默认 `method = "POST"`、`body = '{"considerIp":true}'`、`headers.Content-Type = "application/json"`、`parser = "ichnaea"`。
- `profile = "gmaps"`：默认 `method = "POST"`、`body = '{"considerIp":true}'`、`headers.Content-Type = "application/json"`、`parser = "gmaps"`。
- 显式写出的 `method`、`body`、`headers`、`parser` 覆盖 profile 默认值；`profile` 与 `parser` 同时出现且 `parser` 不是对应值时，配置校验失败。

**内置 provider 预设（`preset`）**：`[[providers]]` 可写 `preset = "<name>"`，配置解析阶段把 `etc/ipclue/presets/<name>.toml` 的字段作为默认值展开，然后应用该条目中显式写出的字段（显式字段覆盖预设）；未知 preset 返回 `CONFIG_INVALID`。预设文件由 `include_str!` 编入二进制，同时随发布包复制到 `/etc/ipclue/presets/`。随包预设：

| preset | 类型 / family | API | 说明 |
|---|---|---|---|
| `ipinfo` | `jq`，`egress_ip_family=ipv6`，`geolocation_family=ipv4` | `https://ipinfo.io/{ip}/json` | 显式 `{ip}` 查询，IPv6 获取出口 + IPv4 HTTP（ipinfo.io 无 AAAA），解析 `.loc`/`.city` |
| `beacondb` | `ichnaea`，`geolocation_family=ipv4` | `https://api.beacondb.net/v1/geolocate` | GeoClue2 Ichnaea 兼容接口，固定 IPv4 连接 |
| `positon` | `ichnaea`，`geolocation_family=ipv4` | `https://api.positon.xyz/v1/geolocate?key={positon}` | GeoClue2 Ichnaea URL，需 `[secrets].positon` 提供 `{positon}`，固定 IPv4 连接 |
| `reallyfreegeoip` | `jq`，`geolocation_family=ipv4` | `https://reallyfreegeoip.org/json/` | 解析 `.latitude/.longitude/.city`，固定 IPv4 连接 |
| `gmaps` | `gmaps`，`geolocation_family=ipv4` | `https://www.googleapis.com/geolocation/v1/geolocate?key={gmaps}` | gmaps 原生解析，需 `[secrets].gmaps` 提供 `{gmaps}` |
| `ip-api-com` | `jq`，`geolocation_family=ipv4` | `http://ip-api.com/json/` | DMS IpClient 接口，解析 `.lat`/`.lon`/`.city`，固定 IPv4 connection |

`gmaps` 预设引用 `{gmaps}`、`positon` 预设引用 `{positon}`，缺少对应 `[secrets]` 项时与其他模板变量缺失一样在启动校验失败。预设的显式覆盖测试必须覆盖 `name`、两个 family 字段、`priority`、`source` 等；`preset` 字段在展开后不进入 `RawProvider`。

原生解析器由 Rust `serde` 结构实现，不经过 jq 子进程：

- `ichnaea`：读取 Ichnaea geolocate `v1` 顶层响应：
  ```json
  {"location": {"lat": 12.3456, "lng": 78.9012}, "accuracy": 25000}
  ```
  `location` 必填且 `lat`/`lng` 为数字；`accuracy` 可缺省（默认取 `[service].default_accuracy`，默认 `25000`）；忽略未知扩展字段。Ichnaea 兼容服务（BeaconDB、Positon、自建 `url`）直接使用该 parser。
- `gmaps`：读取 Google Geolocation API 响应：
  ```json
  {"location": {"lat": 12.3456, "lng": 78.9012}, "accuracy": 25000}
  ```
  与 Ichnaea 结构相同，但额外识别 Google 风格错误响应：
  ```json
  {"error": {"code": 400, "message": "…", "status": "INVALID_ARGUMENT"}}
  ```
  该响应转为 `PROVIDER_API_ERROR`，附带 `code` 与 `status`；`message` 只写日志，不拼进 D-Bus 错误正文/secret 日志。
- `jq`：非 Ichnaea/gmaps 的任意 API 唯一表达式模式；使用外部 `jq`（要求 ≥ 1.8.2）。API 响应必须是合法 JSON；非 JSON 响应不在支持范围。不维护额外的 JSON 路径或正则解析器。

Rust 侧共享结构约定（`src/parser/ichnaea.rs`、`src/parser/gmaps.rs` 或共享模块）：

```rust
#[derive(serde::Deserialize)]
struct LocationEnvelope {
    location: LatLng,
    accuracy: Option<f64>,
    description: Option<String>,
}

#[derive(serde::Deserialize)]
struct LatLng {
    lat: f64,
    lng: f64,
}
```

两个解析器输出统一内部类型 `ParsedLocation { lat, lng, accuracy, timestamp, description }`，之后走同一套范围/有限值校验；未知字段允许以便 API 增加元数据。错误响应（Ichnaea 的 `error` 字段、gmaps 的 `error` 对象、缺失 `location`）不得当成 `0,0` 坐标处理。

`jq` filter 的输入是预校验后的单个 JSON 文档；输出必须恰好是一个对象：

```json
{"lat": 12.3456, "lng": 78.9012, "accuracy": 25000, "timestamp": 1700000000, "description": "Example City"}
```

`lat`、`lng` 必填；`accuracy`、`timestamp`、`description` 可选。多输出、无输出、非对象输出均视为 `PARSE_ERROR`。

`jq` 模式只接受合法 JSON 响应；服务在把 body 交给 `jq` 前先用 `serde_json` 解析为单个文档，限制 body 大小与默认递归深度（128），并拒绝尾部拼接的第二个 JSON 值，防止 jq 流式解析 `input`/`inputs` 读到额外内容。filter 可以是内联 `filter`（作为独立 argv 在 `--` 之后传给子进程，不经 shell；启动时有界编译检查），也可以是 root 拥有的 `filter_file`（通过 `-f` 传入）；两者互斥。`filter_file` 必须是绝对路径、root 拥有的普通文件，不可被 group/other 写且 world-readable（0644 风格），启动时校验权限与所有者。`filter_file` 由 root 配置控制。

### 3.4 Secrets

```toml
[secrets]
gmaps = "…"
```

`{gmaps}` 可用于 `url`、headers 和 `body` 的模板插值；日志、错误和 `jq` 子进程环境中不得出现 secret 值（provider 连接错误的 URL query/userinfo 与 egress 端点 query/fragment/userinfo 会脱敏）。模板变量仅允许 `{ip}`、`{egress_ip_family}`、`{geolocation_family}` 和 `[secrets]` 中声明的名称；未知变量启动时报错（旧 `{family}` 也不再接受）。secret 值不能为空且不得包含 CR/LF/NUL；URL 插值必须做 URL 组件编码，JSON body 插值必须做 JSON 字符串转义，headers 按原值使用（控制字符限制见前）。

## 4. 刷新与缓存算法

1. `Start()` 后，客户端进入 active 集合；首次立即刷新，后续间隔取 `max(service.refetch_interval_secs, min(provider.cache_ttl_secs), client.TimeThreshold)`（最小 provider TTL 的下界与 `refetch_interval_secs` 之间取上界）。
2. 服务按 `priority` 升序尝试 provider：
   - 命中缓存（key = provider name + 解析后的 `{ip}` 或 `connection` + `egress_ip_family` + `geolocation_family`）且未过期则直接使用。
   - 否则发起 HTTP 请求；超时、非 2xx、响应超限、解析失败、校验失败都记录为 provider 失败（不泄露 secret）；负缓存命中时保留原始错误分类。
   - 一个 provider 失败后尝试下一个；全部失败时若有未超过 `max_stale_secs` 的上一成功结果，返回 `fresh=false` 的 stale 结果：客户端已有当前 Location 时不重建对象、不重复发送 `LocationUpdated`，仅尚无 Location 时发布一次旧结果。stale 或无结果时下一轮间隔取 `retry_interval()`：所有 provider 中非零 `negative_cache_ttl_secs` 的最小值，否则回退 `refetch_interval_secs`（至少 1 秒）；没有结果则不发送 `LocationUpdated`，客户端仍保持 active 等待。
3. 同一 key 的并发刷新合并为 single-flight，只发一个 HTTP 请求。
4. 新结果通过校验后才创建 Location 对象；若 `DistanceThreshold > 0` 且与当前 Location 的 haversine 距离小于阈值，抑制 `LocationUpdated`。
5. `Stop()` 后若没有其他 active 客户端，停止定时器；再次 `Start()` 立即刷新（或从仍有效的缓存返回）。

校验规则：

- `lat`/`lng` 必须是有限数；lat ∈ [-90, 90]，lng ∈ [-180, 180]。
- `accuracy` 缺省取 `[service].default_accuracy`（默认 25000）；必须有限且 ≥ 0。
- `timestamp` 缺省当前 Unix 秒；必须是非负整数且 ≤ `253402300799`（9999-12-31T23:59:59Z），否则 `OUTPUT_INVALID`。
- JSON 响应大小在解析前受 `max_body_bytes` 限制；所有 HTTP 重定向受限且仅允许 http/https。

## 5. 出站协议族控制

`egress_ip_family` 与 `geolocation_family` 的取值范围都是 `auto | ipv4 | ipv6`，且分别限制各自的网络行为，而不是仅影响 DNS 顺序：

- `egress_ip_family`（**获取出口 IP 地址**）：控制本机公网接口筛选与 egress endpoint 探测的协议族；`ipv4`/`ipv6` 时只能使用该族地址/endpoint，`auto` 先 IPv4 后 IPv6。指定协议族但不可用时继续下一族或按 provider 失败处理；egress endpoint 的 HTTP 探测也只能用该族。实现使用自定义 resolver（过滤对应地址族）或选定地址直连，不依赖 `gai.conf` 或系统全局设置。
- `geolocation_family`（**获取 IP 地理位置**）：控制访问定位 API 的 HTTP 连接、DNS resolver 与 URL 字面量协议族检查；`connection` 来源的源地址协议族也由它决定。指定 `ipv4`/`ipv6` 时，目标域名没有该族地址即记为 provider 失败并回退下一个 provider，不得回退到另一协议族。
- provider 可分别覆盖 `egress_ip_family` 与 `geolocation_family`；例如 `source = "egress"`、`egress_ip_family = "ipv6"`、`geolocation_family = "ipv4"`：先用本机 IPv6 地址填入 `{ip}`，再用 IPv4 访问无 AAAA 的 `ipinfo.io`。

## 6. jq 执行安全性

威胁模型（仅使用外部 `jq`）：

- 配置文件与 filter 由 root 控制，但 API 响应是不可信输入。
- `jq` 表达式本身不执行 shell、不写文件、不直接发网络请求；但其计算可能耗尽 CPU/内存，`env`/`$__loc__`、`input`/`inputs`、模块路径可能泄露进程环境或本地文件。
- `jq` 是 C 实现，存在解析器/VM 漏洞面，必须使用 ≥ 1.8.2（服务启动时执行 `jq --version` 检查）并持续更新发行版包；它可能被计算炸弹耗尽资源，不能在 D-Bus 线程内同步执行。

硬性要求：

1. **进程边界**：`ichnaea` 与 `gmaps` 两种原生解析器都在 Rust 进程内执行，不启动子进程；`jq` 模式必须运行在独立、可 kill 的子进程。超时 kill 整个进程组。
2. **启动方式**：外部 `jq` 用 `Command::new("jq")` + 参数数组，不经 shell；`filter_file` 通过 `-f <file>`，内联 `filter` 作为 `--` 后的独立 argv；响应 JSON 只从 stdin 输入。禁止把响应/URL/secret 拼入 filter 源码；启动时执行有界语法检查：jq 退出码 3 视为非法 filter 并判配置失败，退出码 5（语法合法但在 null 输入上执行失败）允许，其余非成功退出码判配置失败。
3. **环境与目录**：`env_clear()`，只设置必要 `PATH` 或使用绝对路径；`HOME=/nonexistent`；用每次调用由 `mkdtemp` 创建的私有空临时目录（0500 权限）作为 `-L`，显式替换 jq 默认模块搜索路径（`JQ_LIBRARY_PATH` 不是从环境读取的，不能作为隔离手段）；cwd 置为 `/`；子进程无配置目录读权限。
4. **JSON 预校验**：把 body 交给 `jq` 前先用 `serde_json` 解析为单个文档，限制 `max_body_bytes` 和默认递归深度（128），拒绝尾部拼接的多个 JSON 值；避免 jq 流式 `input`/`inputs` 读取到额外输入。
5. **资源上限**：受控响应大小（默认 256 KiB）、输出上限（默认 16 KiB）、wall-clock 超时（默认 `timeout_ms`）；设置 `RLIMIT_CPU`、`RLIMIT_AS`、`RLIMIT_NOFILE`；systemd 层再设 `MemoryMax`、`CPUQuota`。
6. **服务隔离**：`ipclue.service` 使用静态低权限用户/组 `ipclue`（`User=ipclue`、`Group=ipclue`，不使用 `DynamicUser`）、`NoNewPrivileges=yes`、`ProtectSystem=strict`、`ProtectHome=yes`、`PrivateTmp=yes`；仅暴露配置读取路径。
7. **结果校验**：`jq` 非零退出、无输出、多输出、输出非对象、越界/NaN 均视为 provider 失败；不信任 filter 降低限制。

`filter_file` 路径必须是配置中声明的绝对路径、root 拥有的普通文件，不可被 group/other 写且 world-readable（0644 风格），启动时检查所有者与权限；不允许运行时按请求变量选择 filter 文件。

## 7. 错误模型

内部错误分类（用于日志、测试和回退判断，不直接完整暴露给远端）：

- `CONFIG_INVALID`：启动失败，字段路径 + 原因。
- `NOT_AUTHORIZED`（对外映射为 D-Bus `AccessDenied`）：调用者 UID 不在 `allowed_uids`、`desktop_id` 不允许或客户端已删除。
- `IP_SOURCE_UNAVAILABLE`：无可用本机公网地址且 egress 探测失败。
- `HTTP_ERROR`：连接失败、TLS、超时、非 2xx、重定向超限。
- `RESPONSE_TOO_LARGE`、`PARSE_ERROR`、`OUTPUT_INVALID`、`PROVIDER_API_ERROR`（Ichnaea/gmaps 错误对象）。
- `PROVIDER_TIMEOUT`：`jq` 执行超时或资源超限。

对外 D-Bus 方法错误使用明确前缀（如 `org.freedesktop.GeoClue2.Error.NotAuthorized`）或通用 `org.freedesktop.DBus.Error.Failed` 附带简短原因；日志可包含 provider 名称和错误分类，但不得包含 secret（含 provider URL query/userinfo 与 egress 端点 query/userinfo/fragment）或完整响应体。

## 8. systemd 与安装

服务单元示例（最终以仓库 `etc/systemd/ipclue.service` 为准）：

```ini
[Unit]
Description=ipclue GeoClue2 IP location service
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=/usr/bin/ipclue --config /etc/ipclue/config.toml --bus system
User=ipclue
Group=ipclue
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
MemoryMax=64M
CPUQuota=10%
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK
ReadOnlyPaths=/etc/ipclue
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

安装契约：

- 部署前创建静态系统用户/组 `ipclue`（例如 `useradd --system --no-create-home --shell /usr/sbin/nologin ipclue`）；`ipclue.service` 以该用户运行，不使用 `DynamicUser`。
- D-Bus policy `/usr/share/dbus-1/system.d/org.freedesktop.GeoClue2.conf` 允许 root 和 `ipclue` 占用服务名，默认上下文允许访问 `org.freedesktop.GeoClue2`；同时允许 `root`/`ipclue` 向 `/org/freedesktop/GeoClue2/Agent` 发送 `org.freedesktop.GeoClue2.Agent` 与 `Properties` 调用；服务名称唯一占用。
- 需要替换系统 GeoClue 时停用并 `mask` 原 `geoclue.service`；二者不能同时运行。
- 发布包随附配置与预设：`/etc/ipclue/config.toml` 与 `/etc/ipclue/presets/*.toml`（ipinfo、beacondb、positon、reallyfreegeoip、gmaps、ip-api-com）；预设同时编入二进制，运行时无需额外文件即可按名称加载，文件用于查看、复制与显式覆盖。
- 卸载/回退时应恢复原 GeoClue 服务；配置和过滤文件不自动删除用户数据。

## 9. 测试与验收

### 9.1 单元测试

- 配置解析：未知字段/未知模板变量/非法 family/非法 jq 语法/同时设置 filter 与 filter_file/secret 缺失/模板注入拒绝；`profile`/parser 冲突检查；`preset` 展开、显式覆盖、未知 preset 报错，并校验 `etc/ipclue/presets/` 目录与内置预设列表一致。
- 原生 `ichnaea`/`gmaps` 解析器：标准响应、缺少 `accuracy`、额外字段、错误对象（`{"error":{...}}`）、缺失 `location`、非数字/越界/空响应；确认不会启动 jq 子进程。
- `jq` 解析器（外部 `jq`）：ipinfo `loc` split/tonumber、vore 字符串坐标、gmaps/ipwho.is 样例；缺字段、非数字、越界、空响应、非 JSON、尾部拼接多 JSON、超深 JSON、多输出/非对象输出。
- profile 覆盖：`ichnaea`/`gmaps` 默认 `POST`、body、`Content-Type`；显式字段覆盖默认值；profile/parser 冲突拒绝。
- IP 选择与协议族拆分：本机公网快捷路径（私网、CGNAT、ULA、loopback、特殊保留地址与 ignored pattern 排除，协议族不跨族回退）；“获取出口 IP 地址”（`egress_ip_family`）与“获取 IP 地理位置”（`geolocation_family`）独立配置/继承/覆盖及 IPv6 出口 + IPv4 HTTP 的组合；egress 探测 IPv4/IPv6 endpoint 强制族。
- 缓存：TTL、负缓存、provider 回退、single-flight、stale 上限。
- 校验与错误分类：每个错误分支有确定结果。

### 9.2 D-Bus 集成测试

- 在隔离的 `dbus-run-session`/测试总线启动服务，检查 `Introspect` 暴露的接口、签名和属性权限。
- `GetClient` 对同一 peer 复用 Client，`CreateClient` 每次返回新路径；三个客户端分别受 owner 约束，其他 peer 的 `Start`/`Stop`/`DeleteClient` 返回 `AccessDenied`；peer 断开后 Client/Location 对象回收且 `InUse` 回到 false。
- `GetClient` + 设置 `DesktopId` + `Start` 后收到 `LocationUpdated`，Location 属性可读；`Stop` 后 Active 为 false；已 active 时再次 `Start` 幂等成功。
- 不允许的 DesktopId 且无 Agent 时 `Start` 返回错误；配置 `allowed_uids` 后非允许 UID 的 `Start`/`Stop`/`DeleteClient`/`AddAgent` 返回 `AccessDenied` 且不删除客户端对象。
- Agent：`AddAgent` 白名单校验；`MaxAccuracyLevel=0` 对受信任客户端也拒绝 `Start`；非受信任客户端收到 `AuthorizeApp` 参数与截断后的请求精度，拒绝/超时/断开后行为符合 §2.2；超时后清除 pending 可重试。
- 模拟 `xdg-desktop-portal`：同一连接 `GetClient` 复用同一 Client，设置 `DesktopId="xdg-desktop-portal"`/阈值后 `Start`，收到 `LocationUpdated` 且可读 Location 属性；重复 `GetClient`/`Start` 幂等；断开连接后 Client 回收。
- 多个客户端共享刷新结果；`TimeThreshold`/`DistanceThreshold` 行为可观察。
- 用本地 mock HTTP server 返回 ipinfo/ichnaea/gmaps 数据，校验请求方法/body/Content-Type 与解析结果，验证不依赖外部网络。

### 9.3 安全测试

- 恶意/死循环 filter（如递归定义、超大 `range`、超大字符串）在超时内被 kill，服务仍可响应其他客户端。
- filter 中 `env` 看不到源进程 secret；因为预校验为单个 JSON 文档，`input`/`inputs` 无额外输入可读；`-L` 空目录与 `ProtectSystem` 阻止模块路径读取本地文件。
- 超大响应、慢响应、错误 TLS、重定向循环均在限制内失败；启动时低版本 jq 被拒绝。
- 日志不含 secret、Authorization 头、provider URL query/userinfo、egress 端点 query/fragment/userinfo 或完整响应体。

### 9.4 端到端验收

1. 停用原 `geoclue.service`，启动 `ipclue.service`。
2. 配置 provider：
   - `ipinfo`，`source = "egress"`（或 `"connection"`），`egress_ip_family = "ipv6"`、`geolocation_family = "ipv4"`（ipinfo.io 没有 AAAA）；
   - 解析 `.loc` 得到与响应一致的有效经纬度。
3. 用 DMS 验证 `location.getState` 返回有效经纬度，日志无 QML/服务错误。
4. 用 IPv4/IPv6 切换、清空/无效响应和不可达 provider 验证回退与缓存行为。
