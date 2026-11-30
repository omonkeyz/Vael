@echo off
setlocal EnableExtensions DisableDelayedExpansion
if not "%~1"=="" if /i not "%~1"=="pareto-residency" (
  echo Usage: Play-Vael.cmd pareto-residency 1>&2
  exit /b 2
)
if not defined VAEL_GAME_DIR set "VAEL_GAME_DIR=%~dp0..\GTA6.Xbox.v1.0.2.1"
if not exist "%VAEL_GAME_DIR%\game_scarlett_master.exe" (
  echo Set VAEL_GAME_DIR to your own dump folder containing game_scarlett_master.exe. 1>&2
  exit /b 2
)
set "runner=%~dp0vael-3d-rtx-pareto-residency.exe"
if not exist "%runner%" set "runner=%~dp0target\release\vael.exe"
if not exist "%runner%" (
  echo Extract the Windows release or run cargo build --release --locked -p vael. 1>&2
  exit /b 2
)
if not defined VAEL_AMBIENT_AIR set "VAEL_AMBIENT_AIR=1.5"
if not defined VAEL_CACHE_DIR set "VAEL_CACHE_DIR=%LOCALAPPDATA%\Vael\cache-pareto"
if not defined VAEL_TEXTURE_NO_WAIT set "VAEL_TEXTURE_NO_WAIT=1"
if not defined VAEL_RELAY set "VAEL_RELAY=2"
if not defined VAEL_WIDE_BACK set "VAEL_WIDE_BACK=1"
if not defined VAEL_CARD_REHASH_RUNS set "VAEL_CARD_REHASH_RUNS=1"
if not defined VAEL_JOIN_COPIES set "VAEL_JOIN_COPIES=1"
if not defined VAEL_INDIRECT_WINDOW set "VAEL_INDIRECT_WINDOW=1"
if not defined VAEL_RELAY_COPY set "VAEL_RELAY_COPY=1"
if not defined VAEL_CARD_STEPS set "VAEL_CARD_STEPS=2"
if not defined VAEL_INDIRECT_BATCH set "VAEL_INDIRECT_BATCH=2"
if not defined VAEL_MAP_THREADS set "VAEL_MAP_THREADS=1"
if not defined VAEL_CARD_AWAKE set "VAEL_CARD_AWAKE=1"
if not defined VAEL_SHOW_AFTER set "VAEL_SHOW_AFTER=1"
if not defined VAEL_AMBIENT set "VAEL_AMBIENT=0.8"
if not defined VAEL_THIN set "VAEL_THIN=1"
if not defined VAEL_JOIN_PARTS set "VAEL_JOIN_PARTS=8"
if not defined VAEL_UPLOAD_AHEAD set "VAEL_UPLOAD_AHEAD=1"
if not defined VAEL_LEVELS_ON_DEMAND set "VAEL_LEVELS_ON_DEMAND=1"
if not defined VAEL_CARD_BUFFERS_MIN_KB set "VAEL_CARD_BUFFERS_MIN_KB=64"
if not defined VAEL_LOG if not defined RUST_LOG set "VAEL_LOG=warn"
"%runner%" run "%VAEL_GAME_DIR%\game_scarlett_master.exe" --console series-s --execute
exit /b %errorlevel%
