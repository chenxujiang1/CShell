# CShell

CShell 是使用 Rust 开发的原生 SSH、SFTP 与本地终端客户端，提供多标签终端、分屏、连接管理和文件传输。

**本源码版本为 `1.2.0`，构建编号 `12000`。** 公开发布状态以 GitHub Releases 为准，验证及构建状态以对应提交的 CI 为准。

主分支为 `main`。发布维护分支按系列命名，如 `release/1.0`、`release/1.1`、`release/1.2`；后续沿用 `release/<主版本>.<次版本>` 命名。版本标签使用完整版本号，如 `v1.0.0`。详见 [1.2 发布说明](docs/releases/v1.2.0.md)和[手动发布操作](docs/releases/v1.2.0-publish.md)。

## 获取程序

正式附件在 [GitHub Releases](https://github.com/chenxujiang1/CShell/releases) 发布。发布前的验证包可从对应提交的 CI 下载。请按设备架构选择：

| 设备 | 包名称 | 内容 |
| --- | --- | --- |
| Windows x64 | `CShell-trial-windows-x64.zip` | 桌面程序、后台服务、脚本工作进程 |
| Mac Apple Silicon（M 系列） | `CShell-trial-macos-arm64.zip` | `CShell.app`、首次使用说明 |
| Mac Intel | `CShell-trial-macos-x64.zip` | `CShell.app`、首次使用说明 |

Windows 和 Mac 双架构的包由完整 [CI 构建](https://github.com/chenxujiang1/CShell/actions/workflows/ci.yml)生成。进入全部检查通过的构建记录，在 **Artifacts** 中下载对应架构；任一前置门禁失败时，不生成可分发包。另有 [macOS personal trial 构建](https://github.com/chenxujiang1/CShell/actions/workflows/macos-trial.yml)供个人验证，该流程通过不代表完整 CI 通过。

下载 Actions 产物需要登录 GitHub；解压外层 artifact 后可以找到程序 ZIP 和对应的 `.sha256` 校验文件。Actions 产物保留 14 天，过期后需要重新构建。程序暂不提供自动更新。

包内 `build-info.json` 记录完整软件版本、构建编号、源码提交、工作区状态和三个程序的 SHA-256；CI 会从解压后的包再次核对。CI 分发要求源码工作区干净，本地修改版会明确标记，不能仅凭 HEAD 提交号当成该提交的正式产物。

## 首次运行

### Windows

1. 解压试用 ZIP 到可写目录，保留全部文件。
2. 确认 `CShell.exe`、`cshelld.exe` 和 `cshell-script-worker.exe` 位于同一目录。
3. 双击 `CShell.exe`。程序会按需启动后台服务，用户无需安装 Rust。

如果沿用此前带 `Start-Trial.cmd` 的本地试用目录，请保留启动器与原有 `data` 目录。新版也会在直接运行该目录的 EXE 时识别这个旧布局，沿用原配置与后台目录，不移动或合并数据库。旧布局的数据目录缺失或不可读时会报告错误，避免悄悄创建另一份空配置。

### macOS

1. 在“苹果菜单 → 关于本机”确认芯片类型，下载对应的 arm64 或 x64 包。
2. 解压 ZIP，将 `CShell.app` 拖入“应用程序”，从 Finder 打开。
3. 当前流水线生成的 Mac 包只有 ad-hoc 签名，**没有 Developer ID 签名或 Apple 公证**。如果系统阻止打开，请核对来源和 SHA-256，再按照 [Apple 官方说明](https://support.apple.com/102445)处理；请勿关闭 Gatekeeper 或全局降低安全设置。

Mac 构建运行器使用 macOS 15。更早系统的兼容性、不同硬件组合及浏览器下载后的首次启动体验仍需实际试用验证。

托管 Mac CI 的 Apple Paravirtual 虚拟 GPU 仅在显式授权后执行功能与资源验收，并报告全部回显延迟；这不代表真实 Mac 的性能验收。真实硬件仍须运行 `cargo xtask echo-latency-bench`，按原 P95/P99 阈值验收。

### 建立第一个 SSH 连接

1. 点击“新建 SSH”，填写主机、端口、用户名及认证方式，并保存配置。
2. 根据认证方式设置密码、私钥及口令，或配置可用的 SSH Agent。
3. 首次信任服务器前，通过可信渠道核对服务器 SHA-256 主机密钥指纹。
4. 连接后检查终端输入与显示，并使用非关键文件尝试 SFTP 上传、下载及取消。

连接会根据凭据的实际保存位置决定是否解锁 CShell 凭据库：系统存储和仅使用 Agent 的连接不要求解锁该库；目标服务器或跳板实际使用库内凭据时才解锁。旧库升级或存储索引需要重新验证时，可能要求一次解锁确认。创建库或切换保存位置不会自动迁移已有密码；库异常时也不会静默改用系统中的旧密码。

## 功能范围

- SSH 连接与配置管理；密码、私钥、Agent 和交互式认证。
- 主机密钥验证、凭据存储和主密码保护。
- 本地终端、多标签、分屏、搜索和会话日志。
- SFTP 文件浏览、上传下载与传输队列。
- 同步输入、批量任务和脚本工具；请先在测试目标上确认执行范围与结果。

1.2 本轮新增和完善：

- 本地终端类型下拉选择（PowerShell / CMD / WSL / Git Bash 等）及默认项记忆；支持向本地终端拖放文件并按目标 Shell 语法自动转义（CMD `%`/`!` 风险确认、WSL 网络共享路径检查、分屏落点固定）。
- 修复运行中偶发极度卡顿问题（渲染器异常恢复优先硬件 GPU、Windows AccessKit/UIA 节点缓存节流、回看光标重绘死循环、最小化窗口渲染跳过与后端本地会话清理锁解耦）。
- 修复工具栏「本地终端」与标签栏「新终端」右侧下拉选择按钮过小的问题，统一完整点击热区与视觉对齐。
- 改进 macOS 打包替换回滚与 Windows 快捷方式安装校验。

1.1 已有核心能力：

- Linux 基础资源面板和工具栏入口：打开采集一次，默认间隔 `0` 不自动刷新；不采集历史到本地磁盘。
- 受管理的 A → B 会话、A 上密钥认证及可选跳板复用；终端、上传和资源采集绑定实际会话。
- SFTP 终端拖放任务的暂停、取消、移除和安全失败项重试；原目录、原清单与成功项保留。
- 跳板标签悬停及终端上方身份栏展示实际 SSH 路线，上传和资源面板显示绑定目标。在终端手动执行 `ssh B` 不会切换 CShell 的文件或采集目标；要操作 B，请使用 CShell 建立受管理的 B 会话。
- 上传成功后，可从「上传任务」点击「在 SFTP 中打开目录」。面板自动收起后仍可重新打开任务记录；定位只复用原上传的 SSH 连接，连接已变化或目录不可访问时会提示，避免打开另一个服务器或目录。
- 中文输入、Ctrl+C、选词/整行/全选、滚动回看与焦点恢复；“帮助”下提供独立快捷键说明。

当前不提供 RDP、串口、TELNET、X11 转发或自动更新。Linux 在源码和 CI 中继续维护，本次提供的二进制包面向 Windows 与 Mac。

## 已知限制与更新

服务器重装或更换主机密钥后，连接会提示指纹变化，并展示旧、新指纹。通过服务器控制台或管理员核对后，点击“确认更新并连接”即可更新这台服务器的信任记录；取消会保留原记录。也可在“连接管理 → 主机密钥”中检查指纹更新。已吊销或 CA 托管的主机密钥仍需按管理员的信任策略处理。

本轮还修复了粘贴命令时反色高亮文字不可见或只显示一部分的问题，覆盖内置深色、浅色及自定义主题，以及当前屏幕和历史回看内容。

终端复制与日志回看：双击选择单词或数字，三击选择完整逻辑行；普通单击取消旧选区，`Shift＋单击` 扩展选区。默认在松开左键时复制，可在“终端 · 鼠标与剪贴板”关闭；高级设置可启用路径、URL 和 IP 地址的智能双击。

运行 `tail -f` 等持续输出命令时，向上滚动或选中文字会暂停视图跟随，后台仍接收输出。状态栏区分“跟随最新”和“回看中”，有新输出时显示提示；点击“返回最新”或在回看时按 `End` 恢复跟随，不发送回车。`Shift＋PageUp/PageDown` 翻页并保留一行重叠；Mac 默认支持 `⌘↑/↓` 翻页、`⌘⇧↓` 返回最新，可在鼠标与剪贴板设置中关闭。查找跳转后，可用“返回查找前位置”恢复阅读位置。历史保留量有限，重要日志请另行保存。

- 原生窗口的模拟设备丢失恢复测试不等同于真实显卡驱动故障验证。
- Mac 的 Finder 启动、系统授权提示、钥匙串及替换新包后的行为仍需要实机反馈。
- 发布状态以对应源码提交的完整 CI 为准；个人 Mac 试用构建不代表完整公开发布门禁已通过。
- 当前通过手动替换程序更新。先正常退出桌面与相关后台，再替换整个程序目录或 app；保留已有用户数据，勿在运行中覆盖程序文件。

## 反馈问题

请在 [GitHub Issues](https://github.com/chenxujiang1/CShell/issues)提交问题，尽量包含：

- 包内源码版本或构建记录链接，以及包的 SHA-256。
- 操作系统版本、CPU 架构、显示缩放比例；显示问题附 GPU 信息。
- 可重复的操作步骤、预期结果、实际结果及复现频率。
- 必要的截图或脱敏日志；连接问题可附服务端类型及认证方式。

**不要提交密码、私钥、私钥口令、验证码或未经脱敏的会话内容。**

## 从源码构建

需要仓库指定的 Rust 工具链及所在平台的 C/C++ 编译工具。macOS 需要 Xcode Command Line Tools；Windows 使用 MSVC 工具链及 Windows SDK。

```sh
cargo build --release --locked -p cshell-gui -p cshelld -p cshell-script-worker
```

运行 `target/release` 下的桌面程序，保持三个可执行文件在同一目录。开发检查使用：

```sh
cargo check --workspace --all-targets --all-features --locked
cargo test --workspace --tests --all-features --locked
```

构建和测试复用默认 `target`。Mac 打包脚本为 `.github/scripts/package-trial-macos.sh`，详细交付说明见 [TRIAL.md](TRIAL.md)。

## 许可

项目代码采用 **MIT OR Apache-2.0**，详见 [LICENSE-MIT](LICENSE-MIT) 与 [LICENSE-APACHE](LICENSE-APACHE)。第三方组件沿用各自许可；内嵌 Noto Sans SC 字体的许可位于 [OFL.txt](apps/desktop/assets/fonts/OFL.txt)，vendored 组件保留其原有许可文件。
