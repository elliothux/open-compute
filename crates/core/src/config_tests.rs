use super::*;
use crate::SchedulerKind;
use crate::redact::Redactor;
use crate::secret::SecretString;

#[cfg(not(windows))]
mod fixtures {
    pub(super) const ROOT: &str = "/";
    pub(super) const VAR_LIB: &str = "/var/lib/open-compute";
    pub(super) const SRV_CONFIG_NESTED: &str = "/srv/open-compute/config/nested";
    pub(super) const SRV_CONFIG: &str = "/srv/config";
    pub(super) const SRV_CONFIG_SHORT_NESTED: &str = "/srv/config/nested";
    pub(super) const SRV_STATE: &str = "/srv/open-compute/state";
    pub(super) const SRV_EXT_FILES: &str = "/srv/open-compute/extensions/files";
    pub(super) const SRV_SITES_TEAM: &str = "/srv/open-compute/config/sites/team.caddyfile";
    pub(super) const SRV_CRED_ACCESS: &str = "/srv/open-compute/config/credentials/access";
    pub(super) const SRV_CRED_SECRET: &str = "/srv/open-compute/config/credentials/secret";
    pub(super) const SRV_SECRET_INVENTORY: &str = "/srv/config/secrets/inventory";
    pub(super) const OPT_EXTENSIONS: &str = "/opt/extensions";
    pub(super) const OPT_EXT_FILES: &str = "/opt/extensions/files";
    pub(super) const TMP_SECRET: &str = "/tmp/secret";
    pub(super) const LITERAL_SECRET_FILE: &str = "~/literal-$HOME-*.key";
    pub(super) const RESOLVED_LITERAL_SECRET_FILE: &str =
        "/srv/open-compute/config/nested/~/literal-$HOME-*.key";
}

#[cfg(windows)]
mod fixtures {
    pub(super) const ROOT: &str = r"C:\";
    pub(super) const VAR_LIB: &str = r"C:\var\lib\open-compute";
    pub(super) const SRV_CONFIG_NESTED: &str = r"C:\srv\open-compute\config\nested";
    pub(super) const SRV_CONFIG: &str = r"C:\srv\config";
    pub(super) const SRV_CONFIG_SHORT_NESTED: &str = r"C:\srv\config\nested";
    pub(super) const SRV_STATE: &str = r"C:\srv\open-compute\state";
    pub(super) const SRV_EXT_FILES: &str = r"C:\srv\open-compute\extensions\files";
    pub(super) const SRV_SITES_TEAM: &str = r"C:\srv\open-compute\config\sites\team.caddyfile";
    pub(super) const SRV_CRED_ACCESS: &str = r"C:\srv\open-compute\config\credentials\access";
    pub(super) const SRV_CRED_SECRET: &str = r"C:\srv\open-compute\config\credentials\secret";
    pub(super) const SRV_SECRET_INVENTORY: &str = r"C:\srv\config\secrets\inventory";
    pub(super) const OPT_EXTENSIONS: &str = r"C:\opt\extensions";
    pub(super) const OPT_EXT_FILES: &str = r"C:\opt\extensions\files";
    pub(super) const TMP_SECRET: &str = r"C:\tmp\secret";
    pub(super) const LITERAL_SECRET_FILE: &str = "literal-$HOME-key";
    pub(super) const RESOLVED_LITERAL_SECRET_FILE: &str =
        r"C:\srv\open-compute\config\nested\literal-$HOME-key";
}

fn parse_ok(toml: &str) -> PlatformConfig {
    PlatformConfig::from_toml_str(&complete_config(toml)).unwrap_or_else(|err| panic!("{err}"))
}

fn parse_err(toml: &str) -> PlatformError {
    PlatformConfig::from_toml_str(&complete_config(toml)).expect_err("expected config error")
}

fn complete_config(toml: &str) -> String {
    let mut source = String::new();
    if !toml.contains("[data]") {
        source.push_str(&format!(
            "[data]\npath = {DEFAULT_DATA_DIR:?}\nmaster_key_file = {DEFAULT_MASTER_KEY_FILE:?}\n\n"
        ));
    }
    if !toml.contains("[storage]") {
        source.push_str("[storage]\nbackend = \"local\"\n\n");
    }
    source.push_str(toml);
    source
}

fn s3(config: &PlatformConfig) -> &S3Config {
    config.object_storage.as_s3().expect("S3 config")
}

#[test]
fn documented_defaults_validate() {
    assert_eq!(
        parse_err("[workers]\nmax_request_body_bytes = 16777216\n").code(),
        ErrorCode::ConfigParseFailed
    );
    let config = parse_ok("");
    assert!(config.instance.name.is_none());
    assert_eq!(
        DaemonServerConfig::default().admin_auth.env.as_deref(),
        Some("OPEN_COMPUTE_ADMIN_TOKEN")
    );
    assert_eq!(config.data.path, PathBuf::from(DEFAULT_DATA_DIR));
    assert_eq!(config.data.sqlite_busy_timeout_ms, 5_000);
    assert_eq!(config.object_storage.prefix(), "system/");
    assert_eq!(config.object_storage.r2_prefix(), "tenant/r2/");
    assert_eq!(config.r2.max_object_bytes, 512 * 1024 * 1024);
    assert_eq!(config.object_storage.kind(), ObjectStorageKind::Local);
    assert_eq!(
        config.data.data_lock_path(),
        Path::new(DEFAULT_DATA_DIR).join("platform.lock")
    );
    assert_eq!(config.runtime.startup_timeout_ms, 20_000);
    assert_eq!(config.runtime.shutdown_grace_ms, 10_000);
    assert_eq!(config.cache.max_bytes, 10_737_418_240);
    assert!((config.cache.low_watermark_ratio - 0.80).abs() < f64::EPSILON);
    assert!((config.cache.high_watermark_ratio - 0.90).abs() < f64::EPSILON);
    assert!(config.metrics.enabled);
    assert!(config.extensions.is_empty());
    config.validate().expect("defaults");
}

#[test]
fn instance_name_is_optional_and_never_a_listener_or_storage_identity() {
    let configured = parse_ok("[instance]\nname = \"dev\"\n");
    assert_eq!(configured.instance.name.unwrap().as_str(), "dev");
    assert_eq!(
        parse_err("[instance]\nname = \"Dev\"\n").code(),
        ErrorCode::ConfigParseFailed
    );
    assert_eq!(
        parse_err("[instance]\nname = \"dev\"\nidentity = \"x\"\n").code(),
        ErrorCode::ConfigParseFailed
    );
}

#[test]
fn checked_in_default_config_matches_the_current_schema() {
    let source = include_str!("../../../share/default-config.toml");
    #[cfg(not(windows))]
    let config = PlatformConfig::from_toml_str(source).expect("checked-in default config");
    #[cfg(windows)]
    let config = {
        assert_eq!(
            PlatformConfig::from_toml_str(source).unwrap_err().code(),
            ErrorCode::PathInvalid
        );
        let mut config = PlatformConfig::parse_default_template_draft(source)
            .expect("checked-in default config");
        config.data.path = PathBuf::from(DEFAULT_DATA_DIR);
        config.data.master_key_file = PathBuf::from(DEFAULT_MASTER_KEY_FILE);
        config.set_local_object_root();
        config
    };
    config
        .validate()
        .expect("checked-in default config validates");
    assert_eq!(
        config.workers.max_total_module_bytes,
        WorkersConfig::default().max_total_module_bytes
    );
    assert_eq!(
        config.workers.max_total_module_bytes,
        WorkersConfig::OFFICIAL_MAX_TOTAL_MODULE_BYTES
    );
}

