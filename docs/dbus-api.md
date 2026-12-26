# D-Bus API

服务名：`org.freedesktop.GeoClue2`（系统总线）。对象路径和成员签名必须与 GeoClue2 规范一致。行为由本文件约束；部署前请阅读 [安全模型](security.md) 与 [部署与共存](deployment.md)。

## 1. Manager

对象路径：`/org/freedesktop/GeoClue2/Manager`
接口：`org.freedesktop.GeoClue2.Manager`

| 成员 | 类型 | 行为 |
|---|---|---|
| `GetClient` | method `() -> o` | 对同一 D-Bus peer 返回已有 Client；该 peer 尚无 Client 时创建新对象并记录 owner |
| `CreateClient` | method `() -> o` | 每次调用都创建新的 Client 对象并记录 owner |
| `AddAgent` | method `(s) -> ()` | 注册 `id` 对应用户会话的 Agent；`id` 必须在 `[agent].allowed_ids` 中，Flatpak 应用不能注册 |
| `DeleteClient` | method `(o)` | 停止并销毁客户端；校验 `allowed_uids`、Client owner；从注册表移除对象 |
| `AvailableAccuracyLevel` | property `u`（只读） | IP 定位报告城市级，值 `4` |
| `InUse` | property `b`（只读） | 存在至少一个活动客户端时 `true` |

所有 Client 绑定创建它的 D-Bus peer unique name；peer 断开时由 `NameOwnerChanged` 监听回收其全部 Client 与 Location 对象。非 flatpak 客户端也按 peer 清理。`GetClient`/`CreateClient` 本身不等待 Agent；授权在 `Start()` 执行。

## 2. Client

对象路径：`/org/freedesktop/GeoClue2/Client/N`
接口：`org.freedesktop.GeoClue2.Client`

精度等级使用 GeoClue2 标准枚举值：`NONE=0`、`COUNTRY=1`、`CITY=4`、`NEIGHBORHOOD=5`、`STREET=6`、`EXACT=8`。旧版 `2` 不是有效等级。

| 成员 | 类型 | 行为 |
|---|---|---|
| `DesktopId` | property `s`（读写） | 客户端标识，用于 `allowed_desktop_ids` 检查 |
| `RequestedAccuracyLevel` | property `u`（读写） | 仅接受上述标准值；写入其他值时返回 `InvalidArgs` 且保留原值。`0` 读取为 `0`，启动时按城市级处理；高于城市级的请求按城市级处理，低于城市级的请求在 `Start()` 被拒绝 |
| `TimeThreshold` | property `u`（读写） | 刷新最小间隔秒数；刷新周期同时受 `refetch_interval_secs` 与 provider `cache_ttl_secs` 下限约束 |
| `DistanceThreshold` | property `u`（读写） | 非零时，新位置与旧位置距离小于阈值则抑制 `LocationUpdated` |
| `Active` | property `b`（只读） | `Start()` 后为 `true`，`Stop()` 后为 `false` |
| `Location` | property `o`（只读） | 最近一次 Location 对象路径；尚无结果时为空对象路径 `/` |
| `Start` | method `() -> ()` | 校验 UID/owner/被信任状态后按 Agent 规则授权并启动定位循环；已 active 时为幂等成功 |
| `Stop` | method `() -> ()` | 校验 UID/owner 后停止定位循环并取消等待中的刷新/授权 |
| `LocationUpdated` | signal `(o, o)` | `oldLocationPath, newLocationPath`；首次定位的 old 为空对象路径 `/` |

Client 属性只允许创建该 Client 的 D-Bus peer 且 UID 在 `allowed_uids` 内访问。非 owner 请求 `Properties.Get` 或 `Properties.Set` 返回 `AccessDenied`；`Properties.GetAll` 不返回属性值（空字典）。这些访问同样适用于系统总线上的其他用户。

