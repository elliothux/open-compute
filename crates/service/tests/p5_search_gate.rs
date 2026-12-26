//! Stock-workerd P5 Vectorize, AI Search, and Markdown Conversion tenant gate.

#[path = "p5_search_gate/support.rs"]
mod support;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::routing::post;
use image::{DynamicImage, ImageBuffer, ImageFormat, Rgba};
use open_compute_artifacts::{
    AiSearchObjectStore, ArtifactCache, ArtifactStore, MapEnv, MockS3, ObjectBackend,
    R2ObjectStore, resolve_s3_credentials_with,
};
use open_compute_core::{
    AiAuthConfig, AiBackendConfig, AiBackendProtocol, AiConfig, AiEmbeddingModelConfig,
    AiEmbeddingProfileConfig, AiGenerationCapability, AiGenerationModelConfig,
    AiRerankingModelConfig, AiTokenizer, AiTokenizerArtifactConfig, AiTokenizerConfig, BindingKind,
    CacheConfig, CanonicalBindingConfig, CanonicalPermissions, DataConfig, DocumentParserConfig,
    PlatformConfig, R2Config, Redactor, RequestId, RuntimeConfig, SecretReference, StartupId,
    SystemClock,
};
use open_compute_document_parser::{
    DocumentFormat, InputHeader, PARSER_CONTRACT_SHA256, ParseOutput, ParseRequest,
    decode_output_frame, encode_input_frame, materialize_tessdata,
};
use open_compute_runtime::{
    DirectoryServicePath, OsJitter, PlatformReleaseMeta, StaticConfigCompiler, SupervisorState,
    WorkerdSupervisor, WorkerdSupervisorOptions, verify_runtime_binary,
};
use open_compute_service::ai_search_config::AiSearchCreateInput;
use open_compute_service::document_parser_backend::DocumentParserBindingService;
mod common;

use open_compute_service::runtime_bridge::{
    DispatchTarget, WorkerdTransport, serve_runtime_source,
};
use open_compute_service::service_invocations::ServiceInvocationRegistry;
use open_compute_service::{R2BindingService, serve_binding_backend_with_ai_search};
use open_compute_storage::PlatformStorage;
use open_compute_storage::ai_search::{
    AI_SEARCH_NAMESPACE_SCHEMA_VERSION, AI_SEARCH_SCHEMA_VERSION,
};
use open_compute_storage::r2::R2_SCHEMA_VERSION;
use open_compute_storage::resources::{
    ReserveResourceCreate, ResourceCreateReservation, ResourceRepository,
};
use open_compute_storage::vectorize::{
    VECTORIZE_SCHEMA_VERSION, VectorizeEngine, VectorizeIndexRepository, VectorizePaths,
};
use open_compute_storage::worker_repository::WorkerRepository;
use open_compute_workers::{
    AiSearchInstanceResourceDriver, AiSearchInstanceSpec, AiSearchNamespaceResourceDriver,
    BundleLimits, CanonicalBundle, CreateResourceOutcome, CreateResourceRequest,
    CreateVersionOutcome, CreateVersionRequest, ModuleInput, ModuleType, R2ResourceDriver,
    ResourceController, ResourcePins, RuntimeSource, RuntimeValidator, VectorizeIndexSpec,
    VectorizeResourceDriver, VersionAiInput, VersionBindingInput, VersionContent,
    VersionController, VersionPins, VersionRuntimeFeatures,
};
use sha2::Digest as _;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::*;
use tokio::io::AsyncWriteExt as _;

const EMBEDDING_ALIAS: &str = "@cf/qwen/qwen3-embedding-0.6b";
const GENERATION_ALIAS: &str = "@cf/meta/llama-3.3-70b-instruct-fp8-fast";
const COHERE_RERANK_ALIAS: &str = "@cf/baai/bge-reranker-base";
const GENERIC_RERANK_ALIAS: &str = "fixture/generic-reranker";
const EMBEDDING_KEY_ENV: &str = "OPEN_COMPUTE_TEST_EMBEDDING_API_KEY";
const EMBEDDING_BASE_URL_ENV: &str = "OPEN_COMPUTE_TEST_EMBEDDING_BASE_URL";
const EMBEDDING_FIXTURE_SECRET: &str = "fixture-secret";
const QUALIFICATION_CASE_ENV: &str = "OPEN_COMPUTE_AI_QUALIFICATION_CASE";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum QualificationCase {
    BailianDeepseek,
    Cohere,
    BailianRerank,
}

impl QualificationCase {
    fn from_env() -> Option<Self> {
        match std::env::var(QUALIFICATION_CASE_ENV).ok().as_deref() {
            None => None,
            Some("bailian-embedding-deepseek-chat") => Some(Self::BailianDeepseek),
            Some("bailian-embedding-cohere-rerank-deepseek-chat") => Some(Self::Cohere),
            Some("bailian-embedding-bailian-rerank-deepseek-chat") => Some(Self::BailianRerank),
            Some(_) => panic!("unknown AI provider qualification case"),
        }
    }

    fn rerank_model(self) -> Option<&'static str> {
        match self {
            Self::BailianDeepseek => None,
            Self::Cohere => Some(COHERE_RERANK_ALIAS),
            Self::BailianRerank => Some(GENERIC_RERANK_ALIAS),
        }
    }
}