#[test]
fn document_parser_keeps_cloudflare_default_and_allows_bounded_operator_extension() {
    let defaults = parse_ok("");
    assert_eq!(defaults.document_parser.max_input_bytes, 4 * 1024 * 1024);
    assert_eq!(defaults.document_parser.max_concurrency, 2);
    assert_eq!(
        parse_err("[document_parser]\nmax_concurrency_per_account = 2\n").code(),
        ErrorCode::ConfigParseFailed
    );

    let extended =
        parse_ok("[document_parser]\nmax_input_bytes = 67108864\nmax_batch_bytes = 268435456\n");
    assert_eq!(extended.document_parser.max_input_bytes, 64 * 1024 * 1024);
    assert_eq!(
        parse_err("[document_parser]\nmax_input_bytes = 67108865\nmax_batch_bytes = 268435456\n")
            .code(),
        ErrorCode::LimitInvalid
    );
}

#[test]
fn images_concurrency_is_instance_scoped_without_an_account_limit() {
    assert_eq!(parse_ok("").images.max_concurrency, 2);
    assert_eq!(
        parse_ok("[images]\nmax_concurrency = 3\n")
            .images
            .max_concurrency,
        3
    );
    assert_eq!(
        parse_err("[images]\nmax_concurrency_per_account = 2\n").code(),
        ErrorCode::ConfigParseFailed
    );
}

#[test]
fn instance_limits_use_one_day1_config_vocabulary() {
    let config = parse_ok(
        "[hardening]\nmax_workers = 7\nmax_routes = 9\nmax_resources_per_kind = 11\n\
         [workflows]\nmax_instances = 13\nmax_instances_per_definition = 13\nmax_active = 5\nmax_total_state_bytes = 1073741824\n",
    );
    assert_eq!(config.hardening.max_workers, 7);
    assert_eq!(config.hardening.max_routes, 9);
    assert_eq!(config.hardening.max_resources_per_kind, 11);
    assert_eq!(config.workflows.max_instances, 13);
    assert_eq!(config.workflows.max_active, 5);
    assert_eq!(config.workflows.max_total_state_bytes, 1_073_741_824);
    for old in [
        "[hardening]\nmax_workers_per_account = 7\n",
        "[hardening]\nmax_routes_per_account = 9\n",
        "[hardening]\nmax_resources_per_kind_per_account = 11\n",
        "[workflows]\nmax_instances_per_account = 13\n",
        "[workflows]\nmax_active_per_account = 5\n",
        "[workflows]\nmax_account_state_bytes = 1073741824\n",
    ] {
        assert_eq!(parse_err(old).code(), ErrorCode::ConfigParseFailed);
    }
}

#[test]
fn unknown_fields_are_rejected() {
    let err = parse_err("[auth]\nunknown = true\n");
    assert_eq!(err.code(), ErrorCode::ConfigParseFailed);
    let err = parse_err("[not_a_table]\nx = 1\n");
    assert_eq!(err.code(), ErrorCode::ConfigParseFailed);
}

#[test]
fn artifacts_origin_and_capacity_are_validated() {
    assert_eq!(
        parse_err("[artifacts]\nmax_concurrent_requests = 1\n").code(),
        ErrorCode::ConfigParseFailed
    );
    for input in [
        "[artifacts]\npublic_origin = \"ftp://artifacts.example.com\"\n",
        "[artifacts]\npublic_origin = \"https://user:secret@artifacts.example.com\"\n",
        "[artifacts]\npublic_origin = \"https://artifacts.example.com/git\"\n",
    ] {
        assert_eq!(parse_err(input).code(), ErrorCode::ConfigInvalid);
    }
    assert_eq!(
        parse_err("[artifacts]\nmax_request_bytes = 1048575\n").code(),
        ErrorCode::LimitInvalid
    );
    assert_eq!(
        parse_ok("[artifacts]\npublic_origin = \"https://artifacts.example.com\"\n")
            .artifacts
            .public_origin,
        "https://artifacts.example.com"
    );
}

#[test]
fn data_and_object_storage_sections_are_required() {
    let data_path = Path::new(fixtures::VAR_LIB);
    let master_key = data_path.join("keys").join("master.key");
    let objects = data_path.join("objects");
    assert!(toml::from_str::<PlatformConfig>("").is_err());
    assert!(
        toml::from_str::<PlatformConfig>(&format!(
            "[data]\npath = {data_path:?}\nmaster_key_file = {master_key:?}\n"
        ))
        .is_err()
    );
    assert!(
        toml::from_str::<PlatformConfig>(&format!(
            "[storage]\nbackend = \"local\"\npath = {objects:?}\n"
        ))
        .is_err()
    );
    assert_eq!(
        parse_err(&format!("[data]\nmaster_key_file = {master_key:?}\n")).code(),
        ErrorCode::ConfigParseFailed
    );
}

#[test]
fn example_config_from_design_parses() {
    let data_path = Path::new(fixtures::VAR_LIB);
    let master_key = data_path.join("keys").join("master.key");
    let toml = format!(
        r#"
[data]
path = {data_path:?}
master_key_file = {master_key:?}

[storage]
backend = "s3"
endpoint = "https://s3.example.com"
region = "auto"
bucket = "open-compute"
force_path_style = true
access_key_id_env = "S3_ACCESS_KEY_ID"
secret_access_key_env = "S3_SECRET_ACCESS_KEY"

[runtime]
startup_timeout_ms = 20000
shutdown_grace_ms = 10000

[cache]
max_bytes = 10737418240
low_watermark_ratio = 0.80
"#
    );
    let config = parse_ok(&toml);
    assert_eq!(s3(&config).bucket, "open-compute");
}

#[test]
fn relative_and_parent_paths_are_rejected() {
    let data_path = Path::new(fixtures::VAR_LIB);
    let master_rel_case =
        format!("[data]\npath = {data_path:?}\nmaster_key_file = \"./master.key\"\n");
    let cases = [
        "[data]\npath = \"relative/data\"\n",
        master_rel_case.as_str(),
        "[storage]\nbackend = \"s3\"\naccess_key_id_file = \"creds\"\naccess_key_id_env = \"S3_ACCESS_KEY_ID\"\n",
    ];
    for toml in cases {
        let err = parse_err(toml);
        assert_eq!(err.code(), ErrorCode::PathInvalid, "{toml}");
    }
}

