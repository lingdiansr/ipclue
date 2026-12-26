# ipclue 设计文档（已拆分）

原 `design.md` 的契约内容已按主题拆分，行为契约以拆分后的文档为准：

- [架构与算法](architecture.md)：范围与兼容性定义、组件结构、对象/刷新流程、刷新与缓存算法、IP 选择与双协议族模型。
- [D-Bus API](dbus-api.md)：Manager / Client / Agent / Location 对象、授权矩阵、portal/Flatpak 行为、错误模型。
- [配置参考](configuration.md)：全部配置字段、默认值、约束、模板变量与 secrets、CLI 参数。
- [Provider 与解析器](providers.md)：原生解析器、jq 输出契约、内置预设、添加 provider。
- [安全模型](security.md)：威胁模型、jq 进程边界、资源上限、secret 与日志约束。
- [部署与共存](deployment.md)：安装步骤、systemd/D-Bus 配置、与原 GeoClue 共存、卸载回退。
- [测试与验收](testing.md)：测试布局、检查命令、E2E 探针、验收清单。

文档索引见 [docs/README.md](README.md)。
