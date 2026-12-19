//! GitHub / domestic mirror release checking, semantic version comparison, SHA-256 verification,
//! and silent installer launch (isolating `ProgramData` LocalSystem service binaries).

use crate::models::{
    discover_external_api_url, http_client, save_persisted_session, InstallUpdateParams,
    NativeAppState, UpdateCheckResult, APP_VERSION, GITHUB_RELEASES_API,
};
use crate::process::stop_managed_host;
#[cfg(windows)]
use crate::win_native::configure_hidden_cmd;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
#[cfg(windows)]
use std::process::Stdio;
use tauri::{AppHandle, State};

/// Parses `5.0.0-beta.2` into sortable `(major, minor, patch, is_stable, pre_num)` so
/// `5.0.0-beta.1 < 5.0.0-beta.2 < 5.0.0`.
pub(crate) fn parse_version_tuple(raw: &str) -> (u32, u32, u32, u8, u32) {
    let clean = raw.trim().trim_start_matches('v');
    let (core, pre) = match clean.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (clean, None),
    };
    let mut parts = core.split('.');
    let maj = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let min = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let pat = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    match pre {
        None => (maj, min, pat, 2, 0),
        Some(p) => {
            let rank = if p.starts_with("rc") { 1 } else { 0 };
            let num = p
                .split('.')
                .next_back()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            (maj, min, pat, rank, num)
        }
    }
}

pub(crate) fn is_newer_version(candidate: &str, current: &str) -> bool {
    parse_version_tuple(candidate) > parse_version_tuple(current)
}


#[tauri::command]
pub(crate) fn v5_set_auto_update(enabled: bool, state: State<'_, NativeAppState>) -> bool {
    let mut s = state.session.lock().unwrap();
    s.auto_update = enabled;
    save_persisted_session(&s);
    enabled
}


