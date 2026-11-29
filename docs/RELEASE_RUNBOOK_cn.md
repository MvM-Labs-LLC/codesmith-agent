# CodeSmith 发布运行手册

本手册是发布 Rust crate、GitHub release 资产以及 `codesmith`
npm 包装器的权威依据。

当前打包说明：
- `codesmith-cli` 是唯一的面向最终用户的 crate；它交付 `codesmith`
  二进制（交互式 REPL + 无头子命令）以及 `codes` 启动器别名
  （`src/bin/codes.rs`，负责转交给 `codesmith`）。此前的 `codesmith-tui`
  伴随 crate 已在 0.10.0 中移除。

## 规范发布目标

- 面向最终用户的 crate：
  - `codesmith-cli`
- 从本工作区发布的支撑 crate（顺序与 `scripts/release/crates.sh` 一致，
  该列表由 `publish-crates.sh` 对照工作区成员强制校验，缺一即拒绝运行）：
  - `codesmith-secrets`
  - `codesmith-protocol`
  - `codesmith-mcp`
  - `codesmith-release`
  - `codesmith-config`
  - `codesmith-execpolicy`
  - `codesmith-hooks`
  - `codesmith-tools`
  - `codesmith-agent`
  - `codesmith-state`
  - `codesmith-extensions`
  - `codesmith-agent-runtime`
  - `codesmith-providers`
  - `codesmith-core`
  - `codesmith-app-server`
  - `codesmith-index`
  - `codesmith-tool-impls`

## 版本协调

- Rust crate 继承 [Cargo.toml](../Cargo.toml) 中的共享工作区版本。
- 内部路径依赖的版本应与共享工作区版本一致；一旦工作区版本变动，陈旧的旧版本锁定会成为发布阻塞项。
- npm 包装器的版本位于 [npm/codesmith/package.json](../npm/codesmith/package.json)。
- `codesmithBinaryVersion` 决定 npm 包装器下载哪个 GitHub release 二进制文件。
- 允许仅打包的 npm 发布：
  - 提升 npm 包版本
  - 保持 `codesmithBinaryVersion` 固定在之前已发布的 Rust 二进制版本上
  - 在 `npm publish` 之前重新运行 `npm pack` 冒烟检查

## 预检（Preflight）

打 tag 之前，在仓库根目录运行以下命令：

```bash
./scripts/release/check-versions.sh   # version drift between workspace, npm, lockfile
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo publish --dry-run --locked --allow-dirty -p codesmith-cli
./scripts/release/publish-crates.sh dry-run
```

`check-versions.sh` 也会在 CI 中于每次 push/PR 时运行
（`.github/workflows/ci.yml` 中的 `versions` 作业），因此
`Cargo.toml`、各 crate 清单、`npm/codesmith/package.json` 和
`Cargo.lock` 之间的漂移会在发布之前而不是发布之时被发现。

Linux 工作区测试和 Linux npm 包装器冒烟由 GitHub Actions 承载
（`.github/workflows/ci.yml` 中的 `test` 与 `npm-wrapper-smoke`，
在 `ubuntu-latest` 上与 macOS、Windows 一同运行）。此前它们在
Linux 上被跳过，指向一条并不运行的 CNB 镜像车道——见下文
"CNB Cool 镜像"一节。Linux 的 clippy 和 fmt 有独立的 GitHub
承载方：`lint` 作业在 `ubuntu-latest` 上运行。

所有 CI 车道都用 `rust-toolchain.toml` 钉住的工具链构建：
`dtolnay/rust-toolchain` 步骤只提供 rustup，后续每个 cargo/rustc
步骤由 rustup 解析该钉住版本（首次使用时自动安装），因此本地与
CI 的构建版本天然一致——详见该文件的头部注释。

`publish-crates.sh dry-run` 会对没有未发布工作区依赖的 crate 执行
完整的 `cargo publish --dry-run`，并对依赖工作区的 crate 执行打包
预检。这样既避免了 crates.io 尚未包含新工作区版本时产生的误报，
又能在发布前验证包内容。

对于 npm 包装器的验证，需构建交付的二进制文件并运行跨平台
冒烟测试工具。它会打包 npm 包装器、将其安装到一个干净的临时
项目中、通过 HTTP 提供本地 release 资产，并检查
`codesmith doctor --help` 和 `codesmith --help`。

```bash
cargo build --release --locked -p codesmith-cli
node scripts/release/npm-wrapper-smoke.js
```