属性变化仅向 owner 单播 `org.freedesktop.DBus.Properties.PropertiesChanged`，`LocationUpdated` 也仅发送给 owner。为禁止 zbus 自动广播，Client 属性在 Introspect 中标注 `org.freedesktop.DBus.Property.EmitsChangedSignal=false`；不能据此认为标准属性变化与位置更新完全不会发生。这是有意限制位置和客户端状态在系统总线上扩散的兼容性例外；客户端可监听 owner 收到的信号或直接读取属性及 `LocationUpdated` 中的 Location 对象。

### 2.1 授权规则

`Start()` 的授权规则：

- 若 `[service].allowed_uids` 非空，调用者 UID 必须位于列表中；`Start`/`Stop`/`DeleteClient`/`AddAgent` 均检查，空列表表示不限制调用者 UID。`Start`/`Stop`/`DeleteClient` 还要求调用者就是该 Client 的创建 peer。
- 客户端有效 desktop 标识：优先使用从调用进程 `/proc/<pid>/cgroup` 解析的 Flatpak 应用 ID，否则使用客户端设置的 `DesktopId`；为空时拒绝 `Start`。
- 有效 desktop id 在 `[service].allowed_desktop_ids` 中，或 `allow_all_desktop_ids = true` 时为受信任客户端：跳过 `AuthorizeApp`，但仍受该 UID 已注册 Agent 的 `MaxAccuracyLevel` 约束。
- 请求精度先按城市级截断（`0` 视为城市级）。当前 IP provider 没有可靠的国家级输出，因此低于城市级的请求（含 `COUNTRY`）返回 `AccessDenied`，不启动刷新；不会用伪模糊坐标冒充国家级定位。
- Agent 的 `MaxAccuracyLevel` 使用同一标准枚举；未知值或低于城市级（含 `0`、`COUNTRY`）拒绝 `Start`，受信任客户端也不例外。非受信任客户端：若该调用者 UID 没有已注册 Agent，返回 `AccessDenied`；否则调用 `AuthorizeApp(desktop_id, level)`，参数为请求精度与 `MaxAccuracyLevel` 的较小值（最高城市级）。要求返回 `(true, level)`，`level` 必须是已知等级且 `min(level, MaxAccuracyLevel, requested) >= CITY`；其余拒绝。`AuthorizeApp` 受 `[agent].authorize_timeout_secs` 限制（默认 60）。
- 每次 `Start()` 重新采样 Agent 上限和允许等级，运行中修改设置不改变已启动的会话。`Start()` 授权进行中再次 `Start()` 返回“authorization request already pending”；`Stop`/`DeleteClient` 通过 generation 递增取消未完成的授权结果。授权失败路径必须清除 pending 标记以允许重试。
- `DesktopId` 检查本身不是调用者身份边界；受信任列表用于 DMS/portal 等已知客户端，其他客户端需 Agent 同意。

## 3. Agent

对象路径：`/org/freedesktop/GeoClue2/Agent`
接口：`org.freedesktop.GeoClue2.Agent`

- 方法：`AuthorizeApp(desktop_id: s, requested_accuracy_level: u) -> (authorized: b, allowed_accuracy_level: u)`
- 属性：`MaxAccuracyLevel`（`u`）

`AddAgent` 校验方法存在并读取该属性；Agent peer 断开时从 UID 注册表移除。`MaxAccuracyLevel` 在 `AddAgent` 与每次 `Start` 采样，运行中变更不主动停止已 active 客户端。Flatpak 应用不能注册 Agent。

## 4. Location

对象路径：`/org/freedesktop/GeoClue2/Client/N/Location/M`
接口：`org.freedesktop.GeoClue2.Location`