#[test]
fn config_relative_host_paths_resolve_once_without_shell_expansion() {
    let base = Path::new(fixtures::SRV_CONFIG_NESTED);
    let local = PlatformConfig::from_toml_str_at(
        &format!(
            r#"
[data]
path = "../../state"
master_key_file = "../../state/keys/master.key"

[storage]
backend = "local"

[ai.backends.example]
protocol = "openai_embeddings_v1"
endpoint = "http://127.0.0.1:8123/v1/embeddings"
auth = {{ kind = "bearer", secret = {{ file = {:?} }} }}

[extensions.local-files]
path = "../../extensions/files"
"#,
            fixtures::LITERAL_SECRET_FILE
        ),
        base,
    )
    .unwrap();
    assert_eq!(local.data.path, Path::new(fixtures::SRV_STATE));
    assert_eq!(
        local.data.master_key_file,
        Path::new(fixtures::SRV_STATE)
            .join("keys")
            .join("master.key")
    );
    let mut server: DaemonServerConfig =
        toml::from_str("admin_auth = { file = './secrets/admin' }").unwrap();
    server.resolve_paths(base).unwrap();
    assert_eq!(
        server.admin_auth.file.as_deref(),
        Some(
            Path::new(fixtures::SRV_CONFIG_NESTED)
                .join("secrets")
                .join("admin")
        )
        .as_deref()
    );
    assert_eq!(
        local.object_storage.as_local().unwrap().path,
        Path::new(fixtures::SRV_STATE).join("objects")
    );
    assert_eq!(
        local.extensions["local-files"].path,
        Path::new(fixtures::SRV_EXT_FILES)
    );
    let AiAuthConfig::Bearer { secret } = &local.ai.backends["example"].auth else {
        panic!("expected bearer auth");
    };
    assert_eq!(
        secret.file.as_deref(),
        Some(Path::new(fixtures::RESOLVED_LITERAL_SECRET_FILE))
    );

    let s3 = PlatformConfig::from_toml_str_at(
        r#"
[data]
path = "../../state"
master_key_file = "../../state/keys/master.key"

[storage]
backend = "s3"
access_key_id_file = "../credentials/access"
secret_access_key_file = "../credentials/secret"
"#,
        base,
    )
    .unwrap();
    assert_eq!(
        s3.object_storage
            .as_s3()
            .unwrap()
            .access_key_id_file
            .as_deref(),
        Some(Path::new(fixtures::SRV_CRED_ACCESS))
    );
    assert_eq!(
        s3.object_storage
            .as_s3()
            .unwrap()
            .secret_access_key_file
            .as_deref(),
        Some(Path::new(fixtures::SRV_CRED_SECRET))
    );
}

#[test]
fn public_gateway_instance_declaration_rejects_shared_settings() {
    let source = complete_config(
        r#"
[public_gateway]
base_domain = "Compute.Example.COM."
ingress_ipv4 = ["203.0.113.10"]
"#,
    );
    assert!(PlatformConfig::from_toml_str_at(&source, Path::new(fixtures::SRV_CONFIG)).is_err());
    let mut shared: DaemonGatewayConfig = toml::from_str(
        r#"
ingress_ipv4 = ["203.0.113.10"]
https_listen = "0.0.0.0:8443"
challenge_dns_listen = "0.0.0.0:8053"
[[caddy]]
caddy_file = "../sites/team.caddyfile"
"#,
    )
    .unwrap();
    shared
        .resolve_paths(Path::new(fixtures::SRV_CONFIG_NESTED))
        .unwrap();
    assert_eq!(
        shared.caddy[0].caddy_file,
        Path::new(fixtures::SRV_SITES_TEAM)
    );
}

#[test]
fn local_extensions_reject_non_slug_names_unknown_fields_and_unresolved_paths() {
    let ext_files = fixtures::OPT_EXT_FILES;
    for input in [
        format!("[extensions.Bad_Name]\npath = {ext_files:?}\n"),
        "[extensions.local-files]\npath = \"relative\"\n".to_owned(),
        format!("[extensions.local-files]\npath = {ext_files:?}\nversion = \"1\"\n"),
    ] {
        assert!(PlatformConfig::from_toml_str(&complete_config(&input)).is_err());
    }
}

#[test]
fn local_extensions_have_a_bounded_process_ceiling() {
    let mut config = PlatformConfig::local_test_config();
    for index in 0..65 {
        config.extensions.insert(
            format!("extension-{index}"),
            LocalExtensionConfig {
                path: Path::new(fixtures::OPT_EXTENSIONS).join(index.to_string()),
            },
        );
    }
    assert_eq!(
        config.validate().unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );
}

#[test]
fn private_service_targets_are_strict_and_resolve_credential_paths() {
    let source = complete_config(
        r#"
[private_services.inventory]
scheme = "http"
host = "127.0.0.1"
port = 8080
path_prefixes = ["/v1/"]
methods = ["GET", "POST"]
credential_header = "x-api-key"
credential = { file = "../secrets/inventory" }
allow = [{ account_id = "018f47a23b4c7def8abc0123456789ab", worker_id = "018f47a2-3b4c-7def-8abc-0123456789ac", entrypoint = "api" }]
"#,
    );
    let config =
        PlatformConfig::from_toml_str_at(&source, Path::new(fixtures::SRV_CONFIG_SHORT_NESTED))
            .unwrap();
    assert_eq!(
        config.private_services["inventory"]
            .credential
            .as_ref()
            .unwrap()
            .file
            .as_deref(),
        Some(Path::new(fixtures::SRV_SECRET_INVENTORY))
    );

    for invalid in [
        source.replace("methods = [\"GET\", \"POST\"]", "methods = [\"get\"]"),
        source.replace("path_prefixes = [\"/v1/\"]", "path_prefixes = [\"../v1\"]"),
        source.replace("credential_header = \"x-api-key\"\n", ""),
    ] {
        assert!(
            PlatformConfig::from_toml_str_at(
                &invalid,
                Path::new(fixtures::SRV_CONFIG_SHORT_NESTED)
            )
            .is_err()
        );
    }
}

#[test]
fn bootstrap_config_path_accepts_exact_relative_or_absolute_input() {
    assert!(validate_bootstrap_config_path(Path::new("/etc/open-compute.toml")).is_ok());
    assert!(validate_bootstrap_config_path(Path::new("open-compute.toml")).is_ok());
    assert!(validate_bootstrap_config_path(Path::new("/etc/../tmp/x.toml")).is_ok());
    assert_eq!(
        validate_bootstrap_config_path(Path::new(""))
            .unwrap_err()
            .code(),
        ErrorCode::ConfigPathInvalid
    );
}

#[test]
fn external_runtime_configuration_is_not_supported() {
    for field in ["binary", "lock_file", "assets_dir"] {
        for value in ["/opt/external-runtime", "relative"] {
            let error = parse_err(&format!("[runtime]\n{field} = {value:?}\n"));
            assert_eq!(error.code(), ErrorCode::ConfigParseFailed);
        }
    }
}

#[test]
fn instance_credentials_are_independent_of_shared_listener() {
    let err = parse_err("[auth.admin_auth]\nenv = \"ADMIN_TOKEN\"\n");
    assert_eq!(err.code(), ErrorCode::ConfigParseFailed);
    let loopback = parse_ok("");
    assert_eq!(
        loopback.auth.deployer_auth.env.as_deref(),
        Some("OPEN_COMPUTE_DEPLOYER_TOKEN")
    );
    assert_eq!(
        loopback.auth.read_only_auth.env.as_deref(),
        Some("OPEN_COMPUTE_READ_ONLY_TOKEN")
    );
}

#[test]
fn secret_refs_must_be_mutually_valid() {
    let err = parse_err("[storage]\nbackend = \"s3\"\naccess_key_id_env = \"\"\n");
    assert_eq!(err.code(), ErrorCode::SecretRefInvalid);
    let err = parse_err("[storage]\nbackend = \"s3\"\naccess_key_id_env = \"lowercase\"\n");
    assert_eq!(err.code(), ErrorCode::SecretRefInvalid);
    let access_key = Path::new(fixtures::VAR_LIB).join("keys").join("s3-access");
    let secret_key = Path::new(fixtures::VAR_LIB).join("keys").join("s3-secret");
    let both = parse_ok(&format!(
        r#"
[storage]
backend = "s3"
access_key_id_env = "S3_ACCESS_KEY_ID"
access_key_id_file = {access_key:?}
secret_access_key_env = "S3_SECRET_ACCESS_KEY"
secret_access_key_file = {secret_key:?}
"#
    ));
    assert!(s3(&both).access_key_id_file.is_some());
}

