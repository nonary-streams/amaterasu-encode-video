use super::probe_support::*;
use super::*;

#[test]
fn stock_provider_rejects_unimplemented_encoder_tuning_before_native_work() {
    use crate::model::AmdAv1LatencyMode;

    let (host, mut module) = Host::start();
    let (observations, software) = AcceptanceFactory::install(&module, SoftwareMode::Controlled);
    let mut nvenc = configuration();
    nvenc.nvenc_settings.nvenc_preset = 7;
    let mut amd = configuration();
    amd.amd_av1_latency_mode = AmdAv1LatencyMode::Realtime;
    for (config, code) in [
        (nvenc, "nvenc_settings_unsupported"),
        (amd, "amd_av1_latency_mode_unsupported"),
    ] {
        for request in [
            probe_request(&software, &config),
            open_request(&software, &config),
        ] {
            assert_eq!(
                host.request(&mut module, request),
                json!({"ok":false,"code":code})
            );
        }
    }
    assert_no_session(&module);
    assert!(observations.lock().unwrap().attempts.is_empty());
}

#[cfg(feature = "pyrowave")]
#[test]
fn missing_optional_pyrowave_library_keeps_standard_probe_and_open_available() {
    let library = std::env::temp_dir().join(format!(
        "amaterasu-missing-pyrowave-library-{}",
        std::process::id()
    ));
    assert_standard_path_without_pyrowave(library, "pyrowave_library_unavailable");
}

#[cfg(all(target_os = "linux", feature = "pyrowave"))]
#[test]
#[ignore = "requires a pinned PyroWave library and Vulkan ICDs disabled for this test process"]
fn unavailable_pyrowave_device_keeps_standard_probe_and_open_available() {
    let library = std::env::var_os("AMATERASU_PYROWAVE_LIBRARY").expect("pinned library path");
    assert_standard_path_without_pyrowave(library.into(), "pyrowave_device_unavailable");
}

#[cfg(feature = "pyrowave")]
fn assert_standard_path_without_pyrowave(library: std::path::PathBuf, reason: &str) {
    let (host, mut module) = Host::start_with_settings(json!({
        "enabled": true,
        "pyrowave": {
            "library_path": library,
            "gpu_only": false,
            "transport_enabled": true
        }
    }));
    assert!(module.pyrowave.is_none());
    assert!(module.transport_extensions().is_none());
    assert_eq!(
        host.logs(),
        vec![(
            "encoder.pyrowave".into(),
            format!("PyroWave unavailable at startup reason={reason} fallback=standard_codecs"),
        )]
    );

    #[cfg(amaterasu_x264)]
    let native_available = crate::platform::enumerate().is_ok_and(|encoders| {
        encoders
            .iter()
            .any(|encoder| encoder.identity.clsid == amaterasu_module_sdk::SOFTWARE_ENCODER_ID)
    });
    #[cfg(not(amaterasu_x264))]
    let native_available = false;
    let software_id = if native_available {
        amaterasu_module_sdk::SOFTWARE_ENCODER_ID.into()
    } else {
        AcceptanceFactory::install(&module, SoftwareMode::Controlled)
            .1
            .clsid
    };
    let enumeration = host.request(&mut module, json!({"action":"enumerate"}));
    assert_eq!(enumeration["ok"], true);
    assert!(enumeration.get("transport_extensions").is_none());
    let software = serde_json::from_value(
        enumeration["encoders"]
            .as_array()
            .unwrap()
            .iter()
            .find(|encoder| {
                encoder["identity"]["clsid"] == software_id && encoder["codec"] == "h264"
            })
            .unwrap()["identity"]
            .clone(),
    )
    .unwrap();
    let config = configuration();
    let probe = host.request(&mut module, probe_request(&software, &config));
    assert_probe_reply(&probe, &software, &config, true);
    let opened = host.request(&mut module, open_request(&software, &config));
    assert_eq!(opened["ok"], true, "{opened}");
    let closed = host.request(
        &mut module,
        json!({"action":"close","session_id":opened["session_id"]}),
    );
    assert_eq!(closed["ok"], true, "{closed}");
}

#[test]
fn probe_releases_session_lock_and_preserves_registered_native_table_and_raw_configuration() {
    let (host, mut module) = Host::start();
    let (observations, software) = AcceptanceFactory::install(&module, SoftwareMode::Controlled);
    let mut config = configuration();
    config.sw_preset = Some(String::new());
    config.sw_tune = Some("  film,zerolatency  ".into());
    let reply = host.request(&mut module, probe_request(&software, &config));
    assert_probe_reply(&reply, &software, &config, true);
    assert_no_session(&module);

    let observations = observations.lock().unwrap();
    assert_eq!(observations.attempts.len(), 1);
    let attempt = &observations.attempts[0];
    assert!(
        attempt.shared_lock_available,
        "probe blocked live native sessions"
    );
    assert_eq!(json!(attempt.identity), json!(software));
    assert_eq!(json!(attempt.configuration), json!(config));
    assert_eq!(observations.submitted, 1);
    assert_eq!(observations.drained, 1);
    assert_eq!(observations.closed, 1);
    assert_eq!(observations.packets.len(), 1);
    assert!(observations.packets[0].keyframe);
    assert_eq!(observations.packets[0].timestamp, 1_000_000);
    assert!(observations.packets[0].bytes.starts_with(&[0, 0, 0, 1]));
}

#[test]
fn explicit_fault_hardware_open_does_not_substitute_or_allocate_a_session() {
    let (host, mut module) = Host::start();
    let (observations, _) = AcceptanceFactory::install(&module, SoftwareMode::Controlled);
    let hardware = hardware_identity();
    let config = configuration();
    let reply = host.request(&mut module, open_request(&hardware, &config));
    assert_eq!(reply, json!({"ok":false,"code":"encoder_open_failed"}));
    assert_no_session(&module);
    let observations = observations.lock().unwrap();
    assert_eq!(observations.attempts.len(), 1);
    assert_eq!(json!(observations.attempts[0].identity), json!(hardware));
    assert_eq!(observations.submitted, 0);
    assert_eq!(observations.closed, 0);
}

#[test]
fn transient_probes_leave_the_full_session_operation_history_available() {
    let (host, mut module) = Host::start();
    let (observations, software) = AcceptanceFactory::install(&module, SoftwareMode::Controlled);
    let config = configuration();
    for _ in 0..129 {
        let reply = host.request(&mut module, probe_request(&software, &config));
        assert_probe_reply(&reply, &software, &config, true);
    }
    assert_no_session(&module);
    let reply = host.request(&mut module, open_request(&software, &config));
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["session_id"], 1);
    assert_eq!(module.shared.lock().unwrap().latest_id(), 1);
    assert_eq!(observations.lock().unwrap().closed, 129);
    let closed = host.request(&mut module, json!({"action":"close","session_id":1}));
    assert_eq!(closed["ok"], true);
    assert_eq!(observations.lock().unwrap().closed, 130);
}
