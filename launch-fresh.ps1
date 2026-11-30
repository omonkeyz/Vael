param([hashtable]$More = @{}, [switch]$SeriesS, [switch]$Fresh, [string]$Vael = (Join-Path $PSScriptRoot 'target\release\vael.exe'), [string]$Game = (Join-Path $PSScriptRoot 'game\game_scarlett_master.exe'), [string]$DataDir = (Join-Path (Split-Path $PSScriptRoot -Parent) 'Vael-data'))
$root = (Join-Path $DataDir 'data\7952987A')
$saves = Join-Path $root 'saves'
$last = Join-Path $root 'saves-last'
$chapter = Join-Path $root 'saves-chapter1'
function Get-SaveTitle([string]$dir) {
    $file = Get-ChildItem -LiteralPath $dir -Recurse -File -ErrorAction SilentlyContinue | Where-Object { $_.Name -eq '0' -and $_.FullName -match '\\SARC' } | Select-Object -First 1
    if (-not $file) { return '' }
    $bytes = [System.IO.File]::ReadAllBytes($file.FullName)
    if ($bytes.Length -lt 0x200) { return '' }
    ([System.Text.Encoding]::Unicode.GetString($bytes, 0x28, 0x190)).Split([char]0)[0]
}
if (Test-Path -LiteralPath $saves) {
    if (Test-Path -LiteralPath $last) { Remove-Item -LiteralPath $last -Recurse -Force }
    Copy-Item -LiteralPath $saves -Destination $last -Recurse
}
if ($Fresh) {
    if (Test-Path -LiteralPath $saves) { Remove-Item -LiteralPath $saves -Recurse -Force }
} elseif (Test-Path -LiteralPath $chapter) {
    if (Test-Path -LiteralPath $saves) { Remove-Item -LiteralPath $saves -Recurse -Force }
    Copy-Item -LiteralPath $chapter -Destination $saves -Recurse
}
Write-Host ("save at launch: " + (Get-SaveTitle $saves))
$env:LOCALAPPDATA = (Join-Path $DataDir 'localappdata')
$settings = @{
    VAEL_FETCH_CHECK = '1'
    VAEL_WINDOW_MAX = '1920x1080'
    VAEL_BVH_BUILDER = '1'
    VAEL_SHADER_OPT = '127'
    VAEL_LOG_FILE = (Join-Path $DataDir ('logs\run-{0:yyyyMMdd-HHmmss}.log' -f (Get-Date)))
}
New-Item -ItemType Directory -Force (Join-Path $DataDir 'logs') | Out-Null
foreach ($k in $More.Keys) { $settings[$k] = $More[$k] }
& (Join-Path $PSScriptRoot 'scripts\play-vael.ps1') -Exe $Game -Res 1080to1440 -SeriesS:$SeriesS -More $settings -Vael $Vael
$title = Get-SaveTitle $saves
if (-not (Test-Path -LiteralPath $chapter) -and $title -and $title -notmatch 'Prologue') {
    Copy-Item -LiteralPath $saves -Destination $chapter -Recurse
    Write-Host ("kept as the Chapter 1 start: " + $title)
}
