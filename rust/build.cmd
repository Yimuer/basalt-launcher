@echo off
setlocal
rem Build the pure-Rust (Slint) Basalt launcher, no WebView needed.
rem Reuses CARGO_TARGET_DIR if already set, else keeps target under this folder.
set HERE=%~dp0
if not defined CARGO_TARGET_DIR set CARGO_TARGET_DIR=%HERE%target
set CARGO=%USERPROFILE%\.cargo\bin\cargo.exe
if not exist "%CARGO%" set CARGO=cargo
"%CARGO%" build --release --manifest-path "%HERE%Cargo.toml"
if errorlevel 1 exit /b 1
echo Built: %CARGO_TARGET_DIR%\release\basalt-launcher-rust.exe
