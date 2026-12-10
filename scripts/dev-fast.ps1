<#
.SYNOPSIS
  Fast edit-compile-run loop for OpenCode (Rune) on Windows.

.DESCRIPTION
  Runs `opencode-desktop` with the `dev-fast` profile (`debug = 0` on workspace crates, 64 codegen
  units, `rune` at `-O2`; note Windows MSVC still writes a PDB for std/CRT), skips optional stories
  and the office feature crate via `--no-default-features --features knobs`, and enables plugin hot
  reload (`--plugin-hot`).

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

# Parse simple [build] and [env] entries from the user Cargo config file Cargo selects (`config`
# takes precedence over `config.toml`), supporting bare and quoted TOML keys and stripping trailing
# comments outside quotes. Inline tables, dotted keys, or unsupported forms mark Unparseable so the
# launcher skips injection rather than silently dropping user settings.
function Read-CargoUserConfig {
  $res = @{
    HasBuildRustflags = $false
    HasBasedirs       = $false
    Basedirs          = ''
    HasVerbatim       = $false
    Verbatim          = ''
    Unparseable       = $false
  }
  $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
  $legacyPath = Join-Path $cargoHome 'config'
  $tomlPath = Join-Path $cargoHome 'config.toml'
  $cfgPath = if (Test-Path -LiteralPath $legacyPath) { $legacyPath } elseif (Test-Path -LiteralPath $tomlPath) { $tomlPath } else { $null }
  if (-not $cfgPath) { return $res }

  $section = ''
  foreach ($rawLine in (Get-Content -LiteralPath $cfgPath)) {
    # Strip comments outside single/double quotes.
    $inSingle = $false; $inDouble = $false; $escaped = $false
    $sb = [System.Text.StringBuilder]::new()
    for ($i = 0; $i -lt $rawLine.Length; $i++) {
      $ch = $rawLine[$i]
      if ($escaped) { [void]$sb.Append($ch); $escaped = $false; continue }
      if ($inDouble -and $ch -eq '\') { [void]$sb.Append($ch); $escaped = $true; continue }
      if (-not $inSingle -and $ch -eq '"') { $inDouble = -not $inDouble; [void]$sb.Append($ch); continue }
      if (-not $inDouble -and $ch -eq "'") { $inSingle = -not $inSingle; [void]$sb.Append($ch); continue }
      if (-not $inSingle -and -not $inDouble -and $ch -eq '#') { break }
      [void]$sb.Append($ch)
    }
    $line = $sb.ToString().Trim()
    if (-not $line) { continue }
    if ($line -match '^\[([^\[\]]+)\]$') {
      $hdr = $Matches[1].Trim()
      if ($hdr -match '(SCCACHE_BASEDIRS|SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS|rustflags)') {
        $res.Unparseable = $true
      }
      if ($hdr -match '^["'']?([^"''\.]+)["'']?$') { $section = $Matches[1].Trim() } else { $section = $hdr }
      continue
    }
    if ($section -eq 'build' -and $line -match '^["'']?rustflags["'']?\s*=') {
      $res.HasBuildRustflags = $true
    } elseif ($section -eq 'env' -and $line -match '^["'']?(SCCACHE_BASEDIRS|SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS)["'']?\s*=\s*(.+)$') {
      $key = $Matches[1]
      $val = $Matches[2].Trim()
      $parsed = $null
      if ($val -match "^'([^']*)'$") {
        $parsed = $Matches[1]
      } elseif ($val -match '^"((?:[^"\\]|\\.)*)"$') {
        try { $parsed = ($val | ConvertFrom-Json) } catch { $res.Unparseable = $true }
      } else {
        $res.Unparseable = $true
      }
      if ($null -ne $parsed) {
        if ($key -eq 'SCCACHE_BASEDIRS') {
          $res.HasBasedirs = $true; $res.Basedirs = [string]$parsed
        } else {
          $res.HasVerbatim = $true; $res.Verbatim = [string]$parsed
        }
      }
    } elseif ($line -match '(SCCACHE_BASEDIRS|SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS|build["'']?\s*\.\s*["'']?rustflags)') {
      $res.Unparseable = $true
    }
  }
  return $res
}

Push-Location $root
try {
  if ($useSccache) {
    $cfg = Read-CargoUserConfig
    $explicitEmptyBasedirs = ($hadBasedirs -and $prevBasedirs.Length -eq 0) -or
                             (-not $hadBasedirs -and $cfg.HasBasedirs -and $cfg.Basedirs.Length -eq 0)
    if ($cfg.Unparseable) {
      Write-Warning 'dev-fast: user Cargo config uses an inline table or unsupported TOML form for sccache/rustflags; skipping -Sccache injection to preserve settings.'
    } elseif ($explicitEmptyBasedirs) {
      Write-Warning 'dev-fast: SCCACHE_BASEDIRS is explicitly empty; skipping basedir and --remap-path-prefix injection.'
    } else {
      $touchedEnv = $true
      $basedirsList = [System.Collections.Generic.List[string]]::new()
      $basedirsList.Add($root)
      $sources = @()
      if ($hadBasedirs) { $sources += $prevBasedirs }
      if ($cfg.HasBasedirs -and $cfg.Basedirs.Length -gt 0) { $sources += $cfg.Basedirs }
      foreach ($src in $sources) {
        foreach ($part in ($src -split ';')) {
          $p = $part.Trim()
          if ($p -and ($basedirsList -notcontains $p)) { $basedirsList.Add($p) }
        }
      }
      $env:SCCACHE_BASEDIRS = ($basedirsList -join ';')

      $verbatimList = [System.Collections.Generic.List[string]]::new()
      $vSources = @()
      if ($hadVerbatim) { $vSources += $prevVerbatim }
      if ($cfg.HasVerbatim -and $cfg.Verbatim.Length -gt 0) { $vSources += $cfg.Verbatim }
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
                        $cfg.HasBuildRustflags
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
