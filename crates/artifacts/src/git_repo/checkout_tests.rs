use super::*;
use std::process::Command;

fn run_git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", cwd)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn init_work_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    run_git(dir, &["init", "-b", "main"]);
    run_git(dir, &["config", "user.name", "Open Compute Test"]);
    run_git(dir, &["config", "user.email", "test@open-compute.dev"]);
}

#[test]
fn validate_safe_remote_url_rejects_embedded_credentials_and_unsafe_urls() {
    assert_eq!(
        validate_safe_remote_url("https://github.com/acme/worker.git").unwrap(),
        "https://github.com/acme/worker.git"
    );
    for rejected in [
        "https://user:pass@github.com/acme/worker.git",
        "https://ghp_secret@github.com/acme/worker.git",
        "https://:pass@github.com/acme/worker.git",
        "https://@github.com/acme/worker.git",
        "http://github.com/acme/worker.git",
        "ssh://git@github.com/acme/worker.git",
        "file:///tmp/repo.git",
        "https://127.0.0.1/acme/worker.git",
        "https://10.0.0.1/acme/worker.git",
        "https://github.com/acme/worker.git?token=secret",
        "https://github.com/acme/worker.git#frag",
        "https://github.com:8443/acme/worker.git",
    ] {
        assert!(
            validate_safe_remote_url(rejected).is_err(),
            "expected remote URL to be rejected: {rejected}"
        );
    }
}

