# P26 Windows 原生支持

P26 要在 Windows x64 上原生运行单文件 `ocd.exe`，保留现有产品、接口、限额、隔离和恢复能力。当前状态：**Wave 7 + Clean Hyper-V Windows 11 LTSC VM acceptance (Phase A & Phase B) complete with pure static-CRT binaries — core runtime, Browser, real Containers (via WSL2 `docker-oc`), CI/release workflow prep, clean-VM `install.ps1` / `--system` SCM / Worker deploy+invoke / reboot recovery / offline `doctor --system --json`, and `contract` Gate 13/13 verified on Windows x64 (Phase C blocked only by intentional elevated-token guardrail; remaining pre-GA/external items listed below)**。交付仍以相同 Worker、cf 配置、Build Output 和产品用例在三平台得到相同可观察结果为准。

## 当前验证环境与构建产物

本机验证基于 Windows NT `10.0.26300.0` x64（Windows 11 专业版 Build `26300`，16 CPUs，`LongPathsEnabled = 0`；除注明提权 SCM 验证外均为非提权会话）。工具链为 `rustc`/`cargo 1.100.1`、VS 18 BuildTools（`14.52.37025`，WinSDK `10.0.26100.0`）、`clang-cl 23.1.7`、Bazel `9.3.3`、`go 1.27.5`、`bun 1.4.5`、`python 3.15.2`。

| 产物                                                                                                                            |  大小（字节） | SHA-256                                                                      |
| ------------------------------------------------------------------------------------------------------------------------------- | ------------: | ---------------------------------------------------------------------------- |
| `target\release\ocd.exe`（`ocd 0.4.1`，静态 CRT `+crt-static`，内嵌 `asInvoker` + `ws2:longPathAware` 清单）                    | `199,227,392` | `f177f213ad0077bf104632791cdea86193a29e66aec541d14df5bc97e426bbda`           |
| `workerd.exe`（`--config=release_windows`，静态 CRT `/MT` + `+crt-static`，`2026-12-01`，`open-compute-container-protocol-v4`） | `116,397,568` | `00df35191fc8b2f812e53128a0482888770e4aaba53f056585c24bcfabb6b377`           |
| `workerd-windows-64.gz`                                                                                                         |  `40,408,633` | `41c9275900ff00751c25d523f3497a0003c548332e7b0d31772a43aa0f55bd1b`           |
| `packages/runtime/workerd.lock.json`                                                                                            |       `6,512` | `32abfdc1b63069e37c0edab42837d1ff4c3fba02011e65b5f4adde8dce62ac74`           |
| `compatibility-catalog`                                                                                                         |             — | `5164d3b3fc3a60c5ee2763ad0d5d3528c9e7da078aac65fed1fd5a18e3449668`           |
| `caddy.exe`（`v2.11.9`）                                                                                                        |  `57,666,560` | `f83c9b9d2b6431e0445a39a5519b743b4d7f704dc5c312807836328f31238ff6`           |
| `caddy-windows-x64.gz`                                                                                                          |  `19,797,656` | `6fd4c324157d40ba5f108c684a5bb83ace2333f8a809d0633709dc1fdd2d91ba`           |
| `test/browser-fixture.lock.json` (`windows-x64`, `153.0.8010.12`, `win64`)                                                      |       `1,407` | `7aec872f3090e639c4237467624ea863c20fe2878914c93a6556bdbb52aa6c4c` (archive) |

Note: The current `ocd.exe` above (`199,227,392` B / `f177f213...`) adds the Windows self-uninstall patch on top of the earlier static-CRT `ocd.exe` (`199,221,760` B / `b821f9bd...`), which itself superseded the Wave 7 pre-static-CRT builds (`ocd.exe` `198,536,704` B / `a5395723...`, `workerd.exe` `115,910,656` B / `e098e8be...`, `workerd-windows-64.gz` `40,175,267` B / `2aed97bf...`, `workerd.lock.json` `3c29dae9...`) after the clean-VM CRT defect catch below. `test/browser-fixture.lock.json` itself has SHA-256 `69db0c1578cdde27ff1bb8706758e5ad2acd74d37289f71a8a78f9b0e4620955`; the `windows-x64` entry pins `chrome-headless-shell-win64.zip` (`153.0.8010.12`) with archive SHA-256 `7aec872f3090e639c4237467624ea863c20fe2878914c93a6556bdbb52aa6c4c`. At Wave 7 completion, `test/conformance/baseline.json` tracked `workerdLockSha256` (`32abfdc1b63069e37c0edab42837d1ff4c3fba02011e65b5f4adde8dce62ac74`) and `sourceDigest` (`23903005be93bce7b724fd5df87bc588bc2dcdec9eaba8b7c3a8220630138019`); commit `c234834` later removed both self-hashing fields from `baseline.json`.

`llvm-readobj --coff-resources target\release\ocd.exe` confirmed `MANIFEST (ID 24)` / `Language: (ID 1033)` on the rebuilt static-CRT binary (`f177f213...`).

