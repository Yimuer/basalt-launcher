@echo off
rem Copy the Tauri build to <basalt-root>\launcher-tauri\ (green single exe + icons).
setlocal
if not defined CARGO_TARGET_DIR set "CARGO_TARGET_DIR=C:\Users\97559\dev\basalt-tauri-target"
set "HERE=%~dp0"
for %%I in ("%HERE%..") do set "LAUNCHER_DIR=%%~fI"
for %%I in ("%LAUNCHER_DIR%\..") do set "ROOT=%%~fI"
set "DEST=%ROOT%\launcher-tauri"
if not exist "%CARGO_TARGET_DIR%\release\basalt-launcher-tauri.exe" (
    echo run build.cmd first
    exit /b 1
)
if exist "%DEST%\basalt-launcher-tauri.exe" (
    taskkill /IM basalt-launcher-tauri.exe /F >nul 2>&1
    timeout /t 1 /nobreak >nul
)
if not exist "%DEST%" mkdir "%DEST%"
copy /Y "%CARGO_TARGET_DIR%\release\basalt-launcher-tauri.exe" "%DEST%\" >nul || exit /b 1
copy /Y "%LAUNCHER_DIR%\launcher.png" "%DEST%\" >nul
copy /Y "%LAUNCHER_DIR%\launcher.ico" "%DEST%\" >nul
echo installed: %DEST%\basalt-launcher-tauri.exe
exit /b 0
