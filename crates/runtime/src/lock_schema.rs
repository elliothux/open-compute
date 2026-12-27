//! Build-time `workerd.lock.json` schema parser and strict validator.
//!
//! Compiled directly into `crates/runtime/build.rs` to validate the formal pin
//! and emit typed constants, and shared with `test-support` lock-schema tests.

use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Formatter;
use url::Url;

pub(crate) const SCHEMA_VERSION: u32 = 4;
pub(crate) const MAX_LOCK_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ParsedRuntimeLock {
    #[serde(rename = "schemaVersion")]
    pub(crate) schema_version: u32,
    pub(crate) release: String,
    pub(crate) revision: String,
    pub(crate) source: ParsedRuntimeSourcePin,
    #[serde(rename = "expectedVersionOutput")]
    pub(crate) expected_version_output: String,
    #[serde(rename = "systemCompatibilityDate")]
    pub(crate) system_compatibility_date: String,
    #[serde(rename = "systemCompatibilityFlags")]
    pub(crate) system_compatibility_flags: Vec<String>,
    #[serde(rename = "binaryMaximumCompatibilityDate")]
    pub(crate) binary_maximum_compatibility_date: String,
    #[serde(rename = "compatibilityCatalog")]
    pub(crate) compatibility_catalog: ParsedCompatibilityCatalogPin,
    #[serde(rename = "processFlags")]
    pub(crate) process_flags: Vec<String>,
    #[serde(rename = "pyodideBundle")]
    pub(crate) pyodide_bundle: ParsedPyodideBundlePin,
    #[serde(rename = "workersTypes")]
    pub(crate) workers_types: ParsedWorkersTypesPin,
    #[serde(rename = "workersSdk")]
    pub(crate) workers_sdk: ParsedWorkersSdkPin,
    pub(crate) targets: BTreeMap<String, ParsedRuntimeTarget>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ParsedRuntimeSourcePin {
    pub(crate) repository: String,
    pub(crate) upstream_base: String,
    pub(crate) build_inputs: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ParsedCompatibilityCatalogPin {
    pub(crate) schema_version: u32,
    pub(crate) sha256: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ParsedWorkersTypesPin {
    pub(crate) version: String,
    #[serde(rename = "gitHead")]
    pub(crate) git_head: String,
    #[serde(rename = "packageSha256")]
    pub(crate) package_sha256: String,
    #[serde(rename = "astSha256")]
    pub(crate) ast_sha256: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ParsedPyodideBundlePin {
    pub(crate) version: String,
    #[serde(rename = "fileName")]
    pub(crate) file_name: String,
    #[serde(rename = "archiveName")]
    pub(crate) archive_name: String,
    #[serde(rename = "archiveSha256")]
    pub(crate) archive_sha256: String,
    #[serde(rename = "bundleSha256")]
    pub(crate) bundle_sha256: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ParsedWorkersSdkPin {
    pub(crate) revision: String,
    #[serde(rename = "cfVersion")]
    pub(crate) cf_version: String,
    #[serde(rename = "vitePluginVersion")]
    pub(crate) vite_plugin_version: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ParsedRuntimeTarget {
    #[serde(rename = "archiveName")]
    pub(crate) archive_name: String,
    #[serde(rename = "archiveUrl")]
    pub(crate) archive_url: String,
    #[serde(rename = "archiveSha256")]
    pub(crate) archive_sha256: String,
    #[serde(rename = "binarySha256")]
    pub(crate) binary_sha256: String,
}

pub(crate) fn parse_lock_bytes(bytes: &[u8]) -> Result<ParsedRuntimeLock, &'static str> {
    if bytes.len() > MAX_LOCK_BYTES {
        return Err("workerd lock exceeds the size bound");
    }
    let value: NoDupValue =
        serde_json::from_slice(bytes).map_err(|_| "invalid workerd lock JSON")?;
    let lock: ParsedRuntimeLock =
        serde_json::from_value(value.0).map_err(|_| "invalid workerd lock JSON")?;
    lock.validate()?;
    Ok(lock)
}

impl ParsedRuntimeLock {
    fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != SCHEMA_VERSION {
            return Err("unsupported workerd lock schema version");
        }
        require_nonempty(&self.release)?;
        if self.release.len() > 128
            || !self.release.as_bytes()[0].is_ascii_alphanumeric()
            || !self
                .release
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err("workerd release identifier is malformed");
        }
        require_git_sha(&self.revision)?;
        self.source.validate()?;
        require_nonempty(&self.expected_version_output)?;
        require_compat_date(&self.system_compatibility_date)?;
        require_compat_date(&self.binary_maximum_compatibility_date)?;
        if self.compatibility_catalog.schema_version != 1 {
            return Err("unsupported compatibility catalog schema version");
        }
        require_sha256_hex(&self.compatibility_catalog.sha256)?;
        if self.process_flags.is_empty() {
            return Err("processFlags must not be empty");
        }
        let mut seen_flags = BTreeSet::new();
        for flag in &self.process_flags {
            if !flag.starts_with("--")
                || flag.len() < 3
                || flag.bytes().any(|b| b.is_ascii_whitespace() || b == b'=')
            {
                return Err("process flag is malformed");
            }
            if !seen_flags.insert(flag) {
                return Err("process flag is duplicated");
            }
        }
        self.pyodide_bundle.validate()?;
        require_compat_flags(&self.system_compatibility_flags)?;
        self.workers_types.validate()?;
        self.workers_sdk.validate()?;
        if self.targets.is_empty() {
            return Err("workerd lock must list at least one target");
        }
        for (name, target) in &self.targets {
            validate_target_name(name)?;
            target.validate(&self.source.repository, &self.release, name)?;
        }
        Ok(())
    }
}

impl ParsedPyodideBundlePin {
    fn validate(&self) -> Result<(), &'static str> {
        require_nonempty(&self.version)?;
        if self.version.len() > 128
            || !self
                .version
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err("Pyodide bundle version is malformed");
        }
        let expected = format!("pyodide_{}.capnp.bin", self.version);
        if self.file_name != expected || self.archive_name != format!("{expected}.gz") {
            return Err("Pyodide bundle file names do not match the pinned version");
        }
        require_sha256_hex(&self.archive_sha256)?;
        require_sha256_hex(&self.bundle_sha256)?;
        Ok(())
    }
}

impl ParsedRuntimeTarget {
    pub(crate) fn validate(
        &self,
        repository: &str,
        release: &str,
        target_name: &str,
    ) -> Result<(), &'static str> {
        require_nonempty(&self.archive_name)?;
        if self.archive_name.contains('/')
            || self.archive_name.contains('\\')
            || self.archive_name.contains('\0')
        {
            return Err("archive name must be a file name");
        }
        let url = Url::parse(&self.archive_url).map_err(|_| "archive URL is malformed")?;
        if url.scheme() != "https" {
            return Err("archive URL must be https");
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err("archive URL must not contain credentials");
        }
        if url.host_str() != Some("github.com") {
            return Err("archive URL must be the pinned GitHub release host");
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err("archive URL must not contain a query or fragment");
        }
        let expected_url = format!(
            "{repository}/releases/download/{release}/{}",
            self.archive_name
        );
        if self.archive_url != expected_url {
            return Err("archive URL path must match the release and archive name");
        }
        let expected_archive = match target_name {
            "darwin-arm64" => "workerd-darwin-arm64.gz",
            "darwin-x64" => "workerd-darwin-64.gz",
            "linux-x64" => "workerd-linux-64.gz",
            "linux-arm64" => "workerd-linux-arm64.gz",
            "windows-x64" => "workerd-windows-64.gz",
            _ => "",
        };
        if self.archive_name != expected_archive {
            return Err("archive name must match the workerd target naming");
        }
        require_sha256_hex(&self.archive_sha256)?;
        require_sha256_hex(&self.binary_sha256)?;
        Ok(())
    }
}

