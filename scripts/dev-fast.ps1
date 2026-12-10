<#
.SYNOPSIS
  Fast edit-compile-run loop for OpenCode (Rune) on Windows.

.DESCRIPTION
  Runs `opencode-desktop` with the `dev-fast` profile (debug = 0 on workspace crates, 64 codegen
  units, `rune` at -O2), skips optional stories and the office feature crate via
  `--no-default-features --features knobs`, and enables plugin hot reload (`--plugin-hot`).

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

$hadBasedirs = Test-Path Env:SCCACHE_BASEDIRS
$prevBasedirs = if ($hadBasedirs) { $env:SCCACHE_BASEDIRS } else { $null }
$hadVerbatim = Test-Path Env:SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS
$prevVerbatim = if ($hadVerbatim) { $env:SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS } else { $null }
$touchedEnv = $false

# Read an optional simple string value from user ~/.cargo/config.toml so launcher exports never
# clobber Cargo [env] cache protections or mask [build].rustflags.
function Get-CargoUserConfigText {
  $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
  $cfgPath = Join-Path $cargoHome 'config.toml'
  if (Test-Path -LiteralPath $cfgPath) { return Get-Content -LiteralPath $cfgPath -Raw }
  return ''
}

Push-Location $root
try {
  if ($useSccache) {
    $touchedEnv = $true
    $userCfgText = Get-CargoUserConfigText

    # Honor explicit empty SCCACHE_BASEDIRS opt-out (skip both basedir and /w remap).
    $explicitEmptyBasedirs = $hadBasedirs -and ($prevBasedirs.Length -eq 0)
    if ($explicitEmptyBasedirs) {
      Write-Warning 'dev-fast: SCCACHE_BASEDIRS is explicitly empty; skipping basedir and --remap-path-prefix injection.'
    } else {
      # Merge shell SCCACHE_BASEDIRS with any Cargo [env] SCCACHE_BASEDIRS so configured roots survive.
      $basedirsList = [System.Collections.Generic.List[string]]::new()
      $basedirsList.Add($root)
      $sources = @()
      if ($hadBasedirs) { $sources += $prevBasedirs }
      if ($userCfgText -match '(?m)^s*SCCACHE_BASEDIRSs*=s*["'']([^"'']*)["'']') {
        $sources += $Matches[1]
      }
      foreach ($src in $sources) {
        foreach ($part in ($src -split ';')) {
          $p = $part.Trim()
          if ($p -and ($basedirsList -notcontains $p)) { $basedirsList.Add($p) }
        }
      }
      $env:SCCACHE_BASEDIRS = ($basedirsList -join ';')

      # Merge shell + Cargo [env] verbatim env-deps and ensure CARGO_MANIFEST_DIR/PATH stay verbatim.
      $verbatimList = [System.Collections.Generic.List[string]]::new()
      $vSources = @()
      if ($hadVerbatim) { $vSources += $prevVerbatim }
      if ($userCfgText -match '(?m)^s*SCCACHE_BASEDIRS_VERBATIM_ENV_DEPSs*=s*["'']([^"'']*)["'']') {
        $vSources += $Matches[1]
      }
      foreach ($src in $vSources) {
        foreach ($item in ($src -split ',')) {
          $t = $item.Trim()
          if ($t -and ($verbatimList -notcontains $t)) { $verbatimList.Add($t) }
        }
      }
      foreach ($req in @('CARGO_MANIFEST_DIR', 'CARGO_MANIFEST_PATH')) {
        if ($verbatimList -notcontains $req) { $verbatimList.Add($req) }
      }
      $env:SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS = ($verbatimList -join ',')

      $hasGlobalFlags = (Test-Path Env:RUSTFLAGS) -or
                        (Test-Path Env:CARGO_ENCODED_RUSTFLAGS) -or
                        (Test-Path Env:CARGO_BUILD_RUSTFLAGS) -or
                        ($userCfgText -match '(?ms)^s*[build][^[]*^s*rustflagss*=')
      if ($hasGlobalFlags) {
        Write-Warning 'dev-fast: RUSTFLAGS / CARGO_ENCODED_RUSTFLAGS / build.rustflags is set; skipping --remap-path-prefix injection.'
      } else {
        $hostTriple = ((rustc -vV | Select-String '^host: ').Line -replace '^host: ', '').Trim()
        $rfVar = 'CARGO_TARGET_' + ($hostTriple.ToUpperInvariant() -replace '[-.]', '_') + '_RUSTFLAGS'
        if (Test-Path "Env:$rfVar") {
          Write-Warning "dev-fast: $rfVar is set; skipping --remap-path-prefix injection."
        } else {
          # Serialize as a TOML basic string inside a 1-element array so spaces and backslashes never split.
          $escapedFlag = "--remap-path-prefix=$root=/w" | ConvertTo-Json -Compress
          $cargoArgs += @('--config', "target.$hostTriple.rustflags=[$escapedFlag]")
        }
      }
    }
  }

  $cargoArgs += @('--', '--live', '--plugin-hot') + $Args
  & cargo @cargoArgs
  exit $LASTEXITCODE
} finally {
  Pop-Location
  if ($touchedEnv) {
    if ($hadBasedirs) {
      $env:SCCACHE_BASEDIRS = $prevBasedirs
    } else {
      Remove-Item Env:SCCACHE_BASEDIRS -ErrorAction SilentlyContinue
    }
    if ($hadVerbatim) {
      $env:SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS = $prevVerbatim
    } else {
      Remove-Item Env:SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS -ErrorAction SilentlyContinue
    }
  }
}
