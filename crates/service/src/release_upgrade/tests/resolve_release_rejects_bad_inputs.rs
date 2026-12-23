use super::*;

#[tokio::test]
async fn resolve_release_rejects_bad_inputs() {
    let http = FixtureReleaseHttp::default();
    let err = resolve_release(
        &http,
        "https://fixture.test/download",
        Some("0.1.0-rc.1"),
        host_target(),
    )
    .await
    .unwrap_err();
    assert!(err.message().contains("stable SemVer"));
    let err = resolve_release(
        &http,
        "https://fixture.test/download",
        Some("0.1.0"),
        "freebsd-x64",
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ReleaseUnsupported);
}

#[tokio::test]
async fn upgrade_rejects_invalid_release_inputs_and_staging_path() {
    let temp = TempDir::new().unwrap();
    let (binary, receipt, current) = write_upgradeable_pair(&temp, "0.1.0");
    let original_receipt = fs::read(&receipt).unwrap();
    let mut options = base_options(&temp, &binary, receipt, None, false, false, "0.1.0");
    let registry =
        InstanceRegistry::with_roots(temp.path().join("system"), temp.path().join("user"));
    let manager = FakeServiceManager::default();
    let http = FixtureReleaseHttp::default();

    options.download_base = "https://fixture.test/releases".to_owned();
    let mut out = Vec::new();
    let error = run_upgrade(&options, &http, &registry, &manager, &mut out)
        .await
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::ReleaseUnsupported);
    assert!(error.message().contains("download base is invalid"));
    assert!(out.is_empty());

    options.download_base.push_str("/download");
    fixture_release(
        &http,
        &options.download_base,
        "",
        "0.1.1",
        host_target(),
        &fake_binary("0.1.1"),
    );
    let sums_url = format!("{}/v0.1.1/SHA256SUMS", options.download_base);
    let sums = http.get(&sums_url, MAX_METADATA_BYTES).await.unwrap();
    http.insert(&sums_url, b"digest-with-no-filename\n");
    let error = run_upgrade(&options, &http, &registry, &manager, &mut out)
        .await
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::ReleaseUnsupported);
    assert!(error.message().contains("SHA256SUMS line is malformed"));
    assert!(out.is_empty());
    http.insert(sums_url, sums);

    options.staging_dir = temp.path().join("occupied");
    fs::write(&options.staging_dir, b"keep").unwrap();
    let error = run_upgrade(&options, &http, &registry, &manager, &mut out)
        .await
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::PathInvalid);
    assert!(error.message().contains("create upgrade staging directory"));
    assert_eq!(fs::read(&options.staging_dir).unwrap(), b"keep");
    assert_eq!(fs::read(&binary).unwrap(), current);
    assert_eq!(fs::read(&options.receipt_path).unwrap(), original_receipt);
    assert!(!backup_path(&binary).unwrap().exists());
    assert!(!backup_path(&options.receipt_path).unwrap().exists());
}

#[tokio::test]
async fn upgrade_preserves_install_when_active_instance_fails_staged_preflight() {
    let temp = TempDir::new().unwrap();
    let (binary, receipt, current) = write_upgradeable_pair(&temp, "0.1.0");
    let original_receipt = fs::read(&receipt).unwrap();
    let options = base_options(
        &temp,
        &binary,
        receipt,
        Some("0.1.1"),
        false,
        false,
        "0.1.0",
    );
    let registry =
        InstanceRegistry::with_roots(temp.path().join("system"), temp.path().join("user"));
    let config = write_loadable_config(temp.path());
    let record = registry
        .register(&config, options.scope, SystemTime::now())
        .unwrap();
    let manager = FakeServiceManager::default();
    manager.install(options.scope, None, &binary).unwrap();
    manager.start(options.scope).unwrap();
    manager.set_fail_restart(true);
    let http = FixtureReleaseHttp::default();
    fixture_release(
        &http,
        &options.download_base,
        "",
        "0.1.1",
        host_target(),
        &fake_binary_fail_preflight("0.1.1"),
    );

    let mut out = Vec::new();
    let error = run_upgrade(&options, &http, &registry, &manager, &mut out)
        .await
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::MigrationFailed);
    assert!(error.message().contains("rejected an active instance"));
    let output = String::from_utf8(out).unwrap();
    assert!(output.contains(&format!("UPGRADE_INSTANCE {}", record.instance_id)));
    assert!(!output.contains("UPGRADE_OK"));
    assert_eq!(fs::read(&binary).unwrap(), current);
    assert_eq!(fs::read(&options.receipt_path).unwrap(), original_receipt);
    assert!(!backup_path(&binary).unwrap().exists());
    assert!(!backup_path(&options.receipt_path).unwrap().exists());
    assert_eq!(registry.list_scope(options.scope).unwrap(), vec![record]);
    assert_eq!(manager.started(), vec![options.scope]);
}

// Windows NTFS does not allow a running executable to unlink its own image.
#[cfg(unix)]
#[tokio::test]
async fn upgrade_cleans_backups_when_staged_binary_disappears() {
    let temp = TempDir::new().unwrap();
    let (binary, receipt, current) = write_upgradeable_pair(&temp, "0.1.0");
    let original_receipt = fs::read(&receipt).unwrap();
    let mut options = base_options(
        &temp,
        &binary,
        receipt,
        Some("0.1.1"),
        false,
        false,
        "0.1.0",
    );
    let registry =
        InstanceRegistry::with_roots(temp.path().join("system"), temp.path().join("user"));
    let http = FixtureReleaseHttp::default();
    fixture_release(
        &http,
        &options.download_base,
        "",
        "0.1.1",
        host_target(),
        b"#!/bin/sh\n/bin/rm \"$0\" || exit 1\necho 'ocd 0.1.1'\n",
    );

    for (dry_run, diagnostic) in [
        (true, "failed to remove staged upgrade binary"),
        (false, "failed to atomically replace the ocd binary"),
    ] {
        options.dry_run = dry_run;
        let mut out = Vec::new();
        let error = run_upgrade(
            &options,
            &http,
            &registry,
            &FakeServiceManager::default(),
            &mut out,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), ErrorCode::PathInvalid);
        assert!(error.message().contains(diagnostic), "{}", error.message());
        assert!(!String::from_utf8(out).unwrap().contains("_OK"));
        assert_eq!(fs::read(&binary).unwrap(), current);
        assert_eq!(fs::read(&options.receipt_path).unwrap(), original_receipt);
        assert!(!backup_path(&binary).unwrap().exists());
        assert!(!backup_path(&options.receipt_path).unwrap().exists());
    }
}