impl ParsedWorkersTypesPin {
    fn validate(&self) -> Result<(), &'static str> {
        require_nonempty(&self.version)?;
        require_git_sha(&self.git_head)?;
        require_sha256_hex(&self.package_sha256)?;
        require_sha256_hex(&self.ast_sha256)?;
        Ok(())
    }
}

impl ParsedRuntimeSourcePin {
    fn validate(&self) -> Result<(), &'static str> {
        if self.repository != "https://github.com/elliothux/workerd" {
            return Err("workerd source must name the maintained fork");
        }
        require_git_sha(&self.upstream_base)?;
        for name in ["bazel", "target", "mode", "strip", "macosExecRustStrip"] {
            let value = self
                .build_inputs
                .get(name)
                .ok_or("workerd build provenance is incomplete")?;
            require_nonempty(value)?;
        }
        if self.build_inputs["target"] != "//src/workerd/server:workerd"
            || self.build_inputs["mode"] != "opt"
            || self.build_inputs["strip"] != "always"
            || self.build_inputs["macosExecRustStrip"] != "none"
        {
            return Err("workerd pin must describe the optimized server build");
        }
        if self.build_inputs.len() > 64
            || self.build_inputs.iter().any(|(key, value)| {
                key.is_empty()
                    || key.len() > 128
                    || value.is_empty()
                    || value.len() > 2048
                    || key.chars().any(char::is_control)
                    || value.chars().any(char::is_control)
            })
        {
            return Err("workerd build provenance is malformed");
        }
        Ok(())
    }
}

