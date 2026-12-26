# 部署与共存

## 1. 安装内容

发布 tarball 与仓库文件对应关系：

| 仓库路径 | 发布 tarball 路径 | 安装位置 |
|---|---|---|
| `target/release/ipclue` | `bin/ipclue` | `/usr/bin/ipclue` |
| `etc/ipclue/config.toml` | `etc/ipclue/config.toml` | `/etc/ipclue/config.toml` |
| `etc/ipclue/presets/*.toml` | `etc/ipclue/presets/*.toml` | `/etc/ipclue/presets/`（查看/复制/覆盖用；内置预设已编入二进制） |
| `etc/systemd/ipclue.service` | `etc/systemd/ipclue.service` | `/etc/systemd/system/ipclue.service` |
| `dbus/org.freedesktop.GeoClue2.conf` | `dbus/org.freedesktop.GeoClue2.conf` | `/usr/share/dbus-1/system.d/org.freedesktop.GeoClue2.conf` |
| `dbus/org.freedesktop.GeoClue2.service` | `dbus/org.freedesktop.GeoClue2.service` | `/usr/share/dbus-1/system-services/org.freedesktop.GeoClue2.service` |

发行版包（Arch `.pkg.tar.zst`、Debian `.deb`、RPM、Nix flake/module）的构建配方与包内路径见 [发行版打包](packaging.md)。发行版包把服务单元安装到 `/usr/lib/systemd/system/ipclue.service`，其余配置与 D-Bus 文件路径与下表一致。

## 2. 安装步骤

以下命令以 root 执行，在仓库 checkout 中直接使用 `target/release/ipclue`；若使用发布 tarball，把命令中的该路径替换为解包目录下的 `bin/ipclue`。

```bash
# 1. 创建静态系统用户/组（不是 DynamicUser）
useradd --system --user-group --no-create-home --shell /usr/sbin/nologin ipclue

# 2. 安装二进制与配置（主配置含密钥，仅 root 和 ipclue 组可读）
install -Dm755 target/release/ipclue /usr/bin/ipclue
install -D -o root -g ipclue -m 0640 etc/ipclue/config.toml /etc/ipclue/config.toml
install -d /etc/ipclue/presets
install -m644 etc/ipclue/presets/*.toml /etc/ipclue/presets/

# 3. 安装 systemd 与 D-Bus 文件
install -Dm644 etc/systemd/ipclue.service /etc/systemd/system/ipclue.service
install -Dm644 dbus/org.freedesktop.GeoClue2.conf /usr/share/dbus-1/system.d/org.freedesktop.GeoClue2.conf
install -Dm644 dbus/org.freedesktop.GeoClue2.service /usr/share/dbus-1/system-services/org.freedesktop.GeoClue2.service

# 4. 校验配置与运行时依赖（jq >= 1.8.2）
/usr/bin/ipclue --config /etc/ipclue/config.toml --validate-only

# 5. 启用服务
systemctl daemon-reload
systemctl enable --now ipclue.service
```

已有部署升级时不要重新执行上面的主配置 `install` 命令，它会覆盖现有配置；也不要把主配置的权限直接留在 0644。先补组并收紧现有文件权限：

```bash
getent group ipclue >/dev/null || groupadd --system ipclue
chmod 0600 /etc/ipclue/config.toml
chown root:ipclue /etc/ipclue/config.toml
chmod 0640 /etc/ipclue/config.toml
```

如果旧配置曾以 0644 安装且写入了真实密钥，请轮换所有可能已经暴露的 provider 密钥与令牌。

`etc/ipclue/config.toml` 中 `[secrets]` 与 provider 预设含占位值；部署前按实际 provider 修改配置，并按 [配置参考](configuration.md) 设置 `allowed_uids`、`allowed_desktop_ids` 与 `[agent].allowed_ids`。

## 3. 服务单元与 D-Bus 策略

