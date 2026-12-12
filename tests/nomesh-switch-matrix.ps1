param(
    [switch]$Gpu
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$launcher = Join-Path $root 'examples/Launch-LARP-NoMesh.ps1'
$engine = (Get-Process -Id $PID).Path
$work = Join-Path ([IO.Path]::GetTempPath()) ('nomesh-switch-' + [guid]::NewGuid())
$matrix = @{
    LARP_MESH_EMULATION = '0'
    LARP_NO_BARYCENTRICS = '0'
    LARP_ALLOW_NO_RT = '0'
    LARP_DSP_REVERB = '0'
    LARP_SKIP_SHADOW_MESH = 'keep=3'
    LARP_PROMPTS = 'playstation'
    LARP_RESOLUTION = '1280x720'
    LARP_DISPLAY_MODE = 'borderless'
    LARP_D3D12_DEBUG = '1'
    LARP_D3D12_DRED = '1'
    LARP_D3D12_GBV = '1'
    LARP_MESH_EMU_BATCH = '0'
    LARP_MESH_EMU_COMPACT = '1'
    LARP_MESH_FAST = '1'
    LARP_MESH_EMU_CLEAR = '1'
    LARP_MESH_EMU_GUARD_POS = '1'
    LARP_MESH_EMU_VALIDATE_VS = '1'
    LARP_MESH_EMU_GROUP_CAP = '256'
    LARP_MESH_EMU_MB = '4'
    LARP_WCHEAP_MIRROR = '0'
    LARP_AMBIENT_FLOOR = '0'
    LARP_AMBIENT_SPECULAR = '0'
    LARP_RT_MISS = '0'
    LARP_EMULATE_BARYCENTRICS = '1'
    LARP_FRAME_GENERATION = 'off'
    LARP_FRAME_GENERATOR = 'mvfg'
    LARP_EXPOSURE = '0.5'
    LARP_SHADER_REPLACE = 'custom-replace'
    LARP_FSR_PATH = 'custom-fsr'
}
$names = @($matrix.Keys) + 'LARP_MESH_EMU_BATCH_LIMIT', 'LARP_TEST_CAPTURE'
$original = @{}
foreach ($name in $names) { $original[$name] = [Environment]::GetEnvironmentVariable($name, 'Process') }
function Set-Flag([string]$name, $value) {
    if ($null -eq $value) { Remove-Item -LiteralPath "Env:$name" -ErrorAction SilentlyContinue }
    else { [Environment]::SetEnvironmentVariable($name, [string]$value, 'Process') }
}
function Assert-Flags($actual, $expected) {
    foreach ($name in $expected.Keys) {
        if ([string]$actual.$name -cne [string]$expected[$name]) {
            throw "Flag $name expected '$($expected[$name])', got '$($actual.$name)'"
        }
    }
}
try {
    New-Item -ItemType Directory -Path $work | Out-Null
    New-Item -ItemType Directory -Path (Join-Path $work 'shader-replace'), (Join-Path $work 'fidelityfx') | Out-Null
    $mock = Join-Path $work 'larp-mock.ps1'
    $game = Join-Path $work 'dummy-title.exe'
    New-Item -ItemType File -Path $game | Out-Null
    @'
$values = @{}
Get-ChildItem Env:LARP_* | ForEach-Object { $values[$_.Name] = $_.Value }
$values | ConvertTo-Json | Set-Content -Path $env:LARP_TEST_CAPTURE
exit 0
'@ | Set-Content $mock
    $capture = Join-Path $work 'capture.json'
    Set-Flag LARP_TEST_CAPTURE $capture
    foreach ($name in $matrix.Keys) { Set-Flag $name $null }
    & $engine -NoProfile -ExecutionPolicy Bypass -File $launcher -GameExe $game -LarpExe $mock
    if ($LASTEXITCODE -ne 0) { throw "Default launch failed: $LASTEXITCODE" }
    Assert-Flags (Get-Content $capture -Raw | ConvertFrom-Json) @{
        LARP_MESH_EMULATION=$null; LARP_NO_BARYCENTRICS=$null; LARP_ALLOW_NO_RT='1';
        LARP_DSP_REVERB='1'; LARP_SKIP_SHADOW_MESH='0'; LARP_PROMPTS='auto';
        LARP_SHADER_REPLACE=(Join-Path $work 'shader-replace'); LARP_FSR_PATH=(Join-Path $work 'fidelityfx')
    }
    foreach ($name in $matrix.Keys) { Set-Flag $name $matrix[$name] }
    & $engine -NoProfile -ExecutionPolicy Bypass -File $launcher -GameExe $game -LarpExe $mock
    if ($LASTEXITCODE -ne 0) { throw "Override launch failed: $LASTEXITCODE" }
    Assert-Flags (Get-Content $capture -Raw | ConvertFrom-Json) $matrix
    & $engine -NoProfile -ExecutionPolicy Bypass -File $launcher -GameExe $game -LarpExe $mock -ShadowMode 'keep=2' -Prompts 'xbox' -DebugDred
    if ($LASTEXITCODE -ne 0) { throw "Explicit argument launch failed: $LASTEXITCODE" }
    Assert-Flags (Get-Content $capture -Raw | ConvertFrom-Json) @{
        LARP_SKIP_SHADOW_MESH='keep=2'; LARP_PROMPTS='xbox'; LARP_D3D12_DEBUG='1'; LARP_D3D12_DRED='1'
    }
    Write-Host 'Launcher switch inheritance: PASS'
    if ($Gpu) {
        foreach ($name in $matrix.Keys) { Set-Flag $name $null }
        Set-Flag LARP_D3D12_DEBUG '1'
        Set-Flag LARP_D3D12_DRED '1'
        Set-Flag LARP_D3D12_GBV '1'
        Push-Location (Join-Path $root 'larp')
        try {
            foreach ($batch in '0','1') {
                foreach ($compact in '0','1') {
                    foreach ($fast in '0','1') {
                        Set-Flag LARP_MESH_EMU_BATCH $batch
                        Set-Flag LARP_MESH_EMU_COMPACT $compact
                        Set-Flag LARP_MESH_FAST $fast
                        $log = Join-Path $work "mesh-$batch-$compact-$fast.log"
                        $previous = $ErrorActionPreference
                        $ErrorActionPreference = 'Continue'
                        try {
                            & cargo test -p larp-gpu --lib v100_mesh_emu_full_e2e_test -- --nocapture 2>&1 | Tee-Object -FilePath $log
                            $result = $LASTEXITCODE
                        } finally { $ErrorActionPreference = $previous }
                        if ($result -ne 0 -or -not (Select-String -Path $log -SimpleMatch 'mesh E2E: 128 nonempty draws')) {
                            throw "GPU case batch=$batch compact=$compact fast=$fast did not complete on a GPU"
                        }
                    }
                }
            }
        } finally { Pop-Location }
        Write-Host 'GPU mesh runtime configuration matrix: PASS'
    }
} finally {
    foreach ($name in $names) { Set-Flag $name $original[$name] }
    if (Test-Path $work) { Remove-Item -LiteralPath $work -Recurse -Force }
}
