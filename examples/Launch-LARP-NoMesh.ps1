<#
.SYNOPSIS
    Example launcher for LARP No-Mesh Edition (Volta / Pascal / RDNA 1).
.EXAMPLE
    .\Launch-LARP-NoMesh.ps1 -LarpExe ".\larp.exe" -GameExe "D:\Games\GTA6\game_scarlett_master.exe"
#>
param(
    [Parameter(Mandatory = $true)]
    [string]$LarpExe,
    [Parameter(Mandatory = $true)]
    [string]$GameExe,
    [string]$Adapter = '',
    [ValidateSet('series-s', 'series-x')]
    [string]$Console = 'series-s',
    [ValidateSet('0', 'far', 'keep=1', '1')]
    [string]$ShadowMode = 'far',
    [ValidateSet('auto', 'xbox', 'ps', 'keys')]
    [string]$Prompts = 'auto'
)

$ErrorActionPreference = 'Stop'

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
