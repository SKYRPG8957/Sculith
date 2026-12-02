@echo off
setlocal
set "RUST_LOG=info,sculith_core::net::bedrock=debug"
call "%~dp0start.bat" %*
exit /b %ERRORLEVEL%
