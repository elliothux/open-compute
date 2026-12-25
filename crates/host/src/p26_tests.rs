use crate::{
    ChildStdio, ChildTree, DEFAULT_MAX_LINE_BYTES, LocalPipeClient, LocalPipeListener,
    MAX_PIPE_NAME_LEN, ResourceLimits, SpawnSpec, build_pipe_name, client_exchange_line,
    process_is_dead, read_line_bounded, server_finish_response, system_bin_dir, system_data_root,
    user_bin_dir, user_data_root, validate_pipe_name, write_line,
};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
#[cfg(windows)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tempfile::TempDir;

#[cfg(windows)]
static PIPE_NONCE: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
fn test_pipe_name(role: &str) -> String {
    let id = format!(
        "{}-{}",
        std::process::id(),
        PIPE_NONCE.fetch_add(1, Ordering::Relaxed)
    );
    build_pipe_name(role, &id).expect("valid test pipe name")
}

#[test]
fn env_paths_are_non_empty_and_absolute() {
    let user_data = user_data_root().unwrap();
    let sys_data = system_data_root().unwrap();
    let user_bin = user_bin_dir().unwrap();
    let sys_bin = system_bin_dir().unwrap();

    for path in [&user_data, &sys_data, &user_bin, &sys_bin] {
        assert!(!path.as_os_str().is_empty(), "empty path");
        assert!(path.is_absolute(), "path must be absolute: {path:?}");
    }

    #[cfg(windows)]
    {
        assert!(user_data.ends_with("OpenCompute"));
        assert!(sys_data.ends_with("OpenCompute"));
        assert!(user_bin.ends_with(r"OpenCompute\bin"));
        assert!(sys_bin.ends_with("OpenCompute"));
    }
}

