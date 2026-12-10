<#
.SYNOPSIS
  Fast edit-compile-run loop for OpenCode (Rune) on Windows.

.DESCRIPTION
  Runs `opencode-desktop` with the `dev-fast` profile (no PDB, 64 codegen units, `rune` at -O2),
  skips optional stories and the office feature crate via `--no-default-features --features knobs`,
  and enables plugin hot reload (`--plugin-hot`).

  Pass `-Sccache` (or `OPENCODE_DEV_SCCACHE=1`) when using `sccache >= 0.21` across multiple
  git worktrees: remaps the worktree root to `/w` via a Cargo `--config` TOML array (preserving
  hybrid static-CRT flags and paths containing spaces) and sets `SCCACHE_BASEDIRS` while keeping
  `CARGO_MANIFEST_DIR` / `CARGO_MANIFEST_PATH` verbatim so live plugin loading stays worktree-local.

.EXAMPLE
  pwsh scripts/dev-fast.ps1
  pwsh scripts/dev-fast.ps1 -Sccache
  pwsh scripts/dev-fast.ps1 --server http://127.0.0.1:4096
  pwsh scripts/dev-fast.ps1 -Office
#>
param(
  [switch]$Office,
  [switch]$Sccache
)
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Split-Path $PSScriptRoot -Parent)).Path.TrimEnd('\', '/')
$features = if ($Office -or $env:OPENCODE_DEV_OFFICE -eq '1') { 'knobs,office' } else { 'knobs' }
$useSccache = $Sccache -or $env:OPENCODE_DEV_SCCACHE -eq '1'

$cargoArgs = @('run', '--profile', 'dev-fast', '-p', 'opencode-desktop', '--no-default-features', '--features', $features)

$prevBasedirs = [Environment]::GetEnvironmentVariable('SCCACHE_BASEDIRS', 'Process')
$prevVerbatim = [Environment]::GetEnvironmentVariable('SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS', 'Process')
$touchedEnv = $false

Push-Location $root
try {
  if ($useSccache) {
    $touchedEnv = $true
    # Honor explicit empty SCCACHE_BASEDIRS opt-out; otherwise include the canonical checkout root.
    if ($null -eq $prevBasedirs) {
      $env:SCCACHE_BASEDIRS = $root
    } elseif ($prevBasedirs.Length -gt 0) {
      $parts = $prevBasedirs -split ';'
      if ($parts -notcontains $root) {
        $env:SCCACHE_BASEDIRS = "$root;$prevBasedirs"
      }
    }

    # Always keep CARGO_MANIFEST_DIR & CARGO_MANIFEST_PATH verbatim so apps/desktop loads this worktree's plugins.
    $verbatimList = [System.Collections.Generic.List[string]]::new()
    if (-not [string]::IsNullOrWhiteSpace($prevVerbatim)) {
      foreach ($item in ($prevVerbatim -split ',')) {
        $t = $item.Trim()
        if ($t) { $verbatimList.Add($t) }
      }
    }
    foreach ($req in @('CARGO_MANIFEST_DIR', 'CARGO_MANIFEST_PATH')) {
      if ($verbatimList -notcontains $req) { $verbatimList.Add($req) }
    }
    $env:SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS = ($verbatimList -join ',')

    $hasRustflags = ($null -ne [Environment]::GetEnvironmentVariable('RUSTFLAGS', 'Process')) -or
                    ($null -ne [Environment]::GetEnvironmentVariable('CARGO_ENCODED_RUSTFLAGS', 'Process'))
    if ($hasRustflags) {
      Write-Warning 'dev-fast: RUSTFLAGS or CARGO_ENCODED_RUSTFLAGS is set; skipping --remap-path-prefix injection.'
    } else {
      $hostTriple = ((rustc -vV | Select-String '^host: ').Line -replace '^host: ', '').Trim()
      $rfVar = 'CARGO_TARGET_' + ($hostTriple.ToUpperInvariant() -replace '[-.]', '_') + '_RUSTFLAGS'
      if ($null -ne [Environment]::GetEnvironmentVariable($rfVar, 'Process')) {
        Write-Warning "dev-fast: $rfVar is set; skipping --remap-path-prefix injection."
      } else {
        # Serialize as a TOML basic string inside a 1-element array so spaces and backslashes never split.
        $escapedFlag = "--remap-path-prefix=$root=/w" | ConvertTo-Json -Compress
        $cargoArgs += @('--config', "target.$hostTriple.rustflags=[$escapedFlag]")
      }
    }
  }

  $cargoArgs += @('--', '--live', '--plugin-hot') + $Args
  & cargo @cargoArgs
  exit $LASTEXITCODE
} finally {
  Pop-Location
  if ($touchedEnv) {
    [Environment]::SetEnvironmentVariable('SCCACHE_BASEDIRS', $prevBasedirs, 'Process')
    [Environment]::SetEnvironmentVariable('SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS', $prevVerbatim, 'Process')
  }
}
