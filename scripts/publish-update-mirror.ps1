[CmdletBinding()]
param(
    # Desktop version to publish (defaults to apps/desktop/package.json "version").
    [string]$Version = "",

    # Short Chinese release notes shown in the in-app update card (plain text / markdown).
    [string]$Notes = "",
    [string]$NotesFile = "",

    # SSH target of the control-plane server. Defaults to the host of `apiUrl`
    # in the git-ignored silkwarp.config.json (no server address is hardcoded).
    [string]$TargetHost = "",
    [int]$Port = 22,
    [string]$User = "root",
    [string]$RemoteDir = "/opt/silkwarp/releases",

    # Keep this many most recent installers on the server (older ones are pruned).
    [int]$Keep = 3,

    # Optional extra HTTPS download mirrors advertised in the manifest.
    [string[]]$ExtraMirrors = @(),

    # Skip uploading and only re-run the public HTTPS verification.
    [switch]$VerifyOnly
)

$ErrorActionPreference = "Stop"
$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
$DesktopDir = Join-Path $RepoRoot "apps\desktop"
$ReleaseDir = Join-Path $DesktopDir "release"
$ConfigPath = Join-Path $RepoRoot "silkwarp.config.json"

if (-not $Version) {
    $Version = (Get-Content (Join-Path $DesktopDir "package.json") -Raw | ConvertFrom-Json).version
}
if ($Version -notmatch '^\d+\.\d+\.\d+$') { throw "Invalid version: $Version" }

if (-not (Test-Path -LiteralPath $ConfigPath)) {
    throw "Missing silkwarp.config.json (needed for apiUrl). Import private config first."
}
$ApiUrl = ((Get-Content $ConfigPath -Raw | ConvertFrom-Json).apiUrl).TrimEnd("/")
if ($ApiUrl -notmatch '^https://') { throw "apiUrl must be HTTPS to act as an update mirror." }
if (-not $TargetHost) {
    # Connect by the resolved IPv4 so SSH host-key checking matches the entry
    # created by the original control-plane deployment (strict checking stays on).
    $ApiHost = ([Uri]$ApiUrl).Host
    $Resolved = Resolve-DnsName -Name $ApiHost -Type A -ErrorAction SilentlyContinue |
        Where-Object { $_.IPAddress } | Select-Object -First 1
    $TargetHost = if ($Resolved) { $Resolved.IPAddress } else { $ApiHost }
}

$ExeName = "SilkWarp-Setup-$Version.exe"
$ExePath = Join-Path $ReleaseDir $ExeName
$BlockmapPath = "$ExePath.blockmap"
foreach ($f in @($ExePath, $BlockmapPath)) {
    if (-not (Test-Path -LiteralPath $f)) { throw "Missing release artifact: $f (run electron-builder first)" }
}

if ($NotesFile) { $Notes = Get-Content -LiteralPath $NotesFile -Raw -Encoding UTF8 }
if (-not $Notes) { $Notes = "SilkWarp v$Version" }
if ($Notes.Length -gt 1900) { $Notes = $Notes.Substring(0, 1900) }

$Size = (Get-Item -LiteralPath $ExePath).Length
$Sha256 = (Get-FileHash -LiteralPath $ExePath -Algorithm SHA256).Hash.ToUpperInvariant()
$Manifest = [ordered]@{
    version      = $Version
    name         = "SilkWarp v$Version"
    published_at = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
    file         = $ExeName
    size         = $Size
    sha256       = $Sha256
    notes        = $Notes
}
$SafeMirrors = @($ExtraMirrors | Where-Object { $_ -match '^https://' })
if ($SafeMirrors.Count -gt 0) { $Manifest.mirrors = $SafeMirrors }

$TmpManifest = Join-Path ([IO.Path]::GetTempPath()) "silkwarp-latest-$Version.json"
[IO.File]::WriteAllText($TmpManifest, ($Manifest | ConvertTo-Json -Depth 4), (New-Object Text.UTF8Encoding($false)))

$Remote = "$User@$TargetHost"
$SshOpts = @("-o", "BatchMode=yes", "-o", "ConnectTimeout=15", "-p", "$Port")
$ScpOpts = @("-o", "BatchMode=yes", "-o", "ConnectTimeout=15", "-P", "$Port")

