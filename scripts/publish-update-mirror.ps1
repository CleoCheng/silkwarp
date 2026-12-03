[CmdletBinding()]
param(
    # Desktop version to publish (defaults to apps/desktop/package.json "version").
    [string]$Version = "",

    # Short Chinese release notes shown in the in-app update card (plain text / markdown).
    [string]$Notes = "",
    [string]$NotesFile = "",

    # SSH target of the control-plane server. Defaults to the resolved IPv4 of
    # `apiUrl` in the git-ignored silkwarp.config.json (no address is hardcoded).
    [string]$TargetHost = "",
    [int]$Port = 22,
    [string]$User = "root",
    [string]$RemoteDir = "/opt/silkwarp/releases",

    # Keep this many most recent installers on each server (older ones are pruned).
    [int]$Keep = 3,

    # Optional extra HTTPS download mirrors advertised in the manifest.
    [string[]]$ExtraMirrors = @(),

    # Do not upload to the high-bandwidth mirror (`updateMirror` in silkwarp.config.json).
    [switch]$SkipFastMirror,

    # Skip uploading and only re-run the public HTTPS verification.
    [switch]$VerifyOnly
)

<#
Publishes a desktop release to the self-hosted update mirrors:

  1. High-bandwidth file mirror (optional, `updateMirror` block in silkwarp.config.json,
     e.g. a home-broadband Nginx node): installer + blockmap only.
  2. Control plane (`apiUrl`): installer + blockmap as a reliable fallback, plus
     `latest.json` which advertises the fast mirror first. The control-plane copy is
     pulled server-side from the fast mirror when possible (no second local upload).

latest.json is always switched last and atomically, after every copy passed a
remote SHA-256 check, so clients never see a manifest for a partial upload.
#>

$ErrorActionPreference = "Stop"
$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
$DesktopDir = Join-Path $RepoRoot "apps\desktop"
$ReleaseDir = Join-Path $DesktopDir "release"
$ConfigPath = Join-Path $RepoRoot "silkwarp.config.json"

function Resolve-Ipv4OrHost([string]$HostName) {
    $Resolved = Resolve-DnsName -Name $HostName -Type A -ErrorAction SilentlyContinue |
        Where-Object { $_.IPAddress } | Select-Object -First 1
    if ($Resolved) { return $Resolved.IPAddress }
    return $HostName
}

if (-not $Version) {
    $Version = (Get-Content (Join-Path $DesktopDir "package.json") -Raw | ConvertFrom-Json).version
}
if ($Version -notmatch '^\d+\.\d+\.\d+$') { throw "Invalid version: $Version" }

if (-not (Test-Path -LiteralPath $ConfigPath)) {
    throw "Missing silkwarp.config.json (needed for apiUrl). Import private config first."
}
$Config = Get-Content $ConfigPath -Raw | ConvertFrom-Json
$ApiUrl = ([string]$Config.apiUrl).TrimEnd("/")
if ($ApiUrl -notmatch '^https://') { throw "apiUrl must be HTTPS to act as an update mirror." }
# Connect by resolved IPv4 so strict SSH host-key checking matches the original deployment entry.
if (-not $TargetHost) { $TargetHost = Resolve-Ipv4OrHost ([Uri]$ApiUrl).Host }

$Fast = $null
if (-not $SkipFastMirror -and $Config.updateMirror -and $Config.updateMirror.baseUrl) {
    $FastBase = ([string]$Config.updateMirror.baseUrl).TrimEnd("/")
    if ($FastBase -notmatch '^https://') { throw "updateMirror.baseUrl must be HTTPS." }
    $Fast = [ordered]@{
        BaseUrl   = $FastBase
        Host      = if ($Config.updateMirror.sshHost) { [string]$Config.updateMirror.sshHost } else { ([Uri]$FastBase).Host }
        Port      = if ($Config.updateMirror.sshPort) { [int]$Config.updateMirror.sshPort } else { 22 }
        User      = if ($Config.updateMirror.sshUser) { [string]$Config.updateMirror.sshUser } else { "root" }
        RemoteDir = if ($Config.updateMirror.remoteDir) { [string]$Config.updateMirror.remoteDir } else { "/opt/silkwarp-mirror/releases" }
    }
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
$BlockmapSha = (Get-FileHash -LiteralPath $BlockmapPath -Algorithm SHA256).Hash.ToUpperInvariant()

$MirrorList = @()
if ($Fast) { $MirrorList += "$($Fast.BaseUrl)/downloads/$ExeName" }
$MirrorList += @($ExtraMirrors | Where-Object { $_ -match '^https://' })

$Manifest = [ordered]@{
    version      = $Version
    name         = "SilkWarp v$Version"
    published_at = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
    file         = $ExeName
    size         = $Size
    sha256       = $Sha256
    notes        = $Notes
}
if ($MirrorList.Count -gt 0) { $Manifest.mirrors = $MirrorList }

function Invoke-Remote([string]$RHost, [int]$RPort, [string]$RUser, [string]$Command) {
    $Clean = ($Command -replace "`r", "") + "`n"
    $B64 = [Convert]::ToBase64String([System.Text.UTF8Encoding]::new($false).GetBytes($Clean))
    $PrevEap = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        & ssh -o BatchMode=yes -o ConnectTimeout=15 -p $RPort "$RUser@$RHost" "printf '%s' '$B64' | base64 -d | bash" | Out-Host
        return [int]$LASTEXITCODE
    }
    finally {
        $ErrorActionPreference = $PrevEap
    }
}

