# 测试与验收

## 1. 环境依赖

- Rust toolchain：由 `rust-toolchain.toml` 固定（当前 `1.100.0`，含 rustfmt、clippy）。
- 外部 `jq` ≥ 1.8.2（jq 解析器与 `--validate-only` 需要）。
- `dbus-run-session`（D-Bus 集成测试自行用其启动隔离的总线）。
- Python 3 + PyGObject（`gi`）仅 `tests/e2e/portal_probe.py` 需要；`tests/e2e/mock_provider.py` 仅用标准库。

## 2. 本地检查命令

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked

# 校验随包配置与文档示例
for f in etc/ipclue/config.toml docs/examples/*.toml; do
  ./target/release/ipclue --config "$f" --validate-only
done

# 校验 Cargo.toml 版本与最新已发布 CHANGELOG 段落一致
cargo_version="$(grep -m1 '^version = ' Cargo.toml | sed -E 's/^version = "([^"]+)"/\1/')"
python3 scripts/extract_changelog.py "v$cargo_version" > /dev/null
```

CI（`.github/workflows/ci.yml`）执行同样的顺序：安装 `jq 1.8.2` 与 `dbus`，然后 fmt、clippy、test、release build，校验 `etc/ipclue/config.toml` 与 `docs/examples/*.toml`，运行 `tests/test_*.py`（含打包模板静态检查），并校验 `Cargo.toml` 版本与 `CHANGELOG.md` 最新已发布段落一致；PR 还会运行 `.github/workflows/pr-checker.yml` 校验 Conventional Commits。发版流程见 [CONTRIBUTING](../CONTRIBUTING.md#发版流程)。

## 3. 测试布局

| 路径 | 覆盖 |
|---|---|
| `src/config.rs` 等模块内 `#[cfg(test)]` | 配置解析/校验、模板、解析器、缓存与错误分支的单元测试 |
| `tests/provider.rs` | mock HTTP：provider 回退、缓存/负缓存、single-flight、stale、jq、超时、响应上限、协议族 |
| `tests/dbus.rs` | `dbus-run-session` 隔离的 D-Bus 集成测试：对象、授权、Agent、portal 流程、Introspect、共享刷新、peer 回收 |
| `tests/common/mod.rs` | mock HTTP server 测试工具（请求记录、延迟、原始响应） |
| `tests/e2e/mock_provider.py` | 本地 mock provider：`--bind`（默认 `127.0.0.1`）、`--port`（默认 `18080`）、`--file`（默认同目录 `geolocate.json`） |
| `tests/e2e/portal_probe.py` | 从主机会话或 Flatpak 调用 `org.freedesktop.portal.Location.Start`，等待 `Response` 与 `LocationUpdated`，校验 vardict 含 `Latitude`/`Longitude`/`Accuracy` |
| `tests/e2e/geolocate.json` | mock provider 返回的 Ichnaea 响应样例 |
| `tests/test_release.py` / `tests/test_packaging.py` | 发版脚本/workflow 条件与打包模板、脚本语法、source tarball 布局检查 |

E2E 探针用法：

```bash
# 本地 mock provider（配合指向 http://127.0.0.1:18080/geolocate.json 的 ipclue provider）
python3 tests/e2e/mock_provider.py --port 18080

# portal 探针：在已启用 xdg-desktop-portal Location 后端且后端使用 ipclue 的会话中运行
python3 tests/e2e/portal_probe.py
```

`portal_probe.py` 输出 `sandboxed=`、`response=0`、`session=` 与经纬度/精度；等待 `Response` 最多 120 秒，等待 `LocationUpdated` 的时限由脚本内部计时器控制。

## 4. 单元测试范围

- 配置解析：未知字段/未知模板变量/非法 family/非法 jq 语法/同时设置 filter 与 filter_file/secret 缺失/模板注入拒绝；`profile`/parser 冲突检查；`preset` 展开、显式覆盖、未知 preset 报错，并校验 `etc/ipclue/presets/` 目录与内置预设列表一致。
- 原生 `ichnaea`/`gmaps` 解析器：标准响应、缺少 `accuracy`、额外字段、错误对象（`{"error":{...}}`）、缺失 `location`、非数字/越界/空响应；错误摘要仅保留白名单 `status` 和数值状态码，确认不会启动 jq 子进程。
- `jq` 解析器（外部 `jq`）：ipinfo `loc` split/tonumber、vore 字符串坐标、gmaps/ipwho.is 样例；缺字段、非数字、越界、空响应、非 JSON、尾部拼接多 JSON、超深 JSON、多输出/非对象输出。
- profile 覆盖：`ichnaea`/`gmaps` 默认 `POST`、body、`Content-Type`；显式字段覆盖默认值；profile/parser 冲突拒绝。
- IP 选择与协议族拆分：本机公网快捷路径（私网、CGNAT、ULA、loopback、特殊保留地址与 ignored pattern 排除，协议族不跨族回退）；`auto` 在冷/热探测缓存存在时仍优先全部本机公网候选，无候选再按 IPv4→IPv6 使用缓存或探测；“获取出口 IP 地址”（`egress_ip_family`）与“获取 IP 地理位置”（`geolocation_family`）独立配置/继承/覆盖及 IPv6 出口 + IPv4 HTTP 组合；egress 探测 IPv4/IPv6 endpoint 强制族。
- 缓存：TTL、负缓存、provider 回退、single-flight、stale 上限。
- 校验与错误分类：每个错误分支有确定结果。

## 5. D-Bus 集成测试

- 在隔离的 `dbus-run-session`/测试总线启动服务，检查 `Introspect` 暴露的接口、签名和属性权限；`Timestamp` 为 `(tt)`，未知海拔/速度/航向使用标准未知值，未定义 `RequestedAccuracyLevel` 返回 `InvalidArgs` 且不改原值。
- `GetClient` 对同一 peer 复用 Client，`CreateClient` 每次返回新路径；三个客户端分别受 owner 约束，其他 peer 的 `Start`/`Stop`/`DeleteClient` 返回 `AccessDenied`；同 UID 非 owner 的 Client/Location 属性 `Get`/`Set` 被拒绝、`GetAll` 为空，属性变化和 `LocationUpdated` 信号仅单播给 owner；peer 断开后 Client/Location 对象回收且 `InUse` 回到 false。
- `GetClient` + 设置 `DesktopId` + `Start` 后收到 `LocationUpdated`，Location 属性可读；`Stop` 后 Active 为 false；已 active 时再次 `Start` 幂等成功。
- 不允许的 DesktopId 且无 Agent 时 `Start` 返回错误；配置 `allowed_uids` 后非允许 UID 的 `Start`/`Stop`/`DeleteClient`/`AddAgent` 与属性读写返回 `AccessDenied` 且不删除客户端对象。
- Agent：`AddAgent` 白名单校验；`MaxAccuracyLevel` 使用标准枚举，低于城市级（含 `0`/`COUNTRY`）对受信任客户端也拒绝 `Start`；非受信任客户端收到 `AuthorizeApp` 参数与城市级上限后的请求精度，拒绝/超时/断开后行为符合 [D-Bus API](dbus-api.md)；超时后清除 pending 可重试。
- 模拟 `xdg-desktop-portal`：同一连接 `GetClient` 复用同一 Client，设置 `DesktopId="xdg-desktop-portal"`/阈值后 `Start`，收到 `LocationUpdated` 且可读 Location 属性；重复 `GetClient`/`Start` 幂等；断开连接后 Client 回收。
- 多个客户端共享刷新结果；`TimeThreshold`/`DistanceThreshold` 行为可观察。
- 用本地 mock HTTP server 返回 ipinfo/ichnaea/gmaps 数据，校验请求方法/body/Content-Type 与解析结果，验证不依赖外部网络。

## 6. 安全测试

- 恶意/死循环 filter（如递归定义、超大 `range`、超大字符串）在超时内被 kill，服务仍可响应其他客户端。
- filter 中 `env` 看不到源进程 secret；因为预校验为单个 JSON 文档，`input`/`inputs` 无额外输入可读；`-L` 空目录与 `ProtectSystem` 阻止模块路径读取本地文件。
- 超大响应、慢响应、错误 TLS、重定向循环均在限制内失败；启动时低版本 jq 被拒绝。
- 日志和错误不含 secret、Authorization 头、provider URL query/userinfo、egress 端点 query/fragment/userinfo 或完整响应体；原生解析器 2xx/非 2xx 错误、jq 运行时错误和负缓存命中均覆盖密钥回显场景。

## 7. 端到端验收清单

1. 停用原 `geoclue.service`，启动 `ipclue.service`。
2. 配置 provider：
   - `ipinfo`，`source = "egress"`（或 `"connection"`），`egress_ip_family = "ipv6"`、`geolocation_family = "ipv4"`（ipinfo.io 没有 AAAA）；
   - 解析 `.loc` 得到与响应一致的有效经纬度。
3. 用 DMS 验证 `location.getState` 返回有效经纬度，日志无 QML/服务错误。
4. 用 IPv4/IPv6 切换、清空/无效响应和不可达 provider 验证回退与缓存行为。
