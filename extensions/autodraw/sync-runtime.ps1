# Copies the Windows subset of an AutoDraw release into runtime/.
#
#   .\sync-runtime.ps1 -Source "D:\AutoDraw\runtime"
#   .\sync-runtime.ps1 -Source "D:\AutoDraw\runtime" -Force
#
# runtime/ is git-ignored: the binaries are third-party and about 73 MB.
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Source,
    [switch]$Force
)

$ErrorActionPreference = 'Stop'
$dest = Join-Path $PSScriptRoot 'runtime'
$source = (Resolve-Path -LiteralPath $Source).Path
$exe = Join-Path $source 'AutoDraw.exe'
if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) {
    throw "AutoDraw.exe was not found in $source. Point -Source at the folder that contains AutoDraw.exe."
}

if ((Test-Path -LiteralPath $dest) -and -not $Force) {
    throw "$dest already exists. Re-run with -Force to replace it."
}

# A running AutoDraw (the MCP child or the GUI) locks its own DLLs.
$running = Get-Process -Name AutoDraw -ErrorAction SilentlyContinue | Where-Object {
    $_.Path -and $_.Path.StartsWith($dest, [StringComparison]::OrdinalIgnoreCase)
}
if ($running) {
    $pids = ($running | ForEach-Object { $_.Id }) -join ', '
    throw "AutoDraw is running from $dest (PID $pids). Close it or stop the computer-use MCP server, then retry."
}

$staging = Join-Path $env:TEMP ("autodraw-sync-" + [guid]::NewGuid().ToString('n'))
New-Item -ItemType Directory -Force -Path $staging | Out-Null
try {
    $files = Get-ChildItem -LiteralPath $source -Recurse -File | Where-Object {
        if ($_.Extension -eq '.pdb') { return $false }
        # Keep runtimes\win and runtimes\win-x64 only.
        if ($_.FullName -match '\\runtimes\\([^\\]+)\\') {
            return $Matches[1] -in @('win', 'win-x64')
        }
        return $true
    }
    foreach ($file in $files) {
        $relative = $file.FullName.Substring($source.Length).TrimStart('\')
        $target = Join-Path $staging $relative
        New-Item -ItemType Directory -Force -Path (Split-Path -Parent $target) | Out-Null
        Copy-Item -LiteralPath $file.FullName -Destination $target
    }

    if (Test-Path -LiteralPath $dest) {
        try {
            Remove-Item -LiteralPath $dest -Recurse -Force
        }
        catch {
            throw "Could not replace $dest because a file is in use. Stop AutoDraw and the computer-use MCP server, then retry. $($_.Exception.Message)"
        }
    }
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $dest) | Out-Null
    Move-Item -LiteralPath $staging -Destination $dest

    $copied = Get-ChildItem -LiteralPath $dest -Recurse -File
    $size = ($copied | Measure-Object -Property Length -Sum).Sum
    $hash = (Get-FileHash -LiteralPath (Join-Path $dest 'AutoDraw.exe') -Algorithm SHA256).Hash
    Write-Host "Autodraw runtime synced to $dest"
    Write-Host ("files={0} bytes={1} exe_sha256={2}" -f $copied.Count, $size, $hash)
}
finally {
    if (Test-Path -LiteralPath $staging) {
        Remove-Item -LiteralPath $staging -Recurse -Force -ErrorAction SilentlyContinue
    }
}
