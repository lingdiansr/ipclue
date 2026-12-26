# Changelog

格式基于 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，版本号遵循 [Semantic Versioning](https://semver.org/lang/zh-CN/)。

## [Unreleased]

## [0.3.5] - 2026-12-26

### Added

- 新增 Arch、Debian、RPM 与 Nix 发行版打包配方和构建脚本；Release 工作流自动构建并上传 `.pkg.tar.zst`、`.deb`、`.rpm` 及校验和。

## [0.3.4] - 2026-12-26

### Fixed

- resolve review findings across GeoClue, lifecycle, and release checks

## [0.3.3] - 2026-12-26

### Added

- 新增发版自动化：`cliff.toml` 与 `scripts/prepare_release.py` 按 Conventional Commits 生成新版本 Changelog 段落（并入 `[Unreleased]` 手工条目），`Prepare Release` 工作流开 Release PR；Release 工作流校验 tag/版本并从 `CHANGELOG.md` 提取 release body；PR Check 校验 Conventional Commits 格式。

### Changed

- 文档按主题拆分：`README.md` 收缩为入口；`docs/` 新增文档索引、架构与算法、D-Bus API、配置参考、Provider 与解析器、安全模型、部署与共存、测试与验收；`docs/design.md` 改为拆分后的索引。
- 新增 `CONTRIBUTING.md`、`SECURITY.md`、`CHANGELOG.md` 与可校验的 `docs/examples/` 配置样例；CI 校验所有示例配置，发布包包含完整文档与示例。

## [0.3.2] - 2026-12-26

### Changed

- 确定 egress 探测最终策略与默认值：默认超时提升到 5000ms，保持 ipify HTTPS 端点与按 family 的 3600s 成功缓存。
- 文档整理 preset 说明与 README/design 内容。

### Security

- 清理仓库中与特定主机相关的细节和内嵌 API key。

## [0.3.1] - 2026-12-26

### Added

- 随包分发内置 provider 预设（`ipinfo`、`beacondb`、`positon`、`reallyfreegeoip`、`gmaps`、`ip-api-com`），支持 `[[providers]]` 的 `preset` 展开与显式字段覆盖；预设同时通过 `include_str!` 编入二进制。

## [0.3.0] - 2026-12-25

### Added

- 拆分 `egress_ip_family`（获取出口 IP 地址）与 `geolocation_family`（获取 IP 地理位置），支持全局与 provider 级配置，并新增 `{egress_ip_family}` / `{geolocation_family}` 模板变量。

### Changed

- 默认 `[ip].source` 改为 `egress`，优先使用本机公网接口地址，找不到时才探测 egress endpoint。
- 配置字段 `preferred_family` / `family` 与模板变量 `{family}` 由 `egress_ip_family` / `geolocation_family` 取代（破坏性变更）。

## [0.2.0] - 2026-12-25

### Added

- `CreateClient`、按 peer 复用的 `GetClient` 与 `CreateClient`/`DeleteClient` 生命周期、peer 断连回收。
- `org.freedesktop.GeoClue2.Agent` 授权（`AuthorizeApp` / `MaxAccuracyLevel`）与 Flatpak cgroup 应用 ID 解析。
- `xdg-desktop-portal` 兼容；portal/Flatpak E2E 探针（`tests/e2e/`）与扩展的 D-Bus/provider 测试。

### Changed

- 移除 `jaq` 引擎选项及 `jq_engine` 配置；jq 解析仅使用外部 `jq ≥ 1.8.2`（破坏性变更）。

### Removed

- 未使用的 `UNSUPPORTED` 错误分类与 `jaq` 文档。

## [0.1.0] - 2026-12-25

### Added

- GeoClue2 兼容的 IP 定位服务库：`Manager` / `Client` / `Location` 对象、`ichnaea`/`gmaps`/外部 `jq` 解析器、provider 回退、缓存与超时。
- CLI 入口（`--config`、`--bus`、`--validate-only`）与 systemd/D-Bus 打包文件。
- provider 与 D-Bus 集成测试。
- GPL-3.0-or-later 许可证与 GitHub Actions CI/发布工作流。

[Unreleased]: https://github.com/lingdiansr/ipclue/compare/v0.3.5...HEAD
[0.3.5]: https://github.com/lingdiansr/ipclue/compare/v0.3.4...v0.3.5
[0.3.4]: https://github.com/lingdiansr/ipclue/compare/v0.3.3...v0.3.4
[0.3.3]: https://github.com/lingdiansr/ipclue/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/lingdiansr/ipclue/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/lingdiansr/ipclue/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/lingdiansr/ipclue/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/lingdiansr/ipclue/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/lingdiansr/ipclue/releases/tag/v0.1.0
