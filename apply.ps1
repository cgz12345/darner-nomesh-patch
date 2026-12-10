param(
    [Parameter(Mandatory = $true)]
    [Alias('DarnerDir')]
    [string]$RepoDir,
    [ValidateSet('larp', 'darner')]
    [string]$Target = 'larp',
    [switch]$CheckOnly,
    [switch]$BaseOnly
)

$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path -LiteralPath $RepoDir).Path
$patchDir = Join-Path $PSScriptRoot 'patches'
$series = if ($Target -eq 'darner') {
    @('legacy/darner-nomesh-compat.patch')
} elseif ($BaseOnly -or -not (Test-Path (Join-Path $patchDir 'series.txt'))) {
    @('larp-nomesh-compat.patch')
} else {
    @(Get-Content (Join-Path $patchDir 'series.txt') | Where-Object { $_ -and $_ -notmatch '^\s*#' })
}
$patches = @(foreach ($name in $series) {
    if ($name -notmatch '^(legacy/)?[A-Za-z0-9.-]+\.patch$') { throw "Invalid patch name: $name" }
    $path = Join-Path $patchDir $name
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        $path = Join-Path $PSScriptRoot (Split-Path $name -Leaf)
    }
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { throw "Patch not found: $name" }
    (Resolve-Path -LiteralPath $path).Path
})
if (-not $patches.Count) { throw 'Empty patch series' }
git -C $repo rev-parse --is-inside-work-tree | Out-Null
if ($LASTEXITCODE -ne 0) { throw "Not a Git worktree: $repo" }
$dirty = @(git -C $repo status --porcelain)
if ($LASTEXITCODE -ne 0) { throw 'Git status failed' }
if ($dirty.Count -ne 0) { throw 'Target must be clean. Commit or move your local changes first.' }

function Apply-Series([string]$Directory) {
    foreach ($patch in $patches) {
        git -C $Directory apply --check $patch
        if ($LASTEXITCODE -ne 0) { throw "Patch check failed: $patch" }
        git -C $Directory apply $patch
        if ($LASTEXITCODE -ne 0) { throw "Patch apply failed: $patch" }
    }
}
$temp = Join-Path ([IO.Path]::GetTempPath()) ("larp-patch-" + [guid]::NewGuid().ToString('N'))
git -C $repo worktree add --detach $temp HEAD
if ($LASTEXITCODE -ne 0) { throw 'Could not create isolated validation worktree' }
try {
    Apply-Series $temp
} finally {
    git -C $repo worktree remove --force $temp
    if ($LASTEXITCODE -ne 0) { Write-Warning "Temporary validation worktree remains at $temp" }
}
if (-not $CheckOnly) { Apply-Series $repo }
Write-Host "Verified $($patches.Count) patches; applied=$(-not $CheckOnly)" -ForegroundColor Green
