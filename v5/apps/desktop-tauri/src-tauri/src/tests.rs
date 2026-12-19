use crate::models::*;
use crate::process::*;
use crate::system::*;
use crate::updater::*;
use crate::win_native::{self, *};
use std::fs;
use std::path::Path;

#[test]
fn persisted_session_backwards_compatible_with_legacy_json() {
    let legacy_json = r#"{
        "apiUrl": "https://example.invalid",
        "token": "tok-1",
        "username": "alice",
        "displayName": "Alice",
        "role": "admin",
        "deviceId": "sw5-legacy",
        "deviceName": "Workstation",
        "meshIp": "10.0.0.2",
        "relayEndpoints": ["relay.example.invalid:19851"],
        "networkSecret": "sec"
    }"#;
    let sess: PersistedSession =
        serde_json::from_str(legacy_json).expect("legacy session.json should deserialize");
    assert!(sess.auto_update);
    assert_eq!(sess.audio_device_id, "");
    assert_eq!(sess.audio_volume, 100);
    assert!(sess.ars_enabled);
    assert!(!sess.clarity_lock);
}

#[test]
fn clarity_lock_params_and_session_forward_no_ars_flag_cleanly() {
    let mut sess = PersistedSession::default();
    assert!(!sess.clarity_lock);

    let params_unspecified: LaunchClientParams = serde_json::from_str(
        r#"{
            "host": "127.0.0.1",
            "port": 19850,
            "codec": "hevc",
            "fps": 60,
            "bitrateKbps": 35000
        }"#,
    )
    .expect("LaunchClientParams without clarityLock must deserialize");
    assert_eq!(params_unspecified.clarity_lock, None);
    assert!(resolve_viewer_clarity_args(&params_unspecified, &sess).is_empty());

    // Persisted session clarityLock=true applies when params omits clarityLock
    sess.clarity_lock = true;
    assert_eq!(
        resolve_viewer_clarity_args(&params_unspecified, &sess),
        vec!["--no-ars".to_string()]
    );

    // Explicit params clarityLock=false overrides persisted true
    let params_false: LaunchClientParams = serde_json::from_str(
        r#"{
            "host": "127.0.0.1",
            "port": 19850,
            "codec": "hevc",
            "fps": 60,
            "bitrateKbps": 35000,
            "clarityLock": false
        }"#,
    )
    .expect("LaunchClientParams with clarityLock=false");
    assert!(resolve_viewer_clarity_args(&params_false, &sess).is_empty());

    // Explicit params clarityLock=true overrides persisted false
    sess.clarity_lock = false;
    let params_true: LaunchClientParams = serde_json::from_str(
        r#"{
            "host": "127.0.0.1",
            "port": 19850,
            "codec": "hevc",
            "fps": 60,
            "bitrateKbps": 35000,
            "clarityLock": true
        }"#,
    )
    .expect("LaunchClientParams with clarityLock=true");
    assert_eq!(
        resolve_viewer_clarity_args(&params_true, &sess),
        vec!["--no-ars".to_string()]
    );
}

#[test]
fn start_host_params_default_ars_and_cli_passthrough() {
    let json_default = r#"{
        "bind": "0.0.0.0:19850",
        "codec": "hevc",
        "fps": 60,
        "bitrateKbps": 20000,
        "audioEnabled": true,
        "muteHostOnConnect": false
    }"#;
    let params_on: StartHostParams =
        serde_json::from_str(json_default).expect("StartHostParams default ars");
    assert!(params_on.ars_enabled);

    let sess = PersistedSession::default();
    let args_on = build_host_args(&params_on, &sess);
    assert!(!args_on.iter().any(|a| a == "--no-ars"));

    let params_off = StartHostParams {
        ars_enabled: false,
        ..params_on
    };
    let args_off = build_host_args(&params_off, &sess);
    assert!(args_off.iter().any(|a| a == "--no-ars"));
}

#[test]
fn viewer_audio_args_fallback_override_and_clamping() {
    let sess = PersistedSession {
        audio_device_id: "wasapi-dev-1".to_string(),
        audio_volume: 120,
        ..PersistedSession::default()
    };

    // 1. Omitted params fall back to persisted session preferences
    let params_fallback = LaunchClientParams {
        host: "127.0.0.1".to_string(),
        port: 19850,
        host_id: None,
        relay_csv: None,
        secret: None,
        force_relay: None,
        codec: "hevc".to_string(),
        fps: 60,
        bitrate_kbps: 20_000,
        audio_device_id: None,
        audio_volume: None,
        clarity_lock: None,
        prefer_yuv444: None,
        target_fps: None,
    };
    assert_eq!(
        resolve_viewer_audio_args(&params_fallback, &sess),
        vec!["--audio-device", "wasapi-dev-1", "--audio-volume", "120"]
    );

    // 2. Explicit empty device resets to system default (no --audio-device), volume > 150 clamps to 150
    let params_clamped = LaunchClientParams {
        audio_device_id: Some("   ".to_string()),
        audio_volume: Some(255),
        ..params_fallback
    };
    assert_eq!(
        resolve_viewer_audio_args(&params_clamped, &sess),
        vec!["--audio-volume", "150"]
    );

    // 3. Explicit device and 0% mute
    let params_muted = LaunchClientParams {
        audio_device_id: Some("wasapi-headset".to_string()),
        audio_volume: Some(0),
        ..params_clamped
    };
    assert_eq!(
        resolve_viewer_audio_args(&params_muted, &sess),
        vec!["--audio-device", "wasapi-headset", "--audio-volume", "0"]
    );
}