impl ParsedWorkersSdkPin {
    fn validate(&self) -> Result<(), &'static str> {
        require_git_sha(&self.revision)?;
        require_nonempty(&self.cf_version)?;
        require_nonempty(&self.vite_plugin_version)?;
        Ok(())
    }
}

fn require_sha256_hex(value: &str) -> Result<(), &'static str> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err("sha256 must be 64 lowercase hex characters");
    }
    Ok(())
}

fn require_git_sha(value: &str) -> Result<(), &'static str> {
    if value.len() != 40
        || !value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err("git revision must be a lowercase 40-character SHA-1");
    }
    Ok(())
}

fn require_compat_flags(flags: &[String]) -> Result<(), &'static str> {
    let mut seen = BTreeSet::new();
    for flag in flags {
        if flag.is_empty() || !flag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err("compatibility flag is malformed");
        }
        if !seen.insert(flag) {
            return Err("compatibility flag is duplicated");
        }
    }
    Ok(())
}

fn require_nonempty(value: &str) -> Result<(), &'static str> {
    if value.is_empty() || value.chars().any(char::is_whitespace) && value.trim() != value {
        return Err("lock field is empty or padded");
    }
    Ok(())
}

fn require_compat_date(value: &str) -> Result<(), &'static str> {
    let bytes = value.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes.iter().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                true
            } else {
                b.is_ascii_digit()
            }
        })
    {
        return Err("compatibility date must be YYYY-MM-DD");
    }
    let year = i32::from(bytes[0] - b'0') * 1_000
        + i32::from(bytes[1] - b'0') * 100
        + i32::from(bytes[2] - b'0') * 10
        + i32::from(bytes[3] - b'0');
    let month = u32::from(bytes[5] - b'0') * 10 + u32::from(bytes[6] - b'0');
    let day = u32::from(bytes[8] - b'0') * 10 + u32::from(bytes[9] - b'0');
    if !valid_gregorian_date(year, month, day) {
        return Err("compatibility date is not a real calendar date");
    }
    Ok(())
}

fn valid_gregorian_date(year: i32, month: u32, day: u32) -> bool {
    if year < 1970 || month == 0 || month > 12 || day == 0 {
        return false;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let dim = [
        0,
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    day <= dim[month as usize]
}

fn validate_target_name(name: &str) -> Result<(), &'static str> {
    match name {
        "darwin-arm64" | "darwin-x64" | "linux-x64" | "linux-arm64" | "windows-x64" => Ok(()),
        _ => Err("unknown workerd lock target name"),
    }
}

pub(crate) struct NoDupValue(pub(crate) serde_json::Value);

impl<'de> Deserialize<'de> for NoDupValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(NoDupVisitor)
    }
}

pub(crate) struct NoDupVisitor;

impl<'de> Visitor<'de> for NoDupVisitor {
    type Value = NoDupValue;

    fn expecting(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "a JSON value without duplicate object keys")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
        Ok(NoDupValue(serde_json::Value::Bool(v)))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
        Ok(NoDupValue(serde_json::Value::Number(v.into())))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
        Ok(NoDupValue(serde_json::Value::Number(v.into())))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
        let n = serde_json::Number::from_f64(v)
            .ok_or_else(|| de::Error::custom("invalid JSON number"))?;
        Ok(NoDupValue(serde_json::Value::Number(n)))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        Ok(NoDupValue(serde_json::Value::String(v.to_owned())))
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(NoDupValue(serde_json::Value::Null))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(NoDupValue(serde_json::Value::Null))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut out = Vec::new();
        while let Some(NoDupValue(v)) = seq.next_element()? {
            out.push(v);
        }
        Ok(NoDupValue(serde_json::Value::Array(out)))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut out = serde_json::Map::new();
        while let Some((key, NoDupValue(value))) = map.next_entry::<String, NoDupValue>()? {
            if out.contains_key(&key) {
                return Err(de::Error::custom("duplicate JSON object key"));
            }
            out.insert(key, value);
        }
        Ok(NoDupValue(serde_json::Value::Object(out)))
    }
}
