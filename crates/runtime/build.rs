//! Build the mandatory, target-specific offline runtime payload.

#[path = "src/lock_schema.rs"]
mod lock_schema;

use flate2::read::GzDecoder;
use lock_schema::{ParsedRuntimeLock, ParsedRuntimeTarget};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::env;
use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

const MAX_ARCHIVE: u64 = 64 * 1024 * 1024;
const MAX_BINARY: u64 = 256 * 1024 * 1024;
const MAX_CADDY_BINARY: u64 = 128 * 1024 * 1024;
const MAX_PYODIDE_ARCHIVE: u64 = 16 * 1024 * 1024;
const MAX_PYODIDE_BUNDLE: u64 = 32 * 1024 * 1024;

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-env-changed=OPEN_COMPUTE_BUILD_WORKERD_ARCHIVE");
    println!("cargo:rerun-if-env-changed=OPEN_COMPUTE_BUILD_CADDY");
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?).join("../..");
    let target = build_target()?;
    let lock_bytes = tracked(&root.join("packages/runtime/workerd.lock.json"))?;
    let lock = lock_schema::parse_lock_bytes(&lock_bytes)?;
    let selected = lock
        .targets
        .get(target)
        .ok_or("workerd lock does not include the current build target")?;
    let caddy_lock_bytes = tracked(&root.join("packages/runtime/caddy.lock.json"))?;
    let caddy_lock: serde_json::Value = serde_json::from_slice(&caddy_lock_bytes)?;
    let (caddy, caddy_hash) = verified_caddy(&caddy_lock["targets"][target])?;
    let (archive, archive_hash) = verified_archive(selected)?;
    let (pyodide_archive, pyodide_archive_hash) = verified_pyodide_archive(&root, &lock)?;
    let catalog = verified_compatibility_catalog(&root, &lock)?;
    let assets = runtime_assets(&root, lock_bytes, caddy_lock_bytes, catalog)?;
    let payload_hash = payload_digest(
        target,
        &archive_hash,
        &pyodide_archive_hash,
        &caddy_hash,
        &assets,
    );
    let assets_hash = assets_digest(&assets);
    write_payload(
        archive,
        pyodide_archive,
        caddy,
        &assets,
        &lock,
        target,
        &payload_hash,
        &assets_hash,
    )
}

fn verified_caddy(selected: &serde_json::Value) -> Result<(Vec<u8>, String), Box<dyn Error>> {
    let path = PathBuf::from(
        env::var_os("OPEN_COMPUTE_BUILD_CADDY")
            .ok_or("OPEN_COMPUTE_BUILD_CADDY must select an explicitly prepared release binary")?,
    );
    if !path.is_absolute() {
        return Err("OPEN_COMPUTE_BUILD_CADDY must be absolute".into());
    }
    println!("cargo:rerun-if-changed={}", path.display());
    if !fs::symlink_metadata(&path)?.is_file() {
        return Err("prepared Caddy must be a regular file".into());
    }
    let binary = read_bounded(&path, MAX_CADDY_BINARY)?;
    let hash = hex::encode(Sha256::digest(&binary));
    if selected["binarySha256"].as_str() != Some(&hash) {
        return Err("prepared Caddy does not match the formal pin".into());
    }
    Ok((binary, hash))
}

fn build_target() -> Result<&'static str, Box<dyn Error>> {
    let target = match env::var("TARGET")?.as_str() {
        "aarch64-apple-darwin" => "darwin-arm64",
        "x86_64-apple-darwin" => "darwin-x64",
        "aarch64-unknown-linux-gnu" => "linux-arm64",
        "x86_64-unknown-linux-gnu" => "linux-x64",
        "x86_64-pc-windows-msvc" => "windows-x64",
        _ => return Err("unsupported embedded workerd build target".into()),
    };
    Ok(target)
}

