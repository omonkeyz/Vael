# Starts your own copy of the title with the settings tested on an RTX 4070 SUPER (Series X profile,
# 2560x1440 output, DLSS Quality when NVIDIA Streamline is set up).
#
#   .\scripts\play-vael.ps1 -Exe 'D:\MyDump\game_scarlett_master.exe'
#   .\scripts\play-vael.ps1 -Exe ... -Dlss off            the title's own upscaling, no DLSS
#   .\scripts\play-vael.ps1 -Exe ... -Dlss balanced -FrameGen
#   .\scripts\play-vael.ps1 -Exe ... -SeriesS             Series S profile (1280x720 inside, faster, softer)
#   .\scripts\play-vael.ps1 -Exe ... -Build diag          diagnostics build (slower; captures, timelines)
#   .\scripts\play-vael.ps1 -Exe ... -More @{VAEL_AMBIENT_SPECULAR='0'}   add or override switches
#
# In the game, F1 opens a settings menu (arrow keys pick and change, Enter does it). What it saves goes to
# vael-settings.txt in the repository's folder and is applied here at every start, over the options above;
# delete that file to go back to them.
#
# Build first (README). Run from a normal window, not as administrator. Each run writes a log to
# %LOCALAPPDATA%\vael\logs. Every VAEL_... switch is described in a comment where the code reads it.
param(
    [Parameter(Mandatory)][string]$Exe,
    [ValidateSet('diag', 'release')][string]$Build = 'release',
    [switch]$SeriesS,
    # 1440: output and scene 2560x1440 (Series X, the image is patched); 1080to1440: scene 1920x1080 upscaled by
    # the title; 4k: the stock Series X output (3840x2160).
    [ValidateSet('1440', '1080to1440', '4k')][string]$Res = '1440',
    # DLSS Super Resolution in place of the title's upscaling; needs NVIDIA Streamline (README).
    [ValidateSet('off', 'dlaa', 'quality', 'balanced', 'performance')][string]$Dlss = 'quality',
    # DLSS Frame Generation (RTX 40 or later, hardware-accelerated GPU scheduling on); needs DLSS.
    [switch]$FrameGen,
    # Frames shown for each one rendered with -FrameGen: 2 to 6 (more than 2 needs an RTX 50; the layer asks the
    # driver how many this card does and gives no more).
    [ValidateRange(2, 6)][int]$FrameGenX = 2,
    # Frame generation is made ready at every start with Streamline, on or off, so that the F1 menu switches it
    # and changes its amount while playing. -NoFrameGenReady: only with -FrameGen, as before.
    [switch]$NoFrameGenReady,
    # Frames begin every 1/Fps s whatever the title asks (it asks 1/30). 1000, the default: no cap, a frame
    # begins as soon as the last is done. 30: the title's own rate.
    [ValidateRange(1, 1000)][int]$Fps = 1000,
    [hashtable]$More = @{},
    [string]$Vael = ''
)
$repo = Split-Path $PSScriptRoot -Parent
# What the F1 menu saved: its own choices (VAEL_MENU_...) stand in for this script's options, and its
# switches go over the settings below. An empty value unsets a switch.
$menuFile = Join-Path $repo 'vael-settings.txt'
$menu = [ordered]@{}
if (Test-Path -LiteralPath $menuFile) {
    foreach ($line in Get-Content -LiteralPath $menuFile) {
        if ($line -match '^\s*(VAEL_[A-Z0-9_]+)\s*=(.*)$') { $menu[$Matches[1]] = $Matches[2].Trim() }
    }
}
$fpsWanted = $Fps
if ($menu.Contains('VAEL_MENU_CONSOLE')) { $SeriesS = $menu['VAEL_MENU_CONSOLE'] -eq 'series-s' }
if ($menu['VAEL_MENU_RES'] -in '1440', '1080to1440', '4k') { $Res = $menu['VAEL_MENU_RES'] }
if ($menu['VAEL_MENU_DLSS'] -in 'off', 'dlaa', 'quality', 'balanced', 'performance') { $Dlss = $menu['VAEL_MENU_DLSS'] }
$timesWanted = $FrameGenX
if ($menu.Contains('VAEL_MENU_FRAMEGEN')) {
    # 0: off; 2 to 6: that many frames shown for each one rendered (1, from an older file: 2).
    $FrameGen = $menu['VAEL_MENU_FRAMEGEN'] -match '^[1-6]$'
    if ($menu['VAEL_MENU_FRAMEGEN'] -match '^[2-6]$') { $timesWanted = [int]$menu['VAEL_MENU_FRAMEGEN'] }
}
if ($menu['VAEL_MENU_FPS'] -match '^\d+$' -and [int]$menu['VAEL_MENU_FPS'] -ge 1 -and [int]$menu['VAEL_MENU_FPS'] -le 1000) { $fpsWanted = [int]$menu['VAEL_MENU_FPS'] }
$settings = @{
    # Submission and copy machinery
    VAEL_THIN = '1'; VAEL_JOIN_PARTS = '8'; VAEL_RELAY = '2'; VAEL_RELAY_COPY = '1'; VAEL_WIDE_BACK = '1'
    VAEL_CARD_REHASH_RUNS = '1'; VAEL_JOIN_COPIES = '1'; VAEL_CARD_STEPS = '2'; VAEL_CARD_AWAKE = '1'
    VAEL_CARD_BUFFERS_MIN_KB = '64'; VAEL_INDIRECT_WINDOW = '1'; VAEL_INDIRECT_BATCH = '2'
    VAEL_UPLOAD_AHEAD = '1'; VAEL_SHOW_AFTER = '1'; VAEL_MAP_THREADS = '1'
    # Shader writes into big write-combined copies stay on the card (-5 ms a frame)
    VAEL_WC_NO_BACK = '1'; VAEL_WC_NO_BACK_MIN_KB = '1024'
    # The title's page-mapping copies kept without Windows views (no cutscene freezes at scene cuts)
    VAEL_SOFT_VIEWS = 'copies'
    # Textures: pool with no blocks made ahead, 16 ms a pass, no catch-up, levels not on demand (sharp)
    VAEL_TEXTURE_POOL = '1'; VAEL_RIPE_BLOCKS = '0'; VAEL_TEXTURE_NO_WAIT = '1'; VAEL_TEXTURE_CATCHUP = '0'
    VAEL_TEXTURE_STAGE_MS = '16'; VAEL_LEVELS_ON_DEMAND = '0'
    VAEL_PRELUDE_UPLOADS = '1'; VAEL_SHOW_NEW_LATER = '1'; VAEL_POOL_SMALL = '0'; VAEL_TABLED_REREAD = '1'
    VAEL_QUEUE_HOST_TEXTURES = '0'
    # Descriptor heaps' records
    VAEL_HEAP_SYNC_FIRST = '1'; VAEL_SYNC_IN_PLACE = '1'; VAEL_SPANS_QUICK = '1'; VAEL_SYNC_FINE = '1'
    VAEL_HEAP_SYNC_AT_SUBMIT = '1'
    # Light without the title's ray tracing: an estimate of indirect light and of reflections
    VAEL_AMBIENT = '0.8'; VAEL_AMBIENT_AIR = '1.5'; VAEL_AMBIENT_SPECULAR = '1'
    # Pixel programs keep the console's early depth test
    VAEL_EARLY_DEPTH = '1'
    # Left out: the decal heap's defragmentation (5.6 ms of GPU a frame) and the heat-haze pass (smeared blocks)
    VAEL_LEAVE_OUT = '02384a60fda6f2d0,731a39171b568298'
    # Pipelines the title makes are written down, so `vael warm` can make them ahead
    VAEL_PIPELINE_BOOK = '1'
}
$settings.VAEL_PLACED_ORDER = '1'
$cpus = [Environment]::ProcessorCount
if ($cpus -ge 16) { $settings.VAEL_THIN_THREADS = '12'; $settings.VAEL_UNDER_THREADS = '8'; $settings.VAEL_LAND_THREADS = if ($cpus -ge 24) { '8' } else { '6' } }
if (-not $SeriesS) {
    if ($Res -eq '1440') { $settings.VAEL_NATIVE_1440P = '1' }
    elseif ($Res -eq '1080to1440') { $settings.VAEL_RENDER_1080P = '1' }
}
if ($Dlss -ne 'off') {
    # NVIDIA's files: where VAEL_STREAMLINE_DIR says, else where Get-NVIDIA-DLSS.cmd puts them.
    $sl = if ($env:VAEL_STREAMLINE_DIR) { $env:VAEL_STREAMLINE_DIR } else { Join-Path $repo 'nvidia-sdk\Streamline\bin\x64' }
    if (Test-Path (Join-Path $sl 'sl.interposer.dll')) {
        $settings.VAEL_DLSS = '1'; $settings.VAEL_DLSS_MODE = $Dlss; $settings.VAEL_STREAMLINE_DIR = $sl
        if ($FrameGen) { $settings.VAEL_FRAMEGEN = '1'; $settings.VAEL_FRAMEGEN_X = [string]$timesWanted }
        elseif (-not $NoFrameGenReady) { $settings.VAEL_FRAMEGEN = '1'; $settings.VAEL_FRAMEGEN_X = '0' }   # ready, off
        # Frame generation takes 1.5 to 2 GB of the card's memory, which the layer otherwise fills with textures up
        # to nine tenths of its budget (on a 12 GB card it then ran out: no generated frames). On from the start, it
        # is left a fifth of the budget; ready but off, a little less is held back.
        if ($settings.VAEL_FRAMEGEN -eq '1') { $settings.VAEL_TEXTURE_ROOM_PERCENT = if ($FrameGen) { '80' } else { '86' } }
    } else {
        Write-Host "No NVIDIA files in ${sl}: running without DLSS and frame generation. Get-NVIDIA-DLSS.cmd in the"
        Write-Host "repository folder fetches them from NVIDIA once (about 70 MB); VAEL_STREAMLINE_DIR names another folder."
    }
}
if ($fpsWanted -gt 0) { $settings.VAEL_FRAME_INTERVAL_US = [string][int][math]::Round(1000000 / $fpsWanted) }
foreach ($k in $menu.Keys) {
    if ($k -like 'VAEL_MENU_*') { continue }
    if ($menu[$k]) { $settings[$k] = $menu[$k] } else { $settings.Remove($k) }
}
foreach ($k in $More.Keys) { $settings[$k] = $More[$k] }
$console = if ($SeriesS) { 'series-s' } else { 'series-x' }
# For the menu: what it shows as the current choices, where it saves, and how it starts the game again
# (-More is not carried over a restart from the menu).
$settings.VAEL_MENU_CONSOLE = $console
$settings.VAEL_MENU_RES = $Res
$settings.VAEL_MENU_DLSS = if ($settings.VAEL_DLSS -eq '1') { $Dlss } else { 'off' }
$settings.VAEL_MENU_FRAMEGEN = if ($settings.VAEL_FRAMEGEN -eq '1') { [string]$settings.VAEL_FRAMEGEN_X } else { '0' }
$settings.VAEL_MENU_FPS = [string]$fpsWanted
$settings.VAEL_MENU_FILE = $menuFile
$settings.VAEL_MENU_PLAY = $MyInvocation.MyCommand.Path
$settings.VAEL_MENU_ARGS = "-Exe '$($Exe -replace "'", "''")' -Build $Build$(if ($NoFrameGenReady) { ' -NoFrameGenReady' })"

