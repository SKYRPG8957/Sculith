@echo off
if /i "%~1"=="--check" (
    call "%~dp0start.bat" --check --offline
) else (
    call "%~dp0start.bat" --offline %*
)
exit /b %ERRORLEVEL%
