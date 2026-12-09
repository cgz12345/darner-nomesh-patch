param(
    [Parameter(Mandatory = $true)]
    [Alias('DarnerDir')]
    [string]$RepoDir,
    [ValidateSet('larp', 'darner')]
    [string]$Target = 'larp',
    [switch]$CheckOnly
)

$ErrorActionPreference = 'Stop'
$patchRel = if ($Target -eq 'larp') { 'patches\larp-nomesh-compat.patch' } else { 'patches\legacy\darner-nomesh-compat.patch' }
$patch = Join-Path $PSScriptRoot $patchRel

if (-not (Test-Path $patch)) {
    throw "Patch file not found: $patch"
}
if (-not (Test-Path (Join-Path $RepoDir '.git'))) {
    throw "Target directory is not a git repository: $RepoDir"
}

Push-Location $RepoDir
try {
    if ($CheckOnly) {
        git apply --check $patch
        Write-Host "Patch ($patchRel) applies cleanly to $RepoDir" -ForegroundColor Green
    } else {
        git apply --check $patch
        git apply $patch
        Write-Host "Successfully applied $patchRel to $RepoDir" -ForegroundColor Green
    }
} finally {
    Pop-Location
}