| 属性 | 类型 | 行为 |
|---|---|---|
| `Latitude` | `d` | 必填，来自 provider 输出并已校验 |
| `Longitude` | `d` | 必填，来自 provider 输出并已校验 |
| `Accuracy` | `d` | 米；provider 未提供时使用 `[service].default_accuracy`（默认 `25000`） |
| `Timestamp` | `(tt)` | Unix 秒与微秒分量，例如 `(1700000000, 0)`；provider 未提供时取本次刷新完成时间；要求非负且 ≤ `253402300799`（9999-12-31T23:59:59Z），否则 `OUTPUT_INVALID` |
| `Description` | `s` | 可选；未提供时为空字符串 |
| `Altitude` | `d` | 始终为 `f64::MIN`，表示未知 |
| `Speed` | `d` | 始终为 `-1.0`，表示未知 |
| `Heading` | `d` | 始终为 `-1.0`，表示未知 |

每个 Location 对象绑定创建该 Client 的 D-Bus peer；非 owner 请求 `Properties.Get` 返回 `AccessDenied`，`Properties.GetAll` 不返回属性值（空字典）。

每次成功更新创建新的 Location 对象路径，`LocationUpdated` 先发旧路径再发新路径；最近一次 `LocationUpdated` 的非根旧路径与新路径保留至下次成功发布或停止（以先发生者为准），更早的对象在下次成功发布时回收。停止后回收全部 Location 对象。路径编号只增不重置，避免客户端缓存旧对象时复用同一路径。

## 5. portal / Flatpak 兼容

- `xdg-desktop-portal` 的 Location 后端调用 `GetClient`、设置 `DesktopId = "xdg-desktop-portal"`、`RequestedAccuracyLevel = 5`、`TimeThreshold = 0`、`DistanceThreshold = 0` 后调用 `Start()`，并读取 `LocationUpdated` 与新 Location 的 `Properties.GetAll`。
- 示例配置默认将 `xdg-desktop-portal` 列入受信任列表；portal 自己负责应用权限、Access 提示与 Flatpak 权限存储。ipclue 不导出 `org.freedesktop.portal.Location`，也不实现 portal 权限存储。
- Flatpak 应用直连系统总线时，从 `/proc/<pid>/cgroup` 解析应用 ID，优先于客户端设置的 `DesktopId`。
- 本服务只处理 IP 定位，且返回城市级坐标；`AvailableAccuracyLevel` 报告 `4`（城市级），高精度请求按城市级处理；低于城市级的请求和授权被拒绝。

## 6. 错误模型

内部错误分类（用于日志、测试和 provider 回退判断，不直接完整暴露给远端）：

- `CONFIG_INVALID`：启动失败，字段路径 + 原因。
- `NOT_AUTHORIZED`（对外映射为 D-Bus `AccessDenied`）：调用者 UID 不在 `allowed_uids`、`desktop_id` 不允许、owner 不匹配或客户端已删除。
- `IP_SOURCE_UNAVAILABLE`：无可用本机公网地址且 egress 探测失败。
- `HTTP_ERROR`：连接失败、TLS、超时、非 2xx、重定向超限。
- `RESPONSE_TOO_LARGE`、`PARSE_ERROR`、`OUTPUT_INVALID`、`PROVIDER_API_ERROR`（Ichnaea/gmaps 错误对象）、`PROVIDER_TIMEOUT`（jq 执行超时或资源超限）。
- `IO_ERROR`：本地 I/O 或 D-Bus 基础设施失败。

D-Bus 方法错误使用标准错误名：授权/owner/UID 拒绝返回 `org.freedesktop.DBus.Error.AccessDenied`，未知客户端或未定义精度等级等参数错误返回 `InvalidArgs`，其余失败返回 `org.freedesktop.DBus.Error.Failed` 并附带简短原因。非 owner 读取属性值时返回 `AccessDenied`；`Properties.GetAll` 只返回调用者有权读取的属性，无可用属性时为空字典。

日志可包含 provider 名称和错误分类，但不得包含 secret、Authorization 头、provider URL query/userinfo、egress 端点 query/fragment/userinfo 或完整响应体。