fn verified_archive(selected: &ParsedRuntimeTarget) -> Result<(Vec<u8>, String), Box<dyn Error>> {
    let archive_path = PathBuf::from(env::var_os("OPEN_COMPUTE_BUILD_WORKERD_ARCHIVE").ok_or(
        "OPEN_COMPUTE_BUILD_WORKERD_ARCHIVE must select an explicitly prepared release archive",
    )?);
    if !archive_path.is_absolute() {
        return Err("OPEN_COMPUTE_BUILD_WORKERD_ARCHIVE must be absolute".into());
    }
    if !fs::symlink_metadata(&archive_path)
        .map_err(|_| "prepared workerd archive is unavailable")?
        .is_file()
    {
        return Err("the pinned build archive must be a regular file".into());
    }
    println!("cargo:rerun-if-changed={}", archive_path.display());
    let archive = read_bounded(&archive_path, MAX_ARCHIVE)?;
    let archive_hash = hex::encode(Sha256::digest(&archive));
    if selected.archive_sha256 != archive_hash {
        return Err("archive SHA-256 does not match the build target's formal pin".into());
    }
    verify_archive_binary(&archive, selected)?;
    Ok((archive, archive_hash))
}

fn verify_archive_binary(
    archive: &[u8],
    selected: &ParsedRuntimeTarget,
) -> Result<(), Box<dyn Error>> {
    let mut decoder = GzDecoder::new(archive).take(MAX_BINARY + 1);
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut chunk = [0u8; 65536];
    loop {
        let count = decoder.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        size += count as u64;
        hasher.update(&chunk[..count]);
    }
    if size > MAX_BINARY || selected.binary_sha256 != hex::encode(hasher.finalize()) {
        return Err(
            "decompressed workerd exceeds its bound or does not match the formal pin".into(),
        );
    }

    Ok(())
}

fn verified_pyodide_archive(
    root: &Path,
    lock: &ParsedRuntimeLock,
) -> Result<(Vec<u8>, String), Box<dyn Error>> {
    let pin = &lock.pyodide_bundle;
    let archive_path = root.join("share/pyodide").join(&pin.archive_name);
    if !fs::symlink_metadata(&archive_path)?.is_file() {
        return Err("the pinned Pyodide archive must be a regular file".into());
    }
    println!("cargo:rerun-if-changed={}", archive_path.display());
    let archive = read_bounded(&archive_path, MAX_PYODIDE_ARCHIVE)?;
    let archive_hash = hex::encode(Sha256::digest(&archive));
    if pin.archive_sha256 != archive_hash {
        return Err("Pyodide archive SHA-256 does not match the formal pin".into());
    }
    let mut decoder = GzDecoder::new(archive.as_slice()).take(MAX_PYODIDE_BUNDLE + 1);
    let mut bundle = Vec::new();
    decoder.read_to_end(&mut bundle)?;
    if bundle.len() as u64 > MAX_PYODIDE_BUNDLE
        || pin.bundle_sha256 != hex::encode(Sha256::digest(&bundle))
    {
        return Err(
            "decompressed Pyodide bundle exceeds its bound or does not match the formal pin".into(),
        );
    }
    Ok((archive, archive_hash))
}

fn runtime_assets(
    root: &Path,
    lock_bytes: Vec<u8>,
    caddy_lock_bytes: Vec<u8>,
    compatibility_catalog: Vec<u8>,
) -> Result<BTreeMap<String, Vec<u8>>, Box<dyn Error>> {
    let mut assets = BTreeMap::new();
    assets.insert("runtime/workerd.lock.json".to_owned(), lock_bytes);
    assets.insert("runtime/caddy.lock.json".to_owned(), caddy_lock_bytes);
    assets.insert(
        "runtime/compatibility-catalog.json".to_owned(),
        compatibility_catalog,
    );
    assets.insert(
        "runtime/config.capnp".to_owned(),
        tracked(&root.join("packages/runtime/config.capnp"))?,
    );
    collect(&root.join("packages"), "runtime/dist", &mut assets)?;
    verify_manifest(root, &assets)?;

    Ok(assets)
}