#[test]
fn pipe_name_build_and_validate() {
    let built = build_pipe_name("ctl_1", "abc-XYZ_09").unwrap();
    assert_eq!(built, r"\\.\pipe\open-compute-ctl_1-abc-XYZ_09");
    validate_pipe_name(&built).unwrap();
    validate_pipe_name(r"\\.\PIPE\open-compute-role-id").unwrap();

    let max_ok = format!(r"\\.\pipe\{}", "a".repeat(MAX_PIPE_NAME_LEN - 9));
    assert_eq!(max_ok.len(), MAX_PIPE_NAME_LEN);
    validate_pipe_name(&max_ok).unwrap();

    let too_long = format!(r"\\.\pipe\{}", "a".repeat(MAX_PIPE_NAME_LEN - 8));
    assert_eq!(
        validate_pipe_name(&too_long).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );

    for invalid in [
        "",
        "plain-name",
        r"\\.\pipe\",
        r"\\.\pipe\a\b",
        r"\\.\pipe\a/b",
        r"\\server\pipe\open-compute-ctl-1",
        r"\\?\pipe\open-compute-ctl-1",
        r"\\.\pipe\has space",
        r"\\.\pipe\has.dot",
        r"\\.\pipe\has:colon",
        r"\\.\pipe\unicode-数据",
    ] {
        assert_eq!(
            validate_pipe_name(invalid).unwrap_err().kind(),
            io::ErrorKind::InvalidInput,
            "expected invalid pipe name: {invalid:?}"
        );
    }

    for (role, id) in [("", "1"), ("ctl", ""), ("a/b", "1"), ("ctl", "a\\b")] {
        assert_eq!(
            build_pipe_name(role, id).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}

#[cfg(windows)]
#[tokio::test]
async fn pipe_concurrent_connections_and_full_response_without_truncation() {
    let name = test_pipe_name("conc");
    let mut listener = LocalPipeListener::bind(&name, 8).unwrap();

    let count = 8usize;
    let server = tokio::spawn(async move {
        let mut tasks = Vec::new();
        for _ in 0..count {
            let mut stream = listener.accept().await.unwrap();
            tasks.push(tokio::spawn(async move {
                let req =
                    read_line_bounded(&mut stream, DEFAULT_MAX_LINE_BYTES, Duration::from_secs(5))
                        .await
                        .unwrap();
                let mut reply = b"RESP:".to_vec();
                reply.extend_from_slice(&req);
                reply.extend_from_slice(&vec![b'Z'; 32 * 1024]);
                server_finish_response(
                    stream,
                    &reply,
                    DEFAULT_MAX_LINE_BYTES,
                    Duration::from_secs(5),
                )
                .await
                .unwrap();
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        listener.close();
    });

    let mut clients = Vec::new();
    for i in 0..count {
        let pipe = name.clone();
        clients.push(tokio::spawn(async move {
            let stream = LocalPipeClient::connect(&pipe, Duration::from_secs(5))
                .await
                .unwrap();
            let req = format!("client-{i}");
            let resp = client_exchange_line(
                stream,
                req.as_bytes(),
                DEFAULT_MAX_LINE_BYTES,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
            let mut expected = format!("RESP:{req}").into_bytes();
            expected.extend_from_slice(&vec![b'Z'; 32 * 1024]);
            assert_eq!(resp.len(), expected.len(), "truncated response for {i}");
            assert_eq!(resp, expected, "mismatched response for {i}");
        }));
    }

    for client in clients {
        client.await.unwrap();
    }
    server.await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn pipe_concurrent_connections_and_full_response_without_truncation() {
    let tmp = TempDir::new().unwrap();
    let sock = tmp.path().join("control.sock");
    let mut listener = LocalPipeListener::bind(&sock, 8).unwrap();

    let count = 8usize;
    let server = tokio::spawn(async move {
        let mut tasks = Vec::new();
        for _ in 0..count {
            let mut stream = listener.accept().await.unwrap();
            tasks.push(tokio::spawn(async move {
                let req =
                    read_line_bounded(&mut stream, DEFAULT_MAX_LINE_BYTES, Duration::from_secs(5))
                        .await
                        .unwrap();
                let mut reply = b"RESP:".to_vec();
                reply.extend_from_slice(&req);
                reply.extend_from_slice(&vec![b'Z'; 32 * 1024]);
                server_finish_response(
                    stream,
                    &reply,
                    DEFAULT_MAX_LINE_BYTES,
                    Duration::from_secs(5),
                )
                .await
                .unwrap();
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        listener.close();
    });

    let mut clients = Vec::new();
    for i in 0..count {
        let path = sock.clone();
        clients.push(tokio::spawn(async move {
            let stream = LocalPipeClient::connect(&path, Duration::from_secs(5))
                .await
                .unwrap();
            let req = format!("client-{i}");
            let resp = client_exchange_line(
                stream,
                req.as_bytes(),
                DEFAULT_MAX_LINE_BYTES,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
            let mut expected = format!("RESP:{req}").into_bytes();
            expected.extend_from_slice(&vec![b'Z'; 32 * 1024]);
            assert_eq!(resp, expected);
        }));
    }

    for client in clients {
        client.await.unwrap();
    }
    server.await.unwrap();
}

#[cfg(windows)]
#[tokio::test]
async fn pipe_dacl_is_owner_private_and_rejects_duplicate_first_instance() {
    let name = test_pipe_name("acl");
    let mut listener = LocalPipeListener::bind(&name, 2).unwrap();
    assert!(LocalPipeListener::bind(&name, 2).is_err());

    listener.assert_owner_private_dacl().unwrap();
    listener.close();
}

#[cfg(windows)]
#[tokio::test]
async fn pipe_client_timeout_when_missing_or_saturated() {
    let missing = test_pipe_name("missing");
    let err = LocalPipeClient::connect(&missing, Duration::from_millis(80))
        .await
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);

    let name = test_pipe_name("sat");
    let mut listener = LocalPipeListener::bind(&name, 1).unwrap();
    let server = tokio::spawn(async move {
        let stream = listener.accept().await.unwrap();
        // Hold the sole pipe instance open briefly to saturate it.
        tokio::time::sleep(Duration::from_millis(250)).await;
        drop(stream);
        listener.close();
    });

    let held = LocalPipeClient::connect(&name, Duration::from_secs(2))
        .await
        .unwrap();
    let saturated = LocalPipeClient::connect(&name, Duration::from_millis(80))
        .await
        .unwrap_err();
    assert_eq!(saturated.kind(), io::ErrorKind::TimedOut);
    drop(held);
    server.await.unwrap();
}

#[tokio::test]
async fn pipe_line_bounds_and_invalid_payloads() {
    let (mut a, mut b) = tokio::io::duplex(256);

    assert_eq!(
        write_line(&mut a, b"", 16, Duration::from_secs(1))
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        write_line(&mut a, b"a\nb", 16, Duration::from_secs(1))
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        write_line(&mut a, b"0123456789abcdefX", 16, Duration::from_secs(1))
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );

    tokio::io::AsyncWriteExt::write_all(&mut a, b"toolongline\n")
        .await
        .unwrap();
    assert_eq!(
        read_line_bounded(&mut b, 4, Duration::from_secs(1))
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );

    let (mut c, mut d) = tokio::io::duplex(64);
    tokio::io::AsyncWriteExt::write_all(&mut c, b"partial")
        .await
        .unwrap();
    drop(c);
    assert_eq!(
        read_line_bounded(&mut d, 64, Duration::from_secs(1))
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::UnexpectedEof
    );
}

#[test]
fn child_tree_rejects_relative_paths_and_zero_limits() {
    let tmp = TempDir::new().unwrap();
    let exe = std::env::current_exe().unwrap();

    assert_eq!(
        ChildTree::spawn(SpawnSpec::new("relative.exe", tmp.path()))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        ChildTree::spawn(SpawnSpec::new(&exe, "relative-dir"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );

    let mut zero_mem = SpawnSpec::new(&exe, tmp.path());
    zero_mem.limits(ResourceLimits {
        max_memory_bytes: Some(0),
        max_cpu_seconds: None,
    });
    assert_eq!(
        ChildTree::spawn(zero_mem).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );

    let mut zero_cpu = SpawnSpec::new(&exe, tmp.path());
    zero_cpu.limits(ResourceLimits {
        max_memory_bytes: None,
        max_cpu_seconds: Some(0),
    });
    assert_eq!(
        ChildTree::spawn(zero_cpu).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
}

// Helper entry point invoked by ChildTree tests via the current test binary.
#[test]
fn child_tree_fixture_helper() {
    let Ok(mode) = std::env::var("OC_HOST_TEST_MODE") else {
        return;
    };
    match mode.as_str() {
        "dump_env" => {
            for (k, v) in std::env::vars() {
                println!("{k}={v}");
            }
        }
        "wait_stdin_eof" => {
            let mut buf = Vec::new();
            io::stdin().read_to_end(&mut buf).unwrap();
        }
        "spawn_grandchild" => {
            let exe = std::env::current_exe().unwrap();
            let mut child = Command::new(exe)
                .args(["--exact", "p26_tests::child_tree_fixture_helper"])
                .env("OC_HOST_TEST_MODE", "sleep_forever")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let pid_file = PathBuf::from(std::env::var("OC_HOST_GRANDCHILD_PID_FILE").unwrap());
            std::fs::write(&pid_file, child.id().to_string()).unwrap();
            println!("READY:{}", child.id());
            io::stdout().flush().unwrap();
            let _ = child.wait();
        }
        "sleep_forever" => {
            std::thread::sleep(Duration::from_secs(60));
        }
        #[cfg(windows)]
        "nested_inner_runner" => {
            let tmp = TempDir::new().unwrap();
            let pid_file = tmp.path().join("grandchild.pid");
            let mut tree = spawn_grandchild_tree(tmp.path(), &pid_file);
            let grandchild_pid = read_ready_pid(&mut tree);
            drop(tree);
            assert_process_exited(grandchild_pid, Duration::from_secs(5));
            println!("NESTED_OK");
        }
        other => panic!("unknown OC_HOST_TEST_MODE: {other}"),
    }
}

fn spawn_grandchild_tree(cwd: &std::path::Path, pid_file: &std::path::Path) -> ChildTree {
    let exe = std::env::current_exe().unwrap();
    let mut spec = SpawnSpec::new(exe, cwd);
    spec.args([
        "--exact",
        "p26_tests::child_tree_fixture_helper",
        "--nocapture",
    ])
    .env("OC_HOST_TEST_MODE", "spawn_grandchild")
    .env("OC_HOST_GRANDCHILD_PID_FILE", pid_file)
    .stdout(ChildStdio::Piped)
    .stderr(ChildStdio::Piped);
    ChildTree::spawn(spec).unwrap()
}

fn read_ready_pid(tree: &mut ChildTree) -> u32 {
    let mut stdout = tree.take_stdout().expect("stdout piped");
    let mut line = String::new();
    let mut reader = io::BufReader::new(&mut stdout);
    loop {
        line.clear();
        let n = io::BufRead::read_line(&mut reader, &mut line).unwrap();
        assert!(n > 0, "helper exited before printing READY");
        if let Some(pid_str) = line.trim().strip_prefix("READY:") {
            return pid_str.parse().unwrap();
        }
    }
}

#[cfg(windows)]
fn assert_process_exited(pid: u32, timeout: Duration) {
    use win_custody::{Process, ProcessAccess, WaitOutcome};
    const ERROR_INVALID_PARAMETER: i32 = 87;

    match Process::open(pid, ProcessAccess::QueryLimitedAndSynchronize) {
        Ok(proc) => {
            assert_eq!(
                proc.wait(Some(timeout)).unwrap(),
                WaitOutcome::Signaled,
                "process {pid} still alive after {timeout:?}"
            );
        }
        Err(err) if err.raw_os_error() == Some(ERROR_INVALID_PARAMETER) => {}
        Err(err) => panic!("unexpected error probing process {pid}: {err}"),
    }
}

#[cfg(unix)]
fn assert_process_exited(pid: u32, timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let status = Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .unwrap();
        if !status.success() {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "process {pid} still alive after {timeout:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn child_tree_clears_environment() {
    let tmp = TempDir::new().unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut spec = SpawnSpec::new(exe, tmp.path());
    spec.args([
        "--exact",
        "p26_tests::child_tree_fixture_helper",
        "--nocapture",
    ])
    .env("OC_HOST_TEST_MODE", "dump_env")
    .env("OC_HOST_ONLY_ALLOWED", "present")
    .stdout(ChildStdio::Piped)
    .stderr(ChildStdio::Piped);

    let mut tree = ChildTree::spawn(spec).unwrap();
    let mut stdout = tree.take_stdout().unwrap();
    let mut output = String::new();
    stdout.read_to_string(&mut output).unwrap();
    let done = tree.wait(Duration::from_secs(5)).unwrap().unwrap();
    assert_eq!(done.code, Some(0));

    let vars: Vec<String> = output
        .lines()
        .filter_map(|line| line.split_once('=').map(|(k, _)| k.to_ascii_uppercase()))
        .collect();
    assert!(vars.contains(&"OC_HOST_ONLY_ALLOWED".to_owned()));
    assert!(
        !vars.contains(&"PATH".to_owned()),
        "parent PATH leaked into cleared env: {vars:?}"
    );
}

#[test]
fn child_tree_graceful_shutdown_closes_stdin() {
    let tmp = TempDir::new().unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut spec = SpawnSpec::new(exe, tmp.path());
    spec.args(["--exact", "p26_tests::child_tree_fixture_helper"])
        .env("OC_HOST_TEST_MODE", "wait_stdin_eof")
        .stdin(ChildStdio::Piped);

    let mut tree = ChildTree::spawn(spec).unwrap();
    let done = tree
        .shutdown(Duration::from_secs(5), Duration::from_secs(2))
        .unwrap();
    assert_eq!(done.code, Some(0));
    assert!(!done.forced);
}

#[test]
fn child_tree_kills_child_and_grandchild_on_terminate() {
    let tmp = TempDir::new().unwrap();
    let pid_file = tmp.path().join("grandchild.pid");
    let mut tree = spawn_grandchild_tree(tmp.path(), &pid_file);
    let child_pid = tree.pid();
    let grandchild_pid = read_ready_pid(&mut tree);

    let done = tree.terminate(Duration::from_secs(5)).unwrap();
    assert!(done.forced);
    assert_process_exited(child_pid, Duration::from_secs(5));
    assert_process_exited(grandchild_pid, Duration::from_secs(5));
}

#[test]
fn child_tree_kills_child_and_grandchild_on_drop() {
    let tmp = TempDir::new().unwrap();
    let pid_file = tmp.path().join("grandchild.pid");
    let mut tree = spawn_grandchild_tree(tmp.path(), &pid_file);
    let child_pid = tree.pid();
    let grandchild_pid = read_ready_pid(&mut tree);

    drop(tree);
    assert_process_exited(child_pid, Duration::from_secs(5));
    assert_process_exited(grandchild_pid, Duration::from_secs(5));
}

#[cfg(windows)]
#[test]
fn child_tree_nested_inside_outer_job() {
    use win_custody::{Job, JobLimits, Launch, WaitOutcome, anonymous_pipe};

    let tmp = TempDir::new().unwrap();
    let exe = std::env::current_exe().unwrap();
    let outer_job = Job::create(&JobLimits::new().kill_on_close(true)).unwrap();
    let (read_end, write_end) = anonymous_pipe().unwrap();

    let mut launch = Launch::new(&exe);
    launch
        .args([
            "--exact",
            "p26_tests::child_tree_fixture_helper",
            "--nocapture",
        ])
        .current_dir(tmp.path())
        .env("OC_HOST_TEST_MODE", "nested_inner_runner")
        .stdout(&write_end);
    let proc = launch.spawn_in_job(&outer_job).unwrap();
    drop(write_end);

    assert_eq!(
        proc.wait(Some(Duration::from_secs(15))).unwrap(),
        WaitOutcome::Signaled
    );
    assert_eq!(proc.exit_code().unwrap(), Some(0));

    let mut out = String::new();
    std::fs::File::from(read_end)
        .read_to_string(&mut out)
        .unwrap();
    assert!(out.contains("NESTED_OK"), "unexpected output: {out:?}");
}

#[cfg(windows)]
#[test]
fn child_tree_explicit_handle_list_isolation() {
    use win_custody::anonymous_pipe;

    let tmp = TempDir::new().unwrap();
    let exe = std::env::current_exe().unwrap();

    let (allowed_read, allowed_write) = anonymous_pipe().unwrap();
    let (other_read, other_write) = anonymous_pipe().unwrap();

    let mut spec = SpawnSpec::new(exe, tmp.path());
    spec.args(["--exact", "p26_tests::child_tree_fixture_helper"])
        .env("OC_HOST_TEST_MODE", "wait_stdin_eof")
        .stdin(ChildStdio::Piped)
        .inherit_handle_env("OC_HOST_ALLOWED_HANDLE", allowed_write);

    let mut tree = ChildTree::spawn(spec).unwrap();
    // Parent drops its copy of the unrelated pipe writer while the child is still running.
    drop(other_write);

    // Because `other_write` was not in PROC_THREAD_ATTRIBUTE_HANDLE_LIST, the child
    // does not hold it, so `other_read` must reach EOF immediately while child lives.
    let (other_tx, other_rx) = std::sync::mpsc::channel();
    let other_thread = std::thread::spawn(move || {
        let mut buf = [0_u8; 8];
        let n = std::fs::File::from(other_read).read(&mut buf).unwrap();
        let _ = other_tx.send(n);
    });
    assert_eq!(
        other_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        0,
        "unrelated handle leaked into child"
    );
    other_thread.join().unwrap();

    // Because `allowed_write` WAS explicitly inherited and the parent's copy was dropped
    // inside `ChildTree::spawn`, `allowed_read` stays open until the child exits.
    let (allowed_tx, allowed_rx) = std::sync::mpsc::channel();
    let allowed_thread = std::thread::spawn(move || {
        let mut buf = [0_u8; 8];
        let n = std::fs::File::from(allowed_read).read(&mut buf).unwrap();
        let _ = allowed_tx.send(n);
    });
    assert!(
        allowed_rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "allowed inherited handle was unexpectedly closed before child exited"
    );

    let done = tree
        .shutdown(Duration::from_secs(5), Duration::from_secs(2))
        .unwrap();
    assert_eq!(done.code, Some(0));
    assert_eq!(
        allowed_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        0,
        "allowed inherited handle should reach EOF once child exits"
    );
    allowed_thread.join().unwrap();
}

#[cfg(windows)]
#[test]
fn identity_helpers_and_cross_process_duplicate_handle() {
    use crate::{
        create_unregistered_overlapped_pipe_pair, current_user_sid, duplicate_handle_into_process,
        is_elevated,
    };
    use std::os::windows::io::AsHandle;

    let sid = current_user_sid().unwrap();
    assert!(sid.starts_with("S-1-"), "unexpected SID: {sid}");
    assert_eq!(current_user_sid().unwrap(), sid);
    let _elevated: bool = is_elevated().unwrap();

    let tmp = TempDir::new().unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut spec = SpawnSpec::new(exe, tmp.path());
    spec.args(["--exact", "p26_tests::child_tree_fixture_helper"])
        .env("OC_HOST_TEST_MODE", "wait_stdin_eof")
        .stdin(ChildStdio::Piped);

    let mut tree = ChildTree::spawn(spec).unwrap();
    let target = tree.process_handle().expect("live Windows process handle");
    let name = test_pipe_name("xdup");
    let sddl = format!("D:P(A;;FA;;;{sid})(A;;FA;;;SY)(A;;FA;;;BA)");
    let (server, _client) = create_unregistered_overlapped_pipe_pair(&name, &sddl).unwrap();
    let duplicated = duplicate_handle_into_process(server.as_handle(), target, false).unwrap();
    assert_ne!(duplicated, 0);

    let done = tree
        .shutdown(Duration::from_secs(5), Duration::from_secs(2))
        .unwrap();
    assert_eq!(done.code, Some(0));
}

#[cfg(windows)]
#[tokio::test]
async fn pipe_peer_sids_match_current_user() {
    use crate::current_user_sid;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let expected = current_user_sid().unwrap();
    let name = test_pipe_name("peersid");
    let mut listener = LocalPipeListener::bind(&name, 2).unwrap();

    let server = tokio::spawn(async move {
        let mut stream = listener.accept().await.unwrap();
        let mut first_byte = [0u8; 1];
        stream.read_exact(&mut first_byte).await.unwrap();
        assert_eq!(&first_byte, b"!");
        let client_sid = stream.peer_sid().unwrap();
        stream.write_all(b"ok").await.unwrap();
        listener.close();
        client_sid
    });

    let mut client = LocalPipeClient::connect(&name, Duration::from_secs(5))
        .await
        .unwrap();
    let server_sid = client.peer_sid().unwrap();
    client.write_all(b"!").await.unwrap();
    let mut ack = [0u8; 2];
    client.read_exact(&mut ack).await.unwrap();
    assert_eq!(&ack, b"ok");

    let client_sid = server.await.unwrap();
    assert_eq!(server_sid, expected);
    assert_eq!(client_sid, expected);
}

#[cfg(windows)]
#[tokio::test]
async fn message_pipe_zero_length_eof_half_close_and_reply() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let name = test_pipe_name("msgeof");
    let mut listener = LocalPipeListener::bind_message(&name, 2).unwrap();
    listener.assert_owner_private_dacl().unwrap();

    let server = tokio::spawn(async move {
        let mut stream = listener.accept().await.unwrap();
        let mut buf = [0u8; 64];
        let n = stream.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"hello");
        let eof = stream.read(&mut buf).await.unwrap();
        assert_eq!(eof, 0, "expected zero-length message EOF");
        stream.write_all(b"world").await.unwrap();
        stream.write_message_eof().await.unwrap();
        listener.close();
    });

    let mut client = LocalPipeClient::connect_message(&name, Duration::from_secs(5))
        .await
        .unwrap();
    client.write_all(b"hello").await.unwrap();
    client.write_message_eof().await.unwrap();

    let mut reply = [0u8; 64];
    let n = client.read(&mut reply).await.unwrap();
    assert_eq!(&reply[..n], b"world");
    let eof = client.read(&mut reply).await.unwrap();
    assert_eq!(eof, 0);
    server.await.unwrap();
}

#[cfg(windows)]
#[tokio::test]
async fn pipe_pair_adopt_and_exclusive_addr_use_reexports() {
    use crate::{
        adopt_overlapped_pipe_client, create_unregistered_overlapped_pipe_pair, current_user_sid,
        pipe_client_user_sid, pipe_server_user_sid, set_exclusive_addr_use,
    };
    use std::os::windows::io::{AsHandle, AsSocket, IntoRawHandle};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpSocket;

    let sid = current_user_sid().unwrap();
    let sddl = format!("D:P(A;;FA;;;{sid})(A;;FA;;;SY)(A;;FA;;;BA)");
    let name = test_pipe_name("adopt");
    let (server_raw, client_raw) = create_unregistered_overlapped_pipe_pair(&name, &sddl).unwrap();
    let mut server =
        adopt_overlapped_pipe_client(server_raw.into_raw_handle() as usize as u64).unwrap();
    let mut client =
        adopt_overlapped_pipe_client(client_raw.into_raw_handle() as usize as u64).unwrap();

    client.write_all(b"abc").await.unwrap();
    let mut buf = [0u8; 3];
    server.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"abc");
    assert_eq!(pipe_client_user_sid(server.as_handle()).unwrap(), sid);
    assert_eq!(pipe_server_user_sid(client.as_handle()).unwrap(), sid);

    let sock = TcpSocket::new_v4().unwrap();
    set_exclusive_addr_use(sock.as_socket()).unwrap();
    sock.bind("127.0.0.1:0".parse().unwrap()).unwrap();
}

#[test]
fn process_is_dead_distinguishes_live_and_exited_processes() {
    assert!(!process_is_dead(0));
    assert!(!process_is_dead(std::process::id()));

    let tmp = TempDir::new().unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut spec = SpawnSpec::new(exe, tmp.path());
    spec.args(["--exact", "p26_tests::child_tree_fixture_helper"])
        .env("OC_HOST_TEST_MODE", "wait_stdin_eof")
        .stdin(ChildStdio::Piped);

    let mut tree = ChildTree::spawn(spec).unwrap();
    let child_pid = tree.pid();
    assert!(!process_is_dead(child_pid));

    let done = tree
        .shutdown(Duration::from_secs(5), Duration::from_secs(2))
        .unwrap();
    assert_eq!(done.code, Some(0));
    drop(tree);

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !process_is_dead(child_pid) {
        assert!(
            std::time::Instant::now() < deadline,
            "exited child pid {child_pid} still reported alive"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