function Test-RemoteHashes([string]$RHost, [int]$RPort, [string]$RUser, [string]$Dir, [hashtable]$Expected) {
    $Lines = @("set -e", "cd '$Dir' 2>/dev/null || exit 1")
    foreach ($Name in $Expected.Keys) {
        $Lines += "[ -f '$Name' ] || exit 1"
        $Lines += "a=`$(sha256sum '$Name' | cut -d' ' -f1 | tr 'a-f' 'A-F')"
        $Lines += "[ `"`$a`" = '$($Expected[$Name])' ] || exit 1"
    }
    $Clean = ($Lines -join "`n") + "`n"
    $B64 = [Convert]::ToBase64String([System.Text.UTF8Encoding]::new($false).GetBytes($Clean))
    $PrevEap = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        & ssh -o BatchMode=yes -o ConnectTimeout=15 -p $RPort "$RUser@$RHost" "printf '%s' '$B64' | base64 -d | bash" *> $null
        return ($LASTEXITCODE -eq 0)
    }
    finally {
        $ErrorActionPreference = $PrevEap
    }
}

function Send-File([string]$RHost, [int]$RPort, [string]$RUser, [string]$Local, [string]$Remote) {
    $PrevEap = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        & scp -o BatchMode=yes -o ConnectTimeout=15 -P $RPort $Local "${RUser}@${RHost}:$Remote" | Out-Host
        if ($LASTEXITCODE -ne 0) { throw "Upload failed: $Local -> ${RHost}:$Remote" }
    }
    finally {
        $ErrorActionPreference = $PrevEap
    }
}

