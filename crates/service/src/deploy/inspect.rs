//! Read-only static project inspection for P29.1 `DeployPlan`.
//!
//! NEVER executes untrusted config files, install hooks, or build scripts.
//! Dynamic JavaScript/TypeScript expressions in `cloudflare.config.ts` are explicitly
//! recorded in `unresolved_fields` and never guessed.

use open_compute_core::{ErrorCode, PlatformError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

const MAX_CONFIG_BYTES: u64 = 512 * 1024;
const MAX_MIGRATION_FILES: usize = 256;

/// Detected Worker project language.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeployLanguage {
    Javascript,
    Typescript,
    Rust,
    Python,
    AssetsOnly,
    Unknown,
}

/// Statically declared binding extracted from `cloudflare.config.ts`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaticBindingDecl {
    pub binding_name: String,
    pub kind: String,
    pub resource_name: String,
    pub existing_id: Option<String>,
    pub migrations_dir: Option<String>,
    pub class_name: Option<String>,
    pub script_name: Option<String>,
    pub workflow_name: Option<String>,
    pub index_name: Option<String>,
    pub resolved: bool,
}

/// Statically inspected project metadata (zero code execution).
#[derive(Clone, Debug, Default)]
pub struct StaticProjectInspection {
    pub has_cloudflare_config: bool,
    pub legacy_wrangler_files: Vec<String>,
    pub script_name: Option<String>,
    pub main_entry: Option<String>,
    pub compatibility_date: Option<String>,
    pub compatibility_flags: Vec<String>,
    pub assets_directory: Option<String>,
    pub assets_binding: Option<String>,
    pub assets_html_handling: Option<String>,
    pub assets_not_found_handling: Option<String>,
    pub assets_run_worker_first: Option<serde_json::Value>,
    pub assets_has_unsupported_config: bool,
    pub has_build_command: bool,
    pub build_command: Option<String>,
    pub has_package_json: bool,
    pub has_package_build_script: bool,
    pub has_cargo_toml: bool,
    pub has_pyproject_toml: bool,
    pub language: Option<DeployLanguage>,
    pub bindings: Vec<StaticBindingDecl>,
    pub plain_vars: BTreeMap<String, String>,
    pub secret_names: Vec<String>,
    pub unresolved_fields: Vec<String>,
    pub d1_migrations: Vec<StaticD1MigrationDecl>,
    pub warnings: Vec<String>,
}

/// Statically discovered SQL migration files for a D1 database binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaticD1MigrationDecl {
    pub database_name: String,
    pub binding_name: String,
    pub migrations_dir: String,
    pub migration_files: Vec<String>,
}

