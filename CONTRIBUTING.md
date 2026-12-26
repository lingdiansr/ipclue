# 贡献指南

## 开发环境

- Rust：由 `rust-toolchain.toml` 固定（当前 `1.100.0`，含 `rustfmt` 与 `clippy`）。
- 外部 `jq` ≥ 1.8.2：jq 解析器和 `--validate-only` 需要；CI 从 jqlang 官方 release 安装并校验 SHA-256。运行 jq 的子进程使用清理后的环境（`PATH=/usr/bin:/bin`），本地安装到 `/usr/bin/jq` 最省事。
- `dbus-run-session`：D-Bus 集成测试会自行在隔离会话总线上拉起服务；Debian/Ubuntu 安装 `dbus`。
- Python 3 + PyGObject（`gi`）：仅 `tests/e2e/portal_probe.py` 需要。
- `git-cliff` 2.14.2：仅本地运行 `scripts/prepare_release.py` 时需要（`cargo install git-cliff --version 2.14.2 --locked` 或从官方 release 下载并校验 sha512）；`Prepare Release` 工作流会安装同一版本。

## 检查命令

提交前运行与 CI 相同的检查：

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked

for f in etc/ipclue/config.toml docs/examples/*.toml; do
  ./target/release/ipclue --config "$f" --validate-only
done

# 校验 Cargo.toml 版本与最新已发布 CHANGELOG 段落一致
cargo_version="$(grep -m1 '^version = ' Cargo.toml | sed -E 's/^version = "([^"]+)"/\1/')"
python3 scripts/extract_changelog.py "v$cargo_version" > /dev/null
```

测试布局与各层覆盖见 [docs/testing.md](docs/testing.md)。涉及 UI/门户/Flatpak 的行为变化，应在描述中附上 E2E 探针结果；涉及配置字段、D-Bus 接口或错误名的变化必须同步更新对应文档与示例。

## 提交与 PR 规范

- PR 标题与每个非 merge 提交的首行必须遵循 [Conventional Commits](https://www.conventionalcommits.org/)：
  - 允许类型：`feat`、`fix`、`docs`、`style`、`refactor`、`perf`、`test`、`build`、`ci`、`chore`、`security`、`revert`（另允许 GitHub 自动生成的 `Revert "..."`）。
  - 格式：`<type>(<scope>)?(!)?: <description>`。
  - 破坏性变更使用 `!`（如 `feat!: 移除旧字段`）或在提交正文写 `BREAKING CHANGE: <说明>`；同步在提交正文说明迁移方式。
- `.github/workflows/pr-checker.yml` 校验 PR 标题和非 merge 提交；merge commit 不检查，但 PR 合并后进入历史的提交仍需合规。
- Release PR 的标题固定为 `chore(release): prepare vX.Y.Z`（脚本生成）。
- `feat:` 进入 Changelog 的 `Added`，`fix:` 进入 `Fixed`，`security:` 进入 `Security`，`docs:`/`perf:`/`refactor:` 进入 `Changed`；`chore:`/`ci:`/`build:`/`test:`/`style:` 不进入 release notes（`chore(release)` 与 `chore(deps)` 始终跳过），其他类型归入 `Changed`，破坏性提交带 `**破坏性变更：**` 前缀。

## 发版流程

1. 确认 `main` 工作树干净、CI 通过，且 `Cargo.toml` 版本与 `CHANGELOG.md` 最新已发布版本一致。
2. 运行 `Prepare Release` 工作流（GitHub Actions → Run workflow，输入 `0.3.3` 这类版本号，不带 `v`），或本地执行同一脚本：
   ```bash
   python3 scripts/prepare_release.py 0.3.3
   ```
   脚本在 `vX.Y.Z` 最新 tag 到 `HEAD` 的提交上运行 `git-cliff`（配置见 `cliff.toml`），生成新的 `## [X.Y.Z] - 日期` 段落，把现有 `## [Unreleased]` 的手工条目并入并清空它，更新底部 compare 链接，最后更新 `Cargo.toml` 与 `Cargo.lock` 版本号。脚本拒绝：工作树有未提交改动、已有同名 tag、版本不高于基线 tag、`Cargo.toml` 与基线 tag 不一致、生成的 release notes 为空。
3. 工作流用 `peter-evans/create-pull-request@v8` 创建或更新分支 `release/vX.Y.Z` 的 Release PR（标题 `chore(release): prepare vX.Y.Z`）。
4. Review Release PR：可以人工润色自动生成的条目或补充上下文字段，但不要修改已发布版本的旧段落。
5. 合并后，在合并提交上创建并推送 tag：
   ```bash
   git tag v0.3.3 <merge-commit>
   git push origin v0.3.3
   ```
   `Release` 工作流会校验 tag 格式、tag 与 `Cargo.toml` 版本一致，并用 `scripts/extract_changelog.py` 从 `CHANGELOG.md` 提取 `## [X.Y.Z]` 段落（附带 `**Full Changelog**` compare 链接）写入 release body（`body_path`）。

说明：

- Keep a Changelog 的 `## [Unreleased]` 仅用于发版前补充无法由提交标题覆盖的人工条目；发版脚本会把它并入新版本并清空。普通 PR 不需要直接编辑 `CHANGELOG.md`。
- Release PR 默认使用 `RELEASE_PR_TOKEN`（若配置：拥有 `contents` 与 `pull-requests` write 权限的 PAT），未配置时回退 `GITHUB_TOKEN`。使用 `GITHUB_TOKEN` 创建 PR 时 GitHub 不会自动触发 CI/PR Check（且需仓库允许 Actions 创建 PR），请手动对 PR 分支运行检查，或配置 `RELEASE_PR_TOKEN`。

## 修改文档

- `README.md` 只保留入口信息（简介、状态、快速开始、文档索引、许可证）；参考内容写入 `docs/` 对应主题，避免多处重复。
- 文档索引：[docs/README.md](docs/README.md)。拆分对应关系：
  - 行为/算法 → `docs/architecture.md`
  - D-Bus 接口、授权、错误 → `docs/dbus-api.md`
  - 配置字段/默认值/约束 → `docs/configuration.md`
  - 解析器/预设 → `docs/providers.md`
  - 安全约束 → `docs/security.md`
  - 安装/共存 → `docs/deployment.md`
  - 测试/验收 → `docs/testing.md`
- 修改配置字段或默认值时，同时更新 `docs/configuration.md` 的参考表和相应示例；示例应能通过 `--validate-only`。
- 文档语言与正文一致使用中文；命令、字段名、D-Bus 成员名保持原样。

## 新增内置 provider 预设

1. 在 `etc/ipclue/presets/<name>.toml` 添加预设；字段与普通 `[[providers]]` 条目一致，注意显式写明 `name`、`parser`/`profile`、`url`、协议族与超时/缓存。
2. 在 `src/config.rs` 的 `BUNDLED_PRESETS` 中登记 `(name, include_str!("../etc/ipclue/presets/<name>.toml"))`。
3. 更新 `docs/providers.md` 的预设表与 [CHANGELOG.md](CHANGELOG.md) 的 Unreleased 段（若需要额外人工说明）。
4. 运行测试确认 `etc/ipclue/presets/` 目录与内置列表一致，并用一份引用新预设的配置执行 `--validate-only`（需要 `[secrets]` 的预设同时验证缺失时报 `CONFIG_INVALID`、提供后通过）。

## 发行版打包

- 配方位置：`packaging/{arch,debian,rpm}/`、Nix `flake.nix` 与 `nix/`；说明见 [docs/packaging.md](docs/packaging.md)。
- 打包模板使用 `@VERSION@` 占位符，Release 工作流从 tag 注入版本；不要手工在模板里写死版本号。
- 本地验证：
  ```bash
  python3 -m unittest discover -s tests -p 'test_*.py'
  packaging/scripts/build-arch.sh 0.3.4 dist
  packaging/scripts/build-deb.sh 0.3.4 dist
  packaging/scripts/build-rpm.sh 0.3.4 dist
  nix build .#packages.x86_64-linux.ipclue
  ```
- 修改包内文件列表、systemd/D-Bus 安装路径或依赖时，同步更新 `docs/packaging.md`、`packaging/` 模板与 `tests/test_packaging.py`。

## 安全相关

- 不要提交 API key、主机名、个人路径等敏感信息；示例与预设中的 secret 使用占位值。
- 修改 jq 隔离、模板插值、D-Bus 授权、secret 脱敏或当日志涉及响应体时，同步更新 `docs/security.md` 与 `docs/testing.md` 的安全测试清单；漏洞请按 [SECURITY.md](SECURITY.md) 私下报告。