async fn parse_with_production_limits(
    executable: &Path,
    working_dir: &Path,
    cache_root: &Path,
    tessdata_path: &Path,
    filename: &str,
    content_type: &str,
    body: Vec<u8>,
) -> open_compute_document_parser::ParseSuccess {
    let config = DocumentParserConfig::default();
    let request = ParseRequest {
        header: InputHeader {
            request_id: format!("p5-ocr-{filename}"),
            filename: filename.to_owned(),
            declared_content_type: content_type.to_owned(),
            content_sha256: hex::encode(sha2::Sha256::digest(&body)),
            parser_contract_sha256: PARSER_CONTRACT_SHA256.to_owned(),
            max_input_bytes: config.max_input_bytes,
            tessdata_path: Some(tessdata_path.to_string_lossy().into_owned()),
            vision_candidate_limit: 0,
            html_options: None,
        },
        body,
    };
    let mut child = tokio::process::Command::new(executable)
        .arg("__document-parser-v1")
        .arg(config.max_address_space_bytes.to_string())
        .arg(config.max_cpu_seconds.to_string())
        .env_clear()
        .env("XBERG_CACHE_DIR", cache_root)
        .env("LLVM_PROFILE_FILE", "/dev/null")
        .current_dir(working_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&encode_input_frame(&request).unwrap())
        .await
        .unwrap();
    let output = tokio::time::timeout(Duration::from_secs(60), child.wait_with_output())
        .await
        .expect("parser child deadline")
        .unwrap();
    assert!(
        output.status.success(),
        "parser child failed: status={:?} stderr-bytes={}",
        output.status,
        output.stderr.len()
    );
    match decode_output_frame(&output.stdout).unwrap() {
        ParseOutput::Success(success) => *success,
        ParseOutput::Error(error) => panic!("parser returned {}", error.error.code.as_str()),
    }
}

fn raster_ocr_fixture() -> Vec<u8> {
    let mut raster = ImageBuffer::from_pixel(320, 120, Rgba([255, 255, 255, 255]));
    for y in 25..95 {
        for x in 30..290 {
            if !(35..=84).contains(&y) || !(40..=279).contains(&x) {
                raster.put_pixel(x, y, Rgba([0, 0, 0, 255]));
            }
        }
    }
    let mut png = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(raster)
        .write_to(&mut png, ImageFormat::Png)
        .unwrap();
    png.into_inner()
}

