#Requires -RunAsAdministrator
$ErrorActionPreference = "Stop"

$NewExe = Join-Path $PSScriptRoot "target\release\winimg.exe"
$BootWim = "Y:\sources\boot.wim"
$DataExe = "Z:\winimg.exe"
$MountDir = "C:\Temp\winimg_patch_mount"

if (-not (Test-Path $NewExe)) {
    throw "Cannot find built binary: $NewExe (run `cargo build --release` first)"
}
if (-not (Test-Path -Path $BootWim -PathType Leaf)) {
    throw "Cannot find $BootWim — make sure WINIMG_BOOT is mounted at Y:\"
}

Write-Host "1/4 Clearing hidden/system attributes on $BootWim..." -ForegroundColor Cyan
& attrib.exe -h -s -r $BootWim

New-Item -ItemType Directory -Path $MountDir -Force | Out-Null
$mounted = $false
try {
    Write-Host "2/4 Mounting $BootWim with DISM..." -ForegroundColor Cyan
    & dism.exe /Mount-Wim "/WimFile:$BootWim" /Index:1 "/MountDir:$MountDir"
    if ($LASTEXITCODE -ne 0) { throw "DISM /Mount-Wim failed with exit code $LASTEXITCODE" }
    $mounted = $true

    Write-Host "3/4 Updating winimg.exe and full-screen start script inside boot.wim..." -ForegroundColor Cyan
    $sys32 = Join-Path $MountDir "Windows\System32"
    Copy-Item -Force $NewExe (Join-Path $sys32 "winimg.exe")
    $startCmd = @"
@echo off
title winimg Rescue Environment
echo Initializing storage & USB drivers (wpeinit)...
wpeinit
echo Launching winimg TUI (Full Screen)...
%SYSTEMROOT%\System32\winimg.exe tui --fullscreen
echo.
echo Exited winimg. You are in the WinRE recovery command prompt.
echo Type 'winimg' to re-launch, or 'wpeutil reboot' to reboot.
"@
    Set-Content -Path (Join-Path $sys32 "start_winimg.cmd") -Value $startCmd -Encoding Ascii

    Write-Host "4/4 Committing changes to $BootWim..." -ForegroundColor Cyan
    & dism.exe /Unmount-Wim "/MountDir:$MountDir" /Commit
    if ($LASTEXITCODE -ne 0) { throw "DISM /Unmount-Wim /Commit failed with exit code $LASTEXITCODE" }
    $mounted = $false
}
finally {
    if ($mounted) {
        Write-Warning "Error occurred — discarding temporary WIM mount..."
        & dism.exe /Unmount-Wim "/MountDir:$MountDir" /Discard | Out-Null
    }
    if (Test-Path $MountDir) {
        Remove-Item -Recurse -Force $MountDir -ErrorAction SilentlyContinue
    }
}

if (Test-Path "Z:\") {
    Copy-Item -Force $NewExe $DataExe
}

Write-Host "`n✔ Updated Y:\sources\boot.wim and Z:\winimg.exe successfully (Full-Screen + Delete Image + Cancel Guard ready)!" -ForegroundColor Green
