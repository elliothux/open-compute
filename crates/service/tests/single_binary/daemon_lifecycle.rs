//! Daemon control-channel removal guard and online instance setup checks.

use super::*;
use open_compute_service::instance_registry::InstanceRegistry;

pub(super) async fn assert_raw_remove_denied(registry: &InstanceRegistry, instance_id: &str) {
    let denied = {
        let request = format!("{{\"op\":\"remove\",\"instance_id\":\"{instance_id}\"}}\n");
        #[cfg(unix)]
        {
            let mut control = std::os::unix::net::UnixStream::connect(
                registry
                    .root_for(ServiceScope::User)
                    .join("run/control.sock"),
            )
            .unwrap();
            std::io::Write::write_all(&mut control, request.as_bytes()).unwrap();
            let mut buf = Vec::new();
            std::io::Read::read_to_end(&mut control, &mut buf).unwrap();
            buf
        }
        #[cfg(windows)]
        {
            // Match daemon_control::pipe_name_for_root using native Windows separators.
            let root: PathBuf = registry.root_for(ServiceScope::User).components().collect();
            let same = |a: &Path, b: &Path| match (fs::canonicalize(a), fs::canonicalize(b)) {
                (Ok(ca), Ok(cb)) => ca == cb,
                _ => a == b,
            };
            let role = if open_compute_host::system_data_root()
                .ok()
                .is_some_and(|sys| same(&sys, &root))
            {
                "system".to_owned()
            } else if open_compute_host::user_data_root()
                .ok()
                .is_some_and(|usr| same(&usr, &root))
            {
                format!("user-{}", open_compute_host::current_user_sid().unwrap())
            } else {
                let hash = blake3::hash(root.to_string_lossy().as_bytes()).to_hex();
                format!("test-{}", &hash[..16])
            };
            let pipe = open_compute_host::build_pipe_name(&role, "daemon").unwrap();
            let stream = open_compute_host::LocalPipeClient::connect(&pipe, Duration::from_secs(5))
                .await
                .unwrap();
            open_compute_host::client_exchange_line(
                stream,
                request.trim_end_matches('\n').as_bytes(),
                open_compute_host::DEFAULT_MAX_LINE_BYTES,
                Duration::from_secs(5),
            )
            .await
            .unwrap()
        }
    };
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&denied).unwrap()["error"],
        "INSTANCE_REGISTRY_INVALID"
    );
}

pub(super) fn assert_delta_instance_setup(binary: &Path, registry: &InstanceRegistry, root: &Path) {
    let created_config = registry
        .root_for(ServiceScope::User)
        .join("instances/delta/compute.toml");
    let created_data = root.join("delta-external-data");
    let fs_root = created_config.ancestors().last().unwrap();
    let config_arg = created_config.strip_prefix(fs_root).unwrap();
    let data_arg = created_data.strip_prefix(fs_root).unwrap();
    let setup_args = [
        "instance",
        "setup",
        "--name",
        "delta",
        "--config",
        config_arg.to_str().unwrap(),
        "--data-dir",
        data_arg.to_str().unwrap(),
        "--autostart=false",
        "--start=false",
    ];
    let non_interactive = command(binary)
        .current_dir(fs_root)
        .args(setup_args)
        .output()
        .unwrap();
    assert!(!non_interactive.status.success());
    assert!(String::from_utf8_lossy(&non_interactive.stderr).contains("CONFIG_INVALID"));
    assert!(!created_config.exists() && !created_data.exists());
    let created = command(binary)
        .current_dir(fs_root)
        .args(setup_args)
        .arg("--yes")
        .output()
        .unwrap();
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    assert!(String::from_utf8_lossy(&created.stdout).contains("INSTANCE_CREATED"));
    let delta = registry
        .list_scope(ServiceScope::User)
        .unwrap()
        .into_iter()
        .find(|record| record.name.as_deref() == Some("delta"))
        .unwrap();
    assert!(!delta.autostart);
    assert_eq!(
        delta.data_path,
        common::canonicalize_local(&created_data)
            .unwrap()
            .to_string_lossy()
    );
    assert!(created_data.join("control.sqlite").exists());
    assert!(!created_config.parent().unwrap().join("data").exists());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(
            &successful(binary, &["instances", "--json"]).stdout
        )
        .unwrap()["instances"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["instance_id"] == delta.instance_id)
            .unwrap()["state"],
        "stopped"
    );
    successful(binary, &["instance", "remove", "delta"]);
    assert!(created_config.exists() && created_data.join("control.sqlite").exists());
    assert_eq!(registry.list_scope(ServiceScope::User).unwrap().len(), 2);
}
