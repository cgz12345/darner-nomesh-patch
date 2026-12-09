@echo off
chcp 65001 >nul
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0Launch-LARP-NoMesh.ps1" %*
if errorlevel 1 (
    echo.
    echo [LARP exited with error code %errorlevel%]
    pause
)
