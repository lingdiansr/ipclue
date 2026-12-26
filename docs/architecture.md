# 架构与算法

本文说明 `ipclue` 的范围、组件边界、生命周期和 IP 选择/刷新算法。接口细节见 [D-Bus API](dbus-api.md)，配置字段见 [配置参考](configuration.md)，解析器见 [Provider 与解析器](providers.md)，安全边界见 [安全模型](security.md)。

## 1. 范围与兼容性定义

`ipclue` 在系统总线上占用 `org.freedesktop.GeoClue2`，向客户端提供 GeoClue2 兼容的 `Manager`、`Client`、`Location` 对象。定位数据仅来自 IP。

兼容性分两级：

- **DMS 兼容（v0.1 验收目标）**：DMS 的 GeoClue2 客户端可以创建客户端、启动定位、接收 `LocationUpdated`，读取经纬度与精度。
- **GeoClue2 客户端生命周期/Agent/portal 兼容（已实现）**：`CreateClient`、按 peer 复用的 `GetClient`、peer 断连回收、`org.freedesktop.GeoClue2.Agent` 授权、Flatpak cgroup 应用 ID，以及 `xdg-desktop-portal` 的 Location 后端兼容。ipclue 仍是 IP-only 服务，不实现 portal 的 D-Bus 接口或权限存储；`DeleteClient` 与基于 `allowed_uids` 的调用者 UID 校验已在 v0.1 实现。

目标与非目标：

- 目标：对普通 GeoClue2 客户端（DMS、xdg-desktop-portal、桌面天气/夜间模式等）提供可用的 IP 定位服务；只做 IP 定位，能力边界明确。
- 支持任意 HTTP JSON API：可配置方法、URL 模板、请求头、请求体、超时；支持显式 IP 或由 API 根据连接源地址识别；Rust 原生支持 Ichnaea 与 Google gmaps 响应格式；其他 JSON API 通过 `parser = "jq"`（外部 `jq ≥ 1.8.2`）解析；不维护额外的 JSON/正则解析器。
- 明确区分两个协议族：**获取出口 IP 地址**（`egress_ip_family`）与**获取 IP 地理位置**（`geolocation_family`）。
- 安全默认：配置由 root 管理；`jq` 表达式不作为可信代码在核心服务进程中运行；所有响应都做长度、时长和数值校验。
- 非目标：不实现 `org.freedesktop.portal.Location` 接口或 portal 权限存储（由 `xdg-desktop-portal` 处理）；不内置脚本语言解释器；不修改或依赖 GeoClue 源码。

## 2. 组件结构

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

模块职责：

| 路径 | 职责 |
|---|---|
| `src/main.rs` | CLI 入口、`--validate-only`、信号处理 |
| `src/config.rs` | TOML 配置、preset 展开、profile/parser 校验、模板变量检查 |
| `src/template.rs` | `{ip}` / `{egress_ip_family}` / `{geolocation_family}` / secrets 模板校验与渲染 |
| `src/ip_source.rs` | egress 本机公网地址选择、接口过滤、egress 探测 |
| `src/net.rs` | 强制协议族的 HTTP client / DNS resolver |
| `src/types.rs`、`src/error.rs` | 内部类型与错误分类 |
| `src/dbus/mod.rs` | Manager/Client/Location 对象、生命周期、授权流程 |
| `src/dbus/agent.rs` | Agent D-Bus 调用（`AuthorizeApp` / `MaxAccuracyLevel`） |
| `src/dbus/identity.rs` | Flatpak cgroup 应用 ID 解析 |
| `src/provider/mod.rs` | HTTP、缓存、负缓存、回退链、single-flight、stale |
| `src/parser/{mod,ichnaea,gmaps,jq}.rs` | 响应分发与校验、原生解析器、外部 jq 子进程 |

## 3. 对象与流程概览

对象模型和每个成员的精确签名见 [D-Bus API](dbus-api.md)。核心对象：

- `Manager`（`/org/freedesktop/GeoClue2/Manager`）：创建/复用 Client，注册 Agent，删除 Client。
- `Client`（`/org/freedesktop/GeoClue2/Client/N`）：绑定创建它的 D-Bus peer，持有阈值与刷新循环。
- `Agent`（`/org/freedesktop/GeoClue2/Agent`）：由用户会话提供，处理 `AuthorizeApp` 与 `MaxAccuracyLevel`。
- `Location`（`/org/freedesktop/GeoClue2/Client/N/Location/M`）：每次成功刷新创建新对象路径。

### 3.1 客户端启动与授权

```mermaid
flowchart TD
    A["Start()"] --> B{"调用者 UID 在 allowed_uids 中<br/>且是 Client 创建 peer？"}
    B -- 否 --> X["AccessDenied"]
    B -- 是 --> C{"有效 desktop_id 非空？"}
    C -- 否 --> X
    C -- 是 --> D{"desktop_id 受信任<br/>或 allow_all_desktop_ids？"}
    D -- 是 --> F["跳过 AuthorizeApp"]
    D -- 否 --> G{"同 UID 有已注册 Agent？"}
    G -- 否 --> X
    G -- 是 --> H["按 MaxAccuracyLevel 截断请求精度"]
    H --> I["AuthorizeApp(desktop_id, level)"]
    I -- 拒绝/超时/失败 --> X
    I -- 同意 --> J["启动定位循环"]
    F --> J
```