try {
    if ($VerifyOnly) { Write-Host "==> -VerifyOnly: skipping upload" -ForegroundColor Yellow }
    else {
    Write-Host "==> Preparing $RemoteDir on mirror server" -ForegroundColor Cyan
    & ssh @SshOpts $Remote "mkdir -p '$RemoteDir' && chmod 755 '$RemoteDir'"
    if ($LASTEXITCODE -ne 0) { throw "SSH preparation failed" }

    Write-Host ("==> Uploading {0} ({1:N1} MB)" -f $ExeName, ($Size / 1MB)) -ForegroundColor Cyan
    & scp @ScpOpts $ExePath "${Remote}:$RemoteDir/$ExeName.uploading"
    if ($LASTEXITCODE -ne 0) { throw "Installer upload failed" }
    & scp @ScpOpts $BlockmapPath "${Remote}:$RemoteDir/$ExeName.blockmap.uploading"
    if ($LASTEXITCODE -ne 0) { throw "Blockmap upload failed" }
    & scp @ScpOpts $TmpManifest "${Remote}:$RemoteDir/latest.json.uploading"
    if ($LASTEXITCODE -ne 0) { throw "Manifest upload failed" }

    # Verify the remote hash before switching, then atomically move into place.
    # latest.json is renamed last so clients never see a manifest for a partial upload.
    $RemoteCmd = @"
set -e
cd '$RemoteDir'
actual=`$(sha256sum '$ExeName.uploading' | cut -d' ' -f1 | tr 'a-f' 'A-F')
if [ "`$actual" != '$Sha256' ]; then echo "REMOTE_SHA_MISMATCH `$actual"; rm -f '$ExeName.uploading' '$ExeName.blockmap.uploading' latest.json.uploading; exit 3; fi
chmod 644 '$ExeName.uploading' '$ExeName.blockmap.uploading' latest.json.uploading
mv -f '$ExeName.uploading' '$ExeName'
mv -f '$ExeName.blockmap.uploading' '$ExeName.blockmap'
mv -f latest.json.uploading latest.json
ls -1t SilkWarp-Setup-*.exe 2>/dev/null | tail -n +$($Keep + 1) | while read -r old; do rm -f "`$old" "`$old.blockmap"; done
echo REMOTE_OK
ls -la '$RemoteDir'
"@
    $RemoteCmd = $RemoteCmd -replace "`r", ""
    & ssh @SshOpts $Remote $RemoteCmd
    if ($LASTEXITCODE -ne 0) { throw "Remote verification / activation failed" }
    }
}
finally {
    Remove-Item -LiteralPath $TmpManifest -ErrorAction SilentlyContinue
}

Write-Host "==> Verifying public HTTPS endpoints" -ForegroundColor Cyan
$Latest = Invoke-RestMethod -Uri "$ApiUrl/api/updates/latest" -Headers @{ "Cache-Control" = "no-cache" } -TimeoutSec 20
if ($Latest.version -ne $Version -or $Latest.sha256 -ne $Sha256 -or [int64]$Latest.size -ne $Size) {
    throw "Manifest mismatch: got version=$($Latest.version) sha=$($Latest.sha256) size=$($Latest.size)"
}
$Head = Invoke-WebRequest -Uri "$ApiUrl/$($Latest.download_path)" -Method Head -TimeoutSec 20 -UseBasicParsing
$RemoteLen = [int64]($Head.Headers["Content-Length"] | Select-Object -First 1)
if ($Head.StatusCode -ne 200 -or $RemoteLen -ne $Size) {
    throw "Installer HEAD check failed: status=$($Head.StatusCode) length=$RemoteLen"
}
$Range = $null
try {
    # Windows PowerShell 5.1 forbids setting Range via -Headers; use HttpWebRequest.AddRange.
    $RangeReq = [System.Net.HttpWebRequest]::Create("$ApiUrl/$($Latest.download_path)")
    $RangeReq.Method = "GET"
    $RangeReq.Timeout = 20000
    $RangeReq.AddRange(0, 15)
    $Range = $RangeReq.GetResponse()
    $RangeStatus = [int]$Range.StatusCode
}
finally {
    if ($Range) { $Range.Close() }
}
if ($RangeStatus -ne 206) { throw "Mirror does not support HTTP Range resume (status=$RangeStatus)" }

Write-Host "[OK] Update mirror now serves SilkWarp v$Version" -ForegroundColor Green
Write-Host "     manifest : /api/updates/latest  (version=$($Latest.version))"
Write-Host "     installer: /$($Latest.download_path)  ($Size bytes, Range OK)"
Write-Host "     sha256   : $Sha256"