#[test]
fn object_storage_variants_and_day1_wire_shape_are_strict() {
    for input in [
        "[storage]\nbackend = \"local\"\nendpoint = \"https://s3.example.com\"\n",
        "[storage]\nbackend = \"local\"\npath = \"/var/lib/open-compute/objects\"\n",
        "[storage]\nbackend = \"s3\"\npath = \"/var/lib/open-compute/objects\"\n",
        "[storage]\ndata_dir = \"/var/lib/open-compute\"\n",
        "[object_storage]\nbackend = \"local\"\npath = \"/var/lib/open-compute/objects\"\n",
        "[s3]\nendpoint = \"https://s3.example.com\"\n",
    ] {
        assert_eq!(
            parse_err(input).code(),
            ErrorCode::ConfigParseFailed,
            "{input}"
        );
    }
}

#[test]
fn local_object_root_is_derived_only_from_data_path() {
    let derived = parse_ok("");
    assert_eq!(
        derived.object_storage.as_local().unwrap().path,
        derived.data.path.join("objects")
    );
    for path in [
        "/var/lib/open-compute/instances/default/data",
        "/var/lib/open-compute/instances/default",
        "/var/lib/open-compute/instances/default/data/cache/objects",
        "/var/lib/open-compute/instances/default/data/keys",
    ] {
        let input = format!("[storage]\nbackend = \"local\"\npath = {path:?}\n");
        assert_eq!(
            parse_err(&input).code(),
            ErrorCode::ConfigParseFailed,
            "{path}"
        );
    }
}

#[test]
fn object_storage_prefix_and_s3_timeout_bounds() {
    assert_eq!(
        parse_err("[storage]\nbackend = \"s3\"\nprefix = \"system\"\n").code(),
        ErrorCode::ObjectStoragePrefixInvalid
    );
    assert_eq!(
        parse_err("[storage]\nbackend = \"s3\"\nprefix = \"/system/\"\n").code(),
        ErrorCode::ObjectStoragePrefixInvalid
    );
    assert_eq!(
        parse_err("[storage]\nbackend = \"s3\"\nprefix = \"../system/\"\n").code(),
        ErrorCode::ObjectStoragePrefixInvalid
    );
    assert_eq!(
        parse_err("[storage]\nbackend = \"s3\"\nprefix = \"tenant/foo/\"\n").code(),
        ErrorCode::ObjectStoragePrefixInvalid
    );
    assert_eq!(
        parse_err("[storage]\nbackend = \"s3\"\nr2_prefix = \"system/r2/\"\n").code(),
        ErrorCode::ObjectStoragePrefixInvalid
    );
    assert_eq!(
        parse_err("[storage]\nbackend = \"s3\"\nr2_prefix = \"tenant//r2/\"\n").code(),
        ErrorCode::ObjectStoragePrefixInvalid
    );
    assert_eq!(
        parse_err("[storage]\nbackend = \"local\"\nprefix = \"systèm/\"\n").code(),
        ErrorCode::ObjectStoragePrefixInvalid
    );
    assert_eq!(
        parse_err("[storage]\nbackend = \"s3\"\nmax_retries = 0\n").code(),
        ErrorCode::LimitInvalid
    );
    assert_eq!(
        parse_err(
            "[storage]\nbackend = \"s3\"\nconnect_timeout_ms = 10000\nrequest_timeout_ms = 1000\n"
        )
        .code(),
        ErrorCode::LimitInvalid
    );
    assert_eq!(
        parse_err("[storage]\nbackend = \"s3\"\nendpoint = \"not-a-url\"\n").code(),
        ErrorCode::ConfigInvalid
    );
    assert_eq!(
        parse_err("[storage]\nbackend = \"s3\"\nverify_tls = false\n").code(),
        ErrorCode::ConfigInvalid
    );
    assert_eq!(
        parse_err("[storage]\nbackend = \"s3\"\nendpoint = \"https://user:pass@s3.example.com\"\n")
            .code(),
        ErrorCode::ConfigInvalid
    );
    assert_eq!(
        parse_err("[storage]\nbackend = \"s3\"\nendpoint = \"https://s3.example.com/?x=1\"\n")
            .code(),
        ErrorCode::ConfigInvalid
    );
    assert_eq!(
        parse_err("[storage]\nbackend = \"s3\"\nendpoint = \"https://s3.example.com/#frag\"\n")
            .code(),
        ErrorCode::ConfigInvalid
    );
    assert_eq!(
        parse_err("[storage]\nbackend = \"s3\"\nendpoint = \"ftp://s3.example.com\"\n").code(),
        ErrorCode::ConfigInvalid
    );
    let local = parse_ok("[storage]\nbackend = \"s3\"\nendpoint = \"http://127.0.0.1:9000\"\n");
    assert_eq!(s3(&local).endpoint, "http://127.0.0.1:9000");
    assert!(s3(&local).verify_tls);
}

#[test]
fn r2_bounds_fail_closed() {
    for input in [
        "[r2]\nmax_object_bytes = 0\n",
        "[r2]\nmax_object_bytes = 5363466241\n",
        "[r2]\nmax_concurrent_uploads = 0\n",
        "[r2]\nmax_staging_bytes = 1\n",
        "[r2]\nmax_metadata_head_concurrency = 0\n",
        "[r2]\noperation_timeout_ms = 0\n",
        "[r2]\ncursor_ttl_ms = 86400001\n",
    ] {
        assert_eq!(parse_err(input).code(), ErrorCode::LimitInvalid, "{input}");
    }
}

#[test]
fn removed_config_surfaces_are_rejected() {
    assert_eq!(
        parse_err("[auth]\ntrusted_proxies = [\"10.0.0.0/8\"]\n").code(),
        ErrorCode::ConfigParseFailed
    );
    assert_eq!(
        parse_err("[diagnostics]\nmax_failed_starts = 32\nmax_bytes = 16777216\n").code(),
        ErrorCode::ConfigParseFailed
    );
}

#[test]
fn cache_watermark_and_size_bounds() {
    assert_eq!(
        parse_err("[cache]\nlow_watermark_ratio = 0.95\nhigh_watermark_ratio = 0.90\n").code(),
        ErrorCode::CacheBoundsInvalid
    );
    assert_eq!(
        parse_err("[cache]\nlow_watermark_ratio = 0.0\n").code(),
        ErrorCode::CacheBoundsInvalid
    );
    assert_eq!(
        parse_err("[cache]\nhigh_watermark_ratio = 1.0\n").code(),
        ErrorCode::CacheBoundsInvalid
    );
    assert_eq!(
        parse_err("[cache]\nmax_bytes = 0\n").code(),
        ErrorCode::LimitInvalid
    );
    assert_eq!(
        parse_err("[cache]\nmax_artifact_bytes = 999999999999\n").code(),
        ErrorCode::CacheBoundsInvalid
    );
    assert_eq!(
        parse_err("[cache]\npartial_grace_ms = 0\n").code(),
        ErrorCode::LimitInvalid
    );
}