/// Perform strict read-only static inspection of a checked-out project directory.
pub fn inspect_project_static(
    project_dir: &Path,
) -> Result<StaticProjectInspection, PlatformError> {
    if !project_dir.is_dir() {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "project directory does not exist",
        ));
    }

    let mut result = StaticProjectInspection {
        has_cloudflare_config: project_dir.join("cloudflare.config.ts").is_file(),
        has_package_json: project_dir.join("package.json").is_file(),
        has_cargo_toml: project_dir.join("Cargo.toml").is_file(),
        has_pyproject_toml: project_dir.join("pyproject.toml").is_file(),
        ..StaticProjectInspection::default()
    };

    for legacy in ["wrangler.json", "wrangler.jsonc", "wrangler.toml"] {
        if project_dir.join(legacy).is_file() {
            result.legacy_wrangler_files.push(legacy.to_owned());
        }
    }

    if result.has_cloudflare_config {
        let config_path = project_dir.join("cloudflare.config.ts");
        let text = read_bounded_utf8(&config_path, MAX_CONFIG_BYTES)?;
        parse_cloudflare_config_static(&text, &mut result);
    }

    if result.has_package_json
        && let Ok(text) = read_bounded_utf8(&project_dir.join("package.json"), MAX_CONFIG_BYTES)
        && let Ok(pkg) = serde_json::from_str::<serde_json::Value>(&text)
    {
        if result.script_name.is_none()
            && let Some(name) = pkg.get("name").and_then(serde_json::Value::as_str)
        {
            let sanitized = sanitize_worker_name(name);
            if !sanitized.is_empty() {
                result.script_name = Some(sanitized);
            }
        }
        if pkg
            .pointer("/scripts/build")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|script| !script.trim().is_empty())
        {
            result.has_package_build_script = true;
        }
    }

    // Collect secret names ONLY (never values!) from example files.
    let mut secret_set: BTreeSet<String> = result.secret_names.iter().cloned().collect();
    for env_example in [".dev.vars.example", ".env.example"] {
        let path = project_dir.join(env_example);
        if path.is_file()
            && let Ok(text) = read_bounded_utf8(&path, MAX_CONFIG_BYTES)
        {
            for name in parse_env_example_keys(&text) {
                if !result.plain_vars.contains_key(&name) {
                    secret_set.insert(name);
                }
            }
        }
    }
    result.secret_names = secret_set.into_iter().collect();

    // Detect D1 migration SQL files for every declared D1 binding.
    for binding in &result.bindings {
        if binding.kind != "d1_database" {
            continue;
        }
        let dir_rel = binding
            .migrations_dir
            .as_deref()
            .unwrap_or("migrations")
            .to_owned();
        let files = discover_sql_migrations(project_dir, &dir_rel)?;
        if !files.is_empty() {
            result.d1_migrations.push(StaticD1MigrationDecl {
                database_name: binding.resource_name.clone(),
                binding_name: binding.binding_name.clone(),
                migrations_dir: dir_rel,
                migration_files: files,
            });
        }
    }

    result.language = Some(detect_language(&result));
    result.unresolved_fields.sort();
    result.unresolved_fields.dedup();
    Ok(result)
}

/// Check whether a project can be deployed via `direct_upload` without running build tools.
#[must_use]
pub fn is_direct_upload_eligible(inspection: &StaticProjectInspection) -> bool {
    if !inspection.has_cloudflare_config || !inspection.unresolved_fields.is_empty() {
        return false;
    }
    if inspection.has_build_command || inspection.has_package_build_script {
        return false;
    }
    if inspection.has_cargo_toml || inspection.has_pyproject_toml {
        return false;
    }
    match inspection.language {
        Some(DeployLanguage::AssetsOnly) => inspection.assets_directory.is_some(),
        Some(DeployLanguage::Javascript) => inspection.main_entry.as_deref().is_some_and(|main| {
            let lower = main.to_ascii_lowercase();
            lower.ends_with(".js") || lower.ends_with(".mjs")
        }),
        _ => false,
    }
}

/// Sanitize a package or repo name into a valid Cloudflare Worker script name.
#[must_use]
pub fn sanitize_worker_name(raw: &str) -> String {
    let tail = raw.rsplit('/').next().unwrap_or(raw);
    let tail = tail.strip_suffix(".git").unwrap_or(tail);
    let mut out = String::new();
    let mut last_dash = false;
    for ch in tail.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            out.push(lower);
            last_dash = false;
        } else if !out.is_empty() && !last_dash {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 60 {
            break;
        }
    }
    out.trim_matches('-').to_owned()
}

fn detect_language(inspection: &StaticProjectInspection) -> DeployLanguage {
    if inspection.has_cargo_toml {
        return DeployLanguage::Rust;
    }
    if inspection.has_pyproject_toml {
        return DeployLanguage::Python;
    }
    if let Some(main) = inspection.main_entry.as_deref() {
        let lower = main.to_ascii_lowercase();
        if lower.ends_with(".ts") || lower.ends_with(".tsx") || lower.ends_with(".mts") {
            return DeployLanguage::Typescript;
        }
        if lower.ends_with(".js") || lower.ends_with(".mjs") {
            return DeployLanguage::Javascript;
        }
        if lower.ends_with(".py") {
            return DeployLanguage::Python;
        }
    }
    if inspection.main_entry.is_none() && inspection.assets_directory.is_some() {
        return DeployLanguage::AssetsOnly;
    }
    DeployLanguage::Unknown
}