$vael = if ($Vael) { $Vael } else { Join-Path $repo "target\$Build\vael.exe" }
if (-not (Test-Path $vael)) {
    # Not built yet: built here, once.
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) { Write-Host "No $vael, and no cargo to build it with: install Rust (README), then start this again."; return }
    Write-Host 'Building the layer (a few minutes the first time) ...'
    Push-Location $repo
    try {
        if ($Build -eq 'diag') { cargo build --locked --profile diag -p vael --features diagnostics }
        else { cargo build --release --locked -p vael }
    } finally { Pop-Location }
    if (-not (Test-Path $vael)) { Write-Host "The build did not make $vael."; return }
}
if (-not (Test-Path -LiteralPath $Exe)) { Write-Host "No $Exe."; return }
# Switches left over in this window are cleared; path settings stay (vael.toml gives them otherwise).
$paths = 'VAEL_CONFIG', 'VAEL_GAME_DIR', 'VAEL_CACHE_DIR', 'VAEL_DATA_DIR', 'VAEL_STREAMLINE_DIR'
Get-ChildItem Env:VAEL_* -ErrorAction SilentlyContinue | Where-Object { $_.Name -notin $paths } | ForEach-Object { Remove-Item "Env:$($_.Name)" }
foreach ($k in $settings.Keys) { Set-Item "Env:$k" $settings[$k] }

$logs = Join-Path $env:LOCALAPPDATA 'vael\logs'; New-Item -ItemType Directory -Force $logs | Out-Null
$log = Join-Path $logs ('vael-{0:yyyyMMdd-HHmmss}.log' -f (Get-Date))
$writer = [IO.StreamWriter]::new($log, $false, [Text.UTF8Encoding]::new($false)); $writer.AutoFlush = $true
$writer.WriteLine("# console=$console build=$Build switches: " + (($settings.GetEnumerator() | Sort-Object Name | ForEach-Object { "$($_.Name)=$($_.Value)" }) -join ' '))
Write-Host "Log: $log"
Push-Location $repo   # vael.toml is read from here
try { & $vael run $Exe --console $console --execute 2>&1 | ForEach-Object { $line = "$_"; $writer.WriteLine($line); $line } }
finally { Pop-Location; $writer.Dispose() }
