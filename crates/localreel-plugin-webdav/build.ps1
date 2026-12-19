# Builds the WebDAV plugin and stages an old-format .lrplug package directory in pkg/.
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$targetDir = if ($env:CARGO_TARGET_DIR) {
    if ([System.IO.Path]::IsPathRooted($env:CARGO_TARGET_DIR)) {
        $env:CARGO_TARGET_DIR
    } else {
        Join-Path $root $env:CARGO_TARGET_DIR
    }
} else {
    Join-Path $root 'target'
}
Set-Location $root
cargo build --release --locked --offline -j 1 -p localreel-plugin-webdav
$binary = Join-Path $targetDir 'release\webdav-plugin.exe'
if (-not (Test-Path $binary)) { throw "missing $binary" }
New-Item -ItemType Directory -Force -Path 'pkg\bin' | Out-Null
Copy-Item 'manifest.json' 'pkg\manifest.json' -Force
Copy-Item $binary 'pkg\bin\webdav-plugin.exe' -Force
Write-Host 'plugin staged in pkg/'
