@echo off
rem Push this repository to GitHub (origin) AND Gitee in one go.
rem For WinUI 3 launcher edits, run import-winui3.cmd FIRST (dev folder -> winui3\), then this.
rem Keep this file ASCII-only: cmd.exe decodes .cmd with the active code page (GBK here).
rem Usage:   sync.cmd "what changed"
setlocal enabledelayedexpansion
cd /d "%~dp0"
rem Portable git fallback: this box keeps git under basalt\tools, not on PATH.
where git >nul 2>nul || set "PATH=C:\Program Files\basalt\tools\git\cmd;%PATH%"
if "%~1"=="" (set "MSG=sync from workstation") else (set "MSG=%~1")
echo == git add / commit
git add -A
git commit -m "!MSG!"
echo == push github (origin, ssh over 443)
git push origin HEAD
echo == push gitee
git push gitee HEAD
echo == state
git status -sb
endlocal