完整授权矩阵、Agent 注册约束和取消语义见 [D-Bus API §授权规则](dbus-api.md#21-授权规则)。

### 3.2 刷新与推送

```mermaid
sequenceDiagram
    participant C as Client
    participant S as 刷新循环
    participant E as IP 选择层
    participant P as Provider 链
    participant J as 外部 jq
    C->>S: Start()
    S->>E: 解析 {ip}（仅需要的 provider）
    E-->>S: 本机公网地址或 egress 探测结果
    S->>P: 按 priority 升序尝试
    P->>P: HTTP 请求
    P->>J: 预校验后的单个 JSON 文档（仅 jq parser）
    J-->>P: 单个 JSON 对象
    P-->>S: ParsedLocation 或失败回退下一 provider
    S->>S: 补默认精度/时间戳并做范围校验
    S-->>C: 创建 Location 对象并发送 LocationUpdated
```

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

## 5. IP 选择与出站协议族

`source` 决定 provider 的 `{ip}` 如何解析；`egress_ip_family` 与 `geolocation_family` 的取值都是 `auto | ipv4 | ipv6`，分别约束不同步骤，而不是仅影响 DNS 顺序。

### 5.1 `source = "egress"`（默认，获取出口 IP 地址）

- 解析 `{ip}` 时优先按 provider 的 `egress_ip_family`（默认继承 `[ip].egress_ip_family`）与 `ignored_interfaces` 从本机接口选择符合条件的公网地址（私网、CGNAT、ULA、link-local、loopback、多播及文档/特殊保留段均排除；`allow_private` 不影响本机公网快捷路径）；找到即直接使用，不访问 egress endpoint、不写探测缓存。
- 找不到时再按 `egress_ip_family` 请求对应 endpoint（IPv4 endpoint 必须只能经 IPv4，IPv6 endpoint 必须只能经 IPv6；`auto` 先 IPv4 后 IPv6），从响应文本或 JSON 中解析 IP，按 `allow_private` 校验后缓存 `cache_ttl_secs` 秒；端点顺序尝试与失败回退、single-flight 保持现有行为。探测失败按 provider 失败处理，不返回除 `IP_SOURCE_UNAVAILABLE` 外的任意内容。

### 5.2 `source = "connection"`

不解析 `{ip}`；请求 URL、body、headers 中不得出现 `{ip}`，定位结果由目标 API 根据连接源地址推断。

### 5.3 `geolocation_family`（获取 IP 地理位置）

无论 `egress` 或 `connection`，provider 的 HTTP 请求/DNS 解析与 URL 字面量协议族检查始终使用 provider 的 `geolocation_family`（默认继承 `[ip].geolocation_family`），不借用 `egress_ip_family`。`ipv4`/`ipv6` 时只能使用该族地址/连接，`auto` 决定回退顺序。指定 `ipv4`/`ipv6` 时，目标域名没有该族地址即记为 provider 失败并回退下一个 provider，不得回退到另一协议族。实现使用自定义 resolver（过滤对应地址族）或选定地址直连，不依赖 `gai.conf` 或系统全局设置。

因此可用 `egress_ip_family = "ipv6"` 获取 IPv6 出口地址，同时用 `geolocation_family = "ipv4"` 通过 IPv4 访问只有 A 记录的定位 API。

### 5.4 egress 探测最终策略

- 默认端点保持 `https://api.ipify.org`（IPv4）与 `https://api6.ipify.org`（IPv6），HTTPS；可逐 family 覆盖 endpoints 列表，列表内按顺序回退，每个 endpoint 独立超时。
- 默认 `timeout_ms = 5000`（单次 endpoint 探测；provider 的 HTTP 超时独立，建议 provider `timeout_ms` ≥ egress `timeout_ms`）；`cache_ttl_secs = 3600` 秒。
- 仅按 family 缓存**成功**的探测结果（`HashMap<family, (Instant, IpAddr)>`），命中缓存不再发起 endpoint 请求；**失败不写负缓存**，下一次 provider 刷新会重试（刷新频率受 provider/refetch 间隔约束）。并发探测由按 family 的 single-flight 锁合并。
- 本机存在可用公网地址时直接使用、不探测 endpoint；`source = "connection"` 或不含 `{ip}` 的 provider 永不触发探测。`allow_private` 默认 `false`，仅影响 endpoint 返回地址校验，不影响本机公网快捷路径。
- 隐私影响已明确：默认 ipify 端点会看到本机公网 IP 和探测时间；缓存成功后每 family 每小时最多一次请求，失败重试受 provider 刷新周期限制。希望完全避免第三方探测时使用 `source = "connection"`/本机公网地址，或把 `[ip.egress]` endpoints 指向自建回显服务（可设置空列表以在无本机公网地址时直接失败）。

## 6. 配置、安全与部署

- 配置字段、默认值与校验：[configuration.md](configuration.md)。
- `jq` 威胁模型与执行约束：[security.md](security.md)。
- 安装、systemd/D-Bus 配置与和原 GeoClue 共存：[deployment.md](deployment.md)。
- 测试布局与验收标准：[testing.md](testing.md)。
