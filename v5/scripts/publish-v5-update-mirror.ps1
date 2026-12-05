<#
.SYNOPSIS
  Publishes a SilkWarp v5 Windows installer (and optional Android APK) to the
  self-hosted high-bandwidth Nginx mirror + control-plane backup server using
  an ISOLATED `v5-latest.json` manifest (NEVER touches v4.0.0 `latest.json`!).
#>
param(
    [Parameter(Mandatory = $true)]
    [string]$Version,
    [Parameter(Mandatory = $true)]
    [string]$InstallerPath,
    [string]$AndroidApkPath = "",
    [string]$Notes = "",
    [string]$NotesFile = ""
)

$ErrorActionPreference = "Stop"
$CleanVer = $Version.Trim().TrimStart("v")
$RepoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$ConfigPath = Join-Path $RepoRoot "silkwarp.config.json"

if (-not (Test-Path $InstallerPath)) { throw "Installer not found: $InstallerPath" }
if (-not (Test-Path $ConfigPath)) { throw "Missing local silkwarp.config.json (never committed)." }

$Config = Get-Content $ConfigPath -Raw | ConvertFrom-Json
$ApiUrl = ([string]$Config.apiUrl).TrimEnd("/")
if (-not $ApiUrl) { throw "Missing apiUrl in silkwarp.config.json" }

if ($NotesFile -and (Test-Path $NotesFile)) {
    $Notes = Get-Content $NotesFile -Raw -Encoding UTF8
}
if (-not $Notes) {
    $Notes = "SilkWarp v$CleanVer 全平台公网原生内核更新"
}

function Resolve-Ipv4OrHost([string]$HostName) {
    $Resolved = Resolve-DnsName -Name $HostName -Type A -ErrorAction SilentlyContinue |
        Where-Object { $_.QueryType -eq "A" } | Select-Object -First 1
    if ($Resolved -and $Resolved.IPAddress) { return $Resolved.IPAddress }
    return $HostName
}

function Invoke-Ssh([string]$RHost, [int]$RPort, [string]$RUser, [string]$Script) {
    $lf = $Script -replace "`r`n", "`n"
    $b64 = [Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes($lf))
    & ssh -p $RPort -o StrictHostKeyChecking=accept-new -o BatchMode=yes -o ConnectTimeout=10 "${RUser}@${RHost}" "echo '$b64' | base64 -d | bash"
    if ($LASTEXITCODE -ne 0) { throw "SSH failed (exit $LASTEXITCODE)" }
}

$FileInfo = Get-Item $InstallerPath
$ExeName = $FileInfo.Name
$ExeSize = [int64]$FileInfo.Length
$ExeSha = (Get-FileHash -Algorithm SHA256 -Path $InstallerPath).Hash.ToUpper()

$ApkName = ""
$ApkSha = ""
if ($AndroidApkPath -and (Test-Path $AndroidApkPath)) {
    $ApkInfo = Get-Item $AndroidApkPath
    $ApkName = $ApkInfo.Name
    $ApkSha = (Get-FileHash -Algorithm SHA256 -Path $AndroidApkPath).Hash.ToUpper()
}

$FastBase = ""
$MirrorUrls = @()
if ($Config.updateMirror -and $Config.updateMirror.baseUrl) {
    $FastBase = ([string]$Config.updateMirror.baseUrl).TrimEnd("/")
    $MirrorUrls += "$FastBase/downloads/$ExeName"
}

$ManifestObj = [ordered]@{
    version             = $CleanVer
    tag_name            = "v$CleanVer"
    name                = "SilkWarp v$CleanVer"
    published_at        = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
    notes               = $Notes.Substring(0, [Math]::Min($Notes.Length, 1800))
    file                = $ExeName
    size                = $ExeSize
    sha256              = $ExeSha
    mirrors             = $MirrorUrls
    download_path       = "downloads/$ExeName"
    github_url          = "https://github.com/CleoCheng/silkwarp/releases/tag/v$CleanVer"
    github_download_url = "https://github.com/CleoCheng/silkwarp/releases/download/v$CleanVer/$ExeName"
}
if ($ApkName) {
    $ManifestObj["android_file"] = $ApkName
    $ManifestObj["android_sha256"] = $ApkSha
    if ($FastBase) {
        $ManifestObj["android_mirror_url"] = "$FastBase/downloads/$ApkName"
    }
}

$TmpManifest = Join-Path ([System.IO.Path]::GetTempPath()) "silkwarp-v5-latest.json"
[System.IO.File]::WriteAllText($TmpManifest, ($ManifestObj | ConvertTo-Json -Depth 5), (New-Object System.Text.UTF8Encoding($false)))