# Verifies `<name>.uploading` files against expected hashes and atomically activates them.
function Get-ActivateScript([string]$Dir, [hashtable]$Expected, [bool]$WithManifest) {
    $Lines = @("set -e", "cd '$Dir'")
    foreach ($Name in $Expected.Keys) {
        $Lines += "a=`$(sha256sum '$Name.uploading' | cut -d' ' -f1 | tr 'a-f' 'A-F')"
        $Lines += "if [ `"`$a`" != '$($Expected[$Name])' ]; then echo `"REMOTE_SHA_MISMATCH $Name`"; rm -f ./*.uploading; exit 3; fi"
    }
    foreach ($Name in $Expected.Keys) {
        $Lines += "chmod 644 '$Name.uploading' && mv -f '$Name.uploading' '$Name'"
    }
    if ($WithManifest) {
        $Lines += "chmod 644 latest.json.uploading && mv -f latest.json.uploading latest.json"
    }
    $Lines += "ls -1t SilkWarp-Setup-*.exe 2>/dev/null | tail -n +$($Keep + 1) | while read -r old; do rm -f `"`$old`" `"`$old.blockmap`"; done"
    $Lines += "echo REMOTE_OK; ls -la '$Dir' | grep -v '^total'"
    return ($Lines -join "`n")
}

$Expected = @{ $ExeName = $Sha256; "$ExeName.blockmap" = $BlockmapSha }
$TmpManifest = Join-Path ([IO.Path]::GetTempPath()) "silkwarp-latest-$Version.json"
[IO.File]::WriteAllText($TmpManifest, ($Manifest | ConvertTo-Json -Depth 4), (New-Object Text.UTF8Encoding($false)))

try {
    if ($VerifyOnly) {
        Write-Host "==> -VerifyOnly: skipping upload" -ForegroundColor Yellow
    }
    else {
        if ($Fast) {
            if (Test-RemoteHashes $Fast.Host $Fast.Port $Fast.User $Fast.RemoteDir $Expected) {
                Write-Host "==> [fast mirror] $ExeName already present with verified SHA-256 (skipping upload)" -ForegroundColor Green
            }
            else {
                Write-Host ("==> [fast mirror] Uploading {0} ({1:N1} MB)" -f $ExeName, ($Size / 1MB)) -ForegroundColor Cyan
                if ((Invoke-Remote $Fast.Host $Fast.Port $Fast.User "mkdir -p '$($Fast.RemoteDir)' && chmod 755 '$($Fast.RemoteDir)'") -ne 0) {
                    throw "SSH preparation failed on fast mirror"
                }
                Send-File $Fast.Host $Fast.Port $Fast.User $ExePath "$($Fast.RemoteDir)/$ExeName.uploading"
                Send-File $Fast.Host $Fast.Port $Fast.User $BlockmapPath "$($Fast.RemoteDir)/$ExeName.blockmap.uploading"
                if ((Invoke-Remote $Fast.Host $Fast.Port $Fast.User (Get-ActivateScript $Fast.RemoteDir $Expected $false)) -ne 0) {
                    throw "Fast mirror verification / activation failed"
                }
            }
        }

        Write-Host "==> [control plane] Preparing $RemoteDir" -ForegroundColor Cyan
        if ((Invoke-Remote $TargetHost $Port $User "mkdir -p '$RemoteDir' && chmod 755 '$RemoteDir'") -ne 0) {
            throw "SSH preparation failed on control plane"
        }
        $Pulled = $false
        if ($Fast) {
            Write-Host "==> [control plane] Pulling installer from fast mirror (server-side)" -ForegroundColor Cyan
            $Pull = "set -e; cd '$RemoteDir'; " +
                "curl -fsS --retry 2 --connect-timeout 15 --max-time 900 -o '$ExeName.uploading' '$($Fast.BaseUrl)/downloads/$ExeName'; " +
                "curl -fsS --retry 2 --connect-timeout 15 --max-time 120 -o '$ExeName.blockmap.uploading' '$($Fast.BaseUrl)/downloads/$ExeName.blockmap'; echo PULL_OK"
            $Pulled = ((Invoke-Remote $TargetHost $Port $User $Pull) -eq 0)
            if (-not $Pulled) { Write-Host "    server-side pull failed, falling back to local upload" -ForegroundColor Yellow }
        }
        if (-not $Pulled) {
            Write-Host ("==> [control plane] Uploading {0} ({1:N1} MB)" -f $ExeName, ($Size / 1MB)) -ForegroundColor Cyan
            Send-File $TargetHost $Port $User $ExePath "$RemoteDir/$ExeName.uploading"
            Send-File $TargetHost $Port $User $BlockmapPath "$RemoteDir/$ExeName.blockmap.uploading"
        }
        Send-File $TargetHost $Port $User $TmpManifest "$RemoteDir/latest.json.uploading"
        if ((Invoke-Remote $TargetHost $Port $User (Get-ActivateScript $RemoteDir $Expected $true)) -ne 0) {
            throw "Control plane verification / activation failed"
        }
    }
}
finally {
    Remove-Item -LiteralPath $TmpManifest -ErrorAction SilentlyContinue
}

function Test-Download([string]$Url, [int64]$ExpectedLength) {
    $Head = Invoke-WebRequest -Uri $Url -Method Head -TimeoutSec 20 -UseBasicParsing
    $Len = [int64]($Head.Headers["Content-Length"] | Select-Object -First 1)
    if ($Head.StatusCode -ne 200 -or $Len -ne $ExpectedLength) {
        throw "HEAD check failed for ${Url}: status=$($Head.StatusCode) length=$Len"
    }
    $Resp = $null
    try {
        # Windows PowerShell 5.1 forbids setting Range via -Headers; use HttpWebRequest.AddRange.
        $Req = [System.Net.HttpWebRequest]::Create($Url)
        $Req.Method = "GET"
        $Req.Timeout = 20000
        $Req.AddRange(0, 15)
        $Resp = $Req.GetResponse()
        $Status = [int]$Resp.StatusCode
    }
    finally {
        if ($Resp) { $Resp.Close() }
    }
    if ($Status -ne 206) { throw "HTTP Range resume not supported by $Url (status=$Status)" }
}

Write-Host "==> Verifying public HTTPS endpoints" -ForegroundColor Cyan
$Latest = Invoke-RestMethod -Uri "$ApiUrl/api/updates/latest" -Headers @{ "Cache-Control" = "no-cache" } -TimeoutSec 20
if ($Latest.version -ne $Version -or $Latest.sha256 -ne $Sha256 -or [int64]$Latest.size -ne $Size) {
    throw "Manifest mismatch: got version=$($Latest.version) sha=$($Latest.sha256) size=$($Latest.size)"
}
Test-Download "$ApiUrl/$($Latest.download_path)" $Size
$Sources = @("control-plane fallback: /$($Latest.download_path)")
if ($Fast) {
    $FastUrl = "$($Fast.BaseUrl)/downloads/$ExeName"
    if (-not (@($Latest.mirrors) -contains $FastUrl)) { throw "Manifest does not advertise the fast mirror first" }
    Test-Download $FastUrl $Size
    $Sources = @("fast mirror (preferred): /downloads/$ExeName") + $Sources
}

Write-Host "[OK] Update mirror now serves SilkWarp v$Version" -ForegroundColor Green
Write-Host "     manifest : /api/updates/latest  (version=$($Latest.version))"
foreach ($s in $Sources) { Write-Host "     source   : $s  ($Size bytes, Range OK)" }
Write-Host "     sha256   : $Sha256"
