<#
.SYNOPSIS
    Ready-to-run interactive launcher for LARP No-Mesh Edition (Volta / Pascal / RDNA 1).
    - Double-click `Play-LARP-NoMesh.cmd` (or run this script directly): on first run,
      drag & drop your game folder (or `game_scarlett_master.exe`) into the window!
    - Saves your choices in `larp-nomesh-config.json` beside `larp.exe` (delete it or
      pass `-Reconfigure` to run setup again).
    - Automatically creates persistent `data`, `cache`, and `logs` folders beside
      `larp.exe` and auto-wires `shader-replace` and `fidelityfx` if present.
.EXAMPLE
    .\Launch-LARP-NoMesh.ps1
.EXAMPLE
    .\Launch-LARP-NoMesh.ps1 -GameExe "D:\Games\GTA6\game_scarlett_master.exe"
.EXAMPLE
    .\Launch-LARP-NoMesh.ps1 -DebugDred
#>
param(
    [string]$GameExe = '',
    [string]$LarpExe = (Join-Path $PSScriptRoot 'larp.exe'),
    [string]$Adapter = '',
    [ValidateSet('series-s', 'series-x')]
    [string]$Console = 'series-s',
    [ValidatePattern('^(0|far|1|keep=[0-9]+)$')]
    [string]$ShadowMode = '',
    [ValidateSet('auto', 'xbox', 'ps', 'playstation', 'keys')]
    [string]$Prompts = '',
    [string]$Resolution = '',
    [ValidateSet('windowed', 'borderless')]
    [string]$DisplayMode = '',
    [int]$StreamBudget = 0,
    [ValidateRange(0, 1048576)]
    [int]$CardBudget = 0,
    [ValidateRange(-1, 60000)]
    [int]$PipelineWaitMs = -1,
    [switch]$DebugDred,
    [switch]$ViewLightTest,
    [switch]$Reconfigure
)

$ErrorActionPreference = 'Stop'

if (-not $ShadowMode -and $env:LARP_SKIP_SHADOW_MESH) { $ShadowMode = $env:LARP_SKIP_SHADOW_MESH }
if (-not $Prompts -and $env:LARP_PROMPTS) { $Prompts = $env:LARP_PROMPTS }
if (-not $Resolution -and $env:LARP_RESOLUTION) { $Resolution = $env:LARP_RESOLUTION }
if (-not $DisplayMode -and $env:LARP_DISPLAY_MODE) { $DisplayMode = $env:LARP_DISPLAY_MODE }

if (-not (Test-Path $LarpExe)) {
    Write-Host "[ERROR] larp.exe not found at: $LarpExe" -ForegroundColor Red
    Write-Host "Make sure you extracted the ENTIRE release zip and kept Play-LARP-NoMesh.cmd beside larp.exe." -ForegroundColor Yellow
    exit 1
}

$larpDir = Split-Path -Parent (Resolve-Path $LarpExe)
$configPath = Join-Path $larpDir 'larp-nomesh-config.json'

function Resolve-GameExecutable([string]$rawInput) {
    $cleaned = $rawInput.Trim().Trim('"').Trim("'")
    if (-not $cleaned) { return $null }
    if (Test-Path $cleaned -PathType Container) {
        $candidate = Join-Path $cleaned 'game_scarlett_master.exe'
        if (Test-Path $candidate -PathType Leaf) { return (Resolve-Path $candidate).Path }
        return $null
    }
    if (Test-Path $cleaned -PathType Leaf) {
        return (Resolve-Path $cleaned).Path
    }
    return $null
}

# Load saved config if present
$saved = $null
if ((-not $Reconfigure) -and (Test-Path $configPath)) {
    try {
        $saved = Get-Content $configPath -Raw -Encoding UTF8 | ConvertFrom-Json
    } catch {
        $saved = $null
    }
}

# Interactive first-run setup when -GameExe was not passed and no valid config exists
$resolvedGame = if ($GameExe) { Resolve-GameExecutable $GameExe } elseif ($saved -and $saved.gameExe) { Resolve-GameExecutable $saved.gameExe } else { $null }

