@echo off
setlocal
"%~dp0.venv\Scripts\python.exe" -B -X utf8 "%~dp0server.py" %*
exit /b %errorlevel%
