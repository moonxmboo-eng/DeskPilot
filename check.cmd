@echo off
setlocal
pushd "%~dp0"
".venv\Scripts\python.exe" -B -X utf8 -m unittest discover
if errorlevel 1 exit /b 1
".venv\Scripts\python.exe" -B -X utf8 -u asr.py
exit /b %errorlevel%