fn discover_sql_migrations(
    project_dir: &Path,
    migrations_dir: &str,
) -> Result<Vec<String>, PlatformError> {
    if migrations_dir.is_empty()
        || migrations_dir.starts_with('/')
        || migrations_dir.contains('\\')
        || migrations_dir.bytes().any(|b| b == 0)
        || migrations_dir.split('/').any(|seg| seg == "..")
    {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "D1 migrations_dir must be a relative path without traversal",
        ));
    }
    let dir = project_dir.join(migrations_dir);
    let meta = match fs::symlink_metadata(&dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => {
            return Err(PlatformError::new(
                ErrorCode::ResourceUnavailable,
                "failed to inspect D1 migrations directory",
            ));
        }
    };
    if !meta.is_dir() || open_compute_host::is_reparse_point(&meta) {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "D1 migrations_dir must be a regular directory",
        ));
    }
    let entries = fs::read_dir(&dir).map_err(|_| {
        PlatformError::new(
            ErrorCode::ResourceUnavailable,
            "failed to read D1 migrations directory",
        )
    })?;
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| {
            PlatformError::new(
                ErrorCode::ResourceUnavailable,
                "failed to enumerate D1 migrations directory",
            )
        })?;
        let name = entry.file_name().into_string().map_err(|_| {
            PlatformError::new(
                ErrorCode::ConfigInvalid,
                "D1 migration filename is not valid UTF-8",
            )
        })?;
        if !name.ends_with(".sql") {
            continue;
        }
        let file_type = entry.file_type().map_err(|_| {
            PlatformError::new(
                ErrorCode::ResourceUnavailable,
                "failed to inspect D1 migration file entry",
            )
        })?;
        if file_type.is_symlink() {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "symlinks are not permitted in D1 migrations directory",
            ));
        }
        if !file_type.is_file() {
            continue;
        }
        files.push(name);
    }
    files.sort();
    if files.len() > MAX_MIGRATION_FILES {
        return Err(PlatformError::new(
            ErrorCode::ResourceLimitExceeded,
            "D1 migrations directory exceeds maximum supported SQL file count",
        ));
    }
    Ok(files)
}

fn parse_env_example_keys(text: &str) -> Vec<String> {
    let mut keys = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, _)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().strip_prefix("export ").unwrap_or(key).trim();
        if !key.is_empty()
            && key.len() <= 128
            && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            keys.push(key.to_owned());
        }
    }
    keys
}

fn read_bounded_utf8(path: &Path, max_bytes: u64) -> Result<String, PlatformError> {
    let meta = fs::symlink_metadata(path).map_err(|_| {
        PlatformError::new(ErrorCode::ResourceNotFound, "project file is unavailable")
    })?;
    if !meta.is_file() || meta.len() > max_bytes {
        return Err(PlatformError::new(
            ErrorCode::BundleTooLarge,
            "project manifest exceeds size limit",
        ));
    }
    fs::read_to_string(path).map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigInvalid,
            "project manifest is not valid UTF-8",
        )
    })
}