#[test]
fn checkout_pinned_subtree_extracts_exact_commit_and_subdir_only() {
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("work");
    let bare = temp.path().join("bare.git");
    init_work_repo(&work);

    std::fs::create_dir_all(work.join("apps/worker/src")).unwrap();
    std::fs::write(work.join("README.md"), b"root readme").unwrap();
    std::fs::write(
        work.join("apps/worker/src/index.js"),
        b"export default 1;\n",
    )
    .unwrap();
    run_git(&work, &["add", "."]);
    run_git(&work, &["commit", "-m", "v1"]);
    let commit_v1 = run_git(&work, &["rev-parse", "HEAD"]);
    run_git(&work, &["tag", "-a", "v1.0.0", "-m", "release v1"]);

    // Commit v2 modifies index.js; pinned checkout of commit_v1 MUST still read v1.
    std::fs::write(
        work.join("apps/worker/src/index.js"),
        b"export default 2;\n",
    )
    .unwrap();
    run_git(&work, &["add", "."]);
    run_git(&work, &["commit", "-m", "v2"]);
    let commit_v2 = run_git(&work, &["rev-parse", "HEAD"]);

    run_git(
        temp.path(),
        &[
            "clone",
            "--bare",
            work.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );

    assert_eq!(resolve_commit_oid(&bare, None).unwrap(), commit_v2);
    assert_eq!(resolve_commit_oid(&bare, Some("HEAD")).unwrap(), commit_v2);
    assert_eq!(resolve_commit_oid(&bare, Some("main")).unwrap(), commit_v2);
    assert_eq!(
        resolve_commit_oid(&bare, Some("v1.0.0")).unwrap(),
        commit_v1
    );
    assert_eq!(
        resolve_commit_oid(&bare, Some(&commit_v1)).unwrap(),
        commit_v1
    );

    // Direct ref resolution returns the annotated tag object OID (not the peeled commit OID)
    // and distinguishes confirmed absence (`Ok(None)`) from repository read errors (`Err`).
    let tag_object_oid = run_git(&bare, &["rev-parse", "refs/tags/v1.0.0"]);
    assert_ne!(tag_object_oid, commit_v1);
    let repo_id = open_compute_core::ArtifactRepoId::generate();
    let store_root = temp.path().join("store-repos");
    let quarantine = temp.path().join("store-quarantine");
    std::fs::create_dir_all(&store_root).unwrap();
    std::fs::create_dir_all(&quarantine).unwrap();
    let store = super::super::GitRepositoryStore::open(store_root.clone(), quarantine, 1024 * 1024)
        .unwrap();
    std::fs::rename(&bare, store.path(repo_id)).unwrap();
    assert_eq!(
        store
            .resolve_direct_ref_oid(repo_id, "refs/tags/v1.0.0")
            .unwrap()
            .as_deref(),
        Some(tag_object_oid.as_str())
    );
    assert_eq!(
        store
            .resolve_direct_ref_oid(repo_id, "refs/heads/main")
            .unwrap()
            .as_deref(),
        Some(commit_v2.as_str())
    );
    assert_eq!(
        store
            .resolve_direct_ref_oid(repo_id, "refs/heads/does-not-exist")
            .unwrap(),
        None
    );
    let missing_repo = open_compute_core::ArtifactRepoId::generate();
    assert!(
        store
            .resolve_direct_ref_oid(missing_repo, "refs/heads/main")
            .is_err()
    );
    std::fs::rename(store.path(repo_id), &bare).unwrap();

    let out_v1 = temp.path().join("out-v1");
    let summary = checkout_pinned_subtree(
        &bare,
        &commit_v1,
        "apps/worker",
        &out_v1,
        CheckoutLimits::default(),
    )
    .unwrap();
    assert_eq!(summary.commit_oid, commit_v1);
    assert_eq!(summary.subdir, "apps/worker");
    assert_eq!(summary.files_written, 1);
    assert_eq!(
        std::fs::read_to_string(out_v1.join("src/index.js")).unwrap(),
        "export default 1;\n"
    );
    assert!(!out_v1.join("README.md").exists());
}

#[test]
fn checkout_rejects_traversal_symlinks_submodules_and_limits() {
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("work");
    init_work_repo(&work);

    std::fs::create_dir_all(work.join("sub")).unwrap();
    std::fs::write(work.join("sub/a.txt"), b"hello").unwrap();
    std::fs::write(work.join("sub/b.txt"), b"world").unwrap();
    std::fs::create_dir_all(work.join("sub/d1/d2")).unwrap();
    std::fs::write(work.join("sub/d1/d2/deep.txt"), b"deep").unwrap();
    run_git(&work, &["add", "."]);
    run_git(&work, &["commit", "-m", "clean"]);
    let clean_commit = run_git(&work, &["rev-parse", "HEAD"]);

    // 1. Path traversal in subdir rejected.
    for bad_subdir in ["../etc", "sub/../etc", "/abs/path", r"sub\win", ".git"] {
        let target = temp.path().join("bad-subdir");
        let err = checkout_pinned_subtree(
            &work,
            &clean_commit,
            bad_subdir,
            &target,
            CheckoutLimits::default(),
        )
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::PathInvalid, "subdir={bad_subdir}");
        assert!(!target.exists());
    }

    // 2. Limits enforced & partial extraction cleaned up.
    let target_files = temp.path().join("limit-files");
    assert_eq!(
        checkout_pinned_subtree(
            &work,
            &clean_commit,
            "sub",
            &target_files,
            CheckoutLimits {
                max_files: 2,
                max_total_bytes: 1024,
                max_depth: 10,
            },
        )
        .unwrap_err()
        .code(),
        ErrorCode::ResourceLimitExceeded
    );
    assert!(!target_files.exists());

    let target_bytes = temp.path().join("limit-bytes");
    assert_eq!(
        checkout_pinned_subtree(
            &work,
            &clean_commit,
            "sub",
            &target_bytes,
            CheckoutLimits {
                max_files: 10,
                max_total_bytes: 8,
                max_depth: 10,
            },
        )
        .unwrap_err()
        .code(),
        ErrorCode::ResourceLimitExceeded
    );
    assert!(!target_bytes.exists());

    let target_depth = temp.path().join("limit-depth");
    assert_eq!(
        checkout_pinned_subtree(
            &work,
            &clean_commit,
            "sub",
            &target_depth,
            CheckoutLimits {
                max_files: 10,
                max_total_bytes: 1024,
                max_depth: 1,
            },
        )
        .unwrap_err()
        .code(),
        ErrorCode::ResourceLimitExceeded
    );
    assert!(!target_depth.exists());

    // 3. Symlink entry rejected (recorded directly in Git index mode 120000 so test is portable).
    let escape_file = temp.path().join("link-target.txt");
    std::fs::write(&escape_file, b"../../etc/passwd").unwrap();
    let link_oid = run_git(&work, &["hash-object", "-w", escape_file.to_str().unwrap()]);
    run_git(
        &work,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("120000,{link_oid},sub/escape-link"),
        ],
    );
    run_git(&work, &["commit", "-m", "add escaping symlink"]);
    let symlink_commit = run_git(&work, &["rev-parse", "HEAD"]);
    let target_link = temp.path().join("out-symlink");
    assert_eq!(
        checkout_pinned_subtree(
            &work,
            &symlink_commit,
            "sub",
            &target_link,
            CheckoutLimits::default(),
        )
        .unwrap_err()
        .code(),
        ErrorCode::PathInvalid
    );
    assert!(!target_link.exists());

    // 4. .gitmodules rejected even when checking out a different subdir.
    run_git(&work, &["reset", "--hard", &clean_commit]);
    std::fs::write(
        work.join(".gitmodules"),
        b"[submodule \"x\"]\n\tpath = x\n\turl = https://example.com/x.git\n",
    )
    .unwrap();
    run_git(&work, &["add", ".gitmodules"]);
    run_git(&work, &["commit", "-m", "add gitmodules"]);
    let gitmodules_commit = run_git(&work, &["rev-parse", "HEAD"]);
    let target_gm = temp.path().join("out-gitmodules");
    assert_eq!(
        checkout_pinned_subtree(
            &work,
            &gitmodules_commit,
            "sub",
            &target_gm,
            CheckoutLimits::default(),
        )
        .unwrap_err()
        .code(),
        ErrorCode::ConfigInvalid
    );
    assert!(!target_gm.exists());

    // 5. Raw gitlink submodule (160000) rejected even without .gitmodules.
    run_git(&work, &["reset", "--hard", &clean_commit]);
    run_git(
        &work,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{clean_commit},sub/nested-submod"),
        ],
    );
    run_git(&work, &["commit", "-m", "add gitlink submodule"]);
    let gitlink_commit = run_git(&work, &["rev-parse", "HEAD"]);
    let target_gl = temp.path().join("out-gitlink");
    assert_eq!(
        checkout_pinned_subtree(
            &work,
            &gitlink_commit,
            "sub",
            &target_gl,
            CheckoutLimits::default(),
        )
        .unwrap_err()
        .code(),
        ErrorCode::ConfigInvalid
    );
    assert!(!target_gl.exists());
}
