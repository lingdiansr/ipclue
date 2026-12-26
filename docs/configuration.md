# 配置参考

配置路径：`/etc/ipclue/config.toml`，root 拥有、服务只读。未知字段和非法值在启动时直接拒绝（fail closed），并指出字段路径。示例见 [`etc/ipclue/config.toml`](../etc/ipclue/config.toml) 与 [`docs/examples/`](examples/)。

## 1. CLI

```text
ipclue [--config <PATH>] [--bus system|session] [--validate-only]
```

| 参数 | 默认 | 说明 |
|---|---|---|
| `--config <PATH>` | `/etc/ipclue/config.toml` | TOML 配置文件路径 |
| `--bus system\|session` | `system` | 在哪个总线注册 `org.freedesktop.GeoClue2`；`session` 用于隔离测试 |
| `--validate-only` | — | 校验配置并检查运行时解析器依赖（jq 版本、filter 语法），然后退出 |

`--bus system` 会占用 `org.freedesktop.GeoClue2`，需先停用原 `geoclue.service`。

## 2. `[service]`

| 字段 | 类型 | 默认值 | 约束与说明 |
|---|---|---|---|
| `allowed_desktop_ids` | `string[]` | `[]` | 受信任客户端；其他 DesktopId 走 Agent 授权 |
| `allow_all_desktop_ids` | `bool` | `false` | 为 `true` 时所有客户端视为受信任 |
| `allowed_uids` | `integer[]` | `[]` | 非空时仅允许这些 UID 调用 `Start`/`Stop`/`DeleteClient`/`AddAgent`；空 = 不限制 |
| `default_accuracy` | `float` | `25000` | 必须有限且 ≥ 0；provider 未提供 `accuracy` 时使用 |
| `max_stale_secs` | `integer` | `3600` | 全部 provider 失败时允许返回 stale 结果的最长年龄 |
| `refetch_interval_secs` | `integer` | `600` | 刷新周期下界；实际间隔见 [架构与算法](architecture.md#4-刷新与缓存算法) |

`allowed_desktop_ids`、`allow_all_desktop_ids = false` 与 `agent.allowed_ids` 三者同时为空（没有客户端可启动）时配置无效。

## 3. `[agent]`

| 字段 | 类型 | 默认值 | 约束与说明 |
|---|---|---|---|
| `allowed_ids` | `string[]` | `[]` | 允许通过 `Manager.AddAgent` 注册的 agent id；空 = 禁止注册 agent；每项不得为空 |
| `authorize_timeout_secs` | `integer` | `60` | 必须 > 0；约束 `AuthorizeApp` 调用等待时间 |

## 4. `[ip]`

| 字段 | 类型 | 默认值 | 约束与说明 |
|---|---|---|---|
| `source` | `"egress" \| "connection"` | `"egress"` | `{ip}` 的解析方式；语义见 [架构与算法](architecture.md#5-ip-选择与出站协议族) |
| `egress_ip_family` | `"auto" \| "ipv4" \| "ipv6"` | `"auto"` | 获取出口 IP 地址的协议族，覆盖 provider 默认值 |
| `geolocation_family` | `"auto" \| "ipv4" \| "ipv6"` | `"auto"` | 获取 IP 地理位置的协议族（HTTP/DNS），覆盖 provider 默认值 |
| `allow_private` | `bool` | `false` | 仅影响 egress endpoint 返回地址校验，不影响本机公网快捷路径 |
| `ignored_interfaces` | `string[]` | `["lo", "tailscale*", "tun*", "docker*", "veth*"]` | 本机公网接口筛选时忽略的接口模式 |

### 4.1 `[ip.egress]`

| 字段 | 类型 | 默认值 | 约束与说明 |
|---|---|---|---|
| `timeout_ms` | `integer` | `5000` | 必须 > 0；单次 endpoint 探测超时 |
| `cache_ttl_secs`（别名 `cache_ttl`） | `integer` | `3600` | 按 family 缓存成功探测结果的秒数 |
| `endpoints_v4` | `string[]` | `["https://api.ipify.org"]` | IPv4 egress 探测端点，按顺序回退 |
| `endpoints_v6` | `string[]` | `["https://api6.ipify.org"]` | IPv6 egress 探测端点，按顺序回退 |

仅按 family 缓存成功结果，失败不写负缓存；并发探测由 single-flight 合并。可设置空列表以在无本机公网地址时直接失败（`IP_SOURCE_UNAVAILABLE`）。策略细节见 [架构与算法 §5.4](architecture.md#54-egress-探测最终策略)。

## 5. `[[providers]]`

至少需要一个 provider 条目；按 `priority` 升序尝试（同优先级按配置顺序）。`name` 去空白后不得为空且不得重复。

| 字段 | 类型 | 默认值 | 约束与说明 |
|---|---|---|---|
| `name` | `string` | 必填 | 唯一 provider 名称 |
| `preset` | `string` | — | 引用内置预设，展开后不进入 provider 配置；显式字段覆盖预设值；未知 preset 报 `CONFIG_INVALID` |
| `profile` | `"ichnaea" \| "gmaps"` | — | 预填请求默认值与 parser；与 `parser` 同时出现且值不一致时报错 |
| `parser` | `"ichnaea" \| "gmaps" \| "jq"` | — | `profile` 或 `parser` 至少提供一个；`jq` 还需要 `filter` 或 `filter_file` |
| `url` | `string` | 必填 | 必须以 `http://` 或 `https://` 开头；支持模板变量 |
| `method` | `"GET" \| "POST"` | `GET`（使用 `profile` 时为 `POST`） | 大小写不敏感，编译时转大写 |
| `headers` | `table<string,string>` | `{}` | 头名必须是合法 HTTP header name；值支持模板变量；使用 `profile` 且未显式设置 `Content-Type` 时填入 `application/json` |
| `body` | `string` | 未设置（使用 `profile` 时为 `{"considerIp":true}`） | POST body 模板；支持模板变量 |
| `egress_ip_family` | `"auto" \| "ipv4" \| "ipv6"` | 继承 `[ip].egress_ip_family` | 覆盖获取出口 IP 地址的协议族 |
| `geolocation_family` | `"auto" \| "ipv4" \| "ipv6"` | 继承 `[ip].geolocation_family` | 覆盖获取 IP 地理位置的协议族 |
| `source` | `"egress" \| "connection"` | 继承 `[ip].source` | `connection` 时 `url`/`body`/`headers` 不得含 `{ip}` |
| `timeout_ms` | `integer` | `5000` | 必须 > 0；单次 provider HTTP 请求超时 |
| `max_body_bytes` | `integer` | `262144` | 必须 > 0；响应体大小上限（解析前检查） |
| `max_redirects` | `integer` | `2` | HTTP 重定向上限 |
| `cache_ttl_secs`（别名 `cache_ttl`） | `integer` | `600` | 成功结果缓存秒数 |
| `negative_cache_ttl_secs` | `integer` | `60` | 失败结果缓存秒数；0 表示不缓存 |
| `priority` | `integer` | `0` | 升序尝试，同优先级按配置顺序 |
| `filter` | `string` | — | 仅 `parser = "jq"` 可用的内联 jq 表达式；与 `filter_file` 互斥 |
| `filter_file` | `path` | — | 仅 `parser = "jq"` 可用；与 `filter` 互斥；见下方权限约束 |

`filter` / `filter_file` 只允许与 `parser = "jq"` 搭配；非 jq parser 设置这两个字段会报错。`filter_file` 必须是绝对路径、root 拥有的普通文件、不可被 group/other 写且 world-readable（0644 风格），启动时校验所有者与权限。

`profile` 仅提供默认值，不改变 provider 身份：

- `profile = "ichnaea"`：默认 `method = "POST"`、`body = '{"considerIp":true}'`、`headers.Content-Type = "application/json"`、`parser = "ichnaea"`。
- `profile = "gmaps"`：默认 `method = "POST"`、`body = '{"considerIp":true}'`、`headers.Content-Type = "application/json"`、`parser = "gmaps"`。
- 显式写出的 `method`、`body`、`headers`、`parser` 覆盖 profile 默认值。

## 6. `[secrets]` 与模板变量

```toml
[secrets]
gmaps = "…"
```

- secret 名称必须匹配 `[A-Za-z_][A-Za-z0-9_]*`，且不得为保留名 `ip`、`family`、`egress_ip_family`、`geolocation_family`。
- secret 值不能为空且不得包含 CR/LF/NUL 控制字符。
- `{name}` 可用于 `url`、headers 和 `body` 的模板插值。
- 允许的模板变量仅有：`{ip}`、`{egress_ip_family}`、`{geolocation_family}` 与 `[secrets]` 中声明的名称；未知变量启动时报错（旧 `{family}` 不再接受）。
- URL 插值必须做 URL 组件编码，JSON body 插值必须做 JSON 字符串转义，headers 按原值使用。
- secret 不进入 `jq` 子进程环境；日志、错误和完整响应体不得出现 secret 值（provider 连接错误的 URL query/userinfo 与 egress 端点 query/fragment/userinfo 会脱敏）。

模板和 secrets 的安全约束详见 [安全模型](security.md)。

## 7. 校验与示例

```bash
./target/release/ipclue --config etc/ipclue/config.toml --validate-only
for f in docs/examples/*.toml; do
  ./target/release/ipclue --config "$f" --validate-only
done
```

`--validate-only` 在配置解析之外还会检查运行时解析器依赖：存在 jq provider 时检查 `jq >= 1.8.2` 并对每个 filter 做有界语法检查。

完整可运行样例：

- [`examples/config-minimal-egress.toml`](examples/config-minimal-egress.toml)：最小 egress 配置（ipinfo）。
- [`examples/config-connection.toml`](examples/config-connection.toml)：仅 connection 来源（beacondb）。
- [`examples/config-jq-custom.toml`](examples/config-jq-custom.toml)：自定义 jq provider。
- [`examples/config-privacy-no-egress.toml`](examples/config-privacy-no-egress.toml)：禁用第三方 egress 探测。
- [`etc/ipclue/config.toml`](../etc/ipclue/config.toml)：随包示例配置。