/// Static parser for `export default { ... }` or `defineConfig({ ... })` in `cloudflare.config.ts`.
///
/// Only evaluates string/number/boolean/array/object literals; any dynamic expression
/// (identifiers, function calls, `process.env`, template interpolations, spreads) is
/// flagged in `unresolved_fields` and never guessed.
fn parse_cloudflare_config_static(source: &str, out: &mut StaticProjectInspection) {
    let stripped = strip_js_comments(source);
    let Some(root_obj) = extract_root_object_literal(&stripped) else {
        out.unresolved_fields.push("config_root".to_owned());
        return;
    };

    let entries = split_top_level_object_entries(root_obj);
    for entry in entries {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("...") {
            out.unresolved_fields.push("config_spread".to_owned());
            continue;
        }
        let Some((raw_key, raw_val)) = split_key_value(trimmed) else {
            out.unresolved_fields.push("config_entry".to_owned());
            continue;
        };
        let key = unquote_key(raw_key);
        let val = raw_val.trim();
        if key.starts_with('[') {
            out.unresolved_fields.push(format!("computed:{key}"));
            continue;
        }
        match key.as_str() {
            "name" => match parse_static_string(val) {
                Some(value) => out.script_name = Some(value),
                None => out.unresolved_fields.push("name".to_owned()),
            },
            "main" => match parse_static_string(val) {
                Some(value) => out.main_entry = Some(value),
                None => out.unresolved_fields.push("main".to_owned()),
            },
            "compatibility_date" => match parse_static_string(val) {
                Some(value) => out.compatibility_date = Some(value),
                None => out.unresolved_fields.push("compatibility_date".to_owned()),
            },
            "compatibility_flags" => match parse_static_string_array(val) {
                Some(flags) => out.compatibility_flags = flags,
                None => out.unresolved_fields.push("compatibility_flags".to_owned()),
            },
            "assets" => parse_assets_field(val, out),
            "build" => parse_build_field(val, out),
            "vars" => parse_vars_field(val, out),
            "kv_namespaces" => parse_binding_array(val, "kv_namespace", out),
            "d1_databases" => parse_binding_array(val, "d1_database", out),
            "r2_buckets" => parse_binding_array(val, "r2_bucket", out),
            "vectorize" => parse_binding_array(val, "vectorize", out),
            "queues" => parse_queues_field(val, out),
            "workflows" => parse_binding_array(val, "workflow", out),
            "durable_objects" => parse_durable_objects_field(val, out),
            "secrets" => {
                if let Some(names) = parse_static_string_array(val) {
                    out.secret_names.extend(names);
                } else {
                    out.unresolved_fields.push("secrets".to_owned());
                }
            }
            _ => {}
        }
    }
}

fn parse_assets_field(val: &str, out: &mut StaticProjectInspection) {
    let Some(inner) = unwrap_braces(val) else {
        out.unresolved_fields.push("assets".to_owned());
        return;
    };
    for (key, value) in parse_flat_object_entries(inner, "assets", &mut out.unresolved_fields) {
        match key.as_str() {
            "directory" => match parse_static_string(&value) {
                Some(dir) => out.assets_directory = Some(dir),
                None => out.unresolved_fields.push("assets.directory".to_owned()),
            },
            "binding" => match parse_static_string(&value) {
                Some(binding) if !binding.is_empty() => out.assets_binding = Some(binding),
                _ => out.unresolved_fields.push("assets.binding".to_owned()),
            },
            "html_handling" => match parse_static_string(&value) {
                Some(mode) => out.assets_html_handling = Some(mode),
                None => out
                    .unresolved_fields
                    .push("assets.html_handling".to_owned()),
            },
            "not_found_handling" => match parse_static_string(&value) {
                Some(mode) => out.assets_not_found_handling = Some(mode),
                None => out
                    .unresolved_fields
                    .push("assets.not_found_handling".to_owned()),
            },
            "run_worker_first" => {
                let trimmed = value.trim();
                if trimmed == "true" {
                    out.assets_run_worker_first = Some(serde_json::Value::Bool(true));
                } else if trimmed == "false" {
                    out.assets_run_worker_first = Some(serde_json::Value::Bool(false));
                } else if let Some(rules) = parse_static_string_array(trimmed) {
                    out.assets_run_worker_first = Some(serde_json::Value::Array(
                        rules.into_iter().map(serde_json::Value::String).collect(),
                    ));
                } else {
                    out.unresolved_fields
                        .push("assets.run_worker_first".to_owned());
                }
            }
            "_headers" | "_redirects" => match parse_static_string(&value) {
                Some(text) if !text.is_empty() => out.assets_has_unsupported_config = true,
                Some(_) => {}
                None => out.assets_has_unsupported_config = true,
            },
            _ => {}
        }
    }
}

