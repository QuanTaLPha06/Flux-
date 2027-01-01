param(
    [switch]$AddStartup,
    [switch]$Uninstall
)

$ErrorActionPreference = "Stop"
$appDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$daemonExe = Join-Path $appDir "flux-daemon.exe"
$overlayExe = Join-Path $appDir "flux-overlay.exe"
$icoPath = Join-Path $appDir "flux.ico"
$desktopLnk = Join-Path ([Environment]::GetFolderPath("Desktop")) "Flux.lnk"
$startMenuDir = Join-Path ([Environment]::GetFolderPath("Programs")) "Flux"
$runKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"

if ($Uninstall) {
    Remove-Item $desktopLnk -Force -ErrorAction SilentlyContinue
    Remove-Item $startMenuDir -Recurse -Force -ErrorAction SilentlyContinue
    Remove-ItemProperty -Path $runKey -Name "Flux" -ErrorAction SilentlyContinue
    Write-Host "Removed Flux shortcuts and autostart entry."
    exit 0
}

$ws = New-Object -ComObject WScript.Shell
New-Item -ItemType Directory -Force -Path $startMenuDir | Out-Null

foreach ($entry in @(
    @{ Path = $desktopLnk; Target = $daemonExe; Desc = "Flux - Capture & Replay" },
    @{ Path = (Join-Path $startMenuDir "Flux.lnk"); Target = $daemonExe; Desc = "Flux - Capture & Replay" },
    @{ Path = (Join-Path $startMenuDir "Flux Overlay.lnk"); Target = $overlayExe; Desc = "Flux Minimal Overlay" }
)) {
    $s = $ws.CreateShortcut($entry.Path)
    $s.TargetPath = $entry.Target
    $s.WorkingDirectory = $appDir
    $s.IconLocation = "$icoPath,0"
    $s.Description = $entry.Desc
    $s.Save()
    Write-Host "Created shortcut: $($entry.Path)"
}

if ($AddStartup) {
    Set-ItemProperty -Path $runKey -Name "Flux" -Value "`"$daemonExe`""
    Write-Host "Enabled Start with Windows (HKCU Run)."
}
