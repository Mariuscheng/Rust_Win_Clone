@echo off
setlocal
set "NEW_EXE=%~dp0target\release\winimg.exe"
set "BOOT_WIM=Y:\sources\boot.wim"
set "MOUNT_DIR=C:\Temp\winimg_patch_mount"

if not exist "%NEW_EXE%" (
    echo [ERROR] Cannot find %NEW_EXE%
    pause
    exit /b 1
)
if not exist "%BOOT_WIM%" (
    echo [ERROR] Cannot find %BOOT_WIM% - make sure WINIMG_BOOT is mounted at Y:\
    pause
    exit /b 1
)

echo 1/4 Clearing attributes on %BOOT_WIM%...
"%SystemRoot%\System32\attrib.exe" -h -s -r "%BOOT_WIM%"

if not exist "%MOUNT_DIR%" mkdir "%MOUNT_DIR%"

echo 2/4 Mounting %BOOT_WIM% with DISM...
"%SystemRoot%\System32\dism.exe" /Mount-Wim /WimFile:"%BOOT_WIM%" /Index:1 /MountDir:"%MOUNT_DIR%"
if errorlevel 1 (
    echo [ERROR] DISM mount failed! Make sure you ran as Administrator.
    pause
    exit /b 1
)

echo 3/4 Updating winimg.exe and full-screen boot script...
copy /Y "%NEW_EXE%" "%MOUNT_DIR%\Windows\System32\winimg.exe"
if errorlevel 1 goto :fail_unmount

(
echo @echo off
echo title winimg Rescue Environment
echo echo Initializing storage ^& USB drivers ^(wpeinit^)...
echo wpeinit
echo echo Launching winimg TUI ^(Full Screen^)...
echo %%SYSTEMROOT%%\System32\winimg.exe tui --fullscreen
echo echo.
echo echo Exited winimg. You are in the WinRE recovery command prompt.
echo echo Type 'winimg' to re-launch, or 'wpeutil reboot' to reboot.
) > "%MOUNT_DIR%\Windows\System32\start_winimg.cmd"

echo 4/4 Committing changes to %BOOT_WIM%...
"%SystemRoot%\System32\dism.exe" /Unmount-Wim /MountDir:"%MOUNT_DIR%" /Commit
if errorlevel 1 goto :fail_unmount

if exist "Z:\" copy /Y "%NEW_EXE%" "Z:\winimg.exe" >nul
rmdir /S /Q "%MOUNT_DIR%" 2>nul

echo.
echo [OK] Updated Y:\sources\boot.wim and Z:\winimg.exe successfully!
echo Full-Screen + Delete Image + Cancel Guard are ready.
pause
exit /b 0

:fail_unmount
echo [ERROR] Rolling back DISM mount...
"%SystemRoot%\System32\dism.exe" /Unmount-Wim /MountDir:"%MOUNT_DIR%" /Discard
rmdir /S /Q "%MOUNT_DIR%" 2>nul
pause
exit /b 1