#[test]
fn list_audio_devices_does_not_panic() {
    let devices = tauri::async_runtime::block_on(v5_list_audio_devices());
    for d in devices {
        assert!(!d.id.is_empty());
    }
}

#[test]
fn audio_ipc_dto_uses_camel_case_and_partial_prefs_clamping() {
    let dto = AudioOutputDeviceInfo {
        id: "dev-1".to_string(),
        name: "Speakers".to_string(),
        is_default: true,
    };
    let val = serde_json::to_value(&dto).expect("serialize AudioOutputDeviceInfo");
    assert_eq!(val["id"], "dev-1");
    assert_eq!(val["name"], "Speakers");
    assert_eq!(val["isDefault"], true);
    assert!(val.get("is_default").is_none());

    let only_vol: AudioPrefsParams =
        serde_json::from_str(r#"{"audioVolume": 200}"#).expect("partial audio prefs");
    assert!(only_vol.audio_device_id.is_none());
    assert_eq!(clamp_audio_volume(only_vol.audio_volume.unwrap()), 150);

    let only_dev: AudioPrefsParams =
        serde_json::from_str(r#"{"audioDeviceId": "  headset-1  "}"#).expect("partial dev");
    assert_eq!(only_dev.audio_device_id.as_deref().map(str::trim), Some("headset-1"));
    assert!(only_dev.audio_volume.is_none());
}

#[test]
fn native_runtime_info_backwards_compatible_with_legacy_json() {
    let legacy_json = r#"{
        "isTauri": true,
        "appVersion": "5.0.0-beta.17",
        "os": "windows",
        "arch": "x86_64",
        "hostRunning": true,
        "hostElevated": false,
        "hostBind": "0.0.0.0:19850",
        "nativeBinariesReady": true,
        "suggestedApiUrl": "https://example.invalid",
        "legacyApolloRunning": false,
        "session": {
            "apiUrl": "https://example.invalid",
            "token": "tok-legacy",
            "username": "alice",
            "displayName": "Alice",
            "role": "admin",
            "deviceId": "sw5-legacy",
            "deviceName": "Workstation",
            "meshIp": "10.0.0.2",
            "relayEndpoints": [],
            "networkSecret": ""
        }
    }"#;
    let info: NativeRuntimeInfo = serde_json::from_str(legacy_json)
        .expect("legacy NativeRuntimeInfo JSON without beta.18 fields should deserialize");
    assert!(!info.host_service_installed);
    assert!(!info.host_service_running);
    assert_eq!(info.host_service_state, "");
    assert!(!info.virtual_display_driver_installed);
    assert_eq!(info.virtual_display_driver_version, "");
    assert!(info.session.ars_enabled);
    assert_eq!(info.session.audio_volume, 100);

    let serialized = serde_json::to_value(&info).expect("serialize NativeRuntimeInfo");
    assert_eq!(serialized["hostServiceInstalled"], false);
    assert_eq!(serialized["hostServiceRunning"], false);
    assert_eq!(serialized["hostServiceState"], "");
    assert_eq!(serialized["virtualDisplayDriverInstalled"], false);
    assert_eq!(serialized["virtualDisplayDriverVersion"], "");
    assert!(serialized.get("host_service_installed").is_none());
}

#[test]
fn host_service_status_and_vda_dtos_camel_case_and_defaults() {
    let svc_empty: HostServiceStatus =
        serde_json::from_str("{}").expect("empty HostServiceStatus should default");
    assert!(!svc_empty.installed);
    assert!(!svc_empty.running);
    assert_eq!(svc_empty.state, "");

    let svc = HostServiceStatus {
        installed: true,
        running: true,
        state: "running".to_string(),
        binary_path: r#""C:\ProgramData\SilkWarpV5\bin\sw-host.exe" --service-run --service-config "C:\ProgramData\SilkWarpV5\service-config.json""#.to_string(),
        config_path: r"C:\ProgramData\SilkWarpV5\service-config.json".to_string(),
    };
    let svc_val = serde_json::to_value(&svc).expect("serialize HostServiceStatus");
    assert_eq!(svc_val["installed"], true);
    assert_eq!(svc_val["running"], true);
    assert_eq!(svc_val["state"], "running");
    assert!(svc_val["binaryPath"].as_str().unwrap().contains("sw-host.exe"));
    assert!(svc_val["configPath"].as_str().unwrap().contains("service-config.json"));
    assert!(svc_val.get("binary_path").is_none());

    let vda_empty: VirtualDisplayDriverInfo =
        serde_json::from_str("{}").expect("empty VirtualDisplayDriverInfo should default");
    assert!(!vda_empty.installed);
    assert!(!vda_empty.local_package_found);

    let vda = VirtualDisplayDriverInfo {
        installed: true,
        version: "0.2.3".to_string(),
        local_package_found: true,
        local_package_path: r"C:\ProgramData\SilkWarpV5\drivers\sudovda\SudoVDA.inf".to_string(),
        guide_url: VIRTUAL_DISPLAY_GUIDE_URL.to_string(),
    };
    let vda_val = serde_json::to_value(&vda).expect("serialize VirtualDisplayDriverInfo");
    assert_eq!(vda_val["installed"], true);
    assert_eq!(vda_val["version"], "0.2.3");
    assert_eq!(vda_val["localPackageFound"], true);
    assert_eq!(vda_val["guideUrl"], VIRTUAL_DISPLAY_GUIDE_URL);
    assert!(vda_val.get("local_package_found").is_none());

    let act: VirtualDisplayActionResult =
        serde_json::from_str(r#"{"action":"opened_guide","guideUrl":"https://example.invalid"}"#)
            .expect("partial VirtualDisplayActionResult should default");
    assert_eq!(act.action, "opened_guide");
    assert!(!act.installed);
    assert_eq!(act.guide_url, "https://example.invalid");
}

#[test]
fn service_host_config_validation_redacted_debug_and_compat() {
    let params = StartHostParams {
        bind: " 0.0.0.0:19850 ".to_string(),
        codec: "HEVC".to_string(),
        fps: 240,
        bitrate_kbps: 200_000,
        audio_enabled: true,
        mute_host_on_connect: true,
        ars_enabled: false,
    };
    let sess = PersistedSession {
        device_id: "sw5-node-001".to_string(),
        relay_endpoints: vec![
            "relay.example.invalid:19851".to_string(),
            "public.easytier.top:19851".to_string(),
        ],
        network_secret: "super-secret-token-xyz".to_string(),
        ..PersistedSession::default()
    };

    let cfg = build_service_host_config(&params, &sess).expect("valid service host config");
    assert_eq!(cfg.schema_version, 1);
    assert_eq!(cfg.bind, "0.0.0.0:19850");
    assert_eq!(cfg.codec, "hevc");
    assert_eq!(cfg.fps, 144);
    assert_eq!(cfg.bitrate_kbps, 80_000);
    assert_eq!(cfg.monitor, 0);
    assert!(cfg.audio_enabled);
    assert!(cfg.mute_host_on_connect);
    assert!(!cfg.ars_enabled);
    assert_eq!(cfg.relay_endpoints, vec!["relay.example.invalid:19851"]);
    assert_eq!(cfg.host_id, "sw5-node-001");
    assert_eq!(cfg.network_secret, "super-secret-token-xyz");

    // Debug MUST redact network_secret
    let dbg_str = format!("{cfg:?}");
    assert!(!dbg_str.contains("super-secret-token-xyz"));
    assert!(dbg_str.contains("[REDACTED]"));

    // JSON schema keys match architect contract
    let val = serde_json::to_value(&cfg).expect("serialize ServiceHostConfig");
    assert_eq!(val["schemaVersion"], 1);
    assert_eq!(val["bitrateKbps"], 80_000);
    assert_eq!(val["audioEnabled"], true);
    assert_eq!(val["muteHostOnConnect"], true);
    assert_eq!(val["arsEnabled"], false);
    assert_eq!(val["hostId"], "sw5-node-001");
    assert_eq!(val["networkSecret"], "super-secret-token-xyz");

    // Partial/legacy JSON deserialization fills safe defaults
    let partial: ServiceHostConfig =
        serde_json::from_str(r#"{"bind":"127.0.0.1:19850"}"#).expect("partial ServiceHostConfig");
    assert_eq!(partial.schema_version, 1);
    assert_eq!(partial.codec, "hevc");
    assert_eq!(partial.fps, 60);
    assert_eq!(partial.bitrate_kbps, 20_000);
    assert!(partial.audio_enabled);
    assert!(partial.ars_enabled);

    // Invalid bind address must be rejected before UAC
    let bad_params = StartHostParams {
        bind: "not-a-socket-addr".to_string(),
        ..params
    };
    assert!(build_service_host_config(&bad_params, &sess).is_err());

    // Install CLI args never carry networkSecret
    let install_args = build_host_service_install_args(r"C:\Users\demo\AppData\Roaming\SilkWarpV5\service-config.staging.json");
    assert_eq!(
        install_args,
        vec![
            "--install-service",
            "--import-config",
            r"C:\Users\demo\AppData\Roaming\SilkWarpV5\service-config.staging.json",
        ]
    );
    assert!(!install_args.iter().any(|a| a.contains("secret") || a.contains("super-secret-token-xyz")));
}

#[test]
fn win_arg_quoting_verbatim_strip_and_bin_path_parsing() {
    assert_eq!(quote_win_arg("--install-service"), "--install-service");
    assert_eq!(
        quote_win_arg(r"C:\Program Files\SilkWarp v5\service-config.json"),
        r#""C:\Program Files\SilkWarp v5\service-config.json""#
    );
    assert_eq!(quote_win_arg(""), "\"\"");
    assert_eq!(quote_win_arg(r#"a "b" c\"#), r#""a \"b\" c\\""#);
    assert_eq!(
        join_win_args(&[
            "--install-service".to_string(),
            "--import-config".to_string(),
            r"C:\Users\Test User\staging.json".to_string(),
        ]),
        r#"--install-service --import-config "C:\Users\Test User\staging.json""#
    );

    assert_eq!(
        strip_win_verbatim_prefix(Path::new(r"\\?\C:\ProgramData\SilkWarpV5\service-config.json")),
        r"C:\ProgramData\SilkWarpV5\service-config.json"
    );
    assert_eq!(
        strip_win_verbatim_prefix(Path::new(r"\\?\UNC\server\share\file.inf")),
        r"\\server\share\file.inf"
    );

    assert_eq!(
        extract_service_config_from_bin_path(
            r#""C:\Program Files\SilkWarp v5\sw-host.exe" --service-run --service-config "C:\ProgramData\SilkWarpV5\service-config.json""#
        ),
        Some(r"C:\ProgramData\SilkWarpV5\service-config.json".to_string())
    );
    assert_eq!(
        extract_service_config_from_bin_path(
            r#"sw-host.exe --service-run --service-config C:\cfg\svc.json"#
        ),
        Some(r"C:\cfg\svc.json".to_string())
    );
    assert_eq!(extract_service_config_from_bin_path("sw-host.exe --service-run"), None);

    assert_eq!(service_state_name(1), "stopped");
    assert_eq!(service_state_name(2), "start_pending");
    assert_eq!(service_state_name(3), "stop_pending");
    assert_eq!(service_state_name(4), "running");
    assert_eq!(service_state_name(99), "unknown");
    assert!(default_service_config_path()
        .to_string_lossy()
        .ends_with("service-config.json"));
    assert!(service_staging_config_path()
        .to_string_lossy()
        .ends_with("service-config.staging.json"));
    assert_eq!(HOST_SERVICE_NAME, "SilkWarpV5HostSvc");
}

#[test]
fn staging_file_guard_writes_and_cleans_up_on_drop() {
    let tmp_path = std::env::temp_dir().join(format!(
        "sw5_test_staging_{}_{}.json",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let cfg = ServiceHostConfig {
        schema_version: 1,
        bind: "0.0.0.0:19850".to_string(),
        codec: "hevc".to_string(),
        fps: 60,
        bitrate_kbps: 20_000,
        monitor: 0,
        audio_enabled: true,
        mute_host_on_connect: false,
        ars_enabled: true,
        relay_endpoints: vec![],
        host_id: "sw5-test".to_string(),
        network_secret: "ephemeral-secret".to_string(),
    };
    {
        let _guard = StagingFileGuard::write_json(tmp_path.clone(), &cfg)
            .expect("write staging file");
        assert!(tmp_path.exists());
        let raw = fs::read_to_string(&tmp_path).expect("read staging file");
        let parsed: ServiceHostConfig =
            serde_json::from_str(&raw).expect("parse staging JSON");
        assert_eq!(parsed.host_id, "sw5-test");
        assert_eq!(parsed.network_secret, "ephemeral-secret");
    }
    assert!(!tmp_path.exists(), "StagingFileGuard must delete staging file on drop");
}

#[test]
fn async_service_and_vda_probes_do_not_panic() {
    let svc = tauri::async_runtime::block_on(v5_get_host_service_status());
    assert!(!svc.state.is_empty());

    let vda = tauri::async_runtime::block_on(v5_check_virtual_display_driver());
    assert_eq!(vda.guide_url, VIRTUAL_DISPLAY_GUIDE_URL);
    if vda.installed {
        assert!(!vda.version.is_empty());
    }
}

#[cfg(all(windows, target_pointer_width = "64"))]
#[test]
fn win_shellexecuteinfow_abi_size_matches_win64() {
    assert_eq!(std::mem::size_of::<win_native::ShellExecuteInfoW>(), 112);
}

#[test]
fn pnputil_exit_code_classification_and_messages() {
    assert_eq!(classify_pnputil_exit_code(0), PnpUtilOutcome::Success);
    assert_eq!(classify_pnputil_exit_code(3010), PnpUtilOutcome::RebootRequired);
    assert_eq!(classify_pnputil_exit_code(259), PnpUtilOutcome::NoUpdateNeeded);
    assert_eq!(classify_pnputil_exit_code(1), PnpUtilOutcome::Failed(1));
    assert_eq!(classify_pnputil_exit_code(5), PnpUtilOutcome::Failed(5));
    assert_eq!(
        classify_pnputil_exit_code(0xE000_0247),
        PnpUtilOutcome::Failed(0xE000_0247)
    );

    // Exit 0 + device detected -> installed_local
    let ok_ready = build_pnputil_action_result(PnpUtilOutcome::Success, true, "0.2.3", false)
        .expect("exit 0 installed should succeed");
    assert_eq!(ok_ready.action, "installed_local");
    assert!(ok_ready.installed);
    assert_eq!(ok_ready.version, "0.2.3");

    // Exit 0 + device not yet detected -> opened_guide, explicitly mentions exit 0
    let ok_guide = build_pnputil_action_result(PnpUtilOutcome::Success, false, "", true)
        .expect("exit 0 undetected should return guide action");
    assert_eq!(ok_guide.action, "opened_guide");
    assert!(!ok_guide.installed);
    assert!(ok_guide.message.contains("退出码 0"));
    assert!(ok_guide.message.contains("已成功注册"));

    // Exit 3010 -> reboot_required (never misreported as failure)
    let reboot = build_pnputil_action_result(PnpUtilOutcome::RebootRequired, false, "", false)
        .expect("exit 3010 should return reboot_required");
    assert_eq!(reboot.action, "reboot_required");
    assert!(!reboot.installed);
    assert!(reboot.message.contains("3010"));
    assert!(reboot.message.contains("重启"));

    let reboot_detected =
        build_pnputil_action_result(PnpUtilOutcome::RebootRequired, true, "0.2.3", false)
            .expect("exit 3010 with detected device should succeed");
    assert_eq!(reboot_detected.action, "reboot_required");
    assert!(reboot_detected.installed);
    assert_eq!(reboot_detected.version, "0.2.3");

    // Exit 259 -> already exists / no update needed
    let no_upd_ready =
        build_pnputil_action_result(PnpUtilOutcome::NoUpdateNeeded, true, "0.2.3", false)
            .expect("exit 259 installed should succeed");
    assert_eq!(no_upd_ready.action, "installed_local");
    assert!(no_upd_ready.installed);
    assert!(no_upd_ready.message.contains("259"));

    let no_upd_guide =
        build_pnputil_action_result(PnpUtilOutcome::NoUpdateNeeded, false, "", true)
            .expect("exit 259 undetected should guide user");
    assert_eq!(no_upd_guide.action, "opened_guide");
    assert!(!no_upd_guide.installed);
    assert!(no_upd_guide.message.contains("259"));
    assert!(no_upd_guide.message.contains("无需更新"));

    // Non-zero failure code -> Err with exit code + download URL, NEVER misreporting "已注册"
    let err_opened =
        build_pnputil_action_result(PnpUtilOutcome::Failed(5), false, "", true)
            .expect_err("non-zero pnputil failure must return Err");
    assert!(err_opened.contains("退出码 5"));
    assert!(err_opened.contains("0x00000005"));
    assert!(err_opened.contains(VIRTUAL_DISPLAY_GUIDE_URL));
    assert!(!err_opened.contains("已注册"));

    let err_hex =
        build_pnputil_action_result(PnpUtilOutcome::Failed(0xE000_0247), false, "", false)
            .expect_err("unsigned driver error code must return Err");
    assert!(err_hex.contains("0xE0000247"));
    assert!(err_hex.contains(VIRTUAL_DISPLAY_GUIDE_URL));
    assert!(!err_hex.contains("已注册"));
}

#[test]
fn silent_update_script_isolates_programdata_service_binary() {
    assert!(SILENT_UPDATE_PS_SCRIPT.contains(r"SilkWarpV5\bin"));
    assert!(SILENT_UPDATE_PS_SCRIPT.contains("StartsWith($svcBinDir"));
    assert!(SILENT_UPDATE_PS_SCRIPT.contains("Get-Process -Name 'sw-client'"));
    assert!(SILENT_UPDATE_PS_SCRIPT.contains("Get-Process -Name 'sw-host'"));
    assert!(SILENT_UPDATE_PS_SCRIPT.contains("-ArgumentList '/S'"));
    assert!(
        !SILENT_UPDATE_PS_SCRIPT.contains("Stop-Service"),
        "isolated ProgramData service binary must not be stopped by user-mode silent updater"
    );
}

#[test]
fn t_ipc_01_check_hotkey_conflicts_dto_camel_case_and_19_dedup_invariants() {
    use std::collections::HashSet;
    let dir = std::env::temp_dir().join(format!(
        "sw5_tauri_hk_ipc01_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create isolated temp dir");
    let iso_path = dir.join("hotkeys.json");

    let dto = probe_hotkey_conflicts_dto_at(&iso_path);
    assert_eq!(dto.total_count, 21);
    assert_eq!(dto.items.len(), 21);
    let curtain = dto
        .items
        .iter()
        .find(|i| i.id == "toggle_privacy_curtain")
        .expect("toggle_privacy_curtain must be present");
    assert_eq!(curtain.default_combo, "Ctrl+Alt+B");
    assert_eq!(curtain.category, "remote");
    assert_eq!(dto.customized_count, 0);
    let counted_conflicts = dto.items.iter().filter(|x| x.conflicted).count();
    assert_eq!(dto.conflict_count, counted_conflicts);
    let counted_custom = dto.items.iter().filter(|x| x.customized).count();
    assert_eq!(dto.customized_count, counted_custom);
    assert!(dto.checked_at > 0);

    let mut ids = HashSet::new();
    let mut actions = HashSet::new();
    for item in &dto.items {
        assert!(!item.id.is_empty());
        assert_ne!(item.id, "toggle_fullscreen_alt_enter");
        assert!(ids.insert(item.id.clone()), "duplicate id: {}", item.id);
        assert!(!item.action.is_empty());
        assert!(
            actions.insert(item.action.clone()),
            "duplicate action: {}",
            item.action
        );
        assert!(!item.default_combo.is_empty());
        assert_eq!(item.disabled, item.combo.is_empty());
        assert_eq!(item.customized, item.combo != item.default_combo);
        assert!(
            matches!(
                item.category.as_str(),
                "view" | "display" | "quality" | "audio" | "remote" | "session"
            ),
            "unexpected hotkey category: {}",
            item.category
        );
        if item.disabled {
            assert!(!item.conflicted);
            assert!(item.customized);
            assert!(item.suggestion.is_empty());
        }
        if item.conflicted {
            assert!(!item.disabled);
            assert!(
                !item.suggestion.is_empty(),
                "conflicted item {} must include a non-empty suggestion",
                item.id
            );
        } else {
            assert!(
                item.suggestion.is_empty(),
                "non-conflicted item {} must have empty suggestion",
                item.id
            );
        }
    }

    let fs = dto
        .items
        .iter()
        .find(|i| i.id == "toggle_fullscreen")
        .expect("toggle_fullscreen present");
    assert_eq!(fs.default_combo, "Alt+Enter");
    assert_eq!(fs.combo, "Alt+Enter");

    // Strict camelCase JSON wire contract check (zero snake_case leakage!)
    let val = serde_json::to_value(&dto).expect("serialize HotkeyConflictReportDto");
    let obj = val.as_object().expect("top-level JSON object");
    assert_eq!(obj.len(), 5);
    for key in [
        "checkedAt",
        "totalCount",
        "conflictCount",
        "customizedCount",
        "items",
    ] {
        assert!(obj.contains_key(key), "missing top-level key: {key}");
    }
    for bad in [
        "checked_at",
        "total_count",
        "conflict_count",
        "customized_count",
    ] {
        assert!(!obj.contains_key(bad), "unexpected snake_case key: {bad}");
    }

    let first = obj["items"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|v| v.as_object())
        .expect("items[0] JSON object");
    assert_eq!(first.len(), 9);
    for key in [
        "id",
        "combo",
        "defaultCombo",
        "action",
        "category",
        "conflicted",
        "customized",
        "disabled",
        "suggestion",
    ] {
        assert!(first.contains_key(key), "missing item key: {key}");
    }
    assert!(
        !first.contains_key("default_combo"),
        "unexpected snake_case item key: default_combo"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn t_ipc_02_hotkey_override_save_disable_reject_and_reset_isolated() {
    let dir = std::env::temp_dir().join(format!(
        "sw5_tauri_hk_ipc02_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create isolated temp dir");
    let iso_path = dir.join("hotkeys.json");

    // 1. Baseline check without creating file
    let base = probe_hotkey_conflicts_dto_at(&iso_path);
    assert_eq!(base.total_count, 21);
    assert_eq!(base.customized_count, 0);
    assert!(!iso_path.exists());

    #[cfg(windows)]
    {
        // 2. Save custom override (case/order normalized)
        let after_custom = save_hotkey_override_dto_at(
            &iso_path,
            "toggle_passthrough",
            "shift+alt+ctrl+p",
        )
        .expect("save custom hotkey must succeed");
        assert_eq!(after_custom.total_count, 21);
        assert_eq!(after_custom.customized_count, 1);
        let pt = after_custom
            .items
            .iter()
            .find(|i| i.id == "toggle_passthrough")
            .unwrap();
        assert_eq!(pt.combo, "Ctrl+Alt+Shift+P");
        assert_eq!(pt.default_combo, "Ctrl+Alt+P");
        assert!(pt.customized);
        assert!(!pt.disabled);
        assert!(iso_path.exists());

        // 3. Disable another hotkey with empty string ""
        let after_disable =
            save_hotkey_override_dto_at(&iso_path, "switch_next_monitor", "")
                .expect("disable hotkey with empty string must succeed");
        assert_eq!(after_disable.customized_count, 2);
        let sw = after_disable
            .items
            .iter()
            .find(|i| i.id == "switch_next_monitor")
            .unwrap();
        assert_eq!(sw.combo, "");
        assert_eq!(sw.default_combo, "Ctrl+Alt+S");
        assert!(sw.disabled);
        assert!(sw.customized);
        assert!(!sw.conflicted);
        assert!(sw.suggestion.is_empty());

        // 4. Reject invalid combos (bare key, Win, F12, OS reserved, duplicate) WITHOUT touching disk!
        let snapshot_before = std::fs::read_to_string(&iso_path).expect("read snapshot");
        for (id, bad_combo) in [
            ("toggle_hud", "F5"),
            ("toggle_hud", "Win+P"),
            ("toggle_hud", "Ctrl+Alt+F12"),
            ("toggle_hud", "Ctrl+Alt+Delete"),
            ("toggle_hud", "Alt+F4"),
            ("toggle_hud", "Ctrl+Alt+R"), // duplicate with cycle_resolution
            ("toggle_fullscreen_alt_enter", "Ctrl+Alt+F"), // deprecated unknown id
        ] {
            assert!(
                save_hotkey_override_dto_at(&iso_path, id, bad_combo).is_err(),
                "save_hotkey_override_dto_at({id}, {bad_combo}) must be rejected"
            );
        }
        let snapshot_after = std::fs::read_to_string(&iso_path).expect("read snapshot after");
        assert_eq!(
            snapshot_before, snapshot_after,
            "rejected saves must NEVER modify hotkeys.json on disk"
        );

        // Re-probing from disk reflects both persisted overrides identically
        let reprobed = probe_hotkey_conflicts_dto_at(&iso_path);
        assert_eq!(reprobed.customized_count, 2);
        assert_eq!(
            reprobed
                .items
                .iter()
                .find(|i| i.id == "toggle_passthrough")
                .unwrap()
                .combo,
            "Ctrl+Alt+Shift+P"
        );
        assert!(
            reprobed
                .items
                .iter()
                .find(|i| i.id == "switch_next_monitor")
                .unwrap()
                .disabled
        );

        // 5. Single-item reset restores only toggle_passthrough
        let after_single =
            reset_hotkey_overrides_dto_at(&iso_path, Some("toggle_passthrough"))
                .expect("single reset must succeed");
        assert_eq!(after_single.customized_count, 1);
        let pt_reset = after_single
            .items
            .iter()
            .find(|i| i.id == "toggle_passthrough")
            .unwrap();
        assert_eq!(pt_reset.combo, "Ctrl+Alt+P");
        assert!(!pt_reset.customized);
        assert!(!pt_reset.disabled);
        assert!(
            after_single
                .items
                .iter()
                .find(|i| i.id == "switch_next_monitor")
                .unwrap()
                .disabled
        );

        // 6. Full reset restores all 21 items and writes clean `{version:1, overrides:{}}`
        let after_full = reset_hotkey_overrides_dto_at(&iso_path, None)
            .expect("full reset must succeed");
        assert_eq!(after_full.total_count, 21);
        assert_eq!(after_full.customized_count, 0);
        assert!(after_full.items.iter().all(|i| !i.customized && !i.disabled));
        let persisted: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&iso_path).unwrap()).unwrap();
        assert_eq!(persisted["version"], 1);
        assert_eq!(persisted["overrides"], serde_json::json!({}));
    }

    #[cfg(not(windows))]
    {
        assert!(save_hotkey_override_dto_at(&iso_path, "toggle_hud", "Ctrl+Alt+H").is_err());
        assert!(reset_hotkey_overrides_dto_at(&iso_path, None).is_err());
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn user_host_stop_event_name_and_signal_wakes_real_win32_event() {
    assert_eq!(USER_HOST_STOP_GRACE_MS, 1_500);
    assert_eq!(
        user_host_stop_event_name(4242),
        r"Local\SilkWarpV5UserHostStop_4242"
    );
    #[cfg(windows)]
    {
        // Use a synthetic high PID that cannot collide with a real sw-host process
        let synthetic_pid = std::process::id().wrapping_add(0x4000_0000);
        assert!(
            !win_native::signal_user_host_stop_event(synthetic_pid.wrapping_add(1)),
            "signaling a nonexistent stop event must return false cleanly"
        );
        assert!(
            win_native::test_signal_wakes_created_event(synthetic_pid),
            "signal_user_host_stop_event must wake Local\\SilkWarpV5UserHostStop_<pid> via OpenEventW+SetEvent"
        );
    }
}

#[test]
fn t_fps_01_target_fps_persistence_clamping_and_direct_lan_secret_forwarding() {
    // 1. Backward compatibility: legacy beta.23 session JSON without targetFps defaults to 60
    let legacy: PersistedSession = serde_json::from_str(
        r#"{
            "apiUrl": "https://example.invalid",
            "token": "tok",
            "username": "alice",
            "displayName": "Alice",
            "role": "admin",
            "deviceId": "sw5-legacy",
            "deviceName": "Workstation",
            "meshIp": "10.0.0.2",
            "relayEndpoints": [],
            "networkSecret": "lan-psk-42"
        }"#,
    )
    .expect("legacy session JSON must deserialize");
    assert_eq!(legacy.target_fps, 60);

    // 2. targetFps camelCase serialization roundtrip
    let sess_144 = PersistedSession {
        target_fps: 144,
        network_secret: "lan-psk-42".to_string(),
        ..PersistedSession::default()
    };
    let val = serde_json::to_value(&sess_144).expect("serialize PersistedSession");
    assert_eq!(val["targetFps"], 144);

    // 3. LaunchClientParams supports both fps and targetFps (with 30..=144 clamping)
    let p_120: LaunchClientParams = serde_json::from_str(
        r#"{"host":"192.168.1.50","port":19850,"codec":"hevc","fps":60,"targetFps":120,"bitrateKbps":25000}"#,
    )
    .expect("deserialize LaunchClientParams with targetFps");
    assert_eq!(effective_viewer_fps(&p_120, &legacy), 120);

    let p_over: LaunchClientParams = serde_json::from_str(
        r#"{"host":"192.168.1.50","port":19850,"codec":"hevc","fps":60,"targetFps":360,"bitrateKbps":25000}"#,
    )
    .expect("deserialize LaunchClientParams with >144 targetFps");
    assert_eq!(effective_viewer_fps(&p_over, &legacy), 144);

    let p_low: LaunchClientParams = serde_json::from_str(
        r#"{"host":"192.168.1.50","port":19850,"codec":"hevc","fps":10,"bitrateKbps":25000}"#,
    )
    .expect("deserialize LaunchClientParams with <30 fps");
    assert_eq!(effective_viewer_fps(&p_low, &legacy), 30);

    // 4. Direct LAN session (no relay_csv, no host_id) STILL resolves PSK from session
    //    and NEVER puts secret into host CLI arguments!
    assert_eq!(resolve_viewer_secret(&p_120, &legacy), "lan-psk-42");
    let p_override_sec: LaunchClientParams = serde_json::from_str(
        r#"{"host":"192.168.1.50","port":19850,"codec":"hevc","fps":144,"bitrateKbps":25000,"secret":"  explicit-psk  "}"#,
    )
    .unwrap();
    assert_eq!(resolve_viewer_secret(&p_override_sec, &legacy), "explicit-psk");
    let host_args = build_host_args(
        &StartHostParams {
            bind: "0.0.0.0:19850".to_string(),
            codec: "hevc".to_string(),
            fps: 144,
            bitrate_kbps: 20_000,
            audio_enabled: true,
            mute_host_on_connect: false,
            ars_enabled: true,
        },
        &sess_144,
    );
    assert!(
        !host_args.iter().any(|a| a.contains("lan-psk-42")),
        "host CLI args must NEVER contain plaintext secret"
    );
}

#[test]
fn tauri_launch_args_av1_yuv444_ipv6_and_21_fallback_hotkeys() {
    // 1. Dual-stack IPv4 / bare IPv6 / bracketed IPv6 / full SocketAddr / DNS hostname formatting
    //    (100% isomorphic with sw-transport::format_host_port & bridge.ts::formatHostPort)
    assert_eq!(format_host_port("192.168.1.50", 19850), "192.168.1.50:19850");
    assert_eq!(format_host_port("127.0.0.1:19850", 19850), "127.0.0.1:19850");
    assert_eq!(format_host_port("::1", 19850), "[::1]:19850");
    assert_eq!(format_host_port("[::1]:19850", 19850), "[::1]:19850");
    assert_eq!(format_host_port("2001:db8::42", 19850), "[2001:db8::42]:19850");
    assert_eq!(format_host_port("[2001:db8::42]", 19850), "[2001:db8::42]:19850");
    assert_eq!(format_host_port("fe80::1%12", 19850), "[fe80::1%12]:19850");
    assert_eq!(format_host_port("[fe80::1%12]:19999", 19850), "[fe80::1%12]:19999");
    assert_eq!(format_host_port("host.example.com", 19850), "host.example.com:19850");
    assert_eq!(format_host_port("host.example.com:19850", 19850), "host.example.com:19850");
    assert_eq!(format_host_port("localhost:21000", 19850), "localhost:21000");
    assert_eq!(format_host_port("   ", 19850), "");

    // 2. Codec normalization & service config AV1 support
    assert_eq!(normalize_video_codec("AV1"), "av1");
    assert_eq!(normalize_video_codec("hevc"), "hevc");
    assert_eq!(normalize_video_codec("h264"), "h264");
    assert_eq!(normalize_video_codec("unknown"), "hevc");

    let mut sess = PersistedSession::default();
    assert!(!sess.prefer_yuv444);
    let svc_cfg = build_service_host_config(
        &StartHostParams {
            bind: "0.0.0.0:19850".to_string(),
            codec: "av1".to_string(),
            fps: 60,
            bitrate_kbps: 20_000,
            audio_enabled: true,
            mute_host_on_connect: false,
            ars_enabled: true,
        },
        &sess,
    )
    .expect("service config must accept av1");
    assert_eq!(svc_cfg.codec, "av1");

    // 3. preferYuv444 persistence & --yuv444 CLI arg forwarding
    let p_unset: LaunchClientParams = serde_json::from_str(
        r#"{"host":"2001:db8::1","port":19850,"codec":"av1","fps":60,"bitrateKbps":20000}"#,
    )
    .expect("LaunchClientParams without preferYuv444");
    assert_eq!(p_unset.prefer_yuv444, None);
    assert!(resolve_viewer_yuv444_args(&p_unset, &sess).is_empty());

    sess.prefer_yuv444 = true;
    assert_eq!(
        resolve_viewer_yuv444_args(&p_unset, &sess),
        vec!["--yuv444".to_string()]
    );

    let p_explicit_false: LaunchClientParams = serde_json::from_str(
        r#"{"host":"::1","port":19850,"codec":"av1","fps":60,"bitrateKbps":20000,"preferYuv444":false}"#,
    )
    .expect("LaunchClientParams with preferYuv444=false");
    assert!(resolve_viewer_yuv444_args(&p_explicit_false, &sess).is_empty());

    let json_sess = serde_json::to_value(&sess).expect("serialize PersistedSession");
    assert_eq!(json_sess["preferYuv444"], true);

    // 4. FALLBACK_HOTKEYS (21 items) MUST match sw-render-win VIEWER_HOTKEYS item-for-item!
    assert_eq!(FALLBACK_HOTKEYS.len(), 21);
    assert_eq!(
        FALLBACK_HOTKEYS[3],
        (
            "toggle_relative_mouse",
            "Ctrl+Alt+G",
            "开启/退出相对鼠标模式 (3D/游戏)",
            "view"
        )
    );
    #[cfg(windows)]
    {
        assert_eq!(
            FALLBACK_HOTKEYS.len(),
            sw_render_win::hotkeys::VIEWER_HOTKEYS.len()
        );
        for (idx, (fb, spec)) in FALLBACK_HOTKEYS
            .iter()
            .zip(sw_render_win::hotkeys::VIEWER_HOTKEYS.iter())
            .enumerate()
        {
            assert_eq!(
                (fb.0, fb.1, fb.2, fb.3),
                (spec.id, spec.combo, spec.action, spec.category),
                "FALLBACK_HOTKEYS[{idx}] diverged from VIEWER_HOTKEYS"
            );
        }
    }
}