设置 `CODESMITH_KEEP_SMOKE_DIR=1` 可以保留临时的打包/安装
目录以供检查。

若还要在本地演练 `npm run release:check`，请在启动服务器之前，
使用完整的资产矩阵夹具重新生成本地资产目录：

```bash
CODESMITH_PREPARE_ALL_ASSETS=1 node scripts/release/prepare-local-release-assets.js
cd npm/codesmith
CODESMITH_VERSION=X.Y.Z CODESMITH_RELEASE_BASE_URL=http://127.0.0.1:8123/ npm run release:check
```

将该次本地运行中 `CODESMITH_VERSION` 设置为你要验证的 npm
包版本。

npm 包装器冒烟的 Linux 腿在同一个 `npm-wrapper-smoke` 作业中运行
（PR 在 `ubuntu-latest` 上执行；push 额外加上 macOS 和 Windows）。

发布之后，证明 release 在两个 registry 中均可见：

```bash
./scripts/release/check-published.sh X.Y.Z
```

在该命令看到 npm 上的 `codesmith@X.Y.Z` 以及 crates.io 上每个
`codesmith-*` crate 都处于 `X.Y.Z` 之前，不要将 Rust 发布标记为
完成。对于少见的仅 npm 打包发布，需使用
`--allow-npm-binary-mismatch` 运行，并在 release 说明中明确声明
没有交付新的 Rust 二进制版本。

## 性能预算（bench dry-run → 转正执法）

`codesmith bench`（CI 道路：Linux，产物 `benchmark-report`）度量三条
用户路径——会话打开、回合首 token、session 检索（稳态索引查询）——
预算是源码常量（`crates/cli/src/bench.rs`；有意不可用 env 覆盖）。
执法目前是 **dry-run**：超预算会记录进 `report.json` 并打印，但绝不
让道路变红。

把预算转正为执法需要按序满足：

1. 至少两周的 `benchmark-report` 产物显示 Linux 道路上均值在可重复
   界限内稳定（cv ≤ 0.35）。
2. 预算以 **release** profile（`cargo run --release … -- bench`）重新
   定基线；已发布的常量旁的源码注释记录了 debug-profile 首次基线。
3. 把道路从 dry-run 翻转为执法的 PR 中有明确批准记录（仓库"新执法
   先 dry-run"规则）。
4. 转正后执行"先修后松"：变红的预算道路是发布阻断项，不是调松的
   理由——调松必须在同一 PR 中附书面回归说明。

## Rust Crates 发布

向 crates.io 发布 crate 是**手动的**——没有自动化的
`crates-publish` GitHub 工作流。操作者需在已配置 `cargo login`
的开发者工作站上运行 `scripts/release/` 中的辅助脚本。

1. 更新 [Cargo.toml](../Cargo.toml) 中的工作区版本。
2. 在本地运行 `./scripts/release/check-versions.sh` 和
   `./scripts/release/publish-crates.sh dry-run`；两者都必须干净通过。
3. 将发布打上 `vX.Y.Z` 的 tag（通常做法是把版本号提升推送到
   `main`，让 `auto-tag.yml` 创建 tag——关于 `RELEASE_TAG_PAT`
   的要求，见下文 npm 包装器发布一节）。
4. 按以下顺序使用 `./scripts/release/publish-crates.sh publish` 发布 crate：
   - `codesmith-secrets`
   - `codesmith-protocol`
   - `codesmith-mcp`
   - `codesmith-release`
   - `codesmith-config`
   - `codesmith-execpolicy`
   - `codesmith-hooks`
   - `codesmith-tools`
   - `codesmith-agent`
   - `codesmith-state`
   - `codesmith-extensions`
   - `codesmith-agent-runtime`
   - `codesmith-providers`
   - `codesmith-core`
   - `codesmith-app-server`
   - `codesmith-index`
   - `codesmith-tool-impls`
   - `codesmith-cli`
5. 等待每个已发布的 crate 版本出现在 crates.io 上，再发布其依赖者。

发布辅助脚本对重复运行是幂等的：已发布的 crate 版本会被跳过。

## GitHub Release 资产

`.github/workflows/release.yml` 构建以下二进制文件：

- `codesmith-linux-x64`
- `codesmith-linux-arm64`
- `codesmith-linux-riscv64`
- `codesmith-macos-x64`
- `codesmith-macos-arm64`
- `codesmith-windows-x64.exe`

release 作业还会上传 `codesmith-artifacts-sha256.txt`。npm 安装器和
发布验证脚本都依赖该校验和清单。