- 服务单元 `ipclue.service` 使用 `ExecStart=/usr/bin/ipclue --config /etc/ipclue/config.toml --bus system`，`User=ipclue`、`Group=ipclue`，并施加 `NoNewPrivileges`、`ProtectSystem=strict`、`ProtectHome=yes`、`PrivateTmp=yes`、`MemoryMax=64M`、`CPUQuota=10%`、`RestrictAddressFamilies`、`ReadOnlyPaths=/etc/ipclue`、`Restart=on-failure`。详见仓库 `etc/systemd/ipclue.service` 与 [安全模型](security.md)。
- D-Bus 策略 `/usr/share/dbus-1/system.d/org.freedesktop.GeoClue2.conf` 允许 root 和 `ipclue` 占用服务名 `org.freedesktop.GeoClue2`，默认上下文允许访问 `org.freedesktop.GeoClue2`；同时允许 `root`/`ipclue` 向 `/org/freedesktop/GeoClue2/Agent` 发送 `org.freedesktop.GeoClue2.Agent` 与 `Properties` 调用。服务名称唯一占用。
- `dbus/org.freedesktop.GeoClue2.service` 是 D-Bus activation 文件，`User=ipclue`、`SystemdService=ipclue.service`。

## 4. 与原 GeoClue 共存

- 替换系统 `geoclue.service` 时二者不能同时占用 `org.freedesktop.GeoClue2`，必须明确只启用其中一个。

```bash
systemctl disable --now geoclue.service
systemctl mask geoclue.service   # 防止被其他单元重新拉起
# 再启用 ipclue.service
```

- 若需要完整 GeoClue 行为，更推荐先用 GeoClue + 本地 Ichnaea 适配层；`ipclue` 面向希望完全控制 IP 定位链路、且接受其能力边界的场景。
- 本服务只处理 IP 定位，因此高精度定位请求会退化到城市级；`AvailableAccuracyLevel` 按 IP 能力报告。
- 受信任客户端（`allowed_desktop_ids` 或 `allow_all_desktop_ids = true`）跳过 `AuthorizeApp`，但仍受该 UID 已注册 Agent 的 `MaxAccuracyLevel` 约束；非受信任客户端需要同 UID 已注册且被 `[agent].allowed_ids` 允许的 Agent 同意。
- Flatpak 应用通过 `xdg-desktop-portal` 使用位置（portal 负责应用权限与提示）；Flatpak 应用直连系统总线时，从 `/proc/<pid>/cgroup` 解析应用 ID，优先于客户端设置的 `DesktopId`。
- 示例配置默认将 `xdg-desktop-portal` 列入受信任列表。ipclue 不导出 `org.freedesktop.portal.Location`，也不实现 portal 权限存储。

## 5. 验证

- 配置与 jq 依赖：`/usr/bin/ipclue --config /etc/ipclue/config.toml --validate-only`。
- 服务状态与日志：`systemctl status ipclue.service`、`journalctl -u ipclue.service`。
- D-Bus 对象：`busctl --system introspect org.freedesktop.GeoClue2 /org/freedesktop/GeoClue2/Manager`。
- 客户端验收流程（DMS、portal/Flatpak）见 [测试与验收 §7](testing.md#7-端到端验收清单)。

## 6. 卸载与回退

1. `systemctl disable --now ipclue.service`。
2. 删除 `/etc/systemd/system/ipclue.service`、`/usr/share/dbus-1/system.d/org.freedesktop.GeoClue2.conf`、`/usr/share/dbus-1/system-services/org.freedesktop.GeoClue2.service` 与 `/usr/bin/ipclue`，执行 `systemctl daemon-reload`。
3. 恢复原 GeoClue：`systemctl unmask geoclue.service && systemctl enable --now geoclue.service`。
4. 配置与过滤文件不自动删除用户数据；按需手动清理 `/etc/ipclue/` 与 `ipclue` 用户/组。
