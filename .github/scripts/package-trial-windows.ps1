param(
    [Parameter(Mandatory = $true)]
    [string]$BinaryDirectory,
    [string]$PythonExecutable = 'python'
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$repository = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))
$candidateBinaryPath = if ([System.IO.Path]::IsPathRooted($BinaryDirectory)) {
    $BinaryDirectory
} else {
    Join-Path $repository $BinaryDirectory
}
$binaryPath = [System.IO.Path]::GetFullPath($candidateBinaryPath)
$repositoryPrefix = $repository.TrimEnd([System.IO.Path]::DirectorySeparatorChar) + [System.IO.Path]::DirectorySeparatorChar
if (-not $binaryPath.StartsWith($repositoryPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
    throw 'The binary directory must stay inside the repository.'
}

$outputDirectory = Join-Path $repository 'artifacts\ui-refresh-20261015\bin'
$outputPrefix = [System.IO.Path]::GetFullPath($outputDirectory).TrimEnd([System.IO.Path]::DirectorySeparatorChar) + [System.IO.Path]::DirectorySeparatorChar
$runningTrial = Get-Process -Name 'CShell', 'cshell-gui', 'cshelld', 'cshell-script-worker' -ErrorAction SilentlyContinue |
    Where-Object {
        try {
            $_.Path -and [System.IO.Path]::GetFullPath($_.Path).StartsWith($outputPrefix, [System.StringComparison]::OrdinalIgnoreCase)
        } catch {
            $false
        }
    }
if ($runningTrial) {
    throw 'Exit CShell and its companion processes in artifacts/ui-refresh-20261015/bin before updating the trial package.'
}

$gui = Join-Path $binaryPath 'cshell-gui.exe'
$daemon = Join-Path $binaryPath 'cshelld.exe'
$worker = Join-Path $binaryPath 'cshell-script-worker.exe'
foreach ($binary in @($gui, $daemon, $worker)) {
    if (-not (Test-Path -LiteralPath $binary -PathType Leaf)) {
        throw "Missing trial binary: $binary"
    }
}

$commit = (& git -C $repository rev-parse HEAD).Trim()
if ($LASTEXITCODE -ne 0 -or $commit -notmatch '^[0-9a-f]{40}$') {
    throw 'Unable to identify the source commit for the trial archive.'
}
$sourceStatus = @(& git -C $repository status --porcelain --untracked-files=normal)
if ($LASTEXITCODE -ne 0) { throw 'Unable to inspect the trial source state.' }
if ($sourceStatus.Count -gt 0) { $commit += ' (modified workspace)' }

$metadataTool = Join-Path $repository '.github\scripts\trial_metadata.py'
$versionJson = & $PythonExecutable -B $metadataTool version --repository $repository
if ($LASTEXITCODE -ne 0) { throw 'Unable to identify workspace version metadata.' }
$versionInfo = $versionJson | ConvertFrom-Json
$version = $versionInfo.software_version
$guiVersion = (Get-Item -LiteralPath $gui).VersionInfo
$fixedVersion = "$($guiVersion.ProductMajorPart).$($guiVersion.ProductMinorPart).$($guiVersion.ProductBuildPart).$($guiVersion.ProductPrivatePart)"
if ($guiVersion.ProductVersion -ne $version -or $fixedVersion -ne ($versionInfo.windows_version -join '.') -or $guiVersion.IsPreRelease -ne $versionInfo.windows_prerelease) {
    throw 'The desktop binary version does not match Cargo.toml; rebuild before packaging.'
}

New-Item -ItemType Directory -Force -Path $outputDirectory | Out-Null
$metadataPath = Join-Path $outputDirectory 'build-info-windows-x64.json'
$metadataArguments = @('-B', $metadataTool, 'create', '--repository', $repository, '--platform', 'windows-x64', '--binary-directory', $binaryPath, '--metadata', $metadataPath, '--source-names')
if ($env:GITHUB_ACTIONS -eq 'true') { $metadataArguments += '--require-clean' }
& $PythonExecutable @metadataArguments
if ($LASTEXITCODE -ne 0) { throw 'Trial component version/source verification failed.' }
$archiveName = 'CShell-trial-windows-x64.zip'
$archivePath = Join-Path $outputDirectory $archiveName

Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem
$stream = [System.IO.File]::Open($archivePath, [System.IO.FileMode]::Create)
try {
    $archive = [System.IO.Compression.ZipArchive]::new(
        $stream,
        [System.IO.Compression.ZipArchiveMode]::Create,
        $false,
        [System.Text.Encoding]::UTF8
    )
    try {
        [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
            $archive, $gui, 'CShell.exe', [System.IO.Compression.CompressionLevel]::Optimal
        ) | Out-Null
        [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
            $archive, $daemon, 'cshelld.exe', [System.IO.Compression.CompressionLevel]::Optimal
        ) | Out-Null
        [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
            $archive, $worker, 'cshell-script-worker.exe', [System.IO.Compression.CompressionLevel]::Optimal
        ) | Out-Null
        [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
            $archive, $metadataPath, 'build-info.json', [System.IO.Compression.CompressionLevel]::Optimal
        ) | Out-Null
        foreach ($license in @(
            @('LICENSE-MIT', 'Licenses/LICENSE-MIT'),
            @('LICENSE-APACHE', 'Licenses/LICENSE-APACHE'),
            @('apps/desktop/assets/fonts/OFL.txt', 'Licenses/NotoSansSC-OFL.txt')
        )) {
            [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
                $archive, (Join-Path $repository $license[0]), $license[1], [System.IO.Compression.CompressionLevel]::Optimal
            ) | Out-Null
        }

        $instructions = @(
            'CShell — Windows x64'
            "软件版本：$version"
            "构建编号：$($versionInfo.build_number)"
            "源码版本：$commit"
            ''
            '1. 解压整个 ZIP，保持 CShell.exe、cshelld.exe 和 cshell-script-worker.exe 在同一目录。'
            '2. 双击 CShell.exe。桌面程序会自行启动后台服务。'
            '3. 点击左侧“＋ 新建 SSH”，填写名称、主机、端口、用户名及认证方式，然后保存连接配置。'
            '4. 如使用密码或加密私钥，请在保存连接配置后单独保存凭据。首次连接前，通过可信渠道核对服务器 SHA256 指纹，再确认导入主机密钥。'
            '5. 点击左侧已保存连接旁的“连接”进入终端。'
            ''
            '本次更新：'
            '- 工具栏资源入口提供 Linux 基础指标；默认只采集一次、间隔 0 不自动刷新。'
            '- 支持受管理的 A → B 会话及可选跳板复用，终端、上传和资源采集绑定实际会话。'
            '- SFTP 拖放失败任务可检查并确认重试；保留成功项、原清单和原目录，同名文件不覆盖。'
            '- 原连接失效、清单过期或发布结果不确定时，先核对远端后重新选择上传；ZMODEM 不提供直接重试。'
            '- 服务器重装或主机密钥变化时，展示旧、新指纹；核实后可“确认更新并连接”。取消保留原信任记录。'
            '- 修复粘贴命令时反色高亮文字不可见或只显示一部分的问题。'
            '- 支持向本地终端拖放文件并按目标 Shell 语法自动转义（支持 PowerShell / CMD / WSL / POSIX）。'
            '- 修复运行中偶发极度卡顿问题（渲染器恢复策略、Windows UIA/AccessKit 节流、回看重绘死循环与后台会话清理锁）。'
            '- 修复工具栏「本地终端」与标签栏「新终端」右侧下拉选择按钮过小的问题。'
            ''
            '日志回看与复制：'
            '- 双击选择单词或数字，三击整行；普通单击取消旧选区，Shift+单击扩展。'
            '- tail -f 持续输出时，向上滚动或选择文字会暂停视图跟随，后台继续接收。'
            '- 有新输出时显示提示；点击“返回最新”恢复跟随，不需要发送回车。'
            '- Shift+PageUp/PageDown 翻页，查找后可点击“返回查找前位置”。历史有保留上限，重要日志请另存。'
            ''
            '建议先使用测试服务器和非关键文件。已保存的数据目录与程序目录分离；更新前请正常退出程序及其后台，再替换程序文件。'
            '反馈问题时，请提供操作系统版本、复现步骤、源码版本和脱敏日志。请勿发送密码、私钥或私钥口令。'
        ) -join [System.Environment]::NewLine
        $entry = $archive.CreateEntry('README-first-run.txt', [System.IO.Compression.CompressionLevel]::Optimal)
        $writer = [System.IO.StreamWriter]::new($entry.Open(), [System.Text.UTF8Encoding]::new($false))
        try {
            $writer.Write($instructions)
        } finally {
            $writer.Dispose()
        }
    } finally {
        $archive.Dispose()
    }
} finally {
    $stream.Dispose()
}

$check = [System.IO.Compression.ZipFile]::OpenRead($archivePath)
try {
    $names = @($check.Entries | ForEach-Object FullName | Sort-Object)
    $expected = @('CShell.exe', 'README-first-run.txt', 'cshelld.exe', 'cshell-script-worker.exe', 'build-info.json', 'Licenses/LICENSE-MIT', 'Licenses/LICENSE-APACHE', 'Licenses/NotoSansSC-OFL.txt') | Sort-Object
    if (($names -join '|') -ne ($expected -join '|')) {
        throw "Unexpected trial archive contents: $($names -join ', ')"
    }
} finally {
    $check.Dispose()
}

$hash = (Get-FileHash -LiteralPath $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
[System.IO.File]::WriteAllText("$archivePath.sha256", "$hash  $archiveName`n", [System.Text.ASCIIEncoding]::new())
Write-Output "Trial archive: $archivePath"
Write-Output "SHA-256: $hash"
