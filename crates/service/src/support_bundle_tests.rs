use super::*;
use crate::instance_registry::ServiceScope;
use open_compute_core::{
    AiAuthConfig, AiBackendConfig, AiBackendProtocol, AiEmbeddingModelConfig,
    AiEmbeddingProfileConfig, AiGenerationCapability, AiGenerationModelConfig,
    AiRerankingModelConfig, AiTokenizer, AiTokenizerArtifactConfig, AiTokenizerConfig,
    AiVlmModelConfig, DaemonServerConfig, SecretReference,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;

fn local_loaded_fixture() -> (tempfile::TempDir, LoadedConfig, DaemonServerConfig) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("ocd");
    let config_path = temp.path().join("compute.toml");
    let data_dir = temp.path().join("data");
    crate::setup::create_instance(&root, ServiceScope::User, &config_path, &data_dir, None)
        .unwrap();
    let loaded = crate::config_load::load_platform_config_from(&config_path, temp.path()).unwrap();
    let admin_secret = temp.path().join("admin-auth");
    fs::write(&admin_secret, "local-support-admin-secret").unwrap();
    #[cfg(unix)]
    fs::set_permissions(&admin_secret, fs::Permissions::from_mode(0o600)).unwrap();
    #[cfg(windows)]
    let _ = open_compute_host::set_private_file_permissions(&admin_secret);
    let server = DaemonServerConfig {
        admin_auth: SecretReference {
            env: None,
            file: Some(admin_secret),
        },
        ..DaemonServerConfig::default()
    };
    (temp, loaded, server)
}