if (-not $resolvedGame) {
    Write-Host "============================================================" -ForegroundColor Cyan
    Write-Host "  LARP No-Mesh Edition - First-Time Setup" -ForegroundColor Cyan
    Write-Host "============================================================" -ForegroundColor Cyan
    Write-Host ""

    # Detect GPUs for helpful VRAM hint
    try {
        $gpus = Get-CimInstance Win32_VideoController -ErrorAction SilentlyContinue | Where-Object { $_.Name -notmatch 'Basic Display|Microsoft' }
        if ($gpus) {
            Write-Host "Detected GPU(s):" -ForegroundColor Gray
            foreach ($g in $gpus) {
                $vramGb = if ($g.AdapterRAM -gt 0) { [math]::Round($g.AdapterRAM / 1GB, 1) } else { '?' }
                Write-Host "  - $($g.Name)" -ForegroundColor White
            }
            Write-Host ""
        }
    } catch {}

    while (-not $resolvedGame) {
        Write-Host "Drag and drop your GAME FOLDER (or game_scarlett_master.exe) into this window, then press Enter:" -ForegroundColor Yellow
        $userPath = Read-Host "Game path"
        $resolvedGame = Resolve-GameExecutable $userPath
        if (-not $resolvedGame) {
            Write-Host "[!] Could not find game_scarlett_master.exe at that path. Please try again." -ForegroundColor Red
            Write-Host ""
        }
    }

    if ($Reconfigure -and -not $ShadowMode) {
        Write-Host ""
        Write-Host "Shadow quality preset:" -ForegroundColor Yellow
        Write-Host "  [1] 0    (Full shadows, recommended for correct lighting)"
        Write-Host "  [2] far  (Performance: skips distant cascades; may produce missing shadows)"
        Write-Host "  [3] 1    (Skip all shadow meshes, fastest)"
        $sChoice = (Read-Host "Choose 1/2/3 [default: 1]").Trim()
        $ShadowMode = switch ($sChoice) {
            '2' { 'far' }
            '3' { '1' }
            default { '0' }
        }
    }

    if ($Reconfigure -and $StreamBudget -le 0) {
        Write-Host ""
        Write-Host "Optional VRAM streaming budget (MB) — prevents infinite loading on 6 GB cards:" -ForegroundColor Yellow
        Write-Host "  Enter 2400 for 6 GB GPUs (RX 5600 XT / GTX 1060 6 GB), or any custom MB (e.g. 4500), or press Enter for auto."
        $vChoice = (Read-Host "Stream budget MB [Enter = auto]").Trim()
        if ($vChoice -match '^\d+$' -and [int]$vChoice -gt 0) {
            $StreamBudget = [int]$vChoice
        } elseif ($vChoice -eq 'y' -or $vChoice -eq 'yes') {
            $StreamBudget = 2400
        }
    }

    if (-not $ShadowMode) { $ShadowMode = '0' }
    if (-not $Prompts) { $Prompts = 'auto' }

    $cfgObj = [ordered]@{
        gameExe      = $resolvedGame
        shadowMode   = $ShadowMode
        resolution   = $Resolution
        streamBudget = $StreamBudget
        displayMode  = $DisplayMode
        prompts      = $Prompts
        console      = $Console
    }
    $cfgObj | ConvertTo-Json | Set-Content -Path $configPath -Encoding UTF8
    Write-Host ""
    Write-Host "Saved settings to: $configPath" -ForegroundColor Green
    Write-Host "(You can edit resolution/streamBudget anytime in that JSON file, or run with -Reconfigure.)" -ForegroundColor Gray
    Write-Host ""
} else {
    if (-not $ShadowMode) { $ShadowMode = if ($saved -and $saved.shadowMode) { [string]$saved.shadowMode } else { '0' } }
    if (-not $Prompts)    { $Prompts    = if ($saved -and $saved.prompts)    { [string]$saved.prompts }    else { 'auto' } }
    if (-not $DisplayMode -and $saved -and $saved.displayMode -in @('windowed', 'borderless')) { $DisplayMode = [string]$saved.displayMode }
    if (-not $Resolution -and $saved -and $saved.resolution) { $Resolution = [string]$saved.resolution }
    if ($StreamBudget -le 0 -and $saved -and $saved.streamBudget) { $StreamBudget = [int]$saved.streamBudget }
}

$gameDir = Split-Path -Parent $resolvedGame

# Ensure persistent home / save data / shader cache / logs directories beside larp.exe
$dataDir  = if ([string]::IsNullOrWhiteSpace($env:LARP_DATA_DIR)) { Join-Path $larpDir 'data' } else { $env:LARP_DATA_DIR }
$cacheDir = if ([string]::IsNullOrWhiteSpace($env:LARP_CACHE_DIR)) { Join-Path $larpDir 'cache' } else { $env:LARP_CACHE_DIR }
$logsDir  = Join-Path $larpDir 'logs'
New-Item -ItemType Directory -Force -Path $dataDir, $cacheDir, $logsDir | Out-Null

$env:LARP_HOME = $larpDir
$env:LARP_DATA_DIR = $dataDir
$env:LARP_CACHE_DIR = $cacheDir
$env:LARP_GAME_DIR = $gameDir

