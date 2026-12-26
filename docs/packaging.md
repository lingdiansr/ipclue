# 发行版打包

仓库提供 Arch、Debian、RPM 与 Nix 打包配方，Release 工作流在 tag 发布时自动构建并上传对应产物。

## 1. 打包格式

| 发行版 | 配方与脚本 | 归档产物 |
|---|---|---|
| Arch Linux | `packaging/arch/PKGBUILD.in`、`packaging/arch/ipclue.install`、`packaging/scripts/build-arch.sh` | `ipclue-<version>-1-x86_64.pkg.tar.zst` |
| Debian / Ubuntu | `packaging/debian/`、`packaging/scripts/build-deb.sh` | `ipclue_<version>-1_amd64.deb` |
| Fedora / RHEL / openSUSE | `packaging/rpm/ipclue.spec.in`、`packaging/scripts/build-rpm.sh` | `ipclue-<version>-1.x86_64.rpm` |
| Nix / NixOS | `flake.nix`、`nix/package.nix`、`nix/module.nix` | Nix derivation（不生成独立 release 资产） |

## 2. 包内容

所有发行版包使用相同的安装路径：

| 路径 | 说明 |
|---|---|
| `/usr/bin/ipclue` | 服务二进制 |
| `/etc/ipclue/config.toml` | 主配置（conffile / `%config(noreplace)`，`0640 root:ipclue`） |
| `/etc/ipclue/presets/*.toml` | 内置预设的参考副本 |
| `/usr/lib/systemd/system/ipclue.service` | systemd 服务单元 |
| `/usr/lib/sysusers.d/ipclue.conf` | `ipclue` 系统用户/组 |
| `/usr/share/dbus-1/system.d/org.freedesktop.GeoClue2.conf` | D-Bus 策略 |
| `/usr/share/dbus-1/system-services/org.freedesktop.GeoClue2.service` | D-Bus activation |

运行时依赖包含 `jq >= 1.8.2`、systemd 与 D-Bus。包声明与发行版原 GeoClue 包冲突（Arch `geoclue`、Debian `geoclue-2.0`、RPM `geoclue2`），安装前需先移除原包。

安装后不会自动启用服务；与手工部署一致，需先停用/屏蔽原 `geoclue.service`（若存在），再执行：

```bash
systemctl daemon-reload
systemctl enable --now ipclue.service
/usr/bin/ipclue --config /etc/ipclue/config.toml --validate-only
```

## 3. 版本注入

打包模板不硬编码版本：`PKGBUILD.in`、`debian/changelog.in` 与 `ipclue.spec.in` 使用 `@VERSION@` 占位符；Release CI 从 tag 注入版本号。Nix derivation 直接读取 `Cargo.toml` 的 `package.version`。

## 4. 本地构建

脚本会从当前工作树生成 `ipclue-<version>.tar.gz`，再调用对应发行版工具：

```bash
packaging/scripts/build-arch.sh 0.3.4 dist
packaging/scripts/build-deb.sh 0.3.4 dist
packaging/scripts/build-rpm.sh 0.3.4 dist
```

Nix：

```bash
nix build .#packages.x86_64-linux.ipclue
nix eval .#nixosModules.default
```

Nix 包在构建时把 `src/parser/jq.rs` 中的 `jq` 查找替换为 Nix store 中的 jq 路径，因为 ipclue 子进程使用固定的 `PATH=/usr/bin:/bin`。NixOS 模块提供 `services.ipclue.enable`、`services.ipclue.package` 与 `services.ipclue.configFile`，并在启用时默认关闭 `services.geoclue2`。

## 5. GitHub Release 产物

tag 触发 `.github/workflows/release.yml` 后并行构建并上传：

- source/binary tarball 与 `.sha256`
- Arch `.pkg.tar.zst`
- Debian `.deb`
- RPM `.rpm`

所有包文件在发布前生成同名 `.sha256`。Nix 仅做 `nix build` 与模块求值验证，不附加独立产物。