#[tokio::test]
async fn local_support_bundle_includes_local_summary_and_workerd_last_exit() {
    let (temp, loaded, server) = local_loaded_fixture();
    assert!(matches!(
        loaded.config.object_storage,
        ObjectStorageConfig::Local(_)
    ));

    let policy = redacted_policy(&loaded);
    assert_eq!(policy["object_storage"]["backend"], "local");
    let storage_summary = object_storage_summary(&loaded);
    assert_eq!(storage_summary["backend"], "local");
    assert_eq!(storage_summary["format_version"], 1);

    let last_exit_path = crate::runtime_diagnostics::path(&loaded.config.data.path);
    fs::create_dir_all(last_exit_path.parent().unwrap()).unwrap();
    fs::write(&last_exit_path, br#"{"exitCode":1}"#).unwrap();
    #[cfg(unix)]
    fs::set_permissions(&last_exit_path, fs::Permissions::from_mode(0o600)).unwrap();
    #[cfg(windows)]
    let _ = open_compute_host::set_private_file_permissions(&last_exit_path);

    let output = crate::config_load::canonicalize_path(temp.path())
        .unwrap()
        .join("local-support.tar");
    let result = create_support_bundle(&loaded, &output, &server)
        .await
        .unwrap();
    assert!(result.entries >= 12);
    let archive = fs::read(&output).unwrap();
    assert!(
        archive
            .windows(b"workerd-last-exit.json".len())
            .any(|window| window == b"workerd-last-exit.json")
    );
}

#[test]
fn workerd_last_exit_rejects_malformed_oversized_and_missing_safe() {
    let (_temp, loaded, _server) = local_loaded_fixture();
    assert!(workerd_last_exit(&loaded).unwrap().is_none());

    let last_exit_path = crate::runtime_diagnostics::path(&loaded.config.data.path);
    fs::create_dir_all(last_exit_path.parent().unwrap()).unwrap();
    fs::write(&last_exit_path, b"not-json").unwrap();
    #[cfg(unix)]
    fs::set_permissions(&last_exit_path, fs::Permissions::from_mode(0o600)).unwrap();
    #[cfg(windows)]
    let _ = open_compute_host::set_private_file_permissions(&last_exit_path);
    assert_eq!(
        workerd_last_exit(&loaded).unwrap_err().code(),
        ErrorCode::SupportBundleInvalid
    );

    fs::write(&last_exit_path, vec![b'{'; 41 * 1024]).unwrap();
    assert_eq!(
        workerd_last_exit(&loaded).unwrap_err().code(),
        ErrorCode::SupportBundleInvalid
    );
}

#[test]
fn ai_backend_catalog_digest_and_secret_needles_cover_all_model_and_auth_kinds() {
    let (temp, mut loaded, server) = local_loaded_fixture();
    let bearer_secret = temp.path().join("bearer-secret");
    let header_secret = temp.path().join("header-secret");
    fs::write(&bearer_secret, "ai-bearer-canary-value").unwrap();
    fs::write(&header_secret, "ai-header-canary-value").unwrap();
    #[cfg(unix)]
    {
        fs::set_permissions(&bearer_secret, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&header_secret, fs::Permissions::from_mode(0o600)).unwrap();
    }
    #[cfg(windows)]
    {
        let _ = open_compute_host::set_private_file_permissions(&bearer_secret);
        let _ = open_compute_host::set_private_file_permissions(&header_secret);
    }

    let mut headers = BTreeMap::new();
    headers.insert("X-Beta".to_owned(), "2".to_owned());
    headers.insert("X-Alpha".to_owned(), "1".to_owned());

    loaded.config.ai.backends.insert(
        "embed".to_owned(),
        AiBackendConfig {
            protocol: AiBackendProtocol::OpenAiEmbeddingsV1,
            endpoint: "https://embed.example.test/v1/embeddings".to_owned(),
            auth: AiAuthConfig::Bearer {
                secret: SecretReference {
                    env: None,
                    file: Some(bearer_secret),
                },
            },
            headers,
        },
    );
    loaded.config.ai.backends.insert(
        "chat".to_owned(),
        AiBackendConfig {
            protocol: AiBackendProtocol::OpenAiChatCompletionsV1,
            endpoint: "https://chat.example.test/v1/chat/completions".to_owned(),
            auth: AiAuthConfig::Header {
                name: "X-Api-Key".to_owned(),
                secret: SecretReference {
                    env: None,
                    file: Some(header_secret),
                },
            },
            headers: BTreeMap::new(),
        },
    );
    loaded.config.ai.backends.insert(
        "rerank".to_owned(),
        AiBackendConfig {
            protocol: AiBackendProtocol::RerankV1,
            endpoint: "http://127.0.0.1:8080/v1/rerank".to_owned(),
            auth: AiAuthConfig::None,
            headers: BTreeMap::new(),
        },
    );
    loaded.config.ai.embedding_profiles.insert(
        "@cf/default".to_owned(),
        AiEmbeddingProfileConfig {
            dimensions: 4,
            max_input_tokens: 128,
            send_dimensions: false,
            tokenizer: AiTokenizerConfig {
                kind: AiTokenizer::Custom,
                revision: "rev1".to_owned(),
                artifact: AiTokenizerArtifactConfig {
                    path: temp.path().join("tokenizer.json"),
                    sha256: "a".repeat(64),
                },
            },
        },
    );
    loaded.config.ai.embedding_models.insert(
        "@cf/embed-alias".to_owned(),
        AiEmbeddingModelConfig {
            backend: "embed".to_owned(),
            remote_model: "text-embed".to_owned(),
            provider_revision: None,
            profile: "@cf/default".to_owned(),
        },
    );
    let mut caps = BTreeSet::new();
    caps.insert(AiGenerationCapability::Chat);
    loaded.config.ai.generation_models.insert(
        "@cf/chat-alias".to_owned(),
        AiGenerationModelConfig {
            backend: "chat".to_owned(),
            remote_model: "chat-model".to_owned(),
            provider_revision: None,
            max_context_tokens: 4096,
            capabilities: caps,
        },
    );
    loaded.config.ai.reranking_models.insert(
        "@cf/rerank-alias".to_owned(),
        AiRerankingModelConfig {
            backend: "rerank".to_owned(),
            remote_model: "rerank-model".to_owned(),
            provider_revision: None,
        },
    );
    loaded.config.ai.vlm_models.insert(
        "@cf/vlm-default".to_owned(),
        AiVlmModelConfig {
            backend: "chat".to_owned(),
            remote_model: "vlm-1".to_owned(),
            provider_revision: None,
            max_input_width: 64,
            max_input_height: 64,
            max_input_pixels: 4096,
            max_encoded_image_bytes: 1024,
            max_output_tokens: 64,
        },
    );
    loaded.config.ai.vlm_models.insert(
        "@cf/vlm-other".to_owned(),
        AiVlmModelConfig {
            backend: "chat".to_owned(),
            remote_model: "vlm-2".to_owned(),
            provider_revision: None,
            max_input_width: 64,
            max_input_height: 64,
            max_input_pixels: 4096,
            max_encoded_image_bytes: 1024,
            max_output_tokens: 64,
        },
    );
    loaded.config.ai.default_vlm_model = Some("@cf/vlm-default".to_owned());

    let digest = ai_backend_catalog_sha256(&loaded).unwrap();
    assert_eq!(digest.len(), 64);

    let needles = secret_needles(&loaded, &server, ServiceScope::User).unwrap();
    assert!(
        needles
            .iter()
            .any(|n| n.as_slice() == b"ai-bearer-canary-value")
    );
    assert!(
        needles
            .iter()
            .any(|n| n.as_slice() == b"ai-header-canary-value")
    );
    assert!(
        needles
            .iter()
            .any(|n| n.as_slice() == b"local-support-admin-secret")
    );

    // scan_secrets must reject archives containing any canary needle.
    assert_eq!(
        scan_secrets(b"prefix ai-bearer-canary-value suffix", &needles)
            .unwrap_err()
            .code(),
        ErrorCode::SupportBundleInvalid
    );
    assert!(scan_secrets(b"clean archive bytes", &needles).is_ok());
}

#[test]
fn tar_archive_is_deterministic_ustar_and_enforces_bounds_and_paths() {
    let entries = vec![
        (
            "receipts/last-snapshot.json".to_owned(),
            b"{\"ok\":true}".to_vec(),
        ),
        ("release.json".to_owned(), b"{\"v\":1}".to_vec()),
    ];
    let first = build_tar_archive(&entries, 16 * 1024).unwrap();
    let second = build_tar_archive(&entries, 16 * 1024).unwrap();
    assert_eq!(first, second, "support bundle tar must be deterministic");
    assert_eq!(first.len() % 512, 0);

    let mut reader = tar::Archive::new(first.as_slice());
    let mut unpacked = Vec::new();
    for item in reader.entries().unwrap() {
        let mut entry = item.unwrap();
        let header = entry.header();
        assert_eq!(header.entry_type(), tar::EntryType::Regular);
        assert_eq!(header.mode().unwrap(), 0o600);
        assert_eq!(header.uid().unwrap(), 0);
        assert_eq!(header.gid().unwrap(), 0);
        assert_eq!(header.mtime().unwrap(), 0);
        let path = entry.path().unwrap().to_string_lossy().into_owned();
        let mut body = Vec::new();
        entry.read_to_end(&mut body).unwrap();
        unpacked.push((path, body));
    }
    assert_eq!(unpacked, entries);

    assert_eq!(
        build_tar_archive(&entries, first.len() - 1)
            .unwrap_err()
            .code(),
        ErrorCode::SupportBundleInvalid
    );
    for bad_name in ["", "/abs.json", "../escape.json", &"a".repeat(101)] {
        assert_eq!(
            build_tar_archive(&[(bad_name.to_owned(), b"{}".to_vec())], 16 * 1024)
                .unwrap_err()
                .code(),
            ErrorCode::SupportBundleInvalid,
            "bad path must fail closed: {bad_name}"
        );
    }
}