fn verified_compatibility_catalog(
    root: &Path,
    lock: &ParsedRuntimeLock,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let pin = &lock.compatibility_catalog;
    let expected = pin.sha256.as_str();
    let path = root
        .join(".temp/workerd-build/compatibility-catalog")
        .join(expected)
        .join("compatibility-catalog.json");
    println!("cargo:rerun-if-changed={}", path.display());
    let bytes = read_bounded(&path, 1024 * 1024)
        .map_err(|_| "run bun run build to prepare the workerd compatibility catalog")?;
    if hex::encode(Sha256::digest(&bytes)) != expected {
        return Err("compatibility catalog SHA-256 does not match the formal pin".into());
    }
    let catalog: serde_json::Value = serde_json::from_slice(&bytes)?;
    if catalog["schemaVersion"] != serde_json::json!(pin.schema_version)
        || catalog["validation"] != "code_version"
        || catalog["binaryMaximumDate"] != lock.binary_maximum_compatibility_date.as_str()
        || catalog["futureDatesAllowed"] != false
        || !catalog["features"].is_array()
    {
        return Err("compatibility catalog does not match the formal pin".into());
    }
    Ok(bytes)
}

fn payload_digest(
    target: &str,
    archive_hash: &str,
    pyodide_archive_hash: &str,
    caddy_hash: &str,
    assets: &BTreeMap<String, Vec<u8>>,
) -> String {
    let mut digest = Sha256::new();
    digest.update(b"open-compute/embedded-runtime/v1\0");
    put(&mut digest, target.as_bytes());
    put(&mut digest, archive_hash.as_bytes());
    put(&mut digest, pyodide_archive_hash.as_bytes());
    put(&mut digest, caddy_hash.as_bytes());
    for (name, bytes) in assets {
        put(&mut digest, name.as_bytes());
        put(&mut digest, bytes);
    }
    hex::encode(digest.finalize())
}

fn assets_digest(assets: &BTreeMap<String, Vec<u8>>) -> String {
    let mut assets_digest = Sha256::new();
    assets_digest.update(b"open-compute/runtime-assets/v1\0");
    put(&mut assets_digest, &assets["runtime/config.capnp"]);
    let workers: Vec<_> = assets
        .iter()
        .filter(|(path, _)| {
            path.starts_with("runtime/dist/") && path.as_str() != "runtime/dist/manifest.json"
        })
        .collect();
    assets_digest.update((workers.len() as u64).to_be_bytes());
    for (name, bytes) in workers {
        put(
            &mut assets_digest,
            name.trim_start_matches("runtime/").as_bytes(),
        );
        put(&mut assets_digest, bytes);
    }
    hex::encode(assets_digest.finalize())
}