#[test]
fn runtime_and_storage_timeout_bounds() {
    assert_eq!(
        parse_err("[runtime]\nstartup_timeout_ms = 0\n").code(),
        ErrorCode::LimitInvalid
    );
    assert_eq!(
        parse_err("[runtime]\nrestart_backoff_initial_ms = 40000\nrestart_backoff_max_ms = 30\n")
            .code(),
        ErrorCode::LimitInvalid
    );
    assert_eq!(
        parse_err(&format!(
            "[data]\npath = {:?}\nfree_space_hard_bytes = 99\nfree_space_soft_bytes = 1\n",
            fixtures::VAR_LIB
        ))
        .code(),
        ErrorCode::LimitInvalid
    );
    assert_eq!(
        parse_err("[metrics]\nmax_series = 0\n").code(),
        ErrorCode::ConfigParseFailed
    );
}

#[test]
fn d1_policy_defaults_and_hard_bounds_are_validated() {
    let config = parse_ok("");
    assert_eq!(config.d1, D1Config::default());
    for input in [
        "[d1]\ndatabase_quota_bytes = 1\n",
        "[d1]\nmax_open_databases = 0\n",
        "[d1]\nmax_queued_operations_per_database = 0\n",
        "[d1]\nmax_result_rows = 0\n",
        "[d1]\nmax_result_bytes = 0\n",
        "[d1]\nmax_vm_steps = 1000000001\n",
        "[d1]\nquery_timeout_ms = 300001\n",
        "[d1]\nbatch_timeout_ms = 300001\n",
        "[d1]\nidle_handle_ttl_ms = 86400001\n",
    ] {
        assert_eq!(parse_err(input).code(), ErrorCode::LimitInvalid, "{input}");
    }
}

#[test]
fn durable_object_policy_defaults_and_hard_bounds_are_validated() {
    let config = parse_ok("");
    assert_eq!(config.durable_objects, DurableObjectsConfig::default());
    assert_eq!(config.durable_objects.disk_stop_writes_free_bytes, 2 << 30);
    assert_eq!(config.durable_objects.disk_degraded_free_bytes, 10 << 30);
    for input in [
        "[durable_objects]\nmax_namespace_name_bytes = 0\n",
        "[durable_objects]\nmax_object_name_bytes = 1025\n",
        "[durable_objects]\nmax_fetch_body_bytes = 67108865\n",
        "[durable_objects]\ndispatch_timeout_ms = 300001\n",
        "[durable_objects]\nmax_in_flight_dispatches = 0\n",
        "[durable_objects]\ndisk_degraded_free_bytes = 95\ndisk_stop_writes_free_bytes = 95\n",
        "[durable_objects]\ndisk_stop_writes_free_bytes = 0\n",
        "[durable_objects]\nreconcile_batch = 10001\n",
    ] {
        assert_eq!(parse_err(input).code(), ErrorCode::LimitInvalid, "{input}");
    }
}

#[test]
fn durable_object_legacy_disk_keys_report_the_replacement_and_unit() {
    for (old, new) in [
        ("disk_stop_writes_percent", "disk_stop_writes_free_bytes"),
        ("disk_high_watermark_percent", "disk_degraded_free_bytes"),
    ] {
        let source = complete_config(&format!("[durable_objects]\n{old} = 95\n"));
        let err = PlatformConfig::from_toml_str_at(&source, Path::new(fixtures::ROOT)).unwrap_err();
        assert_eq!(err.code(), ErrorCode::ConfigParseFailed);
        assert!(err.message().contains(old));
        assert!(err.message().contains(new));
        assert!(err.message().contains("in bytes"));
    }
}

#[test]
fn parse_does_not_resolve_secrets_or_search_home() {
    let config = parse_ok(
        r#"
[storage]
backend = "s3"
access_key_id_env = "S3_ACCESS_KEY_ID"
secret_access_key_env = "S3_SECRET_ACCESS_KEY"
"#,
    );
    let debug = format!("{config:?}");
    assert!(!debug.contains("AKIA"));
    assert_eq!(
        s3(&config).access_key_id_env.as_deref(),
        Some("S3_ACCESS_KEY_ID")
    );
}

#[test]
fn file_only_s3_credentials_drop_implicit_default_env_names() {
    let access_key = Path::new(fixtures::VAR_LIB)
        .join("keys")
        .join("s3-access.key");
    let secret_key = Path::new(fixtures::VAR_LIB)
        .join("keys")
        .join("s3-secret.key");
    let config = parse_ok(&format!(
        r#"
[storage]
backend = "s3"
access_key_id_file = {access_key:?}
secret_access_key_file = {secret_key:?}
"#
    ));
    assert!(s3(&config).access_key_id_env.is_none());
    assert!(s3(&config).secret_access_key_env.is_none());
}

#[test]
fn injected_credentials_never_appear_in_debug_display_json_or_redaction() {
    let credential = SecretString::new("AKIAEXAMPLESECRET");
    let master = SecretString::new("ocmk1:dGhpcy1pcy1hLW1hc3Rlci1rZXk");
    let token = SecretString::new("internal-runtime-token-xyz");
    let mut redactor = Redactor::new();
    redactor.register_secret_string(&credential);
    redactor.register_secret_string(&master);
    redactor.register_secret_string(&token);

    let err = PlatformError::new(
        ErrorCode::MasterKeyMismatch,
        "master key fingerprint mismatch",
    );
    let blob = format!(
        "{:?} {} {} {}",
        credential,
        master,
        token,
        serde_json::to_string(&err).unwrap()
    );
    let redacted = redactor.redact(&format!(
        "cred={AKIA} key={KEY} token={TOK} reason=MASTER_KEY_MISMATCH",
        AKIA = credential.expose(),
        KEY = master.expose(),
        TOK = token.expose()
    ));
    assert!(!blob.contains("AKIAEXAMPLESECRET"));
    assert!(!blob.contains("ocmk1:"));
    assert!(!blob.contains("internal-runtime-token-xyz"));
    assert!(!redacted.contains("AKIAEXAMPLESECRET"));
    assert!(!redacted.contains("ocmk1:"));
    assert!(!redacted.contains("internal-runtime-token-xyz"));
    assert!(redacted.contains("MASTER_KEY_MISMATCH"));
    assert_eq!(
        serde_json::to_string(&credential).unwrap(),
        "\"[REDACTED]\""
    );
}

