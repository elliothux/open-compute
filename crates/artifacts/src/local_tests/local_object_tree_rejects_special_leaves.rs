use super::*;

#[tokio::test]
async fn local_object_tree_rejects_special_leaves() {
    let fixture = Fixture::new();
    let key = ObjectKey::new("system/special/value").unwrap();
    let parent = fixture.object_file(&key).parent().unwrap().to_owned();
    fs::create_dir_all(&parent).unwrap();
    for ancestor in parent
        .ancestors()
        .take_while(|path| *path != fixture.config.path)
    {
        set_private_dir(ancestor);
    }
    #[cfg(unix)]
    assert!(
        std::process::Command::new("mkfifo")
            .arg(fixture.object_file(&key))
            .status()
            .unwrap()
            .success()
    );
    #[cfg(windows)]
    {
        let junction_target = fixture
            .config
            .path
            .parent()
            .unwrap()
            .join("junction-target");
        fs::create_dir_all(&junction_target).unwrap();
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(fixture.object_file(&key))
            .arg(&junction_target)
            .status()
            .unwrap();
        assert!(status.success());
    }
    assert_eq!(
        fixture
            .backend
            .head(&key, HeadOptions::default())
            .await
            .unwrap_err(),
        BackendError::Corrupt
    );
}
