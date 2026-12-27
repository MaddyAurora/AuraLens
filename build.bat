@echo off
rem Compiles AuraLens and puts the result in dist\AuraLens.exe
rem "build.bat nopause" skips the key press at the end.
setlocal
cd /d "%~dp0"

where cargo >nul 2>nul
if errorlevel 1 (
    echo Rust is not installed. Get it from https://rustup.rs and run this again.
    goto fail
)

echo Building AuraLens...
cargo build --release
if errorlevel 1 (
    echo.
    echo Build failed. The messages above say why.
    goto fail
)

if not exist dist mkdir dist
copy /y "target\release\AuraLens.exe" "dist\AuraLens.exe" >nul
if errorlevel 1 (
    echo.
    echo Could not replace dist\AuraLens.exe. Close AuraLens and run this again.
    goto fail
)

echo.
echo Done: %~dp0dist\AuraLens.exe
if /i not "%~1"=="nopause" pause
exit /b 0

:fail
if /i not "%~1"=="nopause" pause
exit /b 1
