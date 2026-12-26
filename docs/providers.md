# Provider 与解析器

Provider 负责一次定位请求：按模板发出 HTTP 请求，把响应解析成统一的 `ParsedLocation { lat, lng, accuracy, timestamp, description }`，再做范围/有限值校验。provider 顺序尝试、缓存、负缓存和 stale 回退见 [架构与算法](architecture.md#4-刷新与缓存算法)。

## 1. 解析模式

`profile` 或 `parser` 二选一（或同时提供且一致）：

- `profile = "ichnaea"`：预填 `method = "POST"`、`body = '{"considerIp":true}'`、`headers.Content-Type = "application/json"`、`parser = "ichnaea"`。
- `profile = "gmaps"`：预填 `method = "POST"`、`body = '{"considerIp":true}'`、`headers.Content-Type = "application/json"`、`parser = "gmaps"`。
- 显式 `parser = "ichnaea" | "gmaps"` 只选择解析器，不改请求默认值。
- `parser = "jq"` 必须提供 `filter` 或 `filter_file`（互斥）。

`profile` 与 `parser` 同时出现且值不一致时配置校验失败。非 jq parser 不允许设置 `filter`/`filter_file`。

## 2. 原生解析器

原生解析器由 Rust `serde` 结构实现，不启动 jq 子进程：

- **`ichnaea`**：读取 Ichnaea geolocate `v1` 顶层响应：

  ```json
  {"location": {"lat": 12.3456, "lng": 78.9012}, "accuracy": 25000}
  ```

  `location` 必填且 `lat`/`lng` 为数字；`accuracy` 可缺省（默认取 `[service].default_accuracy`，默认 `25000`）；忽略未知扩展字段。Ichnaea 兼容服务（BeaconDB、Positon、自建 `url`）直接使用该 parser。Ichnaea 的 `error` 字段不得当成 `0,0` 坐标处理。

- **`gmaps`**：读取 Google Geolocation API 响应：

  ```json
  {"location": {"lat": 12.3456, "lng": 78.9012}, "accuracy": 25000}
  ```

  与 Ichnaea 结构相同，但额外识别 Google 风格错误响应：

  ```json
  {"error": {"code": 400, "message": "…", "status": "INVALID_ARGUMENT"}}
  ```

  该响应转为 `PROVIDER_API_ERROR`，仅附加白名单 `status` 与数值 `code`；`message` 及任意扩展字段不会进入错误、日志或负缓存。provider 层还会在写入负缓存前对错误文本按配置 secret 脱敏。

共享结构：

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

两个解析器输出统一内部类型 `ParsedLocation { lat, lng, accuracy, timestamp, description }`，之后走同一套范围/有限值校验；未知字段允许以便 API 增加元数据。缺失 `location` 不得当成 `0,0` 坐标处理。

## 3. jq 解析器

非 Ichnaea/gmaps 的任意 JSON API 的唯一表达式模式；使用外部 `jq`（要求 ≥ 1.8.2）。API 响应必须是合法 JSON；非 JSON 响应不在支持范围。

- filter 的输入是预校验后的单个 JSON 文档；输出必须恰好是一个对象：

  ```json
  {"lat": 12.3456, "lng": 78.9012, "accuracy": 25000, "timestamp": 1700000000, "description": "Example City"}
  ```

- `lat`、`lng` 必填；`accuracy`、`timestamp`、`description` 可选。
- 多输出、无输出、非对象输出、越界/NaN 均视为 `PARSE_ERROR`/`OUTPUT_INVALID`，回退到下一个 provider。
- `filter` 为内联表达式（作为独立 argv 在 `--` 之后传入）；`filter_file` 通过 `-f` 传入，必须是绝对路径、root 拥有的普通文件、不可被 group/other 写且 world-readable（0644 风格）。
- 服务在把 body 交给 jq 前先用 `serde_json` 解析为单个文档，限制 `max_body_bytes` 与默认递归深度（128），并拒绝尾部拼接的第二个 JSON 值，防止 jq 流式解析 `input`/`inputs` 读到额外内容。
- 启动时执行有界语法检查：jq 退出码 3 视为非法 filter 并判配置失败，退出码 5（语法合法但在 null 输入上执行失败）允许，其余非成功退出码判配置失败。

执行环境与资源限制见 [安全模型](security.md)。

## 4. 内置 provider 预设

`[[providers]]` 可写 `preset = "<name>"`。配置解析阶段把 `etc/ipclue/presets/<name>.toml` 的字段作为默认值展开，然后应用该条目中显式写出的字段（显式字段覆盖预设）；未知 preset 返回 `CONFIG_INVALID`。预设文件由 `include_str!` 编入二进制，同时随发布包复制到 `/etc/ipclue/presets/` 供查看和覆盖。展开后 `preset` 字段不进入 provider 配置。

| preset | parser / profile | source | 协议族 | API | 说明 |
|---|---|---|---|---|---|
| `ipinfo` | `jq` | `egress` | `egress_ip_family=ipv6`，`geolocation_family=ipv4` | `https://ipinfo.io/{ip}/json` | 显式 `{ip}` 查询（ipinfo.io 无 AAAA）；解析 `.loc`/`.city`，精度 5000，`timeout_ms=15000` |
| `beacondb` | `profile=ichnaea` | `connection` | `geolocation_family=ipv4` | `https://api.beacondb.net/v1/geolocate` | GeoClue2 Ichnaea 兼容接口；`timeout_ms=10000` |
| `positon` | `profile=ichnaea` | `connection` | `geolocation_family=ipv4` | `https://api.positon.xyz/v1/geolocate?key={positon}` | 需要 `[secrets].positon` 提供 `{positon}`；`timeout_ms=10000` |
| `reallyfreegeoip` | `jq` | `connection` | `geolocation_family=ipv4` | `https://reallyfreegeoip.org/json/` | 解析 `.latitude`/`.longitude`/`.city`，精度 5000；`timeout_ms=10000` |
| `gmaps` | `profile=gmaps` | `connection` | `geolocation_family=ipv4` | `https://www.googleapis.com/geolocation/v1/geolocate?key={gmaps}` | 需要 `[secrets].gmaps` 提供 `{gmaps}`；gmaps 原生解析；`timeout_ms=10000` |
| `ip-api-com` | `jq` | `connection` | `geolocation_family=ipv4` | `http://ip-api.com/json/` | DMS IpClient 接口；解析 `.lat`/`.lon`/`.city`，精度 5000；`timeout_ms=10000` |

所有预设均使用 `cache_ttl = 600`（即 `cache_ttl_secs = 600`）与 `negative_cache_ttl_secs = 60`。

说明：

- `gmaps`、`positon` 缺少对应 `[secrets]` 项时，与其他缺失模板变量一样在启动校验失败。
- `ipinfo` 的 `{ip}` 由 IP 选择层解析后填入；`source = "connection"` 的预设不得在 URL/body/headers 中使用 `{ip}`。
- 预设的显式覆盖必须覆盖 `name`、两个 family 字段、`priority`、`source` 等；仓库测试校验 `etc/ipclue/presets/` 目录与内置预设列表一致。

## 5. 添加自定义 provider

1. 选择解析方式：优先用 `profile`/原生 parser；否则写 jq filter，在本地用 `jq` 验证对样例响应的输出为单个对象且包含数字 `lat`/`lng`。
2. 写入配置 `[[providers]]`，指定 `priority`；把 secret 放进 `[secrets]`，不要在 filter 里引用 secret。
3. 运行 `ipclue --config <file> --validate-only` 验证字段、模板与 filter。
4. 如需新增内置 preset：在 `etc/ipclue/presets/<name>.toml` 加入文件，在 `src/config.rs` 的 `BUNDLED_PRESETS` 中登记，并更新本文件预设表与相关测试（见 [CONTRIBUTING](../CONTRIBUTING.md)）。