#[test]
fn remaining_authority_and_worker_limit_boundaries_fail_closed() {
    let bad_env = format!(
        "[data]\npath = {:?}\nmaster_key_env = \"9BAD\"\n",
        fixtures::VAR_LIB
    );
    let zero_timeout = format!(
        "[data]\npath = {:?}\nsqlite_busy_timeout_ms = 0\n",
        fixtures::VAR_LIB
    );
    for input in [
        bad_env.as_str(),
        zero_timeout.as_str(),
        "[storage]\nbackend = \"s3\"\nregion = \"\"\n",
        "[storage]\nbackend = \"s3\"\nbucket = \"\"\n",
        "[runtime]\nrestart_backoff_initial_ms = 0\n",
        "[runtime]\nrestart_backoff_max_ms = 0\n",
        "[workers]\nmax_total_module_bytes = 0\n",
        "[workers]\ndelete_drain_timeout_ms = 0\n",
        "[workers]\nartifact_gc_grace_ms = 0\n",
        "[workers]\nartifact_gc_interval_ms = 0\n",
        "[workers]\ndelete_recovery_batch = 0\n",
        "[workers]\nretain_ready_versions = 0\n",
        "[workers]\nretain_rejected_versions = 0\n",
        "[workers]\nversion_min_retention_ms = 0\n",
        "[workers]\nmax_total_module_bytes = 67108865\n",
        "[workers]\ndelete_recovery_batch = 10001\n",
        "[scheduler]\npoll_interval_ms = 0\n",
        "[scheduler]\nmax_in_flight = 0\n",
        "[scheduler]\nclaim_lease_ms = 34999\n",
    ] {
        let code = parse_err(input).code();
        assert!(
            matches!(
                code,
                ErrorCode::LimitInvalid | ErrorCode::SecretRefInvalid | ErrorCode::ConfigInvalid
            ),
            "input={input:?} code={code}"
        );
    }
    for endpoint in [
        "ftp://example.com",
        "https://user:pass@example.com",
        "https://example.com?query=1",
        "https://example.com#fragment",
    ] {
        let input = format!("[storage]\nbackend = \"s3\"\nendpoint = {endpoint:?}\n");
        assert_eq!(parse_err(&input).code(), ErrorCode::ConfigInvalid);
    }
}

#[test]
fn workers_max_total_module_bytes_allows_lowering_only_and_rejects_removed_max_bundle_bytes() {
    assert_eq!(
        parse_ok("").workers.max_total_module_bytes,
        64 * 1024 * 1024
    );
    assert_eq!(
        parse_ok("[workers]\nmax_total_module_bytes = 1\n")
            .workers
            .max_total_module_bytes,
        1
    );
    assert_eq!(
        parse_ok("[workers]\nmax_total_module_bytes = 33554432\n")
            .workers
            .max_total_module_bytes,
        32 * 1024 * 1024
    );
    assert_eq!(
        parse_ok("[workers]\nmax_total_module_bytes = 67108864\n")
            .workers
            .max_total_module_bytes,
        64 * 1024 * 1024
    );
    assert_eq!(
        parse_err("[workers]\nmax_total_module_bytes = 0\n").code(),
        ErrorCode::LimitInvalid
    );
    assert_eq!(
        parse_err("[workers]\nmax_total_module_bytes = 67108865\n").code(),
        ErrorCode::LimitInvalid
    );

    let removed = parse_err("[workers]\nmax_bundle_bytes = 35651584\n");
    assert_eq!(removed.code(), ErrorCode::ConfigParseFailed);
    assert!(
        removed.message().contains("max_bundle_bytes")
            && removed.message().contains("workers.max_total_module_bytes")
            && removed.message().contains("64 MiB"),
        "unexpected migration message: {}",
        removed.message()
    );
}

#[test]
fn private_config_helpers_cover_single_source_boundaries() {
    assert_eq!(
        validate_secret_pair(None, None, "test").unwrap_err().code(),
        ErrorCode::SecretRefInvalid
    );
    assert!(validate_secret_pair(None, Some(Path::new(fixtures::TMP_SECRET)), "test").is_ok());
    assert!(validate_secret_pair(Some("TEST_SECRET"), None, "test").is_ok());
    assert!(
        validate_secret_pair(
            Some("TEST_SECRET"),
            Some(Path::new(fixtures::TMP_SECRET)),
            "test"
        )
        .is_ok()
    );
}

#[test]
fn scheduler_pool_defaults_are_independent_of_global_admission() {
    let defaults = parse_ok("[scheduler]\nmax_in_flight = 7\nclaim_lease_ms = 60000\n");
    assert_eq!(defaults.scheduler.pools, SchedulerPoolsConfig::default());
    assert_eq!(
        defaults.scheduler.pool(SchedulerKind::Alarm),
        SchedulerPoolConfig {
            enabled: true,
            max_in_flight: 16,
            claim_batch: 32,
            weight: 1,
        }
    );
    assert_eq!(
        parse_err("[scheduler]\nclaim_batch = 12\n").code(),
        ErrorCode::ConfigParseFailed
    );
    assert_eq!(
        toml::from_str::<SchedulerConfig>(&toml::to_string(&defaults.scheduler).unwrap()).unwrap(),
        defaults.scheduler
    );

    let configured = parse_ok(
        "[scheduler.pools.alarm]\nenabled = true\nmax_in_flight = 5\nclaim_batch = 9\nweight = 2\n",
    );
    assert_eq!(
        configured.scheduler.pool(SchedulerKind::Alarm),
        SchedulerPoolConfig {
            enabled: true,
            max_in_flight: 5,
            claim_batch: 9,
            weight: 2,
        }
    );
    let queue = parse_ok("[scheduler.pools.queue]\nenabled = true\n");
    assert!(queue.scheduler.pool(SchedulerKind::Queue).enabled);
    let cron = parse_ok("[scheduler.pools.cron]\nenabled = true\n");
    assert!(cron.scheduler.pool(SchedulerKind::Cron).enabled);
    let workflow = parse_ok("[scheduler.pools.workflow]\nenabled = true\n");
    assert!(workflow.scheduler.pool(SchedulerKind::Workflow).enabled);
    for (name, kind) in [
        ("alarm", SchedulerKind::Alarm),
        ("queue", SchedulerKind::Queue),
        ("cron", SchedulerKind::Cron),
        ("workflow", SchedulerKind::Workflow),
    ] {
        let partial = parse_ok(&format!("[scheduler.pools.{name}]\nweight = 3\n"));
        let expected = SchedulerPoolConfig {
            weight: 3,
            ..SchedulerConfig::default().pool(kind)
        };
        assert_eq!(partial.scheduler.pool(kind), expected);
        assert_eq!(
            parse_err(&format!("[scheduler.pools.{name}]\nunknown = 3\n")).code(),
            ErrorCode::ConfigParseFailed
        );
    }
}

#[test]
fn scheduler_pool_hard_bounds_fail_closed() {
    for input in [
        "[scheduler.pools.alarm]\nmax_in_flight = 0\n",
        "[scheduler.pools.alarm]\nclaim_batch = 0\n",
        "[scheduler.pools.alarm]\nweight = 0\n",
        "[scheduler.pools.alarm]\nmax_in_flight = 4097\n",
        "[scheduler.pools.alarm]\nclaim_batch = 10001\n",
        "[scheduler.pools.alarm]\nweight = 1025\n",
    ] {
        assert_eq!(parse_err(input).code(), ErrorCode::LimitInvalid);
    }
}