fn write_payload(
    archive: Vec<u8>,
    pyodide_archive: Vec<u8>,
    caddy: Vec<u8>,
    assets: &BTreeMap<String, Vec<u8>>,
    lock: &ParsedRuntimeLock,
    target: &str,
    payload_hash: &str,
    assets_hash: &str,
) -> Result<(), Box<dyn Error>> {
    let out = PathBuf::from(env::var("OUT_DIR")?);
    // Copy exactly the bytes verified above; include_bytes must not reread mutable build inputs.
    fs::write(out.join("workerd.gz"), archive)?;
    fs::write(out.join("pyodide.gz"), pyodide_archive)?;
    fs::write(out.join("caddy"), caddy)?;
    let mut source = format!(
        "pub(super) static ARCHIVE: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/workerd.gz\"));\n\
         pub(super) static PYODIDE_ARCHIVE: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/pyodide.gz\"));\n\
         pub(super) static CADDY: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/caddy\"));\n\
         pub(super) const TARGET: &str = {target:?};\n\
         pub(super) const PAYLOAD_SHA256: &str = {payload_hash:?};\n\
         pub(super) const ASSETS_SHA256: &str = {assets_hash:?};\n\
         pub(super) const LOCK_SCHEMA_VERSION: u32 = {schema_version};\n\
         pub(super) const LOCK_RELEASE: &str = {release:?};\n\
         pub(super) const LOCK_REVISION: &str = {revision:?};\n\
         pub(super) const LOCK_SOURCE_REPOSITORY: &str = {source_repo:?};\n\
         pub(super) const LOCK_SOURCE_UPSTREAM_BASE: &str = {upstream_base:?};\n\
         pub(super) const LOCK_EXPECTED_VERSION_OUTPUT: &str = {expected_version:?};\n\
         pub(super) const LOCK_SYSTEM_COMPATIBILITY_DATE: &str = {sys_date:?};\n\
         pub(super) const LOCK_BINARY_MAXIMUM_COMPATIBILITY_DATE: &str = {max_date:?};\n\
         pub(super) const LOCK_COMPAT_CATALOG_SCHEMA_VERSION: u32 = {cat_schema};\n\
         pub(super) const LOCK_COMPAT_CATALOG_SHA256: &str = {cat_sha:?};\n\
         pub(super) const LOCK_PYODIDE_VERSION: &str = {pyo_ver:?};\n\
         pub(super) const LOCK_PYODIDE_FILE_NAME: &str = {pyo_file:?};\n\
         pub(super) const LOCK_PYODIDE_ARCHIVE_NAME: &str = {pyo_arch:?};\n\
         pub(super) const LOCK_PYODIDE_ARCHIVE_SHA256: &str = {pyo_arch_sha:?};\n\
         pub(super) const LOCK_PYODIDE_BUNDLE_SHA256: &str = {pyo_bundle_sha:?};\n\
         pub(super) const LOCK_WORKERS_TYPES_VERSION: &str = {wt_ver:?};\n\
         pub(super) const LOCK_WORKERS_TYPES_GIT_HEAD: &str = {wt_head:?};\n\
         pub(super) const LOCK_WORKERS_TYPES_PACKAGE_SHA256: &str = {wt_pkg_sha:?};\n\
         pub(super) const LOCK_WORKERS_TYPES_AST_SHA256: &str = {wt_ast_sha:?};\n\
         pub(super) const LOCK_WORKERS_SDK_REVISION: &str = {ws_rev:?};\n\
         pub(super) const LOCK_WORKERS_SDK_CF_VERSION: &str = {ws_cf:?};\n\
         pub(super) const LOCK_WORKERS_SDK_VITE_PLUGIN_VERSION: &str = {ws_vite:?};\n",
        schema_version = lock.schema_version,
        release = lock.release,
        revision = lock.revision,
        source_repo = lock.source.repository,
        upstream_base = lock.source.upstream_base,
        expected_version = lock.expected_version_output,
        sys_date = lock.system_compatibility_date,
        max_date = lock.binary_maximum_compatibility_date,
        cat_schema = lock.compatibility_catalog.schema_version,
        cat_sha = lock.compatibility_catalog.sha256,
        pyo_ver = lock.pyodide_bundle.version,
        pyo_file = lock.pyodide_bundle.file_name,
        pyo_arch = lock.pyodide_bundle.archive_name,
        pyo_arch_sha = lock.pyodide_bundle.archive_sha256,
        pyo_bundle_sha = lock.pyodide_bundle.bundle_sha256,
        wt_ver = lock.workers_types.version,
        wt_head = lock.workers_types.git_head,
        wt_pkg_sha = lock.workers_types.package_sha256,
        wt_ast_sha = lock.workers_types.ast_sha256,
        ws_rev = lock.workers_sdk.revision,
        ws_cf = lock.workers_sdk.cf_version,
        ws_vite = lock.workers_sdk.vite_plugin_version,
    );
    source.push_str("pub(super) const LOCK_SYSTEM_COMPATIBILITY_FLAGS: &[&str] = &[\n");
    for flag in &lock.system_compatibility_flags {
        writeln!(&mut source, "    {flag:?},")?;
    }
    source.push_str("];\n");
    source.push_str("pub(super) const LOCK_PROCESS_FLAGS: &[&str] = &[\n");
    for flag in &lock.process_flags {
        writeln!(&mut source, "    {flag:?},")?;
    }
    source.push_str("];\n");
    source.push_str("pub(super) const LOCK_SOURCE_BUILD_INPUTS: &[(&str, &str)] = &[\n");
    for (key, value) in &lock.source.build_inputs {
        writeln!(&mut source, "    ({key:?}, {value:?}),")?;
    }
    source.push_str("];\n");
    source.push_str("pub(super) const LOCK_TARGETS: &[(&str, &str, &str, &str, &str)] = &[\n");
    for (name, item) in &lock.targets {
        writeln!(
            &mut source,
            "    ({name:?}, {:?}, {:?}, {:?}, {:?}),",
            item.archive_name, item.archive_url, item.archive_sha256, item.binary_sha256
        )?;
    }
    source.push_str("];\n");
    source.push_str("pub(super) static FILES: &[(&str, &[u8])] = &[\n");
    for (index, (name, bytes)) in assets.iter().enumerate() {
        fs::write(out.join(format!("asset-{index}")), bytes)?;
        writeln!(
            &mut source,
            "    ({name:?}, include_bytes!(concat!(env!(\"OUT_DIR\"), \"/asset-{index}\"))),"
        )?;
    }
    source.push_str("];\n");
    fs::write(out.join("embedded_payload.rs"), source)?;
    Ok(())
}

