@echo off
setlocal
cd /d "%~dp0"
set "PYTHONHOME_DIR="
if exist ".venv\pyvenv.cfg" (
    for /f "usebackq tokens=1,* delims==" %%A in (".venv\pyvenv.cfg") do (
        for /f "tokens=* delims= " %%K in ("%%A") do (
            if /i "%%K"=="home" (
                for /f "tokens=* delims= " %%V in ("%%B") do set "PYTHONHOME_DIR=%%V"
            )
        )
    )
)

set "PYEXE="
if defined PYTHONHOME_DIR if exist "%PYTHONHOME_DIR%\python.exe" (
    set "PYEXE=%PYTHONHOME_DIR%\python.exe"
    set "PYTHONPATH=%~dp0.venv\Lib\site-packages;%~dp0"
)
if not defined PYEXE if exist ".venv\Scripts\python.exe" (
    set "PYEXE=.venv\Scripts\python.exe"
)
if not defined PYEXE (
    echo [DeskPilot] Python environment not found in .venv.
    pause
    exit /b 1
)

echo [DeskPilot] Launching standalone Skydive-style floating desktop agent...
"%PYEXE%" "%~dp0skydive_app.py" %*
set "CODE=%ERRORLEVEL%"
if not "%CODE%"=="0" (
    echo [DeskPilot] App exited with code %CODE%.
    pause
)
exit /b %CODE%
