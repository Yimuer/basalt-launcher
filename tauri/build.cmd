@echo off
rem Tauri build script. cargo output goes to CARGO_TARGET_DIR (never inside Program Files).
rem Usage: build.cmd          -> compile only
rem        build.cmd install  -> compile + copy to <basalt-root>\launcher-tauri\
setlocal
if exist "%USERPROFILE%\.cargo\bin\cargo.exe" set "PATH=%USERPROFILE%\.cargo\bin;%PATH%"
where node >nul 2>&1 || set "PATH=C:\Users\97559\tools\node22;%PATH%"
if not defined CARGO_TARGET_DIR set "CARGO_TARGET_DIR=C:\Users\97559\dev\basalt-tauri-target"
set "HERE=%~dp0"
pushd "%HERE%"
call npm run tauri -- build --no-bundle
set "RC=%errorlevel%"
popd
if not "%RC%"=="0" exit /b %RC%
if /i "%1"=="install" (
    "%~dp0install.cmd"
    exit /b %errorlevel%
)
echo.
echo artifact: %CARGO_TARGET_DIR%\release\basalt-launcher-tauri.exe
exit /b 0
