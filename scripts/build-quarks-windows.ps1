[CmdletBinding()]
param(
    [switch]$Offline
)

$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT' -or -not $env:LOCALAPPDATA) {
    throw 'Run this script from a regular Windows PowerShell session.'
}

$workspace = Join-Path (Split-Path -Parent $PSScriptRoot) 'codex-rs'
$quarksTarget = Join-Path $env:LOCALAPPDATA 'Quarks\target'
$cargoArgs = @(
    'build', '--locked', '--target-dir', $quarksTarget
    '-p', 'quarks'
    '-p', 'codex-windows-sandbox'
    '-p', 'codex-code-mode-host'
    '--bin', 'quarks'
    '--bin', 'codex-command-runner'
    '--bin', 'codex-windows-sandbox-setup'
    '--bin', 'codex-code-mode-host'
)
if ($Offline) {
    $cargoArgs += '--offline'
}

Push-Location -LiteralPath $workspace
try {
    & cargo @cargoArgs
    $cargoExit = $LASTEXITCODE
} finally {
    Pop-Location
}
if ($cargoExit -ne 0) {
    exit $cargoExit
}

Write-Output (Join-Path $quarksTarget 'debug\quarks.exe')