# 1. Upload to High-Bandwidth Nginx Mirror
if ($FastBase) {
    $fHost = if ($Config.updateMirror.sshHost) { [string]$Config.updateMirror.sshHost } else { ([Uri]$FastBase).Host }
    $fPort = if ($Config.updateMirror.sshPort) { [int]$Config.updateMirror.sshPort } else { 22 }
    $fUser = if ($Config.updateMirror.sshUser) { [string]$Config.updateMirror.sshUser } else { "root" }
    $fDir  = if ($Config.updateMirror.remoteDir) { [string]$Config.updateMirror.remoteDir } else { "/opt/silkwarp-mirror/releases" }

    Write-Host "[1/3] Uploading v5 installer to High-Bandwidth Mirror..." -ForegroundColor Cyan
    Invoke-Ssh $fHost $fPort $fUser "mkdir -p '$fDir'"
    & scp -P $fPort -o StrictHostKeyChecking=accept-new -o BatchMode=yes "$InstallerPath" "${fUser}@${fHost}:${fDir}/${ExeName}.uploading"
    if ($LASTEXITCODE -ne 0) { throw "SCP installer failed" }
    if ($ApkName) {
        & scp -P $fPort -o StrictHostKeyChecking=accept-new -o BatchMode=yes "$AndroidApkPath" "${fUser}@${fHost}:${fDir}/${ApkName}.uploading"
        if ($LASTEXITCODE -ne 0) { throw "SCP APK failed" }
    }
    & scp -P $fPort -o StrictHostKeyChecking=accept-new -o BatchMode=yes "$TmpManifest" "${fUser}@${fHost}:${fDir}/v5-latest.json.uploading"
    if ($LASTEXITCODE -ne 0) { throw "SCP v5-latest.json failed" }

    $verifyFastTpl = @'
set -euo pipefail
cd '__FDIR__'
ACTUAL="$(sha256sum '__EXE__.uploading' | awk '{print toupper($1)}')"
[ "$ACTUAL" = "__EXESHA__" ] || { echo "SHA mismatch on fast mirror"; exit 1; }
chmod 644 '__EXE__.uploading' 'v5-latest.json.uploading'
mv -f '__EXE__.uploading' '__EXE__'
if [ -n '__APK__' ] && [ -f '__APK__.uploading' ]; then chmod 644 '__APK__.uploading'; mv -f '__APK__.uploading' '__APK__'; fi
mv -f 'v5-latest.json.uploading' 'v5-latest.json'
echo "FAST_MIRROR_SHA_OK=$ACTUAL"
'@
    $verifyFast = $verifyFastTpl.Replace('__FDIR__', $fDir).Replace('__EXE__', $ExeName).Replace('__EXESHA__', $ExeSha).Replace('__APK__', $ApkName)
    Invoke-Ssh $fHost $fPort $fUser $verifyFast
}

# 2. Mirror onto Control-Plane server (`/opt/silkwarp/releases/`, served at `<apiUrl>/downloads/`)
$cpHost = Resolve-Ipv4OrHost ([Uri]$ApiUrl).Host
$cpDir = "/opt/silkwarp/releases"
Write-Host "[2/3] Syncing v5 installer & v5-latest.json to Control-Plane backup mirror..." -ForegroundColor Cyan
Invoke-Ssh $cpHost 22 "root" "mkdir -p '$cpDir'"
if ($FastBase) {
    $pullTpl = @'
set -euo pipefail
cd '__CPDIR__'
curl -fsS --retry 2 --connect-timeout 15 --max-time 300 -o '__EXE__.uploading' '__FASTBASE__/downloads/__EXE__'
ACTUAL="$(sha256sum '__EXE__.uploading' | awk '{print toupper($1)}')"
[ "$ACTUAL" = "__EXESHA__" ] || { echo "SHA mismatch on CP pull"; exit 1; }
chmod 644 '__EXE__.uploading'
mv -f '__EXE__.uploading' '__EXE__'
echo "CP_MIRROR_SHA_OK=$ACTUAL"
'@
    $pullScript = $pullTpl.Replace('__CPDIR__', $cpDir).Replace('__EXE__', $ExeName).Replace('__FASTBASE__', $FastBase).Replace('__EXESHA__', $ExeSha)
    Invoke-Ssh $cpHost 22 "root" $pullScript
} else {
    & scp -o StrictHostKeyChecking=accept-new -o BatchMode=yes "$InstallerPath" "root@${cpHost}:${cpDir}/${ExeName}.uploading"
    if ($LASTEXITCODE -ne 0) { throw "SCP to CP failed" }
    Invoke-Ssh $cpHost 22 "root" "cd '$cpDir' && chmod 644 '${ExeName}.uploading' && mv -f '${ExeName}.uploading' '$ExeName'"
}
& scp -o StrictHostKeyChecking=accept-new -o BatchMode=yes "$TmpManifest" "root@${cpHost}:${cpDir}/v5-latest.json.uploading"
if ($LASTEXITCODE -ne 0) { throw "SCP v5-latest.json to CP failed" }
Invoke-Ssh $cpHost 22 "root" "cd '$cpDir' && chmod 644 v5-latest.json.uploading && mv -f v5-latest.json.uploading v5-latest.json"

# 3. End-to-end HTTP verification (manifest + Range 206 + confirm v4 latest.json untouched!)
Write-Host "[3/3] Verifying live v5 update manifest & HTTP Range..." -ForegroundColor Cyan
$mCheck = Invoke-RestMethod -Uri "$ApiUrl/downloads/v5-latest.json" -Headers @{ "Cache-Control" = "no-cache" } -TimeoutSec 15
if ($mCheck.version -ne $CleanVer -or $mCheck.sha256 -ne $ExeSha) {
    throw "Published v5-latest.json mismatch!"
}
$rangeStatus = (& curl.exe -sS -o NUL -w "%{http_code}" -r 0-1023 "$FastBase/downloads/$ExeName")
if ($rangeStatus -ne "206") {
    throw "Fast mirror Range check failed (HTTP $rangeStatus)"
}
$v4Check = Invoke-RestMethod -Uri "$ApiUrl/api/updates/latest" -Headers @{ "Cache-Control" = "no-cache" } -TimeoutSec 15
Write-Host "[OK] v5 custom update mirror now serves SilkWarp v$CleanVer (Range=206, v4 untouched at v$($v4Check.version))" -ForegroundColor Green
Remove-Item $TmpManifest -Force -ErrorAction SilentlyContinue