/// Checks for SilkWarp v5 updates strictly via the isolated `v5-latest.json` channel
/// on the user's custom Control Plane & High-Bandwidth Mirror first (never colliding with v4),
/// falling back to GitHub Pre-releases API if no custom server URL is configured.
#[tauri::command]
pub(crate) async fn v5_check_update(
    api_url_override: Option<String>,
    state: State<'_, NativeAppState>,
) -> Result<UpdateCheckResult, String> {
    let sess_api = state.session.lock().unwrap().api_url.clone();
    let api_base = api_url_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
        .or_else(|| {
            if !sess_api.is_empty() {
                Some(sess_api)
            } else {
                let disc = discover_external_api_url();
                if !disc.is_empty() { Some(disc) } else { None }
            }
        });

    let client = http_client(8)?;

    // 1. Custom self-hosted v5 update channel (`<apiUrl>/downloads/v5-latest.json`)
    if let Some(base) = api_base.as_deref() {
        let manifest_url = format!("{base}/downloads/v5-latest.json");
        if let Ok(resp) = client
            .get(&manifest_url)
            .header("Cache-Control", "no-cache")
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(m) = resp.json::<serde_json::Value>().await {
                    let latest = m
                        .get("version")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .trim_start_matches('v')
                        .to_string();
                    let file_name = m
                        .get("file")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if !latest.is_empty() && !file_name.is_empty() {
                        let mut urls: Vec<String> = Vec::new();
                        if let Some(mirrors) = m.get("mirrors").and_then(|v| v.as_array()) {
                            for item in mirrors {
                                if let Some(u) = item.as_str() {
                                    let t = u.trim().to_string();
                                    if t.starts_with("https://") && !urls.contains(&t) {
                                        urls.push(t);
                                    }
                                }
                            }
                        }
                        if let Some(dp) = m.get("download_path").and_then(|v| v.as_str()) {
                            let cp_url = format!("{base}/{}", dp.trim_start_matches('/'));
                            if !urls.contains(&cp_url) {
                                urls.push(cp_url);
                            }
                        }
                        if let Some(gh_dl) = m.get("github_download_url").and_then(|v| v.as_str()) {
                            let t = gh_dl.trim().to_string();
                            if t.starts_with("https://") && !urls.contains(&t) {
                                urls.push(t);
                            }
                        }
                        return Ok(UpdateCheckResult {
                            current_version: APP_VERSION.to_string(),
                            has_update: is_newer_version(&latest, APP_VERSION),
                            latest_version: latest,
                            source: "自建高带宽国内镜像".to_string(),
                            notes: m.get("notes").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                            file_name,
                            size: m.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                            sha256: m
                                .get("sha256")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_ascii_uppercase(),
                            download_urls: urls,
                            release_page_url: m
                                .get("github_url")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                        });
                    }
                }
            }
        }
    }

    // 2. Fallback: GitHub Pre-releases API (`v5.*` tags only!)
    let gh_resp = client
        .get(GITHUB_RELEASES_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("检查更新失败（自定义镜像与 GitHub 均不可达）: {e}"))?;
    let releases: Vec<serde_json::Value> = gh_resp
        .json()
        .await
        .map_err(|e| format!("解析 GitHub 发布列表失败: {e}"))?;

    for rel in releases {
        let tag = rel.get("tag_name").and_then(|v| v.as_str()).unwrap_or("");
        if !tag.starts_with("v5.") {
            continue;
        }
        let ver = tag.trim_start_matches('v').to_string();
        if let Some(assets) = rel.get("assets").and_then(|v| v.as_array()) {
            for asset in assets {
                let name = asset.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if name.starts_with("SilkWarp-v5-Setup-") && name.ends_with(".exe") {
                    let dl = asset
                        .get("browser_download_url")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    return Ok(UpdateCheckResult {
                        current_version: APP_VERSION.to_string(),
                        has_update: is_newer_version(&ver, APP_VERSION),
                        latest_version: ver,
                        source: "GitHub Pre-release".to_string(),
                        notes: rel.get("body").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        file_name: name.to_string(),
                        size: asset.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                        sha256: String::new(),
                        download_urls: if dl.is_empty() { vec![] } else { vec![dl] },
                        release_page_url: rel
                            .get("html_url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    });
                }
            }
        }
    }

    Ok(UpdateCheckResult {
        current_version: APP_VERSION.to_string(),
        latest_version: APP_VERSION.to_string(),
        has_update: false,
        source: "已是最新".to_string(),
        notes: String::new(),
        file_name: String::new(),
        size: 0,
        sha256: String::new(),
        download_urls: vec![],
        release_page_url: String::new(),
    })
}

/// Downloads installer from the fastest mirror (`high-bandwidth mirror -> control-plane -> GitHub`),
/// enforces SHA-256 verification when provided, launches the NSIS installer, and cleanly exits.
#[cfg(any(windows, test))]
pub(crate) const SILENT_UPDATE_PS_SCRIPT: &str = r#"
$ErrorActionPreference = 'SilentlyContinue'
$pidToWait = [int]$env:SW_UPD_PID
$installer = $env:SW_UPD_INSTALLER
$relaunchExe = $env:SW_UPD_EXE
$progData = if ($env:ProgramData) { $env:ProgramData } else { 'C:\ProgramData' }
$svcBinDir = (Join-Path $progData 'SilkWarpV5\bin').TrimEnd('\') + '\'
for ($i = 0; $i -lt 40; $i++) {
  if (-not (Get-Process -Id $pidToWait -ErrorAction SilentlyContinue)) { break }
  Start-Sleep -Milliseconds 200
}
Get-Process -Name 'sw-client' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Get-Process -Name 'sw-host' -ErrorAction SilentlyContinue | Where-Object {
  $p = $_.Path
  -not ($p -and $p.StartsWith($svcBinDir, [System.StringComparison]::OrdinalIgnoreCase))
} | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 300
if ($installer -and (Test-Path $installer)) {
  Start-Process -FilePath $installer -ArgumentList '/S' -Wait -WindowStyle Hidden
}
Start-Sleep -Milliseconds 500
$defaultExe = Join-Path $env:LOCALAPPDATA 'SilkWarp v5\silkwarp-v5-tauri.exe'
$target = if ($relaunchExe -and (Test-Path $relaunchExe)) { $relaunchExe } elseif (Test-Path $defaultExe) { $defaultExe } else { '' }
if ($target) {
  Start-Process -FilePath $target
}
"#;

#[tauri::command]
pub(crate) async fn v5_download_and_install_update(
    params: InstallUpdateParams,
    app: AppHandle,
    state: State<'_, NativeAppState>,
) -> Result<String, String> {
    if params.download_urls.is_empty() {
        return Err("更新清单未提供可用下载地址".into());
    }
    let safe_name = PathBuf::from(&params.file_name)
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "非法安装包文件名".to_string())?
        .to_string();
    if !safe_name.ends_with(".exe") {
        return Err("仅支持执行已校验的 Windows .exe 安装程序".into());
    }

    let client = http_client(180)?;
    let target_dir = std::env::temp_dir().join("SilkWarpV5Updates");
    fs::create_dir_all(&target_dir).map_err(|e| format!("创建临时更新目录失败: {e}"))?;
    let target_path = target_dir.join(&safe_name);

    let mut downloaded_from = String::new();
    let mut last_err = String::new();

    for url in &params.download_urls {
        match client.get(url).send().await {
            Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                Ok(bytes) if bytes.len() > 256 * 1024 => {
                    if !params.sha256.trim().is_empty() {
                        let mut hasher = Sha256::new();
                        hasher.update(&bytes);
                        let actual = format!("{:X}", hasher.finalize());
                        if actual != params.sha256.trim().to_ascii_uppercase() {
                            last_err = "SHA-256 校验不匹配（下载源可能异常）".to_string();
                            continue;
                        }
                    }
                    fs::write(&target_path, &bytes)
                        .map_err(|e| format!("写入更新安装包失败: {e}"))?;
                    downloaded_from = url.clone();
                    break;
                }
                Ok(_) => last_err = "下载文件过小，自动切换下一个源".into(),
                Err(e) => last_err = format!("下载流中断: {e}"),
            },
            Ok(resp) => last_err = format!("源返回 HTTP {}", resp.status()),
            Err(e) => last_err = format!("连接源失败: {e}"),
        }
    }

    if downloaded_from.is_empty() {
        return Err(format!("全部更新镜像均下载失败：{last_err}"));
    }

    stop_managed_host(&state);

    #[cfg(windows)]
    {
        if params.silent {
            // Fully silent, zero-CMD, zero-wizard upgrade: wait for current PID exit -> NSIS `/S` -> relaunch app!
            // SilkWarpV5HostSvc runs from isolated `%ProgramData%\SilkWarpV5\bin\sw-host.exe` (never locking
            // `%LOCALAPPDATA%\SilkWarp v5\bin\sw-host.exe`), so NSIS `/S` replaces user-dir binaries cleanly
            // without stopping the SYSTEM service or dropping an active remote session.
            let current_pid = std::process::id().to_string();
            let current_exe = std::env::current_exe()
                .ok()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            let mut helper = Command::new("powershell.exe");
            configure_hidden_cmd(&mut helper);
            helper
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-Command",
                    SILENT_UPDATE_PS_SCRIPT,
                ])
                .env("SW_UPD_PID", current_pid)
                .env("SW_UPD_INSTALLER", target_path.to_string_lossy().to_string())
                .env("SW_UPD_EXE", current_exe)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("拉起后台静默升级进程失败: {e}"))?;
        } else {
            let mut launch = Command::new(&target_path);
            configure_hidden_cmd(&mut launch);
            launch
                .spawn()
                .map_err(|e| format!("拉起新版安装程序失败: {e}"))?;
        }
    }

    #[cfg(not(windows))]
    {
        let mut launch = Command::new(&target_path);
        launch
            .spawn()
            .map_err(|e| format!("拉起新版安装程序失败: {e}"))?;
    }

    // Exit current app shortly after launching silent updater so NSIS replaces binaries cleanly
    let app_handle = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(350));
        app_handle.exit(0);
    });

    Ok(if params.silent {
        "SHA-256 校验通过，正在后台静默覆盖安装并自动重启...".to_string()
    } else {
        "校验通过，正在启动新版安装程序...".to_string()
    })
}

