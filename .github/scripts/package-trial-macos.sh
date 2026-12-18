#!/usr/bin/env bash
# Run on a native macOS builder after building all three release executables.
set -euo pipefail

if [[ $# -ne 2 ]]; then
    echo "Usage: bash $0 <repository-relative-binary-directory> <arm64|x64>" >&2
    exit 1
fi
if [[ $(uname -s) != Darwin ]]; then
    echo 'macOS packaging requires a native macOS builder.' >&2
    exit 1
fi
case "$2" in
    arm64) architecture=arm64 ;;
    x64) architecture=x86_64 ;;
    *) echo 'Expected arm64 or x64.' >&2; exit 1 ;;
esac

repository=$(cd -- "$(dirname -- "$0")/../.." && pwd -P)
binary_directory=$(cd -- "$repository/$1" && pwd -P)
case "$binary_directory/" in
    "$repository/"*) ;;
    *) echo 'The binary directory must stay inside the repository.' >&2; exit 1 ;;
esac
for executable in cshell-gui cshelld cshell-script-worker; do
    test -x "$binary_directory/$executable"
    lipo "$binary_directory/$executable" -verify_arch "$architecture"
done
# Never overwrite an application while its desktop or companion is running.
if pgrep -x CShell >/dev/null || pgrep -x cshelld >/dev/null || pgrep -x cshell-script-worker >/dev/null; then
    echo 'Exit CShell and its companion normally before updating the trial app.' >&2
    exit 1
fi
commit=$(git -C "$repository" rev-parse HEAD)
[[ $commit =~ ^[0-9a-f]{40}$ ]]
source_dirty=false
source_status=$(git -C "$repository" status --porcelain --untracked-files=normal)
if [[ -n $source_status ]]; then source_dirty=true; fi
source_label="$commit"
if [[ $source_dirty == true ]]; then source_label="$commit (modified workspace)"; fi
metadata_tool="$repository/.github/scripts/trial_metadata.py"
version_info=$(python3 -B "$metadata_tool" version --repository "$repository")
version=$(python3 -c 'import json, sys; print(json.loads(sys.argv[1])["software_version"])' "$version_info")
build_number=$(python3 -c 'import json, sys; print(json.loads(sys.argv[1])["build_number"])' "$version_info")
python3 -B "$metadata_tool" check-binaries --repository "$repository" --platform "macos-$2" --binary-directory "$binary_directory" --source-names
output_directory="$repository/artifacts/ui-refresh-20261015/bin"
platform_directory="$output_directory/macos-$2"
archive_name="CShell-trial-macos-$2.zip"
archive="$output_directory/$archive_name"
mkdir -p "$platform_directory"
[[ $(cd -- "$platform_directory" && pwd -P) == "$platform_directory" ]] || {
    echo 'Refusing a redirected trial output directory.' >&2
    exit 1
}
staging_directory=$(mktemp -d "$platform_directory/.CShell.app.staging.XXXXXX")
published=false
cleanup() {
    if [[ $published != true && -d "$staging_directory/previous" ]]; then
        echo "Incomplete rollback. Preserving recovery files in $staging_directory" >&2
        return
    fi
    rm -rf "$staging_directory"
}
trap cleanup EXIT
staged_app="$staging_directory/CShell.app"
staged_metadata_path="$staging_directory/build-info.json"
staged_archive="$staging_directory/$archive_name"
staged_sha256="$staging_directory/$archive_name.sha256"
mkdir -p "$staged_app/Contents/MacOS" "$staged_app/Contents/Resources/Licenses"
install -m 644 "$repository/apps/desktop/assets/icons/cshell.icns" "$staged_app/Contents/Resources/cshell.icns"
install -m 644 "$repository/apps/desktop/assets/fonts/OFL.txt" "$staged_app/Contents/Resources/Licenses/NotoSansSC-OFL.txt"
install -m 644 "$repository/LICENSE-MIT" "$staged_app/Contents/Resources/Licenses/LICENSE-MIT"
install -m 644 "$repository/LICENSE-APACHE" "$staged_app/Contents/Resources/Licenses/LICENSE-APACHE"
install -m 755 "$binary_directory/cshell-gui" "$staged_app/Contents/MacOS/CShell"
install -m 755 "$binary_directory/cshelld" "$staged_app/Contents/MacOS/cshelld"
install -m 755 "$binary_directory/cshell-script-worker" "$staged_app/Contents/MacOS/cshell-script-worker"
python3 - "$staged_app/Contents/Info.plist" "$version_info" "$commit" "$source_dirty" <<'PY'
import json, plistlib, sys
version = json.loads(sys.argv[2])
with open(sys.argv[1], "wb") as output:
    plistlib.dump({
        "CFBundleDevelopmentRegion": "en",
        "CFBundleExecutable": "CShell",
        "CFBundleIdentifier": "io.github.chenxujiang1.cshell",
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleIconFile": "cshell.icns",
        "CFBundleName": "CShell",
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": version["mac_short_version"],
        "CFBundleVersion": version["mac_bundle_version"],
        "CShellVersion": version["software_version"],
        "CShellSourceDirty": sys.argv[4] == "true",
        "CShellSourceCommit": sys.argv[3],
        "NSHighResolutionCapable": True,
    }, output)