Windows `workerd` fork 补丁与删除条件见 [workerd 原生运行时方案](workerd/README.md#p26-windows-原生补丁基于-r27-976935249提交-b45931f)。

## Wave 7 Verified Results

All file sizes, SHA-256 digests, gate reports, and `.temp\scm-verify\output.txt` below were verified directly from disk in Slice 7E2. Checks marked "prior Wave 7" were executed in earlier Wave 7 slices and not re-run in Slice 7E2.

### Workspace Cleanup and Contract Hygiene

- Removed `.claude` (`Test-Path .claude` is `False`; `git status --short -- .claude` shows `D  .claude/skills`).
- Moved `futures` to `[dev-dependencies]` in `crates/core/Cargo.toml`.
- Fetched `third_party/workerd` baseline commit `d37a9a309131fec5c6c3a6ea6db15fe42904cd6a` (`git cat-file -t` returns `commit`); Wave 7 ran with uncommitted patches atop `976935249a14daf08ef8bcc846695ae215611c12`, which commit `c4f0df9` later recorded as submodule gitlink `b45931fbd835375e80d755e5d0309bfb920227b4` (formal pin in `packages/runtime/workerd.lock.json` remains `976935249` until unified fork release).
- Added temp-directory cleanup (`t.after`) in `test/conformance/adapters.test.mjs` and `test/conformance/case-evidence.test.mjs`.
- Added `python3` -> `python` fallback in `test/check-boundaries.sh`; prior Wave 7 ran both `test/check-source-policy.sh` and `test/check-boundaries.sh` to exit 0 in Git Bash.
- **Verified in Slice 7E2**: `python test/gate.py contract --keep-going` (run `20261223T024353-a195a524`) exited `0`, **13/13 PASS**, `11.10 s` total (`prepare` `0.04 s`, `contract` `10.62 s`), `NEW_TEMP_ENTRIES=0`.

### Windows Browser

- Pinned `windows-x64` (`153.0.8010.12`, `chrome-headless-shell-win64.zip`, archive SHA-256 `7aec872f3090e639c4237467624ea863c20fe2878914c93a6556bdbb52aa6c4c`) in `test/browser-fixture.lock.json`.
- Implemented `spawn_private_windows` over `--remote-debugging-io-pipes=<read>,<write>` across `crates/win32-ipc/src/lib.rs`, `crates/host/src/{ipc,lib}.rs`, `crates/runtime/src/persistent_process_windows.rs`, and `crates/runtime/src/browser/process.rs`.
- Added `.with_upgrades()` on `LoopbackMtlsListener::serve` in `crates/service/src/http.rs`.
- Rewrote external-CDP `Browser.setDownloadBehavior` for local Windows loopback in `crates/service/src/browser/mod.rs`.
- Updated `crates/service/tests/workflow_support/platform_process.rs` (graceful shutdown over daemon control pipe), `crates/service/tests/p22_browser_run/native.rs` (minimal Windows env), and `crates/host/src/tests.rs` (`NT SERVICE\TrustedInstaller`).
- **Gate report on disk** (`20261222T222941-806c3272`, `python test/gate.py browser --keep-going`): **3/3 PASS**, `458.03 s` total (`build` `211.35 s`, `prepare` `0.39 s`, `browser` `246.05 s`). This run executed against the prior workerd binary (`ecfce157...`, pin `f4e9d829...`) before the Slice 7C `kj-rs-io` rebuild.

### Real Windows Containers via WSL2 `docker-oc`

- Backend topology (configured in `.temp\wsl-docker\start-docker-oc.sh`, not started in Slice 7E2): isolated rootful Linux Docker Engine inside WSL2 `Ubuntu-26.04` on `unix:///run/docker-oc.sock`, XFS loopback with `prjquota`, classic `overlay2` (`containerd-snapshotter: false`), `cgroupfs` driver, bridge `docker-oc0` (`172.30.0.1/24`), bridged over owner-private message-mode relay `.temp\wsl-docker\pipe-relay\`. Prior Wave 7 reported Engine `29.1.3` with `cgroup v2`, `seccomp`, and `/open-compute/v1/contract` returning `qualified: true, snapshots: true` (not re-queried in Slice 7E2 because `docker-oc` was not started).
- Broker and host changes: `crates/service/src/container_broker/{socket.rs,engine.rs,engine/anchor.rs}` (`validate_endpoint`, `MAX_MESSAGE_WRITE = 4096` cap for upstream `mio-1.2.2` `ERROR_MORE_DATA` truncation, zero-byte EOF `poll_shutdown`); `crates/service/src/container_broker/directory_helper.rs` (`validate_posix_absolute`); `crates/service/tests/p23_containers/http.rs` (preserve Windows env for `node cf`).
- Workerd fork (`third_party/workerd`, 31 modified files, `+1080/-98` after adding static-CRT flags in `.bazelrc`, committed as `b45931f` in `c4f0df9` atop R27 `976935249`): `src/rust/cxx/kj-rs-io/{stream.rs,ffi-test.rs}` async `shutdown_write` drain and 4096-byte chunking (see [workerd 原生运行时方案](workerd/README.md#p26-windows-原生补丁基于-r27-976935249提交-b45931f)).
- Runtime and test fixes: `packages/runtime/src/durable-objects/host.ts` adds `#resetTenantFacets` one-shot `container-start` recovery only when `reused === true` (`if (!target.reused) throw error;`), covered by `packages/runtime/tests/durable-objects/host-container-start.test.mjs`; `test/applications/containers/src/signals-lifecycle.ts` streaming response headers; `test/applications/containers/snapshot-response.test.mjs` `python3` -> `python` fallback; `packages/sdk/scripts/sdk-scan.ts` POSIX separator normalization.
- **Gate report on disk** (`20261223T011416-e4ee0608`, `python test/gate.py containers --keep-going`): **3/3 PASS**, `704.53 s` total (`build` `182.51 s`, `prepare` `0.25 s`, `containers` `521.55 s`), using rebuilt workerd (`e098e8be...`, pin `3c29dae9...`) and `.temp\wsl-docker\containers-input.json`. That Gate run preceded the Slice 7E1b `if (!target.reused)` narrowing in `packages/runtime/src/durable-objects/host.ts`, which was verified by the new unit test and prior Wave 7 `bun run test:js:ci` (578/578).

### CI and Release Preparation (No Real Release Run)

- Unified single `packages/runtime/workerd.lock.json` pin policy across all platforms.
- `scripts/assemble-release.ts`: `releaseTargets` lists 4 targets (`darwin-arm64`, `linux-arm64`, `linux-x64`, `windows-x64`; 8 assets total).
- `scripts/release-test-report.ts`: `gateEvidence` includes `package-gate-windows-x64` (10 gates total); `installEvidence` remains 5 POSIX targets for initial Windows release bootstrap.
- `.github/workflows/release.yml`: defines `package-windows-x64`, `package-gate-windows-x64`, `upgrade-driver`, and excludes `windows-x64` from POSIX `install-lifecycle`.
- `.github/workflows/release-recovery.yml`: checks 24 successful jobs and assembles the 8 assets.
- `.github/workflows/ci.yml`: defines `windows-check`. Actions `.github/actions/setup-open-compute/action.yml` and `.github/actions/prepare-container-fixture-images/action.yml`, `apps/website/src/pages/install.ps1.ts`, and EN/ZH docs are present.
- Prior Wave 7 WSL2 run of `test/release-tools.test.mjs` passed 30/34 (3 CRLF regex mismatches on Windows checkout + 1 missing `jq`); subsequently verified **34/34 PASS** on Linux LF (`node --test test/release-tools.test.mjs`, commit `eb395f8`, updating the `.cargo/config.toml` `+crt-static` expectation).

### Clean-Host Elevated `--system` SCM and Offline `doctor --system --json`

- Slice 7E1c moved Windows ACL transfer in `crates/service/src/setup.rs` after `manager.enable(plan.scope)?;` so fresh hosts without a pre-registered `NT SERVICE\OpenCompute` account avoid `ERROR_NONE_MAPPED (1332)`.
- Verified from `.temp\scm-verify\output.txt` (`target\release\ocd.exe`, `198,536,704` B, `a5395723...`, Windows 11 Pro `10.0.26300` Build `26300`, precheck clean):
  - `setup --yes --system`: exit `0`, `4,099 ms`, `instance=01a29f0e93f771b18a8fd299fcb88cdb`.
  - `Get-Service OpenCompute`: `Running` / `Automatic`; `sc.exe qc OpenCompute`: `"C:\Program Files\OpenCompute\ocd.exe" __windows-service-v1`, `NT SERVICE\OpenCompute`; `sc.exe qsidtype OpenCompute`: `UNRESTRICTED`.
  - `icacls` confirmed `C:\ProgramData\OpenCompute`, `ocd.toml`, `instances\default\compute.toml`, and `instances\default\data` grant only `NT AUTHORITY\SYSTEM`, `BUILTIN\Administrators`, and `NT SERVICE\OpenCompute`.
  - `/health/ready`: `200` after setup, restart, and start.
  - `status --system`: exit `0` (`39 ms`, `OCD_STATUS system running`); `instances --system`: exit `0` (`39 ms` / `33 ms`, `INSTANCE_ID_MATCH=True`); `config check --system`: exit `0` (`755 ms`, `CONFIG_OK`).
  - `restart --system`: exit `0` (`3,811 ms`); `logs --system`: exit `0` (`44 ms`, structured JSON lifecycle events); `support-bundle --system`: exit `0` (`3,456 ms`, `139,776` B).
  - `stop --system (1)`: exit `0` (`3,466 ms`) -> `start --system`: exit `0` (`719 ms`) -> `stop --system (2)`: exit `0` (`6,852 ms`).
  - Offline `doctor --system --json`: exit `0`, `2,027 ms`, `"result":"ok"`, `"lock"` status `"ok"` (`last_restore_receipt` and `last_snapshot_receipt` are `warning`; `local_fsync`, `object_storage_canary`, `r2_canary`, and `runtime_cycle` are `skipped` pending full doctor).
  - Teardown: `FINAL_SERVICE_EXISTS=False`, `FINAL_BIN_DIR_EXISTS=False`, `FINAL_DATA_DIR_EXISTS=False`, `FINAL_PROCS_COUNT=0`, `SCM_VERIFY_EXIT=0`.

### Non-Elevated Verification Summary

- Prior Wave 7 checks reported passing (not re-run in Slice 7E2): `bun run build`, `check:generated`, `bun run test:js:ci` (578/578), 35/35 release/browser/container JS tests, `cargo fmt --all --check`, `cargo clippy --workspace --lib --bins --no-deps -- -D warnings`, `test/check-source-policy.sh`, `test/check-boundaries.sh`, `scripts/verify-release-executable.ts`, and `scripts/verify-release-package.ts`.
- Verified in Slice 7E2: `python test/gate.py contract --keep-going` (13/13 PASS), `bun scripts/check-docs.ts`, `cargo fmt --all --check`, `prettier --check`, and `git diff --check`.
- Executed P26 Windows product/contract Gate targets total **43/43** (40 prior pre-Wave-7 suites + Wave 7 `browser` + `containers` + `contract`), compared with **71** total targets in `python test/gate.py --workspace --list` (`preparation_processes: 71`, `test_processes: 71`).

## Clean Hyper-V Windows 11 VM Acceptance and Static CRT Fix

### VM Specification and Clean Baseline

- Host VM `oc-p26-win11` (Hyper-V Gen2, 4 vCPU, 6 GB static RAM, 64 GB dynamic VHDX under `D:\VMs\oc-p26-win11\`, `Default Switch`, Secure Boot `MicrosoftWindows`, local vTPM, `clean-base` checkpoint, `unattend.iso` purged).
- Guest OS: `Microsoft Windows 11 Enterprise LTSC Evaluation` `10.0.26100` (`26100.1742`, `24H2`) installed from `D:\Images\26100.1742.240906-0331.ge_release_svc_refresh_CLIENT_LTSC_EVAL_x64FRE_en-us.iso` (`5,112,850,432` B, SHA-256 `67cec5865eaa037a72ddc633a717a10a2bed50778862267223ddb9c60ef5da68`, `setup.exe` Authenticode `Valid`, signed by Microsoft Corporation; Microsoft KB `5130867` covers 26H2 Eval only).
- Verified clean baseline (`.temp\hyperv-vm\clean-baseline.txt`): `long_paths_enabled=0`, `vcruntime140_dll=<absent>`, `opencompute_service=<absent>`, and all dev tools absent (`cargo`, `rustc`, `bun`, `node`, `git`, `cl.exe`).
- Payload ISO: `D:\VMs\oc-p26-win11\payload.iso` (`199,372,800` B, SHA-256 `4dea2dd3d5a374b2595d0da427db6071306f70920887c9b603d530071f3e5959`, rebuilt with `ocd.exe` `f177f213...` after the uninstall-only patch below; clean-VM Phase A/B used the prior `199,368,704` B / `778b4ab10b81b275ef7a6a9ce9ed97e90a2188f010f3535d2234965be9aa9cf1` ISO carrying `b821f9bd...`).

### Release-Blocking Defect Caught and Root-Cause Fixes

- **Defect caught**: the initial clean-VM `install.ps1` run failed on `staged ocd --version` (prior `.temp\hyperv-vm\all-elevated-status.json` recorded `acceptance_exit: 1`) because both `ocd.exe` and `workerd.exe` dynamically linked `MSVCP140.dll`, `VCRUNTIME140.dll`, `VCRUNTIME140_1.dll`, and 11 `api-ms-win-crt-*.dll` API sets, which are absent on a fresh Windows 11 LTSC installation.
- **Rust / `ocd.exe` fixes**:
  - Vendored `third_party/xberg-tesseract` (`[patch.crates-io]` in `Cargo.toml`) to honor `CARGO_CFG_TARGET_FEATURE` `crt-static` (`/MT` / `MultiThreaded`) and never emit `/MDd` or `/MTd` in debug profiles.
  - Added `[target.x86_64-pc-windows-msvc]` `rustflags = ["-C", "target-feature=+crt-static"]` in `.cargo/config.toml`.
  - Updated `scripts/package-release.ts` to preserve caller `RUSTFLAGS` while appending `-C target-feature=+crt-static` on `windows-x64`.
- **`workerd.exe` fixes**:
  - Added `build:release_windows --features=static_link_msvcrt` and `--@rules_rust//:extra_rustc_flag=-Ctarget-feature=+crt-static` in `third_party/workerd/.bazelrc`.
  - Rebuilt and repinned `packages/runtime/workerd.lock.json` (`32abfdc1...`) and updated [workerd 原生运行时方案](workerd/README.md).
- **Guardrails and diagnostics**:
  - Extended `scripts/pe-check.ts` with `readPeImports` and standard/delay-load import checks forbidding non-inbox MSVC redistributable DLLs while allowing Windows inbox DLLs such as `msvcp_win.dll`, `msvcrt.dll`, and `api-ms-win-crt-*.dll`.
  - Updated `scripts/install.ps1` to report a hex exit code and single-line stderr snippet when staged `ocd --version` fails.
  - Added regression coverage in `test/windows-distribution.test.mjs`.
- **Verified pure inbox OS DLL imports** (PE delay-load directory 13 is `0x0`, size `0` on all three):
  - `ocd.exe` (`11` DLLs): `kernel32.dll`, `shell32.dll`, `combase.dll`, `ntdll.dll`, `userenv.dll`, `bcryptprimitives.dll`, `api-ms-win-core-synch-l1-2-0.dll`, `ws2_32.dll`, `bcrypt.dll`, `advapi32.dll`, `crypt32.dll`.
  - `workerd.exe` (`10` DLLs): `kernel32.dll`, `WINMM.dll`, `dbghelp.dll`, `ntdll.dll`, `ws2_32.dll`, `advapi32.dll`, `api-ms-win-core-synch-l1-2-0.dll`, `bcryptprimitives.dll`, `bcrypt.dll`, `crypt32.dll`.
  - `caddy.exe` (`1` DLL): `kernel32.dll`.
- **Static-CRT rebuild checks**: `scripts/verify-release-executable.ts`, `scripts/verify-release-package.ts`, `open-compute-document-parser --lib --release` (`25/25`), `kj-rs-io_test`, and `container-client-test@` passed during the static-CRT rebuild (not re-run in the final verification pass below).

### Clean-VM Acceptance Results (`.temp\hyperv-vm\acceptance-report.json`)

Report UTC: `2026-12-22T22:01:42.9316159Z`. Top-level `"result": "failed"` reflects only Phase C hitting the intentional elevated-token guardrail under elevated PowerShell Direct; Phase A and Phase B both passed end-to-end. These clean-VM runs executed against the prior static-CRT `ocd.exe` (`b821f9bd...`) before the Windows `ocd.exe uninstall` self-delete patch (`f177f213...`).

- **Phase A (`result: "ok"`, `2026-12-22T21:58:50.5343759Z`)**:
  - `vcruntime140.present: false`; `install.ps1 -System -DryRun` and real install succeeded (`installed_sha256: b821f9bdfe1f43d4cfe601941d033d95170795eccd764876a1ca6f9f2c0c0e8d`).
  - `setup --yes --system --no-update-check` succeeded (`instance_id: 01a29fc36acf7421bb0b61218370de0c`).
  - `OpenCompute` service: `Running` / `Automatic`, `NT SERVICE\OpenCompute`, SID `S-1-5-80-4099372409-1561177550-9260357-4184473917-150544156`, `SERVICE_SID_TYPE: UNRESTRICTED`.
  - All 4 private ACL checks reported `allowed_only: true` (`C:\ProgramData\OpenCompute`, `keys\admin.token`, `instances\default\compute.toml`, `instances\default\data\keys\deployer.token` grant only `S-1-5-18`, `S-1-5-32-544`, and the service SID).
  - `status`, `instances`, `config check`, `logs` (`logs_line_count: 1`), and `support-bundle` (`139,776` B, `11` entries; `bundle_stdout_lines: 1`, `bundle_stderr_lines: 1`) succeeded.
  - Pure-HTTP Worker deploy and invoke (`p26-smoke`, `p26-smoke.01a29fc36acf7421bb0b61218370de0c.localhost:8787`): `accounts_http_status: 200`, `worker_deploy_status: 200`, `worker_invoke_status: 200`, `worker_body_match: true`.
- **Phase B (`result: "ok"`, `2026-12-22T22:00:31.8140116Z`)**:
  - Graceful guest OS reboot (`2026-12-22T21:57:28.5655640Z` -> `2026-12-22T21:59:13.2048500Z`).
  - `service_auto_started: true`, `instance_id_matched: true`, `post_reboot_worker_ok: true`, `post_restart_worker_ok: true`, `stop1_ok: true`, `start_ok: true`, `stop2_ok: true`.
  - Offline `doctor --system --json`: `"result": "ok"` (`33` checks: `27` `ok`, `2` expected `warning` [`last_restore_receipt`, `last_snapshot_receipt`], `4` `skipped` [`local_fsync`, `object_storage_canary`, `r2_canary`, `runtime_cycle`], `0` failed).
  - `clean_removal_ok: true`, `leftover_process_count: 0`.
- **Phase C (`result: "failed_or_blocked"`, `2026-12-22T22:01:39.4146337Z`, user mode under elevated PowerShell Direct)**:
  - `install_ok: true`, `setup_exit_code: 3` (`CONFIG_INVALID: root setup requires explicit system scope; retry with ocd setup --system --yes` — intentional elevated-token guardrail), `cleanup_ok: true`.

### Final Post-Static-CRT Verification Summary

- `bun run build` (with `OPEN_COMPUTE_TEST_CONTAINERS_INPUT` set): exit `0`.
- `bun run check:generated`: exit `0`.
- `bun run test:js:ci`: exit `0` (`578/578` pass, `0` fail, `0` skipped, `18.31 s`) after warming `open-compute-vendor-schema` (an initial cold run under `CARGO_BUILD_JOBS=1` with `+crt-static` hit `spawnSync cargo ETIMEDOUT` at `300,049 ms` in `test/conformance/p6-contract.test.mjs`).
- `node --test test/windows-distribution.test.mjs`: exit `0` (`4/4` pass).
- `bunx tsc --project scripts/tsconfig.json --noEmit`: exit `0`.
- `test/check-source-policy.sh`: exit `0`.
- `test/check-boundaries.sh`: exit `0`.
- `cargo fmt --all --check`: exit `0`.
- `cargo clippy --workspace --lib --bins --no-deps -- -D warnings`: exit `0` (`0` warnings, `8m 28s`).
- Prior post-static-CRT `contract` / docs checks ran against `sourceDigest` = `cc1a7f80...`; the updated `sourceDigest` (`23903005...`, before commit `c234834` removed `sourceDigest` from `baseline.json`) and re-verified `contract` Gate run are recorded in the self-uninstall fix subsection below.

### Fixed Post-VM: Windows `ocd.exe uninstall` Self-Delete

- **Root cause**: `crates/service/src/release_upgrade.rs::run_uninstall` called `fs::remove_file(&owned)` directly on its own running executable, which fails on Windows with `PermissionDenied` / OS errors `5` or `32`.
- **Fix** (`crates/service/src/release_upgrade.rs`):
  - Keep direct `fs::remove_file(&owned)` first so Unix and unlocked binaries keep identical behavior.
  - On Windows `PermissionDenied` or OS errors `5 | 32` for an existing regular file, compare `owned` against `std::env::current_exe()` via `open_compute_host::open_regular_nofollow` + `open_compute_host::file_identity`. When another process holds `owned` mapped (not the current executable), return the exact existing honest error (`"currently running or in use"`).
  - When `owned` is the current executable, verify non-reparse parent and binary (`check_not_reparse`), sweep stale `.ocd-old-*.exe` siblings, rename `owned` to `.ocd-old-<uuid>.exe`, remove the receipt (rolling back the rename if receipt removal fails), and `sync_parent`.
  - Spawn a detached (`CREATE_NO_WINDOW | DETACHED_PROCESS`, `Stdio::null()`), zero-`PATH`-lookup cleanup helper via `%SystemRoot%\System32\cmd.exe /d /v:off /c` and `%SystemRoot%\System32\PING.EXE` (both verified non-reparse), passing paths strictly via `OCD_SELF_DELETE_PATH` and `OCD_SELF_DELETE_PING` env vars after rejecting `\0`, `\r`, `\n`, and `"`. The loop retries at most 30 times and exits `0` once the `.ocd-old-*.exe` file is deleted; if spawning fails, `uninstall` still succeeds and emits `UNINSTALL_CLEANUP_PENDING`.
- **Verified checks** (not re-run inside `oc-p26-win11`; Phase A/B above ran on `b821f9bd...`):
  - `cargo test -p open-compute-service --lib --features test-support -- release_upgrade::tests`: `43 passed; 0 failed; 1 ignored` (`18.53 s`), followed after rustfmt wrapping by `windows_running_exe_replace_and_rollback`: `4 passed; 0 failed; 1 ignored` (`2.06 s`), covering `windows_uninstall_self_deletes_running_exe` (copied executing binary in `bin (self & test)\ocd.exe`, non-blocking pipe capture, stale sibling sweep, detached helper deleting `.ocd-old-*.exe`), `windows_uninstall_self_delete_rolls_back_when_receipt_removal_fails`, and unchanged `windows_uninstall_fails_honestly_when_binary_is_running`.
  - `cargo fmt --all --check`, `cargo clippy -p open-compute-service --lib --bins --no-deps -- -D warnings` (`0` warnings, `12.87 s`), `test/check-source-policy.sh`, and `test/check-boundaries.sh`: all exit `0`.
  - `cargo build --locked --release -p open-compute-service --bin ocd`: exit `0` (`18m 42s`, `0` warnings), `199,227,392` B, SHA-256 `f177f213ad0077bf104632791cdea86193a29e66aec541d14df5bc97e426bbda`.
  - `scripts/pe-check.ts` (`11` inbox OS DLLs), `llvm-readobj --coff-resources` (`MANIFEST (ID 24)` / `ID 1033`), `scripts/verify-release-executable.ts`, `scripts/verify-release-package.ts`, and `.temp\hyperv-vm\build-payload-iso.ps1` (`199,372,800` B, SHA-256 `4dea2dd3d5a374b2595d0da427db6071306f70920887c9b603d530071f3e5959`): all exit `0`.
  - `python test/gate.py contract --keep-going` (run `20261223T101941-887f61b5`): exit `0`, **13/13 PASS**, `10.54 s` (`prepare` `0.04 s`, `contract` `10.41 s`).

## Remaining Pre-GA and External Items

1. **Non-elevated interactive user-mode `setup --yes`**: validate with a standard non-admin guest account in an active desktop session (`LogonType=InteractiveToken`); elevated PowerShell Direct hits the intentional exit-3 guardrail.
2. **Physical-host sleep/hibernate recovery**: Hyper-V Gen2 firmware reports all sleep and hibernate states unsupported in `powercfg /a`.
3. **Authenticode signing**: sign `ocd.exe` before GA distribution.
4. **Fork tags and real CI release**: push unified `third_party/{workerd,caddy}` tags and run the real release workflow from a clean committed tree (`package-release.ts` rejects dirty worktrees). (`node --test test/release-tools.test.mjs` has been verified **34/34 PASS** on Linux LF at commit `eb395f8`.)
5. **Bootstrap Windows release lifecycle**: add `windows-x64` to `installEvidence` in `scripts/release-test-report.ts` and enable Windows `install-lifecycle` in `.github/workflows/release.yml` after the first official Windows release ships.
6. **Prior Gate re-run note and known cross-platform / upstream items**: prior Gate suites (`browser` `20261222T222941-806c3272`, `containers` `20261223T011416-e4ee0608`, etc.) ran before the static-CRT `workerd.exe` rebuild (`kj-rs-io_test`, `container-client-test@`, and clean-VM Worker deploy/invoke passed on the rebuilt static-CRT `workerd.exe`). `shared_ready()` returning `503` (`STARTING`) on empty starting entries is now fixed and verified (`eb395f8`, `crates/service/src/http/shared.rs` & `shared_tests.rs`). Remaining upstream/platform notes: MSVC `LNK4098` debug/test-only linker warning; WSL2 `loopback0` MTU 1500 note; upstream `mio-1.2.2` `PipeMode::Message` `ERROR_MORE_DATA` truncation bug (worked around with 4096-byte write cap).

## 历史验证基线（Wave 6.6 及更早）

- **Windows Gate**：
  - Wave 6.6 变更域 Gate（`20261222T194809-022888cd`，`python test/gate.py daemon single-binary services-product --keep-going`）：**8 / 8 通过**（`daemon` 3 / 3、`357.93s`；`services-product` 1 / 1、`72.06s`；`single-binary` 4 / 4、`247.94s`；总计 `1004.80s`，`LEFTOVER_PROCS=0`）。
  - Wave 6.5 前全量基线：40 / 41 目标通过；当时 `contract` 为 11 / 13（现已在 Wave 7 同步 `baseline.json` 并补全基线提交后达到 13 / 13）。
- **宿主与长路径修复**：`crates/service/src/task_workspace.rs` 的 `owner_pid_is_dead` 已接入 `open_compute_host::process_is_dead`（`win_custody`）；`crates/runtime/src/compile.rs` 的 `windows_staging_tests` 已确认在 `.partial.<uuid>` 超过 260 字符时，`write_atomic_new`（经 `open_compute_host::extended_io_path`）与 `write_staged_file` 均能成功写入并精确回读字节。
- **Wave 6.6 静态检查与定向单元测试**：`cargo fmt --all --check` 退出 0；`clippy -- -D warnings` 退出 0（`open-compute-host`、`open-compute-runtime --features test-support`、`open-compute-service --features test-support` 均 0 警告）；`open-compute-host --lib` 36/36 通过；`open-compute-runtime --lib --features test-support` 47/47 通过；`open-compute-service --lib --features test-support`（`auth`/`doctor`/`support_bundle`/`service_manager`）75/75 通过（注：2 项 `browser::*authority*` 过滤匹配仅因缺 `chrome-headless-shell` 失败）。
- **11 个核心 crate 单元测试（默认 `--lib`，Wave 6.5 前全量基线）**：共 **1,521 通过 / 3 失败 / 0 忽略**；3 项失败均为 `open-compute-service` 中的 `browser::*`（缺 `windows-x64` `chrome-headless-shell`）：

| Crate                          |      通过 |  失败 |    耗时 |
| ------------------------------ | --------: | ----: | ------: |
| `open-compute-win32-ipc`       |         5 |     0 |   0.06s |
| `open-compute-host`            |        33 |     0 |   0.35s |
| `open-compute-core`            |       130 |     0 |   4.03s |
| `open-compute-artifacts`       |       118 |     0 |   2.54s |
| `open-compute-storage`         |       457 |     0 | 170.44s |
| `open-compute-search`          |        16 |     0 |   0.00s |
| `open-compute-images`          |         8 |     0 |   0.04s |
| `open-compute-document-parser` |        25 |     0 |   0.11s |
| `open-compute-workers`         |       117 |     0 | 139.54s |
| `open-compute-runtime`         |        46 |     0 |   2.19s |
| `open-compute-service`         |       566 |     3 | 142.75s |
| **合计**                       | **1,521** | **3** |       — |

3 项 `browser::*` 失败用例：`browser::live::tests::cdp_live_view_uses_owned_current_targets_and_one_admitted_connection`、`browser::tests::managed_frontend_and_protocol_use_prepared_resources_and_session_authority`、`browser::tests::managed_shutdown_reaps_the_browser_despite_session_authority_failures`。

- **安装与升级测试**：`open-compute-service` 的 `release_upgrade`、`update_check`、`install_receipt` 60/60 通过（含 NTFS 运行中 exe 重命名替换/回滚及拒绝卸载运行中 exe）。
- **发行产物校验与非提权实机验证（当前 `target\release\ocd.exe`，`aac38e9a...`）**：
  - `scripts/verify-release-executable.ts` 与 `scripts/verify-release-package.ts` 针对暂存产物 `.temp\release-test\` 均以 0 退出。
  - 空 `PATH=""` 离线单文件启动：所有只读命令（`--version`、`licenses`、`docs`、`config init`、`config check`）均以 0 退出；冷启达到 `/health/ready` 200，`instance setup --yes` 创建 `01a29da4552275048bf1bd261f34ce34`，`status --json` 与 `instances --json` 正常，`stop` 后重启保持 `instance_id` 一致（`01a29da4552275048bf1bd261f34ce34`），最终 `stop` 退出 0，0 残留进程，临时目录已删除。
  - `scripts/install.ps1` 端到端离线验证：本地 `file://` 仓库安装退出 0，`ocd.exe --version` 为 `ocd 0.4.1`，SHA-256 精确匹配 `aac38e9a...`，收据为无 BOM UTF-8 JSON（`method: "install.ps1"`），`uninstall --dry-run` 退出 0，真实 `%LOCALAPPDATA%\OpenCompute` 不存在且用户 `PATH` 未改动。
  - **Windows `ocd logs --follow` 实时跟踪**：实现于 `crates/service/src/service_manager.rs`（`ServiceManager::stream_logs`）、`crates/service/src/cli/daemon.rs` 与 `crates/service/src/service_manager/windows.rs`（`follow_log_file`：零 `unsafe`、16 KiB 缓冲、`open_regular_nofollow`、`VecDeque` 上限 100 行 / `MAX_LOG_TAIL_BYTES`、经 `Handle::try_current()` 处理 `tokio::signal::ctrl_c()`、`BrokenPipe` 干净退出、原地截断回绕、移走/覆盖轮转 drain 后切换、等待缺失文件、reparse point fail-closed）。在隔离 `LOCALAPPDATA` 下以无缓冲 `StreamReader.ReadLineAsync()` 实测 `target\release\ocd.exe --no-update-check logs --follow`，按 `seed → append → truncate → rotate` 精确顺序输出，0 残留进程，临时目录已删除。
- **非提权用户任务（`schtasks`）实测**：`setup --yes`、`status`、`instances`、`config check`、`restart`、`logs`（结构化 JSON 跨重启追加）、`stop`、`start` 与卸载清理均已通过。
- **提权 `--system` Windows 服务（SCM）实机验证**（`aac38e9a...`，Windows 11 专业版 `10.0.26300` Build `26300`，日志 `.temp\scm-verify\output.txt`）：
  - 早期实机排查并修复 4 个根因：
    1. `crates/service/src/service_manager/windows.rs::enable()`：`query_config().executable_path` 返回完整 `lpBinaryPathName`，原逻辑造成双引号嵌套与重复 `__windows-service-v1`；改为严格 `extract_service_executable_path` 解析器。
    2. `crates/service/src/service_manager/windows.rs::install_system_service()`：补充 `set_config_service_sid_info(ServiceSidType::Unrestricted)`。
    3. `crates/host/src/fs.rs`、`crates/service/src/setup.rs`、`crates/service/src/setup/filesystem.rs`：将 `windows_acl::helper::current_user()`（`GetUserNameW`）替换为 `win_custody::current_user_sid_string()`，新增 `set_service_account_permissions`，并在 `register_first_with_server` 后将 `%ProgramData%\OpenCompute` ACL 移交至 `{NT SERVICE\OpenCompute, S-1-5-18, S-1-5-32-544}`。
    4. `crates/win32-ipc/src/lib.rs`、`crates/host/src/ipc.rs`、`crates/service/src/run/daemon_control.rs`、`crates/service/src/instance_control.rs`：新增 `pipe_client_is_builtin_admin`（`CheckTokenMembership` 检查 `WinBuiltinAdministratorsSid`），使提权管理员（`TokenUser` 为个人 SID、启用组含 `S-1-5-32-544`）可经系统命名管道控制 `NT SERVICE\OpenCompute` daemon，同时拒绝非提权管理员与普通用户。
  - Wave 6.6（Slice 6F2）修复 3 个实机问题：
    1. 空闲停止延迟：`Actor::graceful_stop()` 在 `self.child.is_none()` 时跳过 15 s drain，`bound::run` 检查 `daemon_shutdown`，`ocd.rs` 在 `event_handler` 中立即上报 `StopPending`。
    2. 服务日志可见性：`DaemonLogTeeWriter` 不再吞没文件错误，`run_service` 输出不含秘密的 `tracing::info!` 生命周期日志。
    3. 提权管理员直读密钥文件：新增 `open_compute_host::is_private_service_permissions` 与 `auth::resolve_*_for_scope`，仅接入 `ServiceScope::System` 调用点（`cf_launcher.rs`、`support_bundle.rs`、`doctor`）。
  - **Wave 6.6 SCM 历史验证**（`aac38e9a...`；Wave 7 最新实机结果见上方 `Clean-Host Elevated --system SCM` 小节）：当时 `setup --yes --system`（`3,968 ms`）、`restart --system`（`3,447 ms`）、`stop --system (1)`（`18,131 ms`）→ `start --system`（`725 ms`）→ `stop --system (2)`（`6,666 ms`）已通过，而 `doctor --system --json` 在服务持有 `platform.lock` 时执行返回退出码 `4`。

## 实施入口

先读 [P26-7 本机传输](p26-7-native-ipc.md) 和 [P26-8 Windows 宿主](p26-8-windows-host.md)，两份细则随下表各步交付。新增接口均为设计，源码变动时按职责定位。

| 步骤 | 交付内容                                                                  | 进入下一步前要拿到的结果                                                                              |
| ---- | ------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------- |
| 0    | [P26-6 构建与 Gate 的第 1、4 节](p26-6-distribution.md)，并行做下文的原型 | 可重复的 Windows 原生构建环境，明确编译阻塞项，能启动原生测试进程并报告失败                           |
| 1    | [P26-1 配置、目录与持久化](p26-1-config-storage.md)                       | 两级 TOML 能生成、重读、登记。两种作用域互不干扰，NTFS 上的锁与恢复测试通过                           |
| 2    | [P26-2 进程监管、私有通信与 workerd 配置](p26-2-process-ipc.md)           | 前台 daemon 可部署真实 Worker，读写 KV，执行 Python 准备、DO CONNECT、重启和限额测试                  |
| 3    | [P26-3 原生扩展与 Provider 协议](p26-3-host-extension.md)                 | 同一 Provider 的两个绑定可独立调用和流式读取，跨实例拒绝，取消与崩溃可恢复                            |
| 4    | [P26-4 Windows 系统服务、用户任务与 CLI](p26-4-system-services.md)        | 普通账户登录、系统无人登录启动均可管理两个实例。停止、异常退出、重装恢复与权限测试通过                |
| 5    | [P26-5 Containers、Gateway 与本机产品](p26-5-integrations.md)             | 经 Windows Broker 访问合格 Linux Engine，真实网络、快照、PTY、Gateway、浏览器、OCR 与 Python 合同通过 |
| 6    | [P26-6 原生构建、安装升级与发行](p26-6-distribution.md)                   | 最终 exe 离线运行，安装升级回滚、全产品对照及发行恢复通过，才可声明正式支持                           |

独立修改可并行。缺机器或授权时记录环境、命令和未验收项，继续其他工作。

## 进程与信任边界

```mermaid
flowchart TB
    subgraph win[Windows]
        CLI[本机 CLI] <-->|按作用域授权的命名管道| OCD[ocd.exe]
        UI[cf / Dashboard] --> OCD
        OCD --> Store[SQLite 和本地对象存储]
        OCD <-->|私有 HTTP 与 RPC| Runtime[workerd.exe]
        OCD <-->|会话授权与管道交接| Provider[扩展 Provider.exe]
        Runtime <-->|Cap’n Proto 直连| Provider
        OCD <-->|管理与上游| Caddy[定制 Caddy]
        OCD -->|租约与资源管理| Broker[独立 Container Broker]
        Runtime -->|受限 Docker API| Broker
    end
    subgraph linux[运维方提供的 Linux 容器环境]
        Engine[Docker Engine] --> App[应用容器]
        Engine --> Sidecar[proxy-everything 网络 sidecar]
        App <-->|共享网络命名空间| Sidecar
    end
    Broker -->|Docker Engine API| Engine
```

**Host Extension** 让运维方把本机能力作为 Service Binding 提供给指定 Worker。用户代码调用 `env.FILES`，隔离的扩展 JS 入口使用 `HOST.call` 或 `HOST.stream`。只有这个入口拿到 HOST。ocd 校验绑定并交接通道，业务字节由 workerd 和原生 Provider 直接传输。

**Containers** 的 Docker 客户端逻辑在独立 Broker 中，只有它连接真实 Engine。sidecar 是与应用共用 Linux 网络命名空间的容器。Linux 内核由运行容器的环境提供。仅启用 Containers 时需要该后端，普通 `ocd run` 不负责启动或安装 Broker、Docker、WSL 或虚拟机。

**跨平台部署** 保留 Worker 代码、绑定名、权限和版本语义。原生 Provider 各自提供匹配系统和架构的程序。已有单平台部署要按 P26-3 显式发布多平台修订，保留原来的回滚点。不能只换 exe 后绕过修订校验。

## 先验证高风险项

1. **线程 CPU 限额。** 在 [ThreadCpuClock](../third_party/workerd/src/workerd/server/thread-cpu-clock.c++) 隔离 pthread 头和实现。Windows 的 `captureCurrentThread` 复制真实线程句柄，watchdog 用 [GetThreadTimes](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-getthreadtimes) 累加用户态和内核态时间，将 100 ns 单位安全转换为 KJ 时长。注销时在同一同步边界内停止采样并关闭一次，读取失败不得当成零消耗。对照现有短限额、忙循环、等待 I/O、相邻 isolate、终止后下一次请求和重启。记录计时分辨率与误差，沿用原用例阈值。
2. **workerd 私有通道。** 在同一原型中启动主进程和准备进程，验证继承管道、listen、双向 TLS、DO CONNECT 和 Provider 直连。用另一实例及普通 Worker 尝试访问私有入口，任何未授权请求进入业务处理器都算失败。按 P26-7 比较原生管道与现有 HTTPS，生产只选一种。
3. **真实 Linux 后端。** 记录候选 Engine 的配置和实测限额。Docker Desktop 需要与其他后端通过同一套探测。若本地后端不达标，必须给出已验证的部署拓扑和端口回调路径才能验收 Containers。
4. **Windows 宿主行为。** 在已有 Job 内创建子树，杀父进程确认孙进程退出。实际验证服务账户读写权限、运行中映像更新、同卷发布、文件持锁和启动失败回滚。原型结论决定宿主实现，禁止靠放宽权限或删除限额获得成功。
5. **限额与 EOF。** 先确认文档解析器的地址空间、CPU 和文件写入限制，以及 Docker exec 关闭输入后仍能完整读取输出。只测 Job 提交量和 HTTP 成功不足以放行。

## 实现约束

- 读根目录和涉及子目录的 AGENTS.md。沿用当前分支和已有修改。下载、外部写入、破坏性操作、runtime pin 更新和发行遵循[仓库授权规则](../AGENTS.md)。临时验证放在 `.temp/`，不提交二进制。
- 先把 Unix 专有依赖移到平台条件配置。将跨 crate 共用的文件、进程、身份和通信操作放进拟新增的 `crates/host`，编译期选择具体实现。业务策略留在调用层，保持 `unsafe_code = "forbid"`，优先使用成熟安全封装。每个 fork 改动在 [workerd 路线](workerd/README.md) 写明上游替代条件。
- 按[威胁模型](security.md)保护租户边界。随机端口、路径名和 PID 都不能单独证明对端身份。密钥、token、临时证书私钥与业务内容不得进入 argv、日志、错误、GET、编译缓存或测试报告。故障注入只放在测试和 fixture。
- 以[兼容矩阵](references/cloudflare-compatibility.md)和[已有偏差](references/p1-deviations.md)为基线。禁止增加 Windows 产品豁免、关闭绑定、改用未认证通道、提高超时掩盖失败或只在测试中模拟通过。平台实现可以不同，外部断言保持一致。

## 运行约定

在仓库根目录使用已准备好的构建输入。以下是 Gate 完成 Windows 移植后的 PowerShell 调用。先列出目标再运行，按本次改动选择对应行。子方案末尾的目标列表填在 `python test/gate.py` 之后，附加 `--keep-going`。Unix 对照使用相同目标。

```powershell
python test/gate.py runtime workers services-product --list
cargo test -p open-compute-core --lib
cargo test -p open-compute-storage --lib --features test-support
cargo test -p open-compute-runtime --lib --features test-support
cargo test -p open-compute-service --lib --features test-support
python test/gate.py daemon runtime workers isolation bindings kv --keep-going
python test/gate.py services-product services-rpc services-events services-recovery python-services --keep-going
python test/gate.py contract capabilities recorded cloudflare-sdk cf-cli cf-resources --keep-going
python test/gate.py python-main python-frameworks python-runtime python-queues python-durable-objects python-workflows --keep-going
python test/gate.py alarms scheduler queues workflow-runtime workflow-product workflow-recovery queue-workflow-recovery --keep-going
python test/gate.py assets core-products dashboard single-binary --keep-going
```

补跑子方案对应的存储、恢复、Browser、Containers、搜索和其他真实产品目标。按[测试说明](references/testing.md)执行受影响的静态检查、格式、Clippy 与源码摘要校验。完整 `python test/gate.py --workspace --jobs 2` 只在用户要求或发布时执行。Gate 不能替代 fork 原生测试、真实服务登录和重启、跨平台快照或最终发行文件测试。

## 完成判定

| 检查     | 必须交付的证据                                                                                                                                                                                                               |
| -------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 产品对照 | 同一 revision、锁、用例输入和期望。逐目标列出发现、执行、通过、失败、跳过数量。解释平台专用替代用例。覆盖 KV、D1、R2 本地与 S3、DO、队列、定时任务、Workflow、Vectorize、Images、AI Search、日志、Dashboard 及各子方案的产品 |
| 失败恢复 | 对每个故障记录触发点、可见错误或退出码、恢复耗时、最终数据和剩余进程。重启后能继续读写，切换和回滚仍指向不可变版本。检查跨账户、跨实例和过期连接全部拒绝                                                                     |
| 原生交付 | Windows 版本、CPU、磁盘、服务身份类型、Engine、构建工具、runtime 身份、最终 exe 摘要，附实际命令与脱敏结果。发布前跑完整 Gate、覆盖率、长时间压力、安装升级和发行恢复，所有必需项通过                                        |
| 收尾     | 更新中英文用户文档、扩展协议与示例、运维手册、兼容矩阵、构建与发布说明。按[文档规则](references/README.md)归档方案，保留实际限制与结果                                                                                       |

每批交付写明改动文件、通过的命令、仍未验证的项目和下一步。只编译成功、只在 Unix 跑过、仅有 mock、跳过产品用例或缺少最终 Windows 实机结果，均不能关闭 P26。
