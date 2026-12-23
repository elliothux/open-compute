use super::*;

#[test]
fn verify_staged_version_rejects_bad_executables() {
    let temp = TempDir::new().unwrap();
    let bad = temp.path().join("bad");
    fs::write(&bad, b"not-an-executable").unwrap();
    assert!(verify_staged_version(&bad, "0.1.0").is_err());
    let failing = temp.path().join(format!("failing{}", binary_ext()));
    write_executable_file(&failing, &fake_binary_exit_1());
    assert!(
        verify_staged_version(&failing, "0.1.0")
            .unwrap_err()
            .message()
            .contains("unsuccessfully")
    );
    let collision = temp.path().join(format!("collision{}", binary_ext()));
    write_executable_file(&collision, &fake_binary("10.1.0"));
    set_executable(&collision);
    assert!(verify_staged_version(&collision, "0.1.0").is_err());
}
