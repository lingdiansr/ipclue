# 安全策略

## 支持版本

当前维护最新发布的 `0.3.x` 版本；更早的 `0.1.x`/`0.2.x` 不再接收安全修复。请升级到最新 release。

## 报告漏洞

请通过 GitHub 仓库的 **Security → Report a vulnerability** 私下报告：<https://github.com/lingdiansr/ipclue/security/advisories/new>。

不要在公开 issue 中披露未修复的漏洞、secret 值或可直接利用的 PoC。报告请包含：受影响版本、配置与最小复现、期望与实际行为、影响面（本地提权/信息泄露/拒绝服务/D-Bus 授权绕过等）。维护者会先确认收到并评估范围，修复后再与报告者协调公开时间。

## 范围

重点关注的组件与边界：

- 外部 `jq` 子进程隔离、资源上限与 filter 处理（见 [docs/security.md](docs/security.md)）。
- 配置与 `filter_file` 权限/IPC 校验，以及 secret 在日志、错误、`jq` 环境中的泄漏。
- D-Bus 授权：`allowed_uids`、`allowed_desktop_ids`、Client owner 校验、Agent `AuthorizeApp`/`MaxAccuracyLevel`、Flatpak cgroup 身份解析。
- HTTP provider 的响应解析、重定向/响应体限制、协议族强制。
- systemd 单元与 D-Bus policy 的最小权限。

不在范围内：上游 `jq` 或系统库本身的漏洞（请报告给对应项目，同时可同步给我们以调整最低版本）；仅影响 `--bus session` 且需要本地同用户权限的调试场景；第三方 provider API 的行为。

## 安全模型

威胁模型、实现约束与部署加固见 [docs/security.md](docs/security.md) 与 [docs/deployment.md](docs/deployment.md)。
