# ipclue

`ipclue` 是一个用 Rust 编写的 **GeoClue2 兼容的 IP 定位服务**。它占用系统总线名称 `org.freedesktop.GeoClue2`，只实现 IP 定位源，并通过配置化 HTTP provider + 外部 `jq` 表达式（要求 `jq ≥ 1.8.2`）接入任意返回位置信息的 JSON API。

## 状态

当前实现已包含：

- `ichnaea` / `gmaps` / 外部 `jq` 解析，以及任意 JSON API 配置；内置 provider 预设（`ipinfo`、`beacondb`、`positon`、`reallyfreegeoip`、`gmaps`、`ip-api-com`）随包分发；
- IP 选择：`egress`（默认，本机公网地址优先）与 `connection`，并拆分 `egress_ip_family`（获取出口 IP 地址）与 `geolocation_family`（获取 IP 地理位置）；
- HTTP provider 回退、缓存、负缓存、single-flight 与 stale 回退；
- GeoClue2 `Manager` / `Client` / `Location` D-Bus 服务、`GetClient` 按 peer 复用与 `CreateClient`/`DeleteClient`、peer 断连回收、Agent 授权；
- `xdg-desktop-portal` 兼容与 Flatpak cgroup 应用 ID 解析；
- systemd 与 D-Bus 配置示例。

## 目标与非目标

- 目标：对 DMS、`xdg-desktop-portal`、桌面天气/夜间模式等普通 GeoClue2 客户端提供可用的 IP 定位；只做 IP 定位，能力边界明确；支持任意 HTTP JSON API；明确区分获取出口 IP 地址与获取 IP 地理位置的协议族；安全默认（root 掌管配置、jq 子进程隔离、响应数值与大小校验）；不修改 GeoClue 源码。
- 非目标：不在 ipclue 内实现 `org.freedesktop.portal.Location` 接口或 portal 权限存储（由 `xdg-desktop-portal` 处理）；不内置脚本语言解释器（复杂逻辑使用由 root 管理的 `jq`）。

## 快速开始

```bash
cargo build --release
./target/release/ipclue --config etc/ipclue/config.toml --validate-only
./target/release/ipclue --config etc/ipclue/config.toml --bus session
cargo test
```

`--bus system`（默认）使用系统总线并占用 `org.freedesktop.GeoClue2`，需先停用原 `geoclue.service`；`--bus session` 用于隔离测试。安装步骤见 [部署与共存](docs/deployment.md)。

## 文档

| 文档 | 内容 |
|---|---|
| [docs/README.md](docs/README.md) | 文档索引与阅读路径 |
| [架构与算法](docs/architecture.md) | 范围、组件、刷新/缓存/回退算法、IP 选择与双协议族模型 |
| [D-Bus API](docs/dbus-api.md) | Manager / Client / Agent / Location 对象、授权矩阵、错误模型 |
| [配置参考](docs/configuration.md) | 全部配置字段、默认值、约束、模板变量、CLI 参数 |
| [Provider 与解析器](docs/providers.md) | 原生解析器、jq 输出契约、内置预设 |
| [安全模型](docs/security.md) | 威胁模型、jq 进程边界、资源上限、secret 与日志约束 |
| [部署与共存](docs/deployment.md) | systemd/D-Bus 安装、与原 GeoClue 共存、卸载回退 |
| [发行版打包](docs/packaging.md) | Arch/Debian/RPM/Nix 配方、Release 产物、本地构建 |
| [测试与验收](docs/testing.md) | 测试布局、检查命令、E2E 探针、验收清单 |
| [配置示例](docs/examples/) | 可直接通过 `--validate-only` 的配置样例 |

其他： [CHANGELOG](CHANGELOG.md) · [CONTRIBUTING](CONTRIBUTING.md) · [SECURITY](SECURITY.md)

## 许可证

GPL-3.0-or-later，见 [LICENSE](LICENSE)。
