<#
.SYNOPSIS
    Packs the private, git-ignored configuration of this checkout into one encrypted file.

.DESCRIPTION
    Run this on the old PC. The bundle holds every git-ignored file of the repository except
    dependencies, build outputs and downloaded runtimes (for example silkwarp.config.json,
    secrets\, .env files and local server notes), the SilkWarp app's external
    silkwarp.config.json, the git user name and e-mail, and with -IncludeSsh the files in
    ~/.ssh. Per-device state (login session, device id, EasyTier node config, Moonlight
    pairing) is never exported. Restore the bundle on the new PC with import-private-config.ps1.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File .\scripts\export-private-config.ps1 -IncludeSsh
#>
[CmdletBinding()]
param(
    [string]$OutFile = "",
    [switch]$IncludeSsh,
    [switch]$IncludeCache,
    [string]$SshDir = "",
    [string]$AppDataDir = "",
    [System.Security.SecureString]$Passphrase
)

$ErrorActionPreference = "Stop"
. (Join-Path $PSScriptRoot "private-bundle-common.ps1")

$Root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path.TrimEnd("\")
if (-not $SshDir) { $SshDir = Join-Path $HOME ".ssh" }
if (-not $AppDataDir) { $AppDataDir = $env:APPDATA }
if (-not $OutFile) {
    $desktop = [Environment]::GetFolderPath("Desktop"); if (-not $desktop) { $desktop = $HOME }
    $OutFile = Join-Path $desktop ("silkwarp-private-" + (Get-Date -Format "yyyyMMdd-HHmmss") + ".swpriv")
}
$OutPath = Resolve-FullPath $OutFile
if ($OutPath.StartsWith($Root + "\", [StringComparison]::OrdinalIgnoreCase)) {
    throw "Write the bundle outside the repository, because it contains secrets: $OutPath"
}

$Git = Resolve-GitExe
$listing = Invoke-GitText -Git $Git -WorkDir $Root -Arguments @("ls-files", "--others", "--ignored", "--exclude-standard", "--directory", "-z")
if ($listing.ExitCode -ne 0) { throw "git ls-files failed. Is $Root a git checkout?" }

# Dependencies, build outputs, downloaded runtimes and editor state are rebuilt on the new PC.
$SkipPattern = '(^|/)(node_modules|dist|dist-electron|release|build|target|__pycache__|tmp|\.vscode|\.idea)(/|$)|^apps/desktop/resources(/|$)|\.(pyc|log|swp)$|(^|/)(\.DS_Store|Thumbs\.db)$'
$CachePattern = '^secrets/cache(/|$)'
$items = New-Object System.Collections.Generic.List[object]
$skipped = New-Object System.Collections.Generic.List[string]

function Add-BundleFile([string]$EntryName, [string]$FullPath) {
    $items.Add([pscustomobject]@{ Name = $EntryName; Bytes = [IO.File]::ReadAllBytes($FullPath) })
}

foreach ($rel in ($listing.Text.Split([char]0) | Where-Object { $_ })) {
    if ($rel -match $SkipPattern -or (-not $IncludeCache -and $rel -match $CachePattern)) { $skipped.Add($rel); continue }
    $full = Join-Path $Root ($rel.TrimEnd("/").Replace("/", "\"))
    if (-not $rel.EndsWith("/")) { Add-BundleFile "repo/$rel" $full; continue }
    foreach ($file in (Get-ChildItem -LiteralPath $full -Recurse -File -Force)) {
        $sub = $rel + $file.FullName.Substring($full.Length + 1).Replace("\", "/")
        if ($sub -match $SkipPattern) { continue }
        if (-not $IncludeCache -and $sub -match $CachePattern) {
            if (-not $skipped.Contains("secrets/cache/")) { $skipped.Add("secrets/cache/") }
            continue
        }
        Add-BundleFile "repo/$sub" $file.FullName
    }
}

if ($IncludeSsh) {
    $sshRoot = (Resolve-FullPath $SshDir).TrimEnd("\")
    if (Test-Path -LiteralPath $sshRoot) {
        foreach ($file in (Get-ChildItem -LiteralPath $sshRoot -Recurse -File -Force)) {
            if ($file.Name -like "*.old") { continue }
            Add-BundleFile ("ssh/" + $file.FullName.Substring($sshRoot.Length + 1).Replace("\", "/")) $file.FullName
        }
    } else { Write-Warning "No SSH directory at $sshRoot" }
}
foreach ($app in @("silkwarp-desktop", "SilkWarp")) {
    $cfg = Join-Path (Resolve-FullPath $AppDataDir) "$app\silkwarp.config.json"
    if (Test-Path -LiteralPath $cfg) { Add-BundleFile "appdata/$app/silkwarp.config.json" $cfg }
}

$identity = [ordered]@{}
foreach ($key in @("user.name", "user.email")) {
    $value = (Invoke-GitText -Git $Git -WorkDir $Root -Arguments @("config", "--get", $key)).Text.Trim()
    if ($value) { $identity[$key] = $value }
}

if ($items.Count -eq 0) { throw "No git-ignored private files were found in $Root." }
$total = 0; foreach ($item in $items) { $total += $item.Bytes.Length }
if ($total -gt 512MB) { throw "The bundle would hold $(Format-Size $total). Leave out -IncludeCache or move large files out of the repository." }

Write-Host "==> Files to export" -ForegroundColor Cyan
foreach ($item in $items) { Write-Host ("    {0,10}  {1}" -f (Format-Size $item.Bytes.Length), $item.Name) }
if ($skipped.Count) { Write-Host ("==> Not exported (rebuilt on the new PC): " + ($skipped -join ", ")) -ForegroundColor DarkGray }
if ($identity.Count) { Write-Host ("==> Git identity: {0} <{1}>" -f $identity["user.name"], $identity["user.email"]) }

$manifest = [ordered]@{
    format      = 1
    createdAt   = (Get-Date).ToString("o")
    gitIdentity = $identity
    files       = @($items | ForEach-Object { [ordered]@{ name = $_.Name; size = $_.Bytes.Length } })
    skipped     = @($skipped)
}
$manifestBytes = (New-Object System.Text.UTF8Encoding($false)).GetBytes(($manifest | ConvertTo-Json -Depth 4))
$password = Get-BundlePassphrase -Passphrase $Passphrase -Confirm
Write-Host "==> Encrypting (the key derivation takes a few seconds)" -ForegroundColor Cyan
$zipBytes = New-ZipBytes (@([pscustomobject]@{ Name = "manifest.json"; Bytes = $manifestBytes }) + $items.ToArray())
$bundle = Protect-BundleBytes $zipBytes $password
$outDir = Split-Path -Parent $OutPath
if ($outDir -and -not (Test-Path -LiteralPath $outDir)) { New-Item -ItemType Directory -Force -Path $outDir | Out-Null }
[IO.File]::WriteAllBytes($OutPath, $bundle)

Write-Host ("[OK] Wrote {0} ({1}, {2} files)" -f $OutPath, (Format-Size $bundle.Length), $items.Count) -ForegroundColor Green
Write-Host ("     SHA-256 " + (Get-FileHash -LiteralPath $OutPath -Algorithm SHA256).Hash)
Write-Host "Copy the file to the new PC, then run this from the repository root there:"
Write-Host "    powershell -ExecutionPolicy Bypass -File .\scripts\import-private-config.ps1 -Bundle <path-to-file>"
Write-Host "The bundle holds secrets. Delete it after the import, or keep it offline." -ForegroundColor Yellow
