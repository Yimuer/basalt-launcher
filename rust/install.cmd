@echo off
setlocal
rem Install the Rust launcher next to the Tauri one. launch.vbs prefers it.
rem Rollback: delete ..\launcher-rust and launch.vbs falls back to Tauri.
set HERE=%~dp0
if not defined CARGO_TARGET_DIR set CARGO_TARGET_DIR=%HERE%target
set EXE=%CARGO_TARGET_DIR%\release\basalt-launcher-rust.exe
if not exist "%EXE%" (
  echo Not built yet. Run build.cmd first.
  exit /b 1
)
rem This tree can be checked out as <root>\rust (canonical) or as
rem <root>\launcher\rust (this install). Pick the launcher-rust beside launch.vbs.
set DEST=%HERE%..\launcher-rust
if exist "%HERE%..\..\bin\config.cmd" set DEST=%HERE%..\..\launcher-rust
if not exist "%DEST%" mkdir "%DEST%"
copy /y "%EXE%" "%DEST%\basalt-launcher-rust.exe" >nul
if errorlevel 1 exit /b 1
echo Installed: %DEST%\basalt-launcher-rust.exe