fn parse_build_field(val: &str, out: &mut StaticProjectInspection) {
    let Some(inner) = unwrap_braces(val) else {
        out.unresolved_fields.push("build".to_owned());
        return;
    };
    for (key, value) in parse_flat_object_entries(inner, "build", &mut out.unresolved_fields) {
        if key == "command" {
            match parse_static_string(&value) {
                Some(cmd) if !cmd.trim().is_empty() => {
                    out.has_build_command = true;
                    out.build_command = Some(cmd);
                }
                Some(_) => {}
                None => {
                    out.has_build_command = true;
                    out.unresolved_fields.push("build.command".to_owned());
                }
            }
        }
    }
}

fn parse_vars_field(val: &str, out: &mut StaticProjectInspection) {
    let Some(inner) = unwrap_braces(val) else {
        out.unresolved_fields.push("vars".to_owned());
        return;
    };
    for (key, value) in parse_flat_object_entries(inner, "vars", &mut out.unresolved_fields) {
        if let Some(static_val) = parse_static_scalar(&value) {
            out.plain_vars.insert(key, static_val);
        } else {
            out.unresolved_fields.push(format!("vars.{key}"));
        }
    }
}

fn parse_queues_field(val: &str, out: &mut StaticProjectInspection) {
    let Some(inner) = unwrap_braces(val) else {
        out.unresolved_fields.push("queues".to_owned());
        return;
    };
    for (key, value) in parse_flat_object_entries(inner, "queues", &mut out.unresolved_fields) {
        if key == "producers" {
            parse_binding_array(&value, "queue", out);
        }
    }
}

fn parse_durable_objects_field(val: &str, out: &mut StaticProjectInspection) {
    let Some(inner) = unwrap_braces(val) else {
        out.unresolved_fields.push("durable_objects".to_owned());
        return;
    };
    for (key, value) in
        parse_flat_object_entries(inner, "durable_objects", &mut out.unresolved_fields)
    {
        if key == "bindings" {
            parse_binding_array(&value, "durable_object_namespace", out);
        }
    }
}

fn parse_binding_array(val: &str, kind: &str, out: &mut StaticProjectInspection) {
    let Some(inner) = unwrap_brackets(val) else {
        out.unresolved_fields.push(kind.to_owned());
        return;
    };
    for (idx, item) in split_top_level_commas(inner).into_iter().enumerate() {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(obj_inner) = unwrap_braces(trimmed) else {
            out.unresolved_fields.push(format!("{kind}[{idx}]"));
            continue;
        };
        let mut props = BTreeMap::new();
        let mut item_resolved = true;
        for (k, v) in parse_flat_object_entries(
            obj_inner,
            &format!("{kind}[{idx}]"),
            &mut out.unresolved_fields,
        ) {
            match parse_static_scalar(&v) {
                Some(s) => {
                    props.insert(k, s);
                }
                None => {
                    item_resolved = false;
                    out.unresolved_fields.push(format!("{kind}[{idx}].{k}"));
                }
            }
        }
        let binding_name = props
            .get("binding")
            .or_else(|| props.get("name"))
            .cloned()
            .unwrap_or_else(|| format!("unresolved_{kind}_{idx}"));
        let resource_name = props
            .get("database_name")
            .or_else(|| props.get("bucket_name"))
            .or_else(|| props.get("title"))
            .or_else(|| props.get("queue"))
            .or_else(|| props.get("index_name"))
            .or_else(|| props.get("class_name"))
            .or_else(|| props.get("name"))
            .cloned()
            .unwrap_or_else(|| binding_name.clone());
        let existing_id = props
            .get("id")
            .or_else(|| props.get("database_id"))
            .cloned();
        let migrations_dir = props.get("migrations_dir").cloned();
        let class_name = props.get("class_name").cloned();
        let script_name = props.get("script_name").cloned();
        let workflow_name = (kind == "workflow")
            .then(|| props.get("name").cloned())
            .flatten();
        let index_name = (kind == "vectorize")
            .then(|| props.get("index_name").cloned())
            .flatten();
        out.bindings.push(StaticBindingDecl {
            binding_name,
            kind: kind.to_owned(),
            resource_name,
            existing_id,
            migrations_dir,
            class_name,
            script_name,
            workflow_name,
            index_name,
            resolved: item_resolved,
        });
    }
}