const TENANT_SOURCE: &str = r##"
import { WorkerEntrypoint } from "cloudflare:workers";
const vector = (axis) => Array.from({ length: 32 }, (_, index) => index === axis ? 1 : 0);
export default class Main extends WorkerEntrypoint {
  async fetch(request) {
    let stage = "route";
    try {
    const phase = new URL(request.url).searchParams.get("phase");
    if (phase === "vector") {
    stage = "vector-insert";
    const mutation = await this.env.VECTOR.insert([
      { id: "recent", values: vector(0), metadata: { year: 2026, topic: "search" } },
      { id: "old", values: vector(1), metadata: { year: 2010, topic: "archive" } },
    ]);
    stage = "vector-describe";
    let description;
    for (let attempt = 0; attempt < 600; attempt += 1) {
      description = await this.env.VECTOR.describe();
      if (description.vectorCount === 2) break;
      await new Promise(resolve => setTimeout(resolve, 100));
    }
    stage = "vector-query";
    const matches = await this.env.VECTOR.query(vector(0), {
      topK: 2,
      returnValues: true,
      returnMetadata: "all",
      filter: { year: { $gte: 2020, $lt: 2030 } },
    });
    stage = "vector-invalid-dimension";
    let rejectedDimension = false;
    try { await this.env.VECTOR.query([1, 2], { topK: 1 }); }
    catch { rejectedDimension = true; }
    stage = "vector-get";
    const fetched = await this.env.VECTOR.getByIds(["recent", "missing"]);
    stage = "vector-query-by-id";
    const byId = await this.env.VECTOR.queryById("recent", { topK: 1 });
    stage = "vector-upsert";
    const upsert = await this.env.VECTOR.upsert([
      { id: "recent", values: vector(2), metadata: { year: 2026, topic: "updated" } },
    ]);
    stage = "vector-upsert-poll";
    let updated = [];
    for (let attempt = 0; attempt < 600; attempt += 1) {
      updated = await this.env.VECTOR.getByIds(["recent"]);
      if (updated[0]?.values?.[2] === 1) break;
      await new Promise(resolve => setTimeout(resolve, 100));
    }
    stage = "vector-delete";
    const deletion = await this.env.VECTOR.deleteByIds(["old"]);
    stage = "vector-delete-poll";
    let deleted = [true];
    for (let attempt = 0; attempt < 600; attempt += 1) {
      deleted = await this.env.VECTOR.getByIds(["old"]);
      if (deleted.length === 0) break;
      await new Promise(resolve => setTimeout(resolve, 100));
    }
    return Response.json({
      mutation, description, matches, rejectedDimension, fetched, byId, upsert, updated, deletion, deleted,
    });
    }

    if (phase === "namespace-upload") {
    stage = "search-create";
    const instance = await this.env.SEARCH.create({
      id: "docs",
      embedding_model: "@cf/qwen/qwen3-embedding-0.6b",
      ai_search_model: "@cf/meta/llama-3.3-70b-instruct-fp8-fast",
      index_method: { vector: true, keyword: true },
      chunk: true,
      chunk_size: 128,
      chunk_overlap: 10,
      rewrite_query: new URL(request.url).searchParams.get("qualification") === "1",
      reranking: false,
      custom_metadata: [{ field_name: "category", data_type: "text" }],
    });
    stage = "search-upload";
    const queuedUpload = await instance.items.upload(
      "guide.md",
      new Blob(["# Search guide\n\nThe cobalt retrieval marker belongs to the current document."], { type: "text/markdown" }),
      { metadata: { category: "guide" } },
    );
    return Response.json({ queuedUpload });
    }

    if (phase === "namespace-status") {
    stage = "search-status";
    const selected = this.env.SEARCH.get("docs");
    const items = await selected.items.list({ page: 1, per_page: 10, key: "guide.md" });
    const item = items.result.find(entry => entry.key === "guide.md");
    if (!item) throw new Error("uploaded guide.md item was not listed");
    const selectedItem = selected.items.get(item.id);
    return Response.json({
      item: await selectedItem.info(),
      indexingLogs: await selectedItem.logs({ limit: 10 }),
    });
    }

    if (phase === "namespace-retrieval") {
    stage = "search-retrieval";
    const instance = this.env.SEARCH.get("docs");
    const retrieval = await instance.search({
      query: "cobalt retrieval marker",
      ai_search_options: { retrieval: { retrieval_type: "hybrid", max_num_results: 5 } },
    });
    return Response.json({ retrieval });
    }

    if (phase === "namespace-rerank") {
    stage = "search-rerank";
    const instance = this.env.SEARCH.get("docs");
    const cohere = await instance.search({
      query: "cobalt retrieval marker",
      ai_search_options: {
        retrieval: { retrieval_type: "hybrid", max_num_results: 5 },
        reranking: { enabled: true, model: "@cf/baai/bge-reranker-base", match_threshold: 0.8 },
      },
    });
    const generic = await instance.search({
      query: "cobalt retrieval marker",
      ai_search_options: {
        retrieval: { retrieval_type: "hybrid", max_num_results: 5 },
        reranking: { enabled: true, model: "fixture/generic-reranker" },
      },
    });
    return Response.json({ cohere, generic });
    }

    if (phase === "qualification-search") {
    stage = "qualification-search";
    const instance = this.env.SEARCH.get("docs");
    const model = new URL(request.url).searchParams.get("model");
    const options = { retrieval: { retrieval_type: "hybrid", max_num_results: 3 } };
    if (model) options.reranking = { enabled: true, model };
    const qualificationSearch = await instance.search({
      query: "cobalt retrieval marker",
      ai_search_options: options,
    });
    return Response.json({ qualificationSearch });
    }

    if (phase === "qualification-chat") {
    stage = "qualification-chat";
    const instance = this.env.SEARCH.get("docs");
    const model = new URL(request.url).searchParams.get("model");
    const options = { retrieval: { retrieval_type: "hybrid", max_num_results: 3 } };
    if (model) options.reranking = { enabled: true, model };
    const qualificationChat = await instance.chatCompletions({
      messages: [{ role: "user", content: "Summarize the cobalt retrieval marker." }],
      ai_search_options: options,
    });
    return Response.json({ qualificationChat });
    }

    if (phase === "namespace-management") {
    stage = "search-management-list-instances";
    const listedInstances = await this.env.SEARCH.list({
      page: 1, per_page: 10, search: "doc", order_by: "created_at", order_by_direction: "desc",
    });
    const selected = this.env.SEARCH.get("docs");
    stage = "search-management-instance-info";
    const instanceInfo = await selected.info();
    stage = "search-management-instance-stats";
    const instanceStats = await selected.stats();
    stage = "search-management-instance-update";
    const updatedInstance = await selected.update({ metadata: { gate: "updated" } });
    stage = "search-management-list-items";
    const items = await selected.items.list({ page: 1, per_page: 10, key: "guide.md" });
    const item = items.result.find(entry => entry.key === "guide.md");
    if (!item) throw new Error("uploaded guide.md item was not listed");
    const selectedItem = selected.items.get(item.id);
    stage = "search-management-item-info";
    const selectedItemInfo = await selectedItem.info();
    stage = "search-management-item-download";
    const itemDownload = await selectedItem.download();
    const downloadedText = await new Response(itemDownload.body).text();
    stage = "search-management-item-logs";
    const itemLogs = await selectedItem.logs({ limit: 10 });
    stage = "search-management-item-chunks";
    const itemChunks = await selectedItem.chunks({ limit: 10, offset: 0 });
    stage = "search-management-item-sync";
    const syncStarted = await selectedItem.sync();
    return Response.json({
      listedInstances, instanceInfo, instanceStats, updatedInstance, items,
      selectedItemInfo, itemDownload: { contentType: itemDownload.contentType, filename: itemDownload.filename, size: itemDownload.size },
      downloadedText, itemLogs, itemChunks, syncStarted,
    });
    }

    if (phase === "namespace-sync-status") {
    stage = "search-sync-status";
    const selected = this.env.SEARCH.get("docs");
    const items = await selected.items.list({ page: 1, per_page: 10, key: "guide.md" });
    const item = items.result.find(entry => entry.key === "guide.md");
    if (!item) throw new Error("uploaded guide.md item was not listed");
    return Response.json({ syncedTerminal: await selected.items.get(item.id).info() });
    }

    if (phase === "namespace-jobs") {
    stage = "search-jobs-upload";
    const selected = this.env.SEARCH.get("docs");
    const queuedItem = await selected.items.upload(
      "delete-me.txt",
      "temporary AI Search item",
      { metadata: { category: "guide" } },
    );
    stage = "search-jobs-delete";
    await selected.items.delete(queuedItem.id);

    stage = "search-jobs-create";
    const jobCreated = await selected.jobs.create({ description: "stock workerd reindex" });
    const selectedJob = selected.jobs.get(jobCreated.id);
    stage = "search-jobs-info";
    const jobInfo = await selectedJob.info();
    stage = "search-jobs-logs";
    const jobLogs = await selectedJob.logs({ page: 1, per_page: 10 });
    stage = "search-jobs-cancel";
    const jobCancelled = await selectedJob.cancel();
    stage = "search-jobs-list";
    const jobs = await selected.jobs.list({ page: 1, per_page: 10 });
    return Response.json({
      queuedItem, jobCreated, jobInfo, jobLogs, jobCancelled, jobs,
    });
    }

    if (phase === "r2-create") {
    stage = "r2-source-put";
    await this.env.SOURCE_BUCKET.put(
      "docs/r2-guide.md",
      "# R2 source\n\nThe violet R2 source marker is searchable.",
      {
        httpMetadata: { contentType: "text/markdown" },
        customMetadata: { category: "r2" },
      },
    );
    stage = "r2-search-create";
    const r2Instance = await this.env.SEARCH.create({
      id: "r2-docs",
      type: "r2",
      source: "p5-r2-source",
      source_params: {
        prefix: "docs/",
        include_items: ["**/*.md", "docs/content-address"],
        exclude_items: ["**/private*"],
      },
      sync_interval: 900,
      index_method: { vector: false, keyword: true },
      indexing_options: { keyword_tokenizer: "porter" },
      chunk: true,
      chunk_size: 128,
      chunk_overlap: 0,
      custom_metadata: [{ field_name: "category", data_type: "text" }],
    });
    return Response.json({ r2Instance: await r2Instance.info() });
    }

    if (phase === "r2-status") {
    stage = "r2-search-list";
    const selected = this.env.SEARCH.get("r2-docs");
    const items = await selected.items.list({ page: 1, per_page: 10, key: "docs/r2-guide.md" });
    const item = items.result.find(entry => entry.key === "docs/r2-guide.md");
    if (!item) return Response.json({ r2Item: null });
    const selectedItem = selected.items.get(item.id);
    stage = "r2-search-info";
    const r2Item = await selectedItem.info();
    stage = "r2-search-download-open";
    const download = await selectedItem.download();
    stage = "r2-search-download-read";
    const r2Download = await new Response(download.body).text();
    return Response.json({
      r2Item,
      r2Download,
    });
    }

    if (phase === "r2-search") {
    stage = "r2-search-query";
    const r2Search = await this.env.SEARCH.get("r2-docs").search({
      query: "violet R2 source marker",
    });
    return Response.json({ r2Search });
    }

    if (phase === "r2-paused-explicit") {
    stage = "r2-pause";
    const selected = this.env.SEARCH.get("r2-docs");
    const paused = await selected.update({ paused: true });
    stage = "r2-extensionless-put";
    await this.env.SOURCE_BUCKET.put(
      "docs/content-address",
      "The extensionless indigo marker is searchable.",
      {
        httpMetadata: { contentType: "text/plain; charset=utf-8" },
        customMetadata: { category: "r2" },
      },
    );
    stage = "r2-explicit-job";
    const job = await selected.jobs.create({ description: "explicit paused sync" });
    const items = await selected.items.list({
      page: 1,
      per_page: 10,
      source: "r2:p5-r2-source",
      metadata_filter: JSON.stringify({ category: "r2" }),
      sort_by: "modified_at",
    });
    const item = items.result.find(entry => entry.key === "docs/content-address");
    if (!item) throw new Error("explicit paused sync did not index extensionless key");
    const search = await selected.search({ query: "extensionless indigo marker" });
    await selected.items.delete(item.id);
    const sourcePreserved = await this.env.SOURCE_BUCKET.get("docs/content-address");
    return Response.json({
      r2Paused: paused,
      r2ExplicitJob: job,
      r2ExplicitItem: item,
      r2ExplicitItems: items,
      r2ExplicitSearch: search,
      r2SourcePreserved: sourcePreserved === null ? null : await sourcePreserved.text(),
    });
    }

    if (phase === "direct-upload") {
    stage = "direct-upload";
    const directQueuedUpload = await this.env.DIRECT_SEARCH.items.upload(
      "direct.md",
      new Blob(["# Direct binding\n\nThe amber direct binding marker is searchable."], { type: "text/markdown" }),
    );
    return Response.json({ directQueuedUpload });
    }

    if (phase === "direct-status") {
    stage = "direct-status";
    const items = await this.env.DIRECT_SEARCH.items.list({ page: 1, per_page: 10, key: "direct.md" });
    const item = items.result.find(entry => entry.key === "direct.md");
    if (!item) throw new Error("uploaded direct.md item was not listed");
    return Response.json({ directItem: await this.env.DIRECT_SEARCH.items.get(item.id).info() });
    }

    if (phase === "direct-search") {
    stage = "direct-search";
    const directSearch = await this.env.DIRECT_SEARCH.search({ query: "amber direct binding marker" });
    const multiSearch = await this.env.SEARCH.search({
      query: "binding marker",
      ai_search_options: { instance_ids: ["docs", "direct"], retrieval: { max_num_results: 5 } },
    });
    return Response.json({ directSearch, multiSearch });
    }

    if (phase === "chat") {
    stage = "chat";
    const directChat = await this.env.DIRECT_SEARCH.chatCompletions({
      messages: [{ role: "user", content: "Summarize the direct binding marker." }],
    });
    const directChatStream = await this.env.DIRECT_SEARCH.chatCompletions({
      messages: [{ role: "user", content: "Stream a summary." }],
      stream: true,
    });
    const directChatSse = await new Response(directChatStream).text();
    const multiChat = await this.env.SEARCH.chatCompletions({
      messages: [{ role: "user", content: "Summarize binding markers." }],
      ai_search_options: { instance_ids: ["docs", "direct"] },
    });
    const multiChatStream = await this.env.SEARCH.chatCompletions({
      messages: [{ role: "user", content: "Stream binding markers." }],
      stream: true,
      ai_search_options: { instance_ids: ["docs", "direct"] },
    });
    const multiChatSse = await new Response(multiChatStream).text();
    const trash = await this.env.SEARCH.create({ id: "trash" });
    const trashInfo = await trash.info();
    await this.env.SEARCH.delete("trash");
    return Response.json({
      directChat, directChatSse, multiChat, multiChatSse, trashInfo,
    });
    }

    if (phase === "markdown-single") {
    stage = "markdown-single";
    const markdown = await this.env.AI.toMarkdown({
      name: "tenant.md",
      blob: new Blob(["# Markdown gate\n\nstock workerd"], { type: "text/markdown" }),
    });
    return Response.json({ markdown });
    }

    if (phase === "markdown-transform") {
    stage = "markdown-handle";
    const markdownService = this.env.AI.toMarkdown();
    const transformed = await markdownService.transform({
      name: "tenant.txt",
      blob: new Blob(["handle transform gate"], { type: "text/plain" }),
    });
    stage = "markdown-supported";
    const supported = await markdownService.supported();
    return Response.json({
      transformed, supported, aiGatewayLogId: this.env.AI.aiGatewayLogId,
    });
    }

    if (phase === "markdown-batch") {
    stage = "markdown-batch";
    const markdownBatch = await this.env.AI.toMarkdown([
      { name: "one.md", blob: new Blob(["# one"], { type: "text/markdown" }) },
      { name: "bad.png", blob: new Blob(["not an image"], { type: "image/png" }) },
    ]);
    return Response.json({ markdownBatch });
    }

    if (phase === "markdown-transform-batch") {
    stage = "markdown-handle-batch";
    const markdownService = this.env.AI.toMarkdown();
    const transformedBatch = await markdownService.transform([
      { name: "two.txt", blob: new Blob(["two"], { type: "text/plain" }) },
      { name: "three.md", blob: new Blob(["# three"], { type: "text/markdown" }) },
    ]);
    return Response.json({ transformedBatch });
    }
    return Response.json({ error: "unknown phase" }, { status: 404 });
    } catch (error) {
      return Response.json({ stage, error: String(error) }, { status: 599 });
    }
  }
}
"##;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p5_real_vectorize_ai_search_and_markdown_matrix() {
    let qualification = QualificationCase::from_env();
    let workerd = std::env::var_os("OPEN_COMPUTE_TEST_WORKERD")
        .map(PathBuf::from)
        .expect("OPEN_COMPUTE_TEST_WORKERD must name the verified stock runtime");
    let root = repo_root();
    let lock = root.join("packages/runtime/workerd.lock.json");
    let temporary = common::short_tempdir();
    let storage = Arc::new(
        PlatformStorage::bootstrap(
            &storage_config(&temporary.path().join("data")),
            &SystemClock,
        )
        .unwrap(),
    );
    let mock = MockS3::spawn("open-compute").await;
    let (chat_base_url, rerank_calls, chat_shutdown, chat_task) = spawn_chat_fixture().await;
    let embedding_fixture = if qualification.is_some() {
        None
    } else {
        match std::env::var(EMBEDDING_BASE_URL_ENV) {
            Ok(url) if !url.is_empty() => None,
            _ => Some(spawn_embedding_fixture().await),
        }
    };
    let ai = if qualification.is_some() {
        qualification_ai_config()
    } else {
        let embedding_base_url = embedding_fixture.as_ref().map_or_else(
            || std::env::var(EMBEDDING_BASE_URL_ENV).unwrap(),
            |(url, _, _)| url.clone(),
        );
        ai_config(&chat_base_url, &embedding_base_url, temporary.path())
    };
    let (artifacts, s3_client) = artifact_store(&mock);
    let artifact_cache = Arc::new(
        ArtifactCache::open(
            storage.data_dir().artifact_cache_dir(),
            CacheConfig::default(),
            StartupId::generate(),
        )
        .unwrap(),
    );
    let runtime = verify_runtime_binary(&lock, &workerd, Duration::from_secs(10), &Redactor::new())
        .await
        .unwrap();

    let listeners = common::TestInternalListeners::bind(storage.data_dir().runtime_dir()).await;
    let source_listener = listeners.source_listener;
    let binding_listener = listeners.binding_listener;
    let external_services = listeners.external_services;
    #[cfg(windows)]
    let mtls = listeners.mtls;
    let version_pins = VersionPins::new();
    let resource_pins = ResourcePins::new();
    let r2_config = R2Config {
        max_object_bytes: 8 * 1024 * 1024,
        max_staging_bytes: 16 * 1024 * 1024,
        operation_timeout_ms: 3_000,
        ..R2Config::default()
    };
    let r2_objects = R2ObjectStore::new(s3_client.clone());
    let r2_service = Arc::new(
        R2BindingService::new(
            storage.clone(),
            resource_pins.clone(),
            r2_objects.clone(),
            r2_config.clone(),
        )
        .unwrap(),
    );
    let binding_r2_objects = r2_objects.clone();
    let binding_r2_config = r2_config.clone();
    let (shutdown, mut source_shutdown) = tokio::sync::watch::channel(false);
    let mut binding_shutdown = shutdown.subscribe();
    let source_task = tokio::spawn({
        let source = RuntimeSource::new(
            storage.clone(),
            artifacts.clone(),
            BundleLimits::default(),
            open_compute_service::runtime_bridge::python_runtime_pin(&runtime),
        )
        .unwrap()
        .with_cache(artifact_cache.clone());

        async move {
            serve_runtime_source(source_listener, source, None, async move {
                let _ = source_shutdown.changed().await;
            })
            .await
        }
    });
    let document_parser = Arc::new(
        DocumentParserBindingService::with_executable(
            storage.clone(),
            DocumentParserConfig::default(),
            &AiConfig::default(),
            PathBuf::from(env!("CARGO_BIN_EXE_ocd")),
        )
        .unwrap(),
    );
    let parser_executable = PathBuf::from(env!("CARGO_BIN_EXE_ocd"));
    let parser_cache_root = temporary.path().join("xberg-cache");
    let tessdata = materialize_tessdata(storage.data_dir().root()).unwrap();
    if qualification.is_none() {
        let raster = parse_with_production_limits(
            &parser_executable,
            temporary.path(),
            &parser_cache_root,
            &tessdata,
            "scan.png",
            "image/png",
            raster_ocr_fixture(),
        )
        .await;
        assert_eq!(raster.format, DocumentFormat::Png);
        let scanned_pdf = parse_with_production_limits(
            &parser_executable,
            temporary.path(),
            &parser_cache_root,
            &tessdata,
            "scan.pdf",
            "application/pdf",
            std::fs::read(
                root.join("test/fixtures/document-parser/corpus/apache-tika/pdf/testOCR.pdf"),
            )
            .unwrap(),
        )
        .await;
        assert_eq!(scanned_pdf.format, DocumentFormat::Pdf);
        assert!(!scanned_pdf.markdown.trim().is_empty());
        assert!(
            !parser_cache_root.join("ocr").exists(),
            "Xberg OCR cache must remain unused"
        );
    }
    let binding_task = tokio::spawn({
        let storage = storage.clone();
        let pins = version_pins.clone();
        let resources = resource_pins.clone();
        let services = Arc::new(ServiceInvocationRegistry::new(storage.clone(), pins));
        let ai = ai.clone();
        let objects = AiSearchObjectStore::new(s3_client);
        let r2 = r2_service.clone();
        let ai_search_r2 = (binding_r2_objects, binding_r2_config);
        let parser = document_parser.clone();
        async move {
            serve_binding_backend_with_ai_search(
                binding_listener,
                storage,
                resources,
                None,
                Some(r2),
                open_compute_core::DurableObjectsConfig::default(),
                open_compute_core::QueuesConfig::default(),
                open_compute_core::WorkflowsConfig::default(),
                None,
                services,
                None,
                parser,
                ai,
                objects,
                Some(ai_search_r2),
                async move {
                    let _ = binding_shutdown.changed().await;
                },
            )
            .await
        }
    });

    let compiler = StaticConfigCompiler::new(
        runtime.clone(),
        lock,
        root.join("packages/runtime"),
        storage.data_dir().runtime_dir(),
        storage.data_dir().runtime_dir().join("ingress.sock"),
        PlatformReleaseMeta {
            version: "p5-search-gate".to_owned(),
        },
        Duration::from_secs(20),
        Redactor::new(),
    );
    let supervisor_slot = Arc::new(Mutex::new(None));
    let transport =
        WorkerdTransport::new(supervisor_slot.clone()).with_version_pins(version_pins.clone());
    let do_storage = storage
        .data_dir()
        .prepare_durable_object_storage(
            &storage.identity().instance_id.to_string(),
            runtime.version_output(),
        )
        .unwrap();
    let cache_dir =
        open_compute_service::workerd_cache::prepare_workerd_cache_dir(storage.data_dir().root())
            .unwrap();
    let kv_dirs =
        open_compute_service::workerd_kv::prepare_workerd_kv_dirs(storage.data_dir().root())
            .unwrap();
    let d1_dir =
        open_compute_service::workerd_d1::prepare_workerd_d1_dir(storage.data_dir().root())
            .unwrap();
    let assets_dir =
        open_compute_service::workerd_assets::prepare_workerd_assets_dir(storage.data_dir().root())
            .unwrap();
    let directory_services = vec![
        DirectoryServicePath::local("do-storage", &do_storage).unwrap(),
        DirectoryServicePath::cache_dir(&cache_dir).unwrap(),
        DirectoryServicePath::kv_do_storage(&kv_dirs.do_storage).unwrap(),
        DirectoryServicePath::kv_blobs(&kv_dirs.blobs).unwrap(),
        DirectoryServicePath::d1_do_storage(&d1_dir).unwrap(),
        DirectoryServicePath::assets_disk(&assets_dir).unwrap(),
    ];
    #[cfg(unix)]
    let supervisor = Arc::new(WorkerdSupervisor::new(
        WorkerdSupervisorOptions {
            runtime,
            compiler,
            config: runtime_config(),
            clock: Arc::new(SystemClock),
            jitter: Arc::new(OsJitter),
            lease_path: Some(storage.data_dir().runtime_dir().join("p5-search.lease")),
        },
        external_services,
        directory_services,
    ));
    #[cfg(windows)]
    let supervisor = Arc::new(WorkerdSupervisor::new_with_mtls(
        WorkerdSupervisorOptions {
            runtime,
            compiler,
            config: runtime_config(),
            clock: Arc::new(SystemClock),
            jitter: Arc::new(OsJitter),
            lease_path: Some(storage.data_dir().runtime_dir().join("p5-search.lease")),
        },
        external_services,
        directory_services,
        Some(open_compute_runtime::HostExtensionBrokerRegistry::new()),
        mtls,
    ));
    *supervisor_slot.lock().unwrap() = Some(supervisor.clone());
    supervisor.start();
    wait_running(&supervisor, Duration::from_secs(30)).await;

    let account = storage.identity().instance_id;
    let vectorize_id = create_vectorize(&storage, resource_pins.clone(), account);
    let search_id = create_ai_search_namespace(&storage, resource_pins.clone(), account);
    let direct_search_id =
        create_ai_search_instance(&storage, resource_pins.clone(), &ai, account, search_id);
    let r2_source_id = create_r2_bucket(&storage, &r2_objects, &r2_config, account).await;
    create_metadata_index(&storage, account, vectorize_id);
    let workers = WorkerRepository::new(storage.db());
    let worker = workers
        .create_worker(account, "p5-search", RequestId::generate(), 1, 1_000_000)
        .unwrap()
        .0;
    let controller = VersionController::new(
        &storage,
        artifacts,
        Arc::new(transport.clone()) as Arc<dyn RuntimeValidator>,
        BundleLimits::default(),
    );
    let version = deploy(
        &controller,
        version_request(
            account,
            worker.id,
            vectorize_id,
            search_id,
            direct_search_id,
            r2_source_id,
        ),
        &supervisor,
    )
    .await;
    macro_rules! request_phase {
        ($phase:expr) => {{
            let phase = $phase;
            let uri = format!("/gate?phase={phase}");
            let response = dispatch(
                &transport,
                &supervisor,
                &workers,
                account,
                worker.id,
                &version,
                &uri,
            )
            .await;
            if response.0 != 200 {
                let diagnostics = supervisor.last_diagnostics();
                supervisor.shutdown().await;
                panic!(
                    "tenant phase={phase} response status={}: {}; diagnostics={:?}",
                    response.0, response.1, diagnostics
                );
            }
            match serde_json::from_str::<serde_json::Value>(&response.1).unwrap() {
                serde_json::Value::Object(fields) => fields,
                value => panic!("tenant phase={phase} returned a non-object: {value}"),
            }
        }};
    }
    fn merge_phase_fields(
        target: &mut serde_json::Map<String, serde_json::Value>,
        phase: &str,
        fields: serde_json::Map<String, serde_json::Value>,
    ) {
        for (key, value) in fields {
            assert!(
                target.insert(key.clone(), value).is_none(),
                "tenant phase {phase} returned duplicate field {key}"
            );
        }
    }

    let mut body_fields = serde_json::Map::new();
    for phase in if qualification.is_some() {
        &["namespace-upload&qualification=1"][..]
    } else {
        &["vector", "namespace-upload", "r2-create"][..]
    } {
        merge_phase_fields(&mut body_fields, phase, request_phase!(phase));
    }
    let namespace_started = Instant::now();
    let namespace_item = loop {
        let fields = request_phase!("namespace-status");
        let status = fields["item"]["status"].as_str();
        if matches!(status, Some("completed" | "error" | "skipped" | "outdated")) {
            break fields;
        }
        if namespace_started.elapsed() >= Duration::from_secs(60) {
            panic!("namespace item did not reach a terminal state: {fields:?}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    merge_phase_fields(&mut body_fields, "namespace-status", namespace_item);
    if let Some(case) = qualification {
        let model = case.rerank_model().unwrap_or_default();
        let search = request_phase!(&format!("qualification-search&model={model}"));
        let result = &search["qualificationSearch"];
        assert_eq!(result["query_kind"], "text");
        let chunks = result["chunks"].as_array().expect("qualification chunks");
        assert!(!chunks.is_empty());
        assert!(chunks.iter().any(|chunk| {
            chunk["text"]
                .as_str()
                .is_some_and(|text| text.contains("cobalt retrieval marker"))
        }));
        assert_eq!(
            chunks[0]["scoring_details"]["reranking_score"].is_number(),
            case.rerank_model().is_some()
        );
        let chat = request_phase!(&format!("qualification-chat&model={model}"));
        assert!(
            chat["qualificationChat"]["choices"][0]["message"]["content"]
                .as_str()
                .is_some_and(|content| !content.trim().is_empty())
        );

        supervisor.shutdown().await;
        assert_eq!(supervisor.owner_registry_len(), 0);
        let _ = shutdown.send(true);
        source_task.await.unwrap().unwrap();
        binding_task.await.unwrap().unwrap();
        let _ = chat_shutdown.send(());
        chat_task.await.unwrap();
        return;
    }
    let r2_started = Instant::now();
    let r2_item = loop {
        let fields = request_phase!("r2-status");
        let status = fields["r2Item"]["status"].as_str();
        if matches!(status, Some("completed" | "error" | "skipped" | "outdated")) {
            break fields;
        }
        assert!(
            r2_started.elapsed() < Duration::from_secs(60),
            "R2 source item did not reach a terminal state: {fields:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    merge_phase_fields(&mut body_fields, "r2-status", r2_item);
    merge_phase_fields(&mut body_fields, "r2-search", request_phase!("r2-search"));
    merge_phase_fields(
        &mut body_fields,
        "r2-paused-explicit",
        request_phase!("r2-paused-explicit"),
    );
    merge_phase_fields(
        &mut body_fields,
        "namespace-retrieval",
        request_phase!("namespace-retrieval"),
    );
    assert_eq!(rerank_calls.load(Ordering::SeqCst), 0);
    merge_phase_fields(
        &mut body_fields,
        "namespace-rerank",
        request_phase!("namespace-rerank"),
    );
    assert_eq!(rerank_calls.load(Ordering::SeqCst), 2);
    for phase in ["namespace-management"] {
        merge_phase_fields(&mut body_fields, phase, request_phase!(phase));
    }
    let sync_started = Instant::now();
    let synced_item = loop {
        let fields = request_phase!("namespace-sync-status");
        let status = fields["syncedTerminal"]["status"].as_str();
        if matches!(status, Some("completed" | "error" | "skipped" | "outdated")) {
            break fields;
        }
        assert!(
            sync_started.elapsed() < Duration::from_secs(60),
            "namespace sync did not reach a terminal state"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    merge_phase_fields(&mut body_fields, "namespace-sync-status", synced_item);
    for phase in ["namespace-jobs", "direct-upload"] {
        merge_phase_fields(&mut body_fields, phase, request_phase!(phase));
    }
    let direct_started = Instant::now();
    let direct_item = loop {
        let fields = request_phase!("direct-status");
        let status = fields["directItem"]["status"].as_str();
        if matches!(status, Some("completed" | "error" | "skipped" | "outdated")) {
            break fields;
        }
        assert!(
            direct_started.elapsed() < Duration::from_secs(60),
            "direct item did not reach a terminal state"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    merge_phase_fields(&mut body_fields, "direct-status", direct_item);
    for phase in [
        "direct-search",
        "chat",
        "markdown-single",
        "markdown-transform",
        "markdown-batch",
        "markdown-transform-batch",
    ] {
        merge_phase_fields(&mut body_fields, phase, request_phase!(phase));
    }
    let body = serde_json::Value::Object(body_fields);
    assert!(body["mutation"]["mutationId"].as_str().is_some());
    assert_eq!(body["description"]["dimensions"], 32);
    assert_eq!(body["description"]["vectorCount"], 2);
    assert_eq!(body["matches"]["count"], 1);
    assert_eq!(body["matches"]["matches"][0]["id"], "recent");
    assert_eq!(body["matches"]["matches"][0]["metadata"]["year"], 2026);
    assert_eq!(body["rejectedDimension"], true);
    assert_eq!(body["fetched"].as_array().unwrap().len(), 1);
    assert_eq!(body["byId"]["matches"][0]["id"], "recent");
    assert!(body["upsert"]["mutationId"].as_str().is_some());
    assert_eq!(body["updated"][0]["values"][2], 1.0);
    assert!(body["deletion"]["mutationId"].as_str().is_some());
    assert!(body["deleted"].as_array().unwrap().is_empty());
    assert_eq!(body["queuedUpload"]["status"], "queued");
    assert_eq!(body["item"]["status"], "completed");
    assert_eq!(body["r2Instance"]["type"], "r2");
    assert_eq!(body["r2Instance"]["source"], "p5-r2-source");
    assert_eq!(body["r2Item"]["status"], "completed");
    assert_eq!(body["r2Item"]["source_id"], "r2:p5-r2-source");
    assert_eq!(body["r2Item"]["metadata"]["category"], "r2");
    assert!(
        body["r2Download"]
            .as_str()
            .is_some_and(|text| text.contains("violet R2 source marker"))
    );
    assert!(
        body["r2Search"]["chunks"]
            .as_array()
            .is_some_and(|chunks| chunks.iter().any(|chunk| chunk["text"]
                .as_str()
                .is_some_and(|text| text.contains("violet R2 source marker"))))
    );
    assert_eq!(body["r2Paused"]["paused"], true);
    assert_eq!(body["r2ExplicitJob"]["source"], "user");
    assert_eq!(body["r2ExplicitItem"]["status"], "completed");
    assert_eq!(body["r2ExplicitItem"]["source_id"], "r2:p5-r2-source");
    assert_eq!(body["r2ExplicitItems"]["result_info"]["total_count"], 2);
    assert!(
        body["r2ExplicitSearch"]["chunks"]
            .as_array()
            .is_some_and(|chunks| chunks.iter().any(|chunk| chunk["text"]
                .as_str()
                .is_some_and(|text| text.contains("extensionless indigo marker"))))
    );
    assert_eq!(
        body["r2SourcePreserved"],
        "The extensionless indigo marker is searchable."
    );
    assert!(
        body["retrieval"]["chunks"]
            .as_array()
            .is_some_and(|chunks| chunks.iter().any(|chunk| chunk["text"]
                .as_str()
                .is_some_and(|text| text.contains("cobalt retrieval marker"))))
    );
    for protocol in ["cohere", "generic"] {
        assert_eq!(body[protocol]["query_kind"], "text");
        let chunks = body[protocol]["chunks"].as_array().unwrap();
        assert!(!chunks.is_empty());
        let threshold = if protocol == "cohere" { 0.8 } else { 0.4 };
        assert!(chunks.iter().all(|chunk| {
            chunk["score"]
                .as_f64()
                .is_some_and(|score| score >= threshold)
                && chunk["scoring_details"]["reranking_score"] == chunk["score"]
        }));
        if protocol == "generic" {
            assert!(chunks.iter().any(|chunk| {
                chunk["score"]
                    .as_f64()
                    .is_some_and(|score| (0.4..0.8).contains(&score))
            }));
        }
    }
    assert!(
        body["listedInstances"]["result"]
            .as_array()
            .is_some_and(|instances| instances.iter().any(|instance| instance["id"] == "docs"))
    );
    assert_eq!(body["instanceInfo"]["id"], "docs");
    assert_eq!(body["instanceInfo"]["status"], "ready");
    assert!(
        body["instanceStats"]["completed"]
            .as_u64()
            .unwrap_or_default()
            >= 1
    );
    assert_eq!(body["updatedInstance"]["metadata"]["gate"], "updated");
    assert!(
        body["items"]["result"]
            .as_array()
            .is_some_and(|items| items.iter().any(|entry| entry["id"] == body["item"]["id"]))
    );
    assert_eq!(body["selectedItemInfo"]["id"], body["item"]["id"]);
    assert_eq!(body["itemDownload"]["filename"], "guide.md");
    assert_eq!(
        body["itemDownload"]["size"].as_u64(),
        Some(body["downloadedText"].as_str().unwrap().len() as u64)
    );
    assert!(
        body["downloadedText"]
            .as_str()
            .is_some_and(|text| text.contains("cobalt retrieval marker"))
    );
    assert!(body["itemLogs"]["result"].is_array());
    assert!(
        body["itemChunks"]["result"]
            .as_array()
            .is_some_and(|chunks| chunks.iter().any(|chunk| {
                chunk["item"]["key"] == "guide.md"
                    && chunk["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("cobalt retrieval marker"))
            }))
    );
    assert!(matches!(
        body["syncedTerminal"]["status"].as_str(),
        Some("completed" | "skipped")
    ));
    assert!(body["queuedItem"]["id"].as_str().is_some());
    assert_eq!(body["jobCreated"]["id"], body["jobInfo"]["id"]);
    assert_eq!(body["jobCreated"]["id"], body["jobCancelled"]["id"]);
    assert!(body["jobLogs"]["result"].is_array());
    assert!(
        body["jobs"]["result"]
            .as_array()
            .is_some_and(|jobs| jobs.iter().any(|job| job["id"] == body["jobCreated"]["id"]))
    );
    assert_eq!(body["directQueuedUpload"]["status"], "queued");
    assert_eq!(body["directItem"]["status"], "completed");
    assert!(
        body["directSearch"]["chunks"]
            .as_array()
            .is_some_and(|chunks| chunks.iter().any(|chunk| chunk["text"]
                .as_str()
                .is_some_and(|text| text.contains("amber direct binding marker"))))
    );
    assert!(
        body["multiSearch"]["chunks"]
            .as_array()
            .is_some_and(|chunks| chunks.iter().all(|chunk| chunk["instance_id"]
                .as_str()
                .is_some_and(|id| id == "docs" || id == "direct")))
    );
    assert_eq!(
        body["directChat"]["choices"][0]["message"]["content"],
        "answer"
    );
    assert_eq!(
        body["multiChat"]["choices"][0]["message"]["content"],
        "answer"
    );
    for stream in ["directChatSse", "multiChatSse"] {
        let sse = body[stream].as_str().unwrap();
        assert!(sse.starts_with("event: chunks\ndata: "));
        assert!(sse.contains("hel"));
        assert!(sse.contains("lo"));
        assert!(sse.ends_with("data: [DONE]\n\n"));
    }
    assert_eq!(body["trashInfo"]["id"], "trash");
    assert!(body["aiGatewayLogId"].is_null());
    assert_eq!(body["markdown"]["format"], "markdown");
    assert!(
        body["markdown"]["data"]
            .as_str()
            .is_some_and(|text| text.contains("Markdown gate"))
    );
    assert_eq!(body["transformed"]["format"], "markdown");
    assert!(
        body["transformed"]["data"]
            .as_str()
            .is_some_and(|text| text.contains("handle transform gate"))
    );
    assert_eq!(body["markdownBatch"].as_array().unwrap().len(), 2);
    assert_eq!(body["markdownBatch"][0]["format"], "markdown");
    assert_eq!(body["markdownBatch"][1]["format"], "error");
    assert_eq!(body["transformedBatch"].as_array().unwrap().len(), 2);
    assert!(
        body["transformedBatch"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["format"] == "markdown")
    );
    assert!(
        body["supported"]
            .as_array()
            .is_some_and(|formats| formats.iter().any(|format| format["extension"] == ".pdf"))
    );

    supervisor.shutdown().await;
    assert_eq!(supervisor.owner_registry_len(), 0);
    let _ = shutdown.send(true);
    source_task.await.unwrap().unwrap();
    binding_task.await.unwrap().unwrap();
    let _ = chat_shutdown.send(());
    chat_task.await.unwrap();
    if let Some((_, embedding_shutdown, embedding_task)) = embedding_fixture {
        let _ = embedding_shutdown.send(());
        embedding_task.await.unwrap();
    }
}
