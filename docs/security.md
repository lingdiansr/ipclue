# 安全模型

本文覆盖 `ipclue` 的威胁模型、`jq` 进程边界、资源上限、secret 与日志约束，以及部署时的 systemd 加固。漏洞报告渠道见 [SECURITY.md](../SECURITY.md)。

## 1. 威胁模型

- 配置文件与 filter 由 root 控制，但 API 响应是不可信输入。
- `jq` 表达式本身不执行 shell、不写文件、不直接发网络请求；但其计算可能耗尽 CPU/内存，`env`/`$__loc__`、`input`/`inputs`、模块路径可能泄露进程环境或本地文件。
- `jq` 是 C 实现，存在解析器/VM 漏洞面，必须使用 ≥ 1.8.2（服务启动时执行 `jq --version` 检查）并持续更新发行版包；它可能被计算炸弹耗尽资源，不能在 D-Bus 线程内同步执行。
- 服务进程本身以静态低权限用户运行，仅暴露配置读取路径。

## 2. 硬性要求

1. **进程边界**：`ichnaea` 与 `gmaps` 两种原生解析器都在 Rust 进程内执行，不启动子进程；`jq` 模式必须运行在独立、可 kill 的子进程。超时 kill 整个进程组。
2. **启动方式**：外部 `jq` 用 `Command::new("jq")` + 参数数组，不经 shell；`filter_file` 通过 `-f <file>`，内联 `filter` 作为 `--` 后的独立 argv；响应 JSON 只从 stdin 输入。禁止把响应/URL/secret 拼入 filter 源码；启动时执行有界语法检查（退出码 3 视为非法 filter 并判配置失败，退出码 5 允许，其余非成功退出码判配置失败）。
3. **环境与目录**：`env_clear()`，只设置必要 `PATH` 或使用绝对路径；`HOME=/nonexistent`；用每次调用由 `mkdtemp` 创建的私有空临时目录（0500 权限）作为 `-L`，显式替换 jq 默认模块搜索路径（`JQ_LIBRARY_PATH` 不是从环境读取的，不能作为隔离手段）；cwd 置为 `/`；子进程无配置目录读权限。
4. **JSON 预校验**：把 body 交给 `jq` 前先用 `serde_json` 解析为单个文档，限制 `max_body_bytes`（默认 256 KiB）和默认递归深度（128），拒绝尾部拼接的多个 JSON 值；避免 jq 流式 `input`/`inputs` 读取到额外输入。
5. **资源上限**：受控响应大小（默认 256 KiB）、输出上限（默认 16 KiB）、wall-clock 超时（默认 `timeout_ms`）；设置 `RLIMIT_CPU`、`RLIMIT_AS`、`RLIMIT_NOFILE`；systemd 层再设 `MemoryMax`、`CPUQuota`。
6. **服务隔离**：`ipclue.service` 使用静态低权限用户/组 `ipclue`（`User=ipclue`、`Group=ipclue`，不使用 `DynamicUser`）、`NoNewPrivileges=yes`、`ProtectSystem=strict`、`ProtectHome=yes`、`PrivateTmp=yes`；仅暴露配置读取路径。
7. **结果校验**：`jq` 非零退出、无输出、多输出、输出非对象、越界/NaN 均视为 provider 失败；不信任 filter 降低限制。

## 3. filter 文件与配置

- 配置文件与 jq filter 文件由 root 持有；主配置包含 `[secrets]`，安装为 `root:ipclue`、`0640`，服务以静态低权限账户 `ipclue`（systemd `User=ipclue`/`Group=ipclue`）读取。
- `filter_file` 必须是配置中声明的绝对路径、root 拥有的普通文件，不可被 group/other 写且 world-readable（0644 风格），启动时检查所有者与权限；不允许运行时按请求变量选择 filter 文件。
- `filter` 与 `filter_file` 互斥；filter 仅用于 `parser = "jq"`。
- 模板变量仅允许 `{ip}`、`{egress_ip_family}`、`{geolocation_family}` 和 `[secrets]` 中声明的名称；未知变量启动时报错（旧 `{family}` 也不再接受）。

## 4. secrets 与日志

- secret 值不能为空且不得包含 CR/LF/NUL；名称不得使用保留名。
- `{name}` 可用于 `url`、headers 和 `body` 的模板插值；URL 插值必须做 URL 组件编码，JSON body 插值必须做 JSON 字符串转义，headers 按原值使用（控制字符限制见前）。
- secret 不进入 `jq` 子进程环境。
- 日志、错误和 `jq` 子进程环境中不得出现 secret 值；provider 连接错误的 URL query/userinfo 与 egress 端点 query/fragment/userinfo 会脱敏；日志不得包含完整响应体。
- 原生 gmaps/Ichnaea 响应中的错误对象只输出固定错误前缀、白名单 `status` 和数值 HTTP 状态码；`message`、未知字段和任意嵌套值不写入错误、日志或负缓存。provider 错误在写入负缓存和记录日志前统一按配置的 secret 值脱敏；`jq` 运行时失败不回显 stderr。

## 5. D-Bus 与授权

授权矩阵见 [D-Bus API](dbus-api.md#21-授权规则)。要点：

- 若 `[service].allowed_uids` 非空，`Start`/`Stop`/`DeleteClient`/`AddAgent` 校验调用者 UID；`Start`/`Stop`/`DeleteClient` 还要求调用者就是创建该 Client 的同一 D-Bus peer。
- `Client` 属性仅允许创建该 Client 且 UID 允许的同一 D-Bus peer 读写；`Location` 属性仅允许其所属 Client 的创建 peer 读取。非 owner 的 `Get`/`Set` 返回 `AccessDenied`，`GetAll` 返回空字典。
- 属性变化 `PropertiesChanged` 与 `LocationUpdated` 均只向 owner 单播，不向系统总线广播；`EmitsChangedSignal=false` 是禁止 zbus 自动广播的隐私例外，详见 [D-Bus API](dbus-api.md#2-client)。
- `DesktopId` 检查本身不是调用者身份边界；受信任列表用于 DMS/portal 等已知客户端，其他客户端需 Agent 同意。
- Flatpak 应用不能通过 `AddAgent` 注册 Agent；Flatpak 应用直连系统总线时由 cgroup 解析应用 ID。
- D-Bus 系统策略文件允许 root 和 `ipclue` 占用服务名，并允许向 `/org/freedesktop/GeoClue2/Agent` 发送 `org.freedesktop.GeoClue2.Agent` 与 `Properties` 调用。

## 6. systemd 加固

`etc/systemd/ipclue.service` 设置：

```ini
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
```

部署前创建静态系统用户/组 `ipclue`，不使用 `DynamicUser`；详见 [部署与共存](deployment.md)。