fn put(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err("embedded build input exceeds its size bound".into());
    }
    Ok(bytes)
}

fn tracked(path: &Path) -> Result<Vec<u8>, Box<dyn Error>> {
    println!("cargo:rerun-if-changed={}", path.display());
    if !fs::symlink_metadata(path)?.is_file() {
        return Err("embedded asset must be a regular file, not a symlink".into());
    }
    read_bounded(path, 1024 * 1024)
}

fn collect(
    root: &Path,
    relative: &str,
    assets: &mut BTreeMap<String, Vec<u8>>,
) -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed={}", root.join(relative).display());
    if !fs::symlink_metadata(root.join(relative))?.is_dir() {
        return Err("runtime asset/source directory must be a regular directory".into());
    }
    for entry in fs::read_dir(root.join(relative))? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "asset path is not UTF-8")?;
        let path = format!("{relative}/{name}");
        if entry.file_type()?.is_dir() {
            collect(root, &path, assets)?;
        } else {
            assets.insert(path.clone(), tracked(&root.join(path))?);
        }
    }
    if assets.len() > 4096 || assets.values().map(Vec::len).sum::<usize>() > 8 * 1024 * 1024 {
        return Err("embedded assets exceed their size/count bounds".into());
    }
    Ok(())
}

fn verify_manifest(root: &Path, assets: &BTreeMap<String, Vec<u8>>) -> Result<(), Box<dyn Error>> {
    let manifest: serde_json::Value = serde_json::from_slice(
        assets
            .get("runtime/dist/manifest.json")
            .ok_or("runtime assets are missing; run bun run build before Cargo")?,
    )?;
    let mut inputs = BTreeMap::new();
    collect(root, "packages/runtime/src", &mut inputs)?;
    collect(root, "packages/browser-actions/src", &mut inputs)?;
    for name in [
        "bun.lock",
        "third_party/workerd/src/cloudflare/workers.ts",
        "third_party/workerd/src/cloudflare/workflows.ts",
        "third_party/workerd/src/node/async_hooks.ts",
        "package.json",
        "tsconfig.json",
        "packages/browser-actions/package.json",
        "packages/browser-actions/tsconfig.json",
        "packages/runtime/build.ts",
        "packages/runtime/package.json",
        "packages/runtime/tsconfig.json",
        "packages/runtime/tsconfig.build.json",
    ] {
        inputs.insert(name.to_owned(), tracked(&root.join(name))?);
    }
    let expected_inputs = manifest["inputs"]
        .as_object()
        .ok_or("missing runtime build inputs")?;
    if inputs.len() != expected_inputs.len()
        || inputs.iter().any(|(name, bytes)| {
            expected_inputs
                .get(name)
                .and_then(serde_json::Value::as_str)
                != Some(hex::encode(Sha256::digest(bytes)).as_str())
        })
    {
        return Err(
            "runtime assets are stale for the current sources/toolchain; run bun run build".into(),
        );
    }
    let sources = manifest["sources"]
        .as_object()
        .ok_or("invalid runtime manifest")?;
    if manifest["schemaVersion"] != 1 || sources.len() + 5 != assets.len() {
        return Err("runtime manifest does not cover the exact embedded file set".into());
    }
    for (name, expected) in sources {
        let bytes = assets
            .get(&format!("runtime/dist/{name}"))
            .ok_or("runtime manifest source is missing")?;
        if expected.as_str() != Some(&hex::encode(Sha256::digest(bytes))) {
            return Err("generated runtime does not match its manifest; run bun run build".into());
        }
    }
    Ok(())
}
