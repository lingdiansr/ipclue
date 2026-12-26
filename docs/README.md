# ipclue 文档索引

`ipclue` 是一个 GeoClue2 兼容的 IP 定位服务。文档按主题拆分，行为契约以各参考文档为准。

| 文档 | 内容 | 主要读者 |
|---|---|---|
| [架构与算法](architecture.md) | 范围与兼容性定义、组件结构、刷新/缓存/回退算法、IP 选择与双协议族模型 | 开发者、评审者 |
| [D-Bus API](dbus-api.md) | Manager / Client / Agent / Location 对象、方法、属性、信号、授权矩阵、错误模型 | 客户端集成者、开发者 |
| [配置参考](configuration.md) | 配置文件字段、默认值、约束、模板变量、secrets、CLI 参数 | 部署者、用户 |
| [Provider 与解析器](providers.md) | 原生解析器、jq 输出契约、内置预设、添加 provider | 用户、贡献者 |
| [安全模型](security.md) | 威胁模型、jq 进程边界、资源上限、secret 处理与日志脱敏 | 部署者、安全评审 |
| [部署与共存](deployment.md) | 安装步骤、systemd/D-Bus 配置、与原 GeoClue 共存、回退 | 部署者、打包者 |
| [发行版打包](packaging.md) | Arch/Debian/RPM/Nix 配方、Release 产物、本地构建 | 打包者、维护者 |
| [测试与验收](testing.md) | 测试布局、运行命令、E2E 探针、验收 checklist | 贡献者 |
| [配置示例](examples/) | 可直接通过 `--validate-only` 的配置样例 | 用户 |

阅读路径：

- **只想用**：根目录 [README](../README.md) → [配置参考](configuration.md) → [配置示例](examples/) → [部署与共存](deployment.md) → [发行版打包](packaging.md)。
- **接入客户端**：→ [D-Bus API](dbus-api.md)。
- **改代码**：→ [架构与算法](architecture.md) → [Provider 与解析器](providers.md) → [测试与验收](testing.md) → [CONTRIBUTING](../CONTRIBUTING.md)。
- **审安全**：→ [安全模型](security.md)。

其他仓库文档：

- [CHANGELOG](../CHANGELOG.md)：版本变更与破坏性配置变更。
- [CONTRIBUTING](../CONTRIBUTING.md)：开发环境、测试、提交规范、发版流程、新增 preset 与文档同步要求。
- [SECURITY](../SECURITY.md)：漏洞报告渠道与支持版本。

发版流程（Conventional Commits → `Prepare Release` 生成 Changelog/版本 PR → 打 tag 发布）见 [CONTRIBUTING §发版流程](../CONTRIBUTING.md#发版流程)。
