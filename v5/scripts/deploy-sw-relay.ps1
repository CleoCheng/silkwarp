<#
.SYNOPSIS
  Deploys the SilkWarp v5 static Linux `sw-relay` daemon (UDP 19851) to the
  self-hosted high-bandwidth relay server and/or control-plane server defined in
  local `silkwarp.config.json` (never hardcoded in the repository).
#>
param(
    [Parameter(Mandatory = $true)]
    [string]$RelayBinaryPath,
    [string]$NetworkSecret = "",
    [int]$RelayPort = 19851,
    [switch]$SkipFastRelay,
    [switch]$SkipControlPlane
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$ConfigPath = Join-Path $RepoRoot "silkwarp.config.json"

if (-not (Test-Path $RelayBinaryPath)) {
    throw "Missing sw-relay Linux binary at: $RelayBinaryPath"
}
if (-not (Test-Path $ConfigPath)) {
    throw "Missing local silkwarp.config.json (never committed to git)."
}

$Config = Get-Content $ConfigPath -Raw | ConvertFrom-Json

function Resolve-Ipv4OrHost([string]$HostName) {
    $Resolved = Resolve-DnsName -Name $HostName -Type A -ErrorAction SilentlyContinue |
        Where-Object { $_.QueryType -eq "A" } | Select-Object -First 1
    if ($Resolved -and $Resolved.IPAddress) { return $Resolved.IPAddress }
    return $HostName
}

function Invoke-Ssh([string]$RHost, [int]$RPort, [string]$RUser, [string]$Script) {
    $lfScript = $Script -replace "`r`n", "`n"
    $b64 = [Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes($lfScript))
    & ssh -p $RPort -o StrictHostKeyChecking=accept-new -o BatchMode=yes -o ConnectTimeout=10 "${RUser}@${RHost}" "echo '$b64' | base64 -d | bash"
    if ($LASTEXITCODE -ne 0) {
        throw "SSH deployment command failed (exit $LASTEXITCODE)"
    }
}

function Deploy-OneNode([string]$Label, [string]$RHost, [int]$RPort, [string]$RUser, [string]$SecretVal) {
    Write-Host "=== Deploying sw-relay to [$Label] (UDP $RelayPort) ===" -ForegroundColor Cyan
    Invoke-Ssh $RHost $RPort $RUser "mkdir -p /opt/silkwarp/v5-relay"
    & scp -P $RPort -o StrictHostKeyChecking=accept-new -o BatchMode=yes "$RelayBinaryPath" "${RUser}@${RHost}:/opt/silkwarp/v5-relay/sw-relay.new"
    if ($LASTEXITCODE -ne 0) { throw "SCP upload failed for [$Label]" }

    $secretB64 = ""
    if ($SecretVal) {
        $secretB64 = [Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes($SecretVal))
    }

    $template = @'
set -euo pipefail
mv -f /opt/silkwarp/v5-relay/sw-relay.new /opt/silkwarp/v5-relay/sw-relay
chmod +x /opt/silkwarp/v5-relay/sw-relay

ENV_FILE=/opt/silkwarp/v5-relay/relay.env
SECRET_B64="__SECRET_B64__"
if [ -n "$SECRET_B64" ]; then
  SEC="$(printf '%s' "$SECRET_B64" | base64 -d)"
  printf 'SILKWARP_NETWORK_SECRET=%s\n' "$SEC" > "$ENV_FILE"
elif [ ! -f "$ENV_FILE" ]; then
  if [ -f /opt/silkwarp/control-plane/.env ]; then
    grep -E '^SILKWARP_NETWORK_SECRET=' /opt/silkwarp/control-plane/.env > "$ENV_FILE" || true
  elif [ -f /etc/systemd/system/easytier-relay.service ]; then
    SEC="$(grep -oP '(?<=--network-secret )[^ ]+' /etc/systemd/system/easytier-relay.service | head -n 1 || true)"
    if [ -n "$SEC" ]; then printf 'SILKWARP_NETWORK_SECRET=%s\n' "$SEC" > "$ENV_FILE"; fi
  elif [ -f /etc/systemd/system/easytier.service ]; then
    SEC="$(grep -oP '(?<=--network-secret )[^ ]+' /etc/systemd/system/easytier.service | head -n 1 || true)"
    if [ -n "$SEC" ]; then printf 'SILKWARP_NETWORK_SECRET=%s\n' "$SEC" > "$ENV_FILE"; fi
  else
    touch "$ENV_FILE"
  fi
fi
chmod 600 "$ENV_FILE"

cat > /etc/systemd/system/silkwarp-v5-relay.service << 'UNIT'
[Unit]
Description=SilkWarp v5 Public UDP Rendezvous & Zero-Knowledge Relay
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
EnvironmentFile=-/opt/silkwarp/v5-relay/relay.env
ExecStart=/opt/silkwarp/v5-relay/sw-relay --bind 0.0.0.0:__PORT__
Restart=always
RestartSec=2
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
UNIT

if command -v ufw >/dev/null 2>&1 && ufw status | grep -q "Status: active"; then
  ufw allow __PORT__/udp >/dev/null || true
elif command -v firewall-cmd >/dev/null 2>&1 && systemctl is-active --quiet firewalld; then
  firewall-cmd --permanent --add-port=__PORT__/udp >/dev/null || true
  firewall-cmd --reload >/dev/null || true
fi

systemctl daemon-reload
systemctl enable silkwarp-v5-relay.service >/dev/null 2>&1
systemctl restart silkwarp-v5-relay.service
sleep 1
echo "SERVICE_STATUS=$(systemctl is-active silkwarp-v5-relay.service)"
ss -ulnp | grep ":__PORT__ " || true
'@

    $installScript = $template.Replace("__PORT__", [string]$RelayPort).Replace("__SECRET_B64__", $secretB64)
    Invoke-Ssh $RHost $RPort $RUser $installScript
    Write-Host "[OK] sw-relay active on [$Label] (UDP $RelayPort)" -ForegroundColor Green
}

if (-not $SkipFastRelay -and $Config.updateMirror -and $Config.updateMirror.baseUrl) {
    $rHost = if ($Config.updateMirror.sshHost) { [string]$Config.updateMirror.sshHost } else { ([Uri]([string]$Config.updateMirror.baseUrl)).Host }
    $rPort = if ($Config.updateMirror.sshPort) { [int]$Config.updateMirror.sshPort } else { 22 }
    $rUser = if ($Config.updateMirror.sshUser) { [string]$Config.updateMirror.sshUser } else { "root" }
    Deploy-OneNode "High-Bandwidth Relay Node" $rHost $rPort $rUser $NetworkSecret
}

if (-not $SkipControlPlane -and $Config.apiUrl) {
    $cpHost = Resolve-Ipv4OrHost ([Uri]([string]$Config.apiUrl)).Host
    Deploy-OneNode "Control-Plane Backup Relay Node" $cpHost 22 "root" $NetworkSecret
}