fn parse_flat_object_entries(
    inner: &str,
    prefix: &str,
    unresolved: &mut Vec<String>,
) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for entry in split_top_level_object_entries(inner) {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("...") {
            unresolved.push(format!("{prefix}.spread"));
            continue;
        }
        let Some((k, v)) = split_key_value(trimmed) else {
            unresolved.push(format!("{prefix}.entry"));
            continue;
        };
        pairs.push((unquote_key(k), v.trim().to_owned()));
    }
    pairs
}

fn strip_js_comments(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            out.push(b as char);
            if b == b'\\' && i + 1 < bytes.len() {
                i += 1;
                out.push(bytes[i] as char);
            } else if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' || b == b'`' {
            quote = Some(b);
            out.push(b as char);
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        out.push(b as char);
        i += 1;
    }
    out
}

fn extract_root_object_literal(source: &str) -> Option<&str> {
    let export_pos = source.find("export default")?;
    let after_export = &source[export_pos + "export default".len()..];
    let trimmed = after_export.trim_start();
    // Reject dynamic arrow/function default exports like `export default () => ({ ... })`.
    if trimmed.starts_with('(') || trimmed.starts_with("async") || trimmed.starts_with("function") {
        return None;
    }
    let open = after_export.find('{')?;
    // Ensure nothing before `{` looks like an arbitrary function call other than defineConfig/satisfies.
    let prefix = after_export[..open].trim();
    if !prefix.is_empty()
        && !prefix.ends_with("defineConfig(")
        && !prefix.ends_with("defineWorkerConfig(")
    {
        return None;
    }
    let slice = &after_export[open..];
    let close = find_matching_delimiter(slice, b'{', b'}')?;
    Some(&slice[1..close])
}

fn find_matching_delimiter(slice: &str, open: u8, close: u8) -> Option<usize> {
    let bytes = slice.as_bytes();
    if bytes.first().copied() != Some(open) {
        return None;
    }
    let mut depth = 0_usize;
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' || b == b'`' {
            quote = Some(b);
        } else if b == open {
            depth += 1;
        } else if b == close {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn split_top_level_object_entries(inner: &str) -> Vec<&str> {
    split_top_level_commas(inner)
}

fn split_top_level_commas(inner: &str) -> Vec<&str> {
    let bytes = inner.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    let mut brace = 0_usize;
    let mut bracket = 0_usize;
    let mut paren = 0_usize;
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' | b'`' => quote = Some(b),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b',' if brace == 0 && bracket == 0 && paren == 0 => {
                parts.push(&inner[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < inner.len() {
        parts.push(&inner[start..]);
    }
    parts
}

fn split_key_value(entry: &str) -> Option<(&str, &str)> {
    let bytes = entry.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b':' {
            return Some((entry[..i].trim(), entry[i + 1..].trim()));
        }
        i += 1;
    }
    None
}

fn unquote_key(raw: &str) -> String {
    parse_static_string(raw).unwrap_or_else(|| raw.trim().to_owned())
}

fn unwrap_braces(val: &str) -> Option<&str> {
    let trimmed = val.trim();
    let close = find_matching_delimiter(trimmed, b'{', b'}')?;
    if trimmed[close + 1..].trim().is_empty() {
        Some(&trimmed[1..close])
    } else {
        None
    }
}

fn unwrap_brackets(val: &str) -> Option<&str> {
    let trimmed = val.trim();
    let close = find_matching_delimiter(trimmed, b'[', b']')?;
    if trimmed[close + 1..].trim().is_empty() {
        Some(&trimmed[1..close])
    } else {
        None
    }
}

fn parse_static_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() < 2 {
        return None;
    }
    let first = trimmed.as_bytes()[0];
    let last = *trimmed.as_bytes().last()?;
    if (first == b'"' || first == b'\'' || first == b'`') && first == last {
        let inner = &trimmed[1..trimmed.len() - 1];
        if first == b'`' && inner.contains("${") {
            return None;
        }
        // Reject concatenated strings like `"a" + b`.
        if contains_unescaped_quote(inner, first) {
            return None;
        }
        return Some(inner.replace("\\\"", "\"").replace("\\'", "'"));
    }
    None
}

fn contains_unescaped_quote(inner: &str, quote: u8) -> bool {
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return true;
        }
        i += 1;
    }
    false
}