# Auto-wire bundled runtime folders if present beside larp.exe
$shaderReplace = Join-Path $larpDir 'shader-replace'
if ((Test-Path $shaderReplace) -and [string]::IsNullOrWhiteSpace($env:LARP_SHADER_REPLACE)) { $env:LARP_SHADER_REPLACE = $shaderReplace }

$fsrDir = Join-Path $larpDir 'fidelityfx'
if ((Test-Path $fsrDir) -and [string]::IsNullOrWhiteSpace($env:LARP_FSR_PATH)) { $env:LARP_FSR_PATH = $fsrDir }

$dittoDir = Join-Path $larpDir 'dittosr'
if ((Test-Path (Join-Path $dittoDir 'amd_fidelityfx_dx12.dll')) -and [string]::IsNullOrWhiteSpace($env:LARP_DITTOSR_PATH)) { $env:LARP_DITTOSR_PATH = $dittoDir }

if ($Adapter) { $env:LARP_ADAPTER = $Adapter }
if ($Resolution) { $env:LARP_RESOLUTION = $Resolution }
if ($DisplayMode) { $env:LARP_DISPLAY_MODE = $DisplayMode }
if ([string]::IsNullOrWhiteSpace($env:LARP_ALLOW_NO_RT)) { $env:LARP_ALLOW_NO_RT = '1' }
$env:LARP_SKIP_SHADOW_MESH = $ShadowMode
$env:LARP_PROMPTS = $Prompts
if ([string]::IsNullOrWhiteSpace($env:LARP_DSP_REVERB)) { $env:LARP_DSP_REVERB = '1' }

if ($PipelineWaitMs -ge 0) { $env:LARP_PIPELINE_WAIT_MS = [string]$PipelineWaitMs }

if ($ViewLightTest) {
    $env:LARP_AMBIENT_WORLD_CACHE = '1'
    $env:LARP_FRAME_GENERATION = 'off'
}

if ($DebugDred) {
    $env:LARP_D3D12_DRED = '1'
    $env:LARP_D3D12_DEBUG = '1'
}

$argList = @('run', '--execute', '--console', $Console)
if ($StreamBudget -gt 0) {
    $argList += @('--stream-budget', "$StreamBudget")
}
if ($CardBudget -gt 0) {
    $argList += @('--card-budget', "$CardBudget")
}
$argList += $resolvedGame

$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$logPrefix = if ($DebugDred) { 'dred' } else { 'larp' }
$logFile = Join-Path $logsDir "$logPrefix-$stamp.log"

Write-Host "============================================================" -ForegroundColor Cyan
Write-Host "  Launching LARP No-Mesh Edition" -ForegroundColor Cyan
Write-Host "  Game    : $resolvedGame"
Write-Host "  Saves   : $dataDir"
Write-Host "  Cache   : $cacheDir"
Write-Host "  Log     : $logFile"
Write-Host "  DittoSR : $(if ($env:LARP_DITTOSR_PATH) { $env:LARP_DITTOSR_PATH } else { 'runtime not found' })"
Write-Host "  Shadows : $ShadowMode | Console: $Console | StreamBudget: $(if ($StreamBudget -gt 0) { "$StreamBudget MB" } else { 'auto' })"
Write-Host "  CardBudget: $(if ($CardBudget -gt 0) { "$CardBudget MB" } else { 'auto' }) | PipelineWait: $(if ($env:LARP_PIPELINE_WAIT_MS) { "$env:LARP_PIPELINE_WAIT_MS ms" } else { 'default' })"
if ($ViewLightTest) { Write-Host "  Experiment: world light cache only (FG off)" -ForegroundColor Yellow }
Write-Host "  Keys    : F10=Settings, F9=FPS Overlay, F7=First-Person; Alt+Enter=Fullscreen"
Write-Host "============================================================" -ForegroundColor Cyan

# Always record stderr/stdout to logs\ so crashes never leave an empty logs folder (#13)
$prevEap = $ErrorActionPreference
$ErrorActionPreference = 'Continue'
& $LarpExe @argList 2>&1 | Tee-Object -FilePath $logFile
$exitCode = $LASTEXITCODE
$ErrorActionPreference = $prevEap

if ($exitCode -ne 0) {
    Write-Host ""
    Write-Host "[!] larp.exe exited with code $exitCode" -ForegroundColor Red
    Write-Host "    Full log saved to: $logFile" -ForegroundColor Yellow
    if (-not $DebugDred) {
        Write-Host "    To capture a GPU crash DRED log, run: .\Play-LARP-NoMesh.cmd -DebugDred" -ForegroundColor Yellow
    }
    exit $exitCode
}
