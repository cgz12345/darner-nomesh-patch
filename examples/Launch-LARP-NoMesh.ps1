<#
.SYNOPSIS
    Ready-to-run launcher for LARP No-Mesh Edition (Volta / Pascal / RDNA 1).
    Automatically detects `shader-replace` and `fidelityfx` folders beside `larp.exe`.
.EXAMPLE
    .\Launch-LARP-NoMesh.ps1 -GameExe "D:\Games\GTA6\game_scarlett_master.exe"
#>
param(
    [Parameter(Mandatory = $true)]
    [string]$GameExe,
    [string]$LarpExe = (Join-Path $PSScriptRoot 'larp.exe'),
    [string]$Adapter = '',
    [ValidateSet('series-s', 'series-x')]
    [string]$Console = 'series-s',
    [ValidateSet('0', 'far', 'keep=1', '1')]
    [string]$ShadowMode = 'far',
    [ValidateSet('auto', 'xbox', 'ps', 'keys')]
    [string]$Prompts = 'auto'
)

$ErrorActionPreference = 'Stop'
if (-not (Test-Path $LarpExe)) {
    throw "larp.exe not found at: $LarpExe"
}
$larpDir = Split-Path -Parent (Resolve-Path $LarpExe)

# Auto-wire bundled runtime folders if present beside larp.exe
$shaderReplace = Join-Path $larpDir 'shader-replace'
if (Test-Path $shaderReplace) { $env:LARP_SHADER_REPLACE = $shaderReplace }

$fsrDir = Join-Path $larpDir 'fidelityfx'
if (Test-Path $fsrDir) { $env:LARP_FSR_PATH = $fsrDir }

if ($Adapter) { $env:LARP_ADAPTER = $Adapter }
$env:LARP_MESH_EMULATION = '1'
$env:LARP_NO_BARYCENTRICS = '1'
$env:LARP_ALLOW_NO_RT = '1'
$env:LARP_MESH_EMU_BATCH = '1'
$env:LARP_AMBIENT_SPECULAR = '0.75,0.12'
$env:LARP_SKIP_SHADOW_MESH = $ShadowMode
$env:LARP_PROMPTS = $Prompts
$env:LARP_DSP_REVERB = '0'

# Ensure debug layers are unset for normal play
Remove-Item Env:LARP_D3D12_DEBUG -ErrorAction SilentlyContinue
Remove-Item Env:LARP_D3D12_DRED -ErrorAction SilentlyContinue
Remove-Item Env:LARP_D3D12_GBV -ErrorAction SilentlyContinue

& $LarpExe run --execute --console $Console $GameExe