fn parse_static_scalar(raw: &str) -> Option<String> {
    if let Some(s) = parse_static_string(raw) {
        return Some(s);
    }
    let trimmed = raw.trim();
    if matches!(trimmed, "true" | "false") || trimmed.parse::<f64>().is_ok() {
        return Some(trimmed.to_owned());
    }
    None
}

fn parse_static_string_array(raw: &str) -> Option<Vec<String>> {
    let inner = unwrap_brackets(raw)?;
    let mut values = Vec::new();
    for item in split_top_level_commas(inner) {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        values.push(parse_static_string(trimmed)?);
    }
    Some(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_inspector_reads_literals_and_marks_dynamic_fields_unresolved() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join("cloudflare.config.ts"),
            r#"
export default {
  name: "my-app",
  main: "src/index.js",
  compatibility_date: "2026-01-01",
  kv_namespaces: [
    { binding: "CACHE", title: "app-cache" }
  ],
  d1_databases: [
    { binding: "DB", database_name: "app-db", migrations_dir: "migrations" }
  ],
  vars: {
    STATIC_VAR: "hello",
    DYNAMIC_VAR: process.env.EXTERNAL_FLAG,
  }
};
"#,
        )
        .unwrap();
        fs::write(
            temp.path().join(".dev.vars.example"),
            "API_KEY=replace-me\nSTATIC_VAR=ignored\n",
        )
        .unwrap();
        fs::create_dir_all(temp.path().join("migrations")).unwrap();
        fs::write(
            temp.path().join("migrations/0001_init.sql"),
            "CREATE TABLE t (id INTEGER PRIMARY KEY);",
        )
        .unwrap();

        let inspected = inspect_project_static(temp.path()).unwrap();
        assert_eq!(inspected.script_name.as_deref(), Some("my-app"));
        assert_eq!(inspected.main_entry.as_deref(), Some("src/index.js"));
        assert_eq!(inspected.bindings.len(), 2);
        assert_eq!(
            inspected.plain_vars.get("STATIC_VAR").map(String::as_str),
            Some("hello")
        );
        assert_eq!(inspected.secret_names, vec!["API_KEY".to_owned()]);
        assert_eq!(
            inspected.unresolved_fields,
            vec!["vars.DYNAMIC_VAR".to_owned()]
        );
        assert_eq!(inspected.d1_migrations.len(), 1);
        assert_eq!(
            inspected.d1_migrations[0].migration_files,
            vec!["0001_init.sql".to_owned()]
        );
        // Unresolved dynamic field prevents direct_upload without explicit resolution.
        assert!(!is_direct_upload_eligible(&inspected));
    }

    #[test]
    fn static_inspector_detects_legacy_wrangler_files_without_guessing() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("wrangler.toml"), "name = \"legacy\"\n").unwrap();
        let inspected = inspect_project_static(temp.path()).unwrap();
        assert!(!inspected.has_cloudflare_config);
        assert_eq!(
            inspected.legacy_wrangler_files,
            vec!["wrangler.toml".to_owned()]
        );
    }

    #[test]
    fn discover_sql_migrations_rejects_over_limit_instead_of_truncating() {
        let temp = tempfile::tempdir().unwrap();
        let mig_dir = temp.path().join("migrations");
        fs::create_dir_all(&mig_dir).unwrap();
        for i in 0..=MAX_MIGRATION_FILES {
            fs::write(mig_dir.join(format!("{i:04}_m.sql")), "SELECT 1;").unwrap();
        }
        let err = discover_sql_migrations(temp.path(), "migrations").unwrap_err();
        assert_eq!(err.code(), ErrorCode::ResourceLimitExceeded);
    }
}