#[test]
fn p1_hardening_and_remaining_static_error_paths_are_validated() {
    for input in [
        "[hardening]\nmax_workers = 0\n",
        "[hardening]\nmax_routes = 10000001\n",
        "[hardening]\nmax_versions_per_worker = 0\n",
        "[hardening]\nmax_resources_per_kind = 0\n",
        "[hardening]\nemergency_reserve_bytes = 0\n",
        "[hardening]\nmax_snapshot_files = 0\n",
        "[hardening]\nmax_snapshot_file_bytes = 0\n",
        "[hardening]\nmax_snapshot_file_bytes = 2\nmax_snapshot_total_bytes = 1\n",
        "[hardening]\nmax_snapshot_manifest_bytes = 67108865\n",
        "[hardening]\nsnapshot_staging_margin_bytes = 0\n",
        "[hardening]\nincomplete_snapshot_grace_ms = 0\n",
        "[hardening]\nsnapshot_stale_after_ms = 0\n",
        "[hardening]\nmax_support_bundle_bytes = 0\n",
        "[hardening]\nemergency_reserve_bytes = 268435456\n",
        "[kv]\nnamespace_quota_bytes = 1\n",
        "[queues]\ndefault_max_backlog_bytes = 0\n",
        "[queues]\nmax_in_flight_requests = 0\n",
        "[queues]\nmax_in_flight_requests = 2\nmax_in_flight_requests_per_binding = 3\n",
        "[server]\npublic_bind = \"not-an-address\"\n",
        "[server]\nadmin_bind = \"not-an-address\"\n",
        "[auth]\nadmin_auth = { env = \"bad-name\" }\n",
        "[data]\nfree_space_soft_bytes = 0\n",
        "[data]\nfree_space_hard_bytes = 0\n",
        "[storage]\nbackend = \"s3\"\nsecret_access_key_env = \"bad-name\"\n",
        "[storage]\nbackend = \"s3\"\nretry_backoff_ms = 0\n",
        "[storage]\nbackend = \"s3\"\nconnect_timeout_ms = 0\n",
        "[storage]\nbackend = \"s3\"\nrequest_timeout_ms = 0\n",
        "[runtime]\nshutdown_grace_ms = 0\n",
        "[runtime]\ndrain_timeout_ms = 0\n",
        "[runtime]\nkill_timeout_ms = 0\n",
        "[runtime]\nrestart_budget = 0\n",
        "[runtime]\nrestart_window_ms = 0\n",
        "[cache]\nmax_artifact_bytes = 0\n",
        "[metrics]\nmax_label_value_bytes = 0\n",
        "[diagnostics]\nmax_bytes = 0\n",
        "[scheduler]\ndispatch_timeout_ms = 18446744073709551615\nlease_guard_ms = 1\n",
        "[storage]\nbackend = \"s3\"\nendpoint = \"https:///\"\n",
    ] {
        let _ = parse_err(input);
    }

    let config = DaemonServerConfig {
        admin_bind: Some("not-an-address".to_owned()),
        ..DaemonServerConfig::default()
    };
    assert!(config.admin_addr().is_err());
    assert!(
        validate_secret_pair(
            Some("bad-name"),
            Some(Path::new(fixtures::TMP_SECRET)),
            "test"
        )
        .is_err()
    );
}

#[test]
fn daemon_listener_config_is_independent_of_instance_credentials() {
    let server: DaemonServerConfig =
        toml::from_str("public_bind = \"127.0.0.1:9191\"\nadmin_bind = \"127.0.0.1:9192\"\n")
            .unwrap();
    server.validate().unwrap();
    assert_eq!(server.public_addr().unwrap().port(), 9191);
    assert_eq!(server.admin_addr().unwrap().unwrap().port(), 9192);
    let token: DaemonServerConfig = toml::from_str("admin_auth = { env = \"TOKEN\" }").unwrap();
    assert_eq!(token.admin_auth.env.as_deref(), Some("TOKEN"));
    assert_eq!(
        parse_err("[server]\npublic_bind = \"127.0.0.1:8787\"\n").code(),
        ErrorCode::ConfigParseFailed
    );
    assert!(
        toml::from_str::<DaemonServerConfig>("public_bind = \"invalid\"")
            .unwrap()
            .validate()
            .is_err()
    );
}

#[test]
fn product_and_storage_validation_reports_the_conflicting_policy() {
    type Case = (
        &'static str,
        fn(&mut PlatformConfig),
        ErrorCode,
        &'static str,
    );
    let cases: &[Case] = &[
        (
            "observability queue capacity",
            |c| c.observability.ingest_queue_events = c.observability.ingest_batch_events - 1,
            ErrorCode::LimitInvalid,
            "observability policy exceeds the bounded Day 1 contract",
        ),
        (
            "observability query window",
            |c| c.observability.query_max_timeframe_ms = c.observability.retention_ms + 1,
            ErrorCode::LimitInvalid,
            "observability policy exceeds the bounded Day 1 contract",
        ),
        (
            "observability tail TTL",
            |c| c.observability.tail_session_ttl_ms = 9_999,
            ErrorCode::LimitInvalid,
            "observability policy exceeds the bounded Day 1 contract",
        ),
        (
            "observability origin syntax",
            |c| c.observability.external_control_origin = "/control".into(),
            ErrorCode::ConfigInvalid,
            "observability.external_control_origin must be an absolute HTTP(S) origin",
        ),
        (
            "observability origin path",
            |c| c.observability.external_control_origin.push_str("/control"),
            ErrorCode::ConfigInvalid,
            "observability.external_control_origin must be an HTTP(S) origin without credentials or a path",
        ),
        (
            "artifact origin syntax",
            |c| c.artifacts.public_origin = "/artifacts".into(),
            ErrorCode::ConfigInvalid,
            "artifacts.public_origin must be an absolute HTTP(S) origin",
        ),
        (
            "local storage reserve ordering",
            |c| {
                if let ObjectStorageConfig::Local(local) = &mut c.object_storage {
                    local.free_space_hard_bytes = local.free_space_soft_bytes + 1;
                }
            },
            ErrorCode::LimitInvalid,
            "storage.free_space_hard_bytes must be <= storage.free_space_soft_bytes",
        ),
        (
            "local storage derived root",
            |c| c.data.path.push("moved"),
            ErrorCode::PathInvalid,
            "local object root must be data.path/objects",
        ),
        (
            "local storage master key overlap",
            |c| c.data.master_key_file = c.data.path.join("objects/master.key"),
            ErrorCode::PathInvalid,
            "local object root overlaps the master key path",
        ),
    ];
    let valid = parse_ok("");
    for &(field, mutate, code, message) in cases {
        let mut config = valid.clone();
        mutate(&mut config);
        let error = config.validate().expect_err(field);
        assert_eq!((error.code(), error.message()), (code, message), "{field}");
    }
}

