param(
    [Parameter(Mandatory = $true)]
    [string]$DarnerDir,
    [switch]$CheckOnly
)

$ErrorActionPreference = 'Stop'
$patch = Join-Path $PSScriptRoot 'patches\darner-nomesh-compat.patch'

if (-not (Test-Path $patch)) {
    throw "Patch file not found: $patch"
}
if (-not (Test-Path (Join-Path $DarnerDir '.git'))) {
    throw "Target directory is not a git repository: $DarnerDir"
}

Push-Location $DarnerDir
try {
    if ($CheckOnly) {
        git apply --check $patch
        Write-Host "Patch applies cleanly to $DarnerDir" -ForegroundColor Green
    } else {
        git apply --check $patch
        git apply $patch
        Write-Host "Successfully applied darner-nomesh-compat.patch to $DarnerDir" -ForegroundColor Green
    }
} finally {
    Pop-Location
}
