param([string]$DesktopDirectory = [Environment]::GetFolderPath('Desktop'))
$ErrorActionPreference = 'Stop'
if ([string]::IsNullOrWhiteSpace($DesktopDirectory)) {
    throw 'Unable to resolve Desktop directory; pass -DesktopDirectory explicitly.'
}
$projectRoot = Split-Path -Parent $PSScriptRoot
$trialRoot = Join-Path $projectRoot 'artifacts\ui-refresh-20261015'
$bin = Join-Path $trialRoot 'bin'
$program = Join-Path $bin 'cshell-gui.exe'
if (!(Test-Path -LiteralPath $program -PathType Leaf)) {
    $program = Join-Path $bin 'CShell.exe'
}
foreach ($file in @($program, (Join-Path $bin 'cshelld.exe'), (Join-Path $bin 'cshell-script-worker.exe'))) {
    if (!(Test-Path -LiteralPath $file -PathType Leaf)) {
        throw "Missing trial executable: $file"
    }
}
$shell = New-Object -ComObject WScript.Shell
$shortcutPath = Join-Path $DesktopDirectory 'CShell.lnk'
$shortcut = $shell.CreateShortcut($shortcutPath)
$shortcut.TargetPath = $program
$shortcut.Arguments = ''
$shortcut.WorkingDirectory = $trialRoot
$shortcut.IconLocation = $program + ',0'
$shortcut.Description = 'CShell SSH / SFTP'
$shortcut.WindowStyle = 1
$shortcut.Save()
Write-Output $shortcutPath
