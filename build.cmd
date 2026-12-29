@echo off
rem Tests Lagentic, then builds the installer in target\release\bundle\nsis.
cd /d "%~dp0"
set "PATH=%~dp0.tools\mingw64\bin;%PATH%"
cargo test --release || exit /b 1
npx --yes @tauri-apps/cli@2.13.1 build || exit /b 1