#[cfg(windows)]
#[test]
fn windows_paths_preserve_unicode_and_derive_omitted_master_key() {
    let unicode_data = r"D:\OC Data\生产";
    let config = PlatformConfig::from_toml_str(&format!(
        "[data]\npath = '{unicode_data}'\n[storage]\nbackend = \"local\"\n"
    ))
    .unwrap();
    assert_eq!(config.data.path, Path::new(unicode_data));
    assert_eq!(
        config.data.master_key_file,
        Path::new(r"D:\OC Data\生产\keys\master.key")
    );
    assert_eq!(
        config.object_storage.as_local().unwrap().path,
        Path::new(r"D:\OC Data\生产\objects")
    );

    let err = PlatformConfig::from_toml_str(&format!(
        "[data]\npath = '{unicode_data}'\nmaster_key_file = \"\"\n[storage]\nbackend = \"local\"\n"
    ))
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::PathInvalid);

    let base = Path::new(r"C:\OC Instances\Default");
    let relative = PlatformConfig::from_toml_str_at(
        r#"
[data]
path = "data"

[storage]
backend = "local"
"#,
        base,
    )
    .unwrap();
    assert_eq!(
        relative.data.path,
        Path::new(r"C:\OC Instances\Default\data")
    );
    assert_eq!(
        relative.data.master_key_file,
        Path::new(r"C:\OC Instances\Default\data\keys\master.key")
    );

    let explicit_rel = PlatformConfig::from_toml_str_at(
        r#"
[data]
path = "data"
master_key_file = "keys/Custom.Key"

[storage]
backend = "local"
"#,
        base,
    )
    .unwrap();
    assert_eq!(
        explicit_rel.data.master_key_file,
        Path::new(r"C:\OC Instances\Default\keys\Custom.Key")
    );

    let empty_rel = PlatformConfig::from_toml_str_at(
        r#"
[data]
path = "data"
master_key_file = ""

[storage]
backend = "local"
"#,
        base,
    )
    .unwrap_err();
    assert_eq!(empty_rel.code(), ErrorCode::PathInvalid);

    let dotted_empty = PlatformConfig::from_toml_str_at(
        r#"
data.path = "data"
data.master_key_file = ""

[storage]
backend = "local"
"#,
        base,
    )
    .unwrap_err();
    assert_eq!(dotted_empty.code(), ErrorCode::PathInvalid);

    for invalid in [
        "C:foo",
        r"\foo",
        r"\\.\pipe\x",
        r"\\?\C:\a",
        r"\\server\share\a",
        r"C:\a\b:ads",
        r"C:\a\CON",
        r"C:\a\nul.txt",
        r"C:\a\COM1.log",
        r"C:\a\lpt9",
        r"C:\a\foo.",
        r"C:\a\foo ",
        r"%TEMP%\x",
        "~/x",
        r"~\x",
        r"C:\a\bad*name",
    ] {
        let abs_toml = format!("[data]\npath = {invalid:?}\n[storage]\nbackend = \"local\"\n");
        assert_eq!(
            PlatformConfig::from_toml_str(&abs_toml).unwrap_err().code(),
            ErrorCode::PathInvalid,
            "expected from_toml_str rejection for {invalid:?}"
        );
        assert_eq!(
            PlatformConfig::from_toml_str_at(&abs_toml, base)
                .unwrap_err()
                .code(),
            ErrorCode::PathInvalid,
            "expected from_toml_str_at rejection for {invalid:?}"
        );
    }

    assert_eq!(
        PlatformConfig::from_toml_str(
            "[data]\npath = \"C:\\\\a\\\\bad\\u0000name\"\n[storage]\nbackend = \"local\"\n",
        )
        .unwrap_err()
        .code(),
        ErrorCode::PathInvalid
    );
    assert_eq!(
        require_absolute(Path::new("C:\\a\\bad\0name"), "data.path")
            .unwrap_err()
            .code(),
        ErrorCode::PathInvalid
    );
    assert_eq!(
        resolve_host_path(base, Path::new("bad\0name"))
            .unwrap_err()
            .code(),
        ErrorCode::PathInvalid
    );

    assert_eq!(
        PlatformConfig::from_toml_str_at(
            "[data]\npath = 'C:\\..\\escape'\n[storage]\nbackend = \"local\"\n",
            base,
        )
        .unwrap_err()
        .code(),
        ErrorCode::PathInvalid
    );
}

#[test]
fn instance_env_file_validates_strict_explicit_paths_without_ambient_discovery() {
    let default_cfg = parse_ok("");
    assert!(default_cfg.instance.env_file.is_none());

    let explicit = parse_ok(&format!(
        "[instance]\nenv_file = {:?}\n",
        fixtures::TMP_SECRET
    ));
    assert_eq!(
        explicit.instance.env_file.as_deref(),
        Some(Path::new(fixtures::TMP_SECRET))
    );

    let resolved = PlatformConfig::from_toml_str_at(
        &complete_config("[instance]\nenv_file = \"./secrets/instance.env\"\n"),
        Path::new(fixtures::SRV_CONFIG_NESTED),
    )
    .expect("config-relative instance.env_file resolves against config base");
    assert_eq!(
        resolved.instance.env_file,
        Some(Path::new(fixtures::SRV_CONFIG_NESTED).join("secrets/instance.env"))
    );

    for bad in [
        "",
        "relative.env",
        "~",
        "~/.env",
        "~\\.env",
        "$HOME/.env",
        "${HOME}/.env",
        "%USERPROFILE%\\.env",
    ] {
        assert_eq!(
            parse_err(&format!("[instance]\nenv_file = {bad:?}\n")).code(),
            ErrorCode::PathInvalid,
            "expected PathInvalid for {bad:?}"
        );
    }

    for ambient in ["~", "~/.env", "$HOME/.env", "${HOME}/.env", ""] {
        assert_eq!(
            PlatformConfig::from_toml_str_at(
                &complete_config(&format!("[instance]\nenv_file = {ambient:?}\n")),
                Path::new(fixtures::SRV_CONFIG_NESTED),
            )
            .unwrap_err()
            .code(),
            ErrorCode::PathInvalid,
            "expected from_toml_str_at rejection for {ambient:?}"
        );
        assert_eq!(
            validate_bootstrap_env_file_path(Path::new(ambient))
                .unwrap_err()
                .code(),
            ErrorCode::ConfigPathInvalid,
            "expected ConfigPathInvalid for --env-file {ambient:?}"
        );
    }
    validate_bootstrap_env_file_path(Path::new(fixtures::TMP_SECRET)).unwrap();
}

#[test]
fn logging_config_defaults_and_bounds_validate() {
    let default_cfg = LoggingConfig::default();
    assert_eq!(default_cfg.level, LogLevel::Info);
    assert_eq!(default_cfg.format, LogFormat::Json);
    assert_eq!(default_cfg.max_file_bytes, DEFAULT_LOG_FILE_BYTES);
    assert_eq!(default_cfg.max_rotated_files, DEFAULT_LOG_ROTATED_FILES);
    assert!(default_cfg.validate().is_ok());

    let custom: LoggingConfig = toml::from_str(
        "level = \"debug\"\nformat = \"text\"\nmax_file_bytes = 4096\nmax_rotated_files = 0\n",
    )
    .unwrap();
    assert_eq!(custom.level, LogLevel::Debug);
    assert_eq!(custom.format, LogFormat::Text);
    assert_eq!(custom.max_file_bytes, 4096);
    assert_eq!(custom.max_rotated_files, 0);
    assert!(custom.validate().is_ok());

    assert!(toml::from_str::<LoggingConfig>("level = \"verbose\"\n").is_err());
    assert!(toml::from_str::<LoggingConfig>("format = \"yaml\"\n").is_err());
    assert_eq!(
        toml::from_str::<LoggingConfig>("max_file_bytes = 0\n")
            .unwrap()
            .validate()
            .unwrap_err()
            .code(),
        ErrorCode::LimitInvalid
    );
    assert_eq!(
        toml::from_str::<LoggingConfig>("max_file_bytes = 512\n")
            .unwrap()
            .validate()
            .unwrap_err()
            .code(),
        ErrorCode::LimitInvalid
    );
    assert_eq!(
        toml::from_str::<LoggingConfig>("max_file_bytes = 536870912\n")
            .unwrap()
            .validate()
            .unwrap_err()
            .code(),
        ErrorCode::LimitInvalid
    );
    assert_eq!(
        toml::from_str::<LoggingConfig>("max_rotated_files = 51\n")
            .unwrap()
            .validate()
            .unwrap_err()
            .code(),
        ErrorCode::LimitInvalid
    );
    assert!(toml::from_str::<LoggingConfig>("unknown = true\n").is_err());

    // Instance configs must reject `[logging]` so the daemon manifest remains the sole authority.
    assert_eq!(
        parse_err("[logging]\nlevel = \"debug\"\n").code(),
        ErrorCode::ConfigParseFailed
    );
}
