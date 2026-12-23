use super::*;

pub(super) struct PlatformConfigInput<'a> {
    pub(super) temp: &'a tempfile::TempDir,
    pub(super) name: &'a str,
    pub(super) path: &'a std::path::Path,
    pub(super) master_key: &'a std::path::Path,
    pub(super) mock: &'a MockS3,
}

pub(super) fn write_platform_config(input: &PlatformConfigInput<'_>) -> PathBuf {
    let access_key = input.temp.path().join("p1-s3-access-key");
    let secret_key = input.temp.path().join("p1-s3-secret-key");
    fs::write(&access_key, b"AKIAEXAMPLEKEYID01").unwrap();
    fs::write(&secret_key, b"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY").unwrap();
    open_compute_host::set_private_file_permissions(&access_key).unwrap();
    open_compute_host::set_private_file_permissions(&secret_key).unwrap();
    let admin_token = input
        .temp
        .path()
        .join(format!("{}-admin.token", input.name));
    let deployer_token = input
        .temp
        .path()
        .join(format!("{}-deployer.token", input.name));
    let read_only_token = input
        .temp
        .path()
        .join(format!("{}-read-only.token", input.name));
    fs::write(&admin_token, b"p0-exit-admin\n").unwrap();
    fs::write(&deployer_token, b"p0-exit-deployer\n").unwrap();
    fs::write(&read_only_token, b"p0-exit-read-only\n").unwrap();
    open_compute_host::set_private_file_permissions(&admin_token).unwrap();
    open_compute_host::set_private_file_permissions(&deployer_token).unwrap();
    open_compute_host::set_private_file_permissions(&read_only_token).unwrap();
    let path = input.temp.path().join(format!("{}.toml", input.name));
    fs::write(
        &path,
        format!(
            r#"
[auth]
[auth.deployer_auth]
file = {deployer_token}

[auth.read_only_auth]
file = {read_only_token}

[data]
path = {data_dir}
master_key_file = {master_key}

[storage]
backend = "s3"
endpoint = "{endpoint}"
region = "us-east-1"
bucket = "open-compute"
force_path_style = true
access_key_id_file = {access_key}
secret_access_key_file = {secret_key}
prefix = "system/"
r2_prefix = "tenant/r2/"
max_retries = 1
retry_backoff_ms = 10
connect_timeout_ms = 500
request_timeout_ms = 5000

[runtime]

[cache]
max_bytes = 67108864
high_watermark_ratio = 0.9
low_watermark_ratio = 0.8
max_artifact_bytes = 67108864

[metrics]
enabled = true
max_label_value_bytes = 64
"#,
            data_dir = common::toml_path(input.path),
            master_key = common::toml_path(input.master_key),
            endpoint = input.mock.endpoint,
            access_key = common::toml_path(&access_key),
            secret_key = common::toml_path(&secret_key),
            deployer_token = common::toml_path(&deployer_token),
            read_only_token = common::toml_path(&read_only_token),
        ),
    )
    .unwrap();
    path
}
