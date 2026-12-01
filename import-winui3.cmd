@echo off
rem Copy the WinUI 3 launcher sources from the dev folder into winui3\ inside this repository,
rem then run: sync.cmd "what changed"
rem /E copies everything (no deleting on the target side); build output and logs are excluded.
rem Keep this file ASCII-only: cmd.exe decodes .cmd with the active code page (GBK here).
setlocal
set "DEV=%USERPROFILE%\dev\basalt-launcher3"
if not exist "%DEV%\src\BasaltLauncher3" (echo DEV FOLDER NOT FOUND: %DEV% & exit /b 1)
robocopy "%DEV%" "%~dp0winui3" /E /NFL /NDL /NJH /NJS /XD bin obj artifacts .vs /XF build1.log
if %ERRORLEVEL% GEQ 8 (echo ROBOCOPY FAILED & exit /b 1)
echo COPIED %DEV% -> %~dp0winui3
echo next: sync.cmd "what changed"
endlocal
