<#
.SYNOPSIS
    Restores a bundle written by export-private-config.ps1 into this checkout.

.DESCRIPTION
    Repository files are restored only where this checkout's .gitignore ignores them, so a
    restored file can never be committed. A file that already exists with different content
    is kept unless -Force is given; replaced and merged files are first copied to -BackupDir,
    outside the repository. SSH known_hosts is merged, and restored SSH files are limited to
    the current user. A repo-local git identity is set only when none is configured.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File .\scripts\import-private-config.ps1 -Bundle D:\silkwarp-private.swpriv -ListOnly
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Bundle,
    [switch]$ListOnly,
    [switch]$Force,
    [switch]$SkipSsh,
    [string]$SshDir = "",
    [string]$AppDataDir = "",
    [string]$BackupDir = "",
    [System.Security.SecureString]$Passphrase
)

$ErrorActionPreference = "Stop"
. (Join-Path $PSScriptRoot "private-bundle-common.ps1")

$Root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path.TrimEnd("\")
if (-not $SshDir) { $SshDir = Join-Path $HOME ".ssh" }
if (-not $AppDataDir) { $AppDataDir = $env:APPDATA }
if (-not $BackupDir) { $BackupDir = Join-Path $env:LOCALAPPDATA ("SilkWarp\import-backups\" + (Get-Date -Format "yyyyMMdd-HHmmss")) }
$SshDir = Resolve-FullPath $SshDir; $AppDataDir = Resolve-FullPath $AppDataDir; $BackupDir = Resolve-FullPath $BackupDir
$BundlePath = (Resolve-Path -LiteralPath $Bundle).Path
$Git = Resolve-GitExe

$password = Get-BundlePassphrase -Passphrase $Passphrase
Write-Host "==> Decrypting $BundlePath" -ForegroundColor Cyan
$entries = Read-ZipEntries (Unprotect-BundleBytes ([IO.File]::ReadAllBytes($BundlePath)) $password)
if (-not $entries.Contains("manifest.json")) { throw "The bundle has no manifest.json." }
$manifest = [Text.Encoding]::UTF8.GetString($entries["manifest.json"]) | ConvertFrom-Json

# 1. Validate every entry and resolve its destination before anything is written.
$plan = New-Object System.Collections.Generic.List[object]
foreach ($name in @($entries.Keys)) {
    if ($name -eq "manifest.json") { continue }
    $kind, $rel = $name -split "/", 2
    if ($kind -eq "repo") { $base = $Root }
    elseif ($kind -eq "ssh") { $base = $SshDir }
    elseif ($kind -eq "appdata" -and $rel -match '^(silkwarp-desktop|SilkWarp)/silkwarp\.config\.json$') { $base = $AppDataDir }
    else { throw "Unexpected bundle entry: $name" }
    $plan.Add([pscustomobject]@{ Name = $name; Kind = $kind; Rel = $rel; Target = (Resolve-ChildPath $base $rel); Bytes = $entries[$name]; Status = ""; Extra = @() })
}

# 2. Repository files are restored only where this checkout's .gitignore ignores them.
$ignored = @{}
$repoRels = @($plan | Where-Object { $_.Kind -eq "repo" } | ForEach-Object { $_.Rel })
if ($repoRels.Count) {
    $check = Invoke-GitText -Git $Git -WorkDir $Root -Arguments @("check-ignore", "--stdin", "-z") -InputText (($repoRels -join [char]0) + [char]0)
    if ($check.ExitCode -gt 1) { throw "git check-ignore failed. Is $Root a git checkout?" }
    foreach ($p in $check.Text.Split([char]0)) { if ($p) { $ignored[$p] = $true } }
}

# 3. Decide what happens to each file.
foreach ($item in $plan) {
    if ($item.Kind -eq "repo" -and -not $ignored.ContainsKey($item.Rel)) { $item.Status = "skip (not git-ignored here)"; continue }
    if ($item.Kind -eq "ssh" -and $SkipSsh) { $item.Status = "skip (-SkipSsh)"; continue }
    if (-not (Test-Path -LiteralPath $item.Target)) { $item.Status = "new"; continue }
    if ((Get-BytesSha256 ([IO.File]::ReadAllBytes($item.Target))) -eq (Get-BytesSha256 $item.Bytes)) { $item.Status = "unchanged"; continue }
    if ($item.Kind -eq "ssh" -and $item.Rel -eq "known_hosts") {
        $have = [IO.File]::ReadAllText($item.Target) -split "`r?`n"
        $item.Extra = @(([Text.Encoding]::UTF8.GetString($item.Bytes) -split "`r?`n") | Where-Object { $_.Trim() -and ($have -cnotcontains $_) })
        $item.Status = if ($item.Extra.Count) { "merge (+$($item.Extra.Count) lines)" } else { "unchanged" }
        continue
    }
    $item.Status = if ($Force) { "replace" } else { "kept (differs, use -Force)" }
}
foreach ($item in $plan) { Write-Host ("    {0,-28} {1}" -f $item.Status, $item.Name) }
if ($ListOnly) { Write-Host "[List only] Nothing was written." -ForegroundColor Yellow; return }

# 4. Write the files, backing up anything that is replaced or merged.
$backups = 0; $written = 0
foreach ($item in $plan) {
    if ($item.Status -ne "new" -and $item.Status -ne "replace" -and $item.Status -notlike "merge*") { continue }
    if ($item.Status -ne "new") {
        $backup = Join-Path $BackupDir ($item.Name.Replace("/", "\"))
        New-Item -ItemType Directory -Force -Path (Split-Path -Parent $backup) | Out-Null
        [IO.File]::Copy($item.Target, $backup, $true); $backups++
    }
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $item.Target) | Out-Null
    if ($item.Status -like "merge*") {
        $text = [IO.File]::ReadAllText($item.Target)
        $prefix = if ($text.Length -and -not $text.EndsWith("`n")) { "`n" } else { "" }
        [IO.File]::AppendAllText($item.Target, $prefix + ($item.Extra -join "`n") + "`n")
    } else {
        [IO.File]::WriteAllBytes($item.Target, $item.Bytes)
    }
    if ($item.Kind -eq "ssh") { Protect-PrivateFile $item.Target }
    $written++
}

# 5. Git identity: set it for this repository only when none is configured.
$id = $manifest.gitIdentity
if ($id -and $id.'user.name' -and $id.'user.email' -and -not (Invoke-GitText -Git $Git -WorkDir $Root -Arguments @("config", "--get", "user.email")).Text.Trim()) {
    [void](Invoke-GitText -Git $Git -WorkDir $Root -Arguments @("config", "user.name", $id.'user.name'))
    [void](Invoke-GitText -Git $Git -WorkDir $Root -Arguments @("config", "user.email", $id.'user.email'))
    Write-Host ("==> Set the repo-local git identity: {0} <{1}>" -f $id.'user.name', $id.'user.email')
}

# 6. Restored repository files must stay invisible to git.
$gitStatus = (Invoke-GitText -Git $Git -WorkDir $Root -Arguments @("status", "--porcelain=v1", "-z", "--untracked-files=all")).Text
$visible = @($plan | Where-Object { $_.Kind -eq "repo" -and $_.Status -notlike "skip*" -and $gitStatus.Contains(" " + $_.Rel + [char]0) } | ForEach-Object { $_.Rel })
if ($visible.Count) { Write-Warning ("Visible to git, do not commit: " + ($visible -join ", ")) }

Write-Host ("[OK] Wrote {0} file(s)." -f $written) -ForegroundColor Green
if ($backups) { Write-Host "     Previous versions were saved under $BackupDir" }
Write-Host "Delete the bundle once everything works, or keep it offline: $BundlePath" -ForegroundColor Yellow