npm 包装器的资产清单（`npm/codesmith/scripts/artifacts.js` 的
`ASSET_MATRIX`）是这六个二进制加一个额外项：`codesmith.bat`——随
`codesmith-windows-x64.exe` 一起发布、但从不作为二进制安装的 Windows
启动器。没有任何 release workflow 构建它，安装器也从不下载它，但
`prepublishOnly` 把它列为必需项——release 必须先带上该文件及其在
`codesmith-artifacts-sha256.txt` 中的一行，`npm publish` 才能通过。目前只有
`scripts/release/prepare-local-release-assets.js` 会生成它（只要待准备的
资产里有 `codesmith-windows-x64.exe`，它就写出启动器及其清单行）；发布 npm
包装器的人需要自己生成并上传它。

## npm 包装器发布

**npm publish 步骤是手动的。** `release.yml` 不运行
`npm publish`，因为 npm 账户在每次发布时都要求 2FA OTP，而且尚未
配置可绕过 2FA 的自动化 token。GitHub Release 流程完全自动
化；只有 npm 包装器的发布需要开发者在装有 `npm login` 和身份验证
器应用的工作站上执行。

### 步骤

1. 将 [npm/codesmith/package.json](../npm/codesmith/package.json) 中的 npm 包版本设置为与工作区 `Cargo.toml` 一致。CI 的版本漂移守卫会在打 tag 之前发现不匹配。
2. 将 `codesmithBinaryVersion` 设置为应提供二进制文件的 GitHub release tag。
3. 将版本号提升推送到 `main`。`auto-tag.yml` 会创建对应的 `vX.Y.Z` tag，`release.yml` 会构建二进制矩阵并起草 GitHub Release。
4. **等待 GitHub Release 完成**，包含全部签名 release 资产以及 `codesmith-artifacts-sha256.txt`。npm 的 `prepublishOnly` 钩子（`scripts/verify-release-assets.js`）要求每个资产都必须存在——包括 workflow 并不构建的 `codesmith.bat`（见上文"GitHub Release 资产"一节）。
5. 在开发者机器上手动发布 npm 包装器：

```bash
cd npm/codesmith
npm publish --access public
# (you will be prompted for the npm OTP from your authenticator)
```

### 为什么不自动化？

- `release.yml` 旧的 `publish-npm` 作业使用 `secrets.NPM_TOKEN`，但 npm 默认启用 2FA 的策略意味着发布 token 必须是启用了"Bypass 2FA for token authentication"的自动化 token，或者是账户级关闭 2FA 的状态。这两种我们都没有配置。
- 独立的 `publish-npm.yml` 和 `crates-publish.yml` 工作流已被移除；没有残留的闲置自动化管线。未来如果转向 npm Trusted Publishing（OIDC），届时会重新引入一个专用工作流。

### 如果之后修复了 token

要重新启用自动发布：配置一个启用了"Bypass 2FA for token authentication"的 npm 自动化 token（或通过 OIDC 设置 npm Trusted Publishing），将相应的 secret 存储到仓库中，并向 `release.yml`（或一个专用工作流）重新添加 `publish-npm` 作业，同时撤销本节的"手动"表述。

## CNB Cool 镜像

没有 `Sync to CNB` 工作流：`CNB_GIT_TOKEN` secret 未配置，
镜像推送无法运行。`cnb.cool/codesmith.net/codesmith` 上的副本
可能缺失或已过期——从它安装不会看到新的发布，
发布 tag 之后也没有镜像可供验证。如需手动更新，或者将来恢复镜像：

```bash
git remote add cnb https://cnb.cool/codesmith.net/codesmith.git
git push cnb <ref>   # 例如 main 或 vX.Y.Z
```

## 恢复与回滚

- Crate 部分发布：
  - 重新运行 `./scripts/release/publish-crates.sh publish`
  - 已发布的 crate 版本会被跳过
- GitHub 资产缺失或校验和清单不完整：
  - 修复 `.github/workflows/release.yml`
  - 在 `npm publish` 之前重新打 tag 或上传修正后的资产
- 仅 npm 打包问题：
  - 仅提升 npm 包版本
  - 保持 `codesmithBinaryVersion` 指向最后一个已知良好的 Rust 发布
  - 重新打包并重新发布包装器
- 一次错误的 npm 发布无法被覆盖：
  - 发布一个修正了元数据或安装逻辑的新 npm 版本