PY
plutil -lint "$staged_app/Contents/Info.plist"
cat > "$staged_app/Contents/Resources/README-first-run.txt" <<EOF
CShell — macOS $2
软件版本：$version
构建编号：$build_number
源码版本：$source_label

1. 解压后将 CShell.app 拖入“应用程序”，再双击打开。后台程序已包含在 app 内。
2. 本包只有本地 ad-hoc 签名，没有 Developer ID 签名或 Apple 公证。
   若系统阻止打开，请核对下载来源与 SHA-256，并按 Apple 的说明处理：
   https://support.apple.com/102445
   请勿关闭系统 Gatekeeper 或全局降低安全设置。
3. 新建 SSH 连接，保存配置和凭据；先通过可信渠道核对服务器 SHA256 指纹。
4. 建议先使用测试服务器和非关键文件。更新前请正常退出程序及其后台。
5. 反馈请附源码版本、芯片类型、macOS 版本、复现步骤和脱敏日志；不要发送密码、私钥或验证码。

请在 Apple Silicon 上选择 arm64 包，在 Intel 上选择 x64 包。

本次更新：
- 工具栏资源入口提供 Linux 基础指标；默认只采集一次、间隔 0 不自动刷新。
- 支持受管理的 A → B 会话及可选跳板复用，终端、上传和资源采集绑定实际会话。
- SFTP 拖放失败任务可检查并确认重试；保留成功项、原清单和原目录，同名文件不覆盖。
- 原连接失效、清单过期或发布结果不确定时，先核对远端后重新选择上传；ZMODEM 不提供直接重试。
- 服务器重装或主机密钥变化时，展示旧、新指纹；核实后可“确认更新并连接”。取消保留原信任记录。
- 修复粘贴命令时反色高亮文字不可见或只显示一部分的问题。
- 支持向本地终端拖放文件并按目标 Shell 语法自动转义；修复运行中偶发卡顿与本地终端下拉按钮热区过小问题。
- 更新程序前正常退出旧版，保留原有用户数据；替换 app 不需要重新创建连接配置。

日志回看与复制：
- 双击选择单词或数字，三击整行；普通单击取消旧选区，Shift+单击扩展。
- tail -f 持续输出时，向上滚动或选择文字会暂停视图跟随，后台继续接收。
- 有新输出时显示提示；点击“返回最新”恢复跟随，不需要发送回车。
- Shift+PageUp/PageDown 或 ⌘↑/↓ 翻页，⌘⇧↓ 返回最新；Mac 快捷键可在鼠标与剪贴板设置中关闭。
- 查找后可点击“返回查找前位置”。历史有保留上限，重要日志请另存。
EOF
# The companion stays beside CFBundleExecutable to match start_companion_daemon.
# Sign nested executable first, then the bundle; this is not Developer ID signing.
codesign --force --sign - "$staged_app/Contents/MacOS/cshelld"
codesign --force --sign - "$staged_app/Contents/MacOS/cshell-script-worker"
codesign --force --sign - --identifier io.github.chenxujiang1.cshell "$staged_app"
codesign --verify --deep --strict --verbose=2 "$staged_app"
clean_arguments=()
if [[ ${GITHUB_ACTIONS:-} == true ]]; then clean_arguments+=(--require-clean); fi
python3 -B "$metadata_tool" create --repository "$repository" --platform "macos-$2" --binary-directory "$staged_app/Contents/MacOS" --metadata "$staged_metadata_path" ${clean_arguments[@]+"${clean_arguments[@]}"}
python3 -B "$metadata_tool" verify --repository "$repository" --platform "macos-$2" --binary-directory "$staged_app/Contents/MacOS" --metadata "$staged_metadata_path" ${clean_arguments[@]+"${clean_arguments[@]}"}
ditto -c -k --sequesterRsrc --keepParent "$staged_app" "$staged_archive"
# Keep the opening instructions readable before Gatekeeper permits app launch.
zip -j "$staged_archive" "$staged_app/Contents/Resources/README-first-run.txt" "$staged_metadata_path"
(
    cd -- "$staging_directory"
    shasum -a 256 "$archive_name" > "$staged_sha256"
)
# Only replace canonical artifacts after all staging, signing, and verification succeeded.
if pgrep -x CShell >/dev/null || pgrep -x cshelld >/dev/null || pgrep -x cshell-script-worker >/dev/null; then
    echo 'CShell started during packaging. Leaving the existing trial untouched.' >&2
    exit 1
fi
python3 -B "$repository/.github/scripts/publish_macos_trial.py" "$staging_directory"
published=true
echo "Trial archive: $archive"
