//! Embed the release-owned operator dashboard static assets.

use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::env;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

const MAX_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FILES: usize = 20_000;
const WINDOWS_MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings xmlns:ws2="http://schemas.microsoft.com/SMI/2016/WindowsSettings">
      <ws2:longPathAware>true</ws2:longPathAware>
    </windowsSettings>
  </application>
</assembly>
"#;

fn main() -> Result<(), Box<dyn Error>> {
    let out = PathBuf::from(env::var("OUT_DIR")?);
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        // Match the 8 MiB Linux/macOS default stack to prevent STATUS_STACK_OVERFLOW in deep paths.
        println!("cargo:rustc-link-arg-bins=/STACK:8388608");
        let manifest_path = out.join("ocd.manifest");
        fs::write(&manifest_path, WINDOWS_MANIFEST)?;
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
            manifest_path.display()
        );
    }
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?).join("../..");
    let dist = root.join("apps/dashboard/dist");
    println!("cargo:rerun-if-changed={}", dist.display());
    if !fs::symlink_metadata(&dist)?.is_dir() {
        return Err("apps/dashboard/dist is missing; run bun run build before Cargo".into());
    }
    let mut files = BTreeMap::new();
    collect(&dist, &dist, &mut files)?;
    if files.is_empty() {
        return Err("apps/dashboard/dist is empty; run bun run build before Cargo".into());
    }
    if files.len() > MAX_FILES {
        return Err("embedded dashboard exceeds its file-count bound".into());
    }
    let total: u64 = files.values().map(|bytes| bytes.len() as u64).sum();
    if total > MAX_TOTAL_BYTES {
        return Err("embedded dashboard exceeds its total-size bound".into());
    }

    let mut digest = Sha256::new();
    digest.update(b"open-compute/embedded-dashboard/v1\0");
    for (path, bytes) in &files {
        put(&mut digest, path.as_bytes());
        put(&mut digest, bytes);
    }
    let assets_hash = hex::encode(digest.finalize());

    let mut source = format!(
        "pub(super) const ASSETS_SHA256: &str = {assets_hash:?};\n\
         pub(super) const FILES: &[(&str, &[u8])] = &[\n"
    );
    for (index, (path, bytes)) in files.iter().enumerate() {
        fs::write(out.join(format!("dashboard-{index}")), bytes)?;
        source.push_str(&format!(
            "({path:?}, include_bytes!(concat!(env!(\"OUT_DIR\"), \"/dashboard-{index}\"))),\n"
        ));
    }
    source.push_str("];\n");
    fs::write(out.join("embedded_dashboard.rs"), source)?;

    embed_templates(&root, &out)?;
    Ok(())
}

fn embed_templates(root: &Path, out: &Path) -> Result<(), Box<dyn Error>> {
    let templates_dir = root.join("share/templates");
    println!("cargo:rerun-if-changed={}", templates_dir.display());
    let catalog_path = templates_dir.join("catalog.json");
    let sig_path = templates_dir.join("catalog.json.sig");
    println!("cargo:rerun-if-changed={}", catalog_path.display());
    println!("cargo:rerun-if-changed={}", sig_path.display());
    let catalog_bytes = read_bounded(&catalog_path, 2 * 1024 * 1024)?;
    let sig_bytes = read_bounded(&sig_path, 4096)?;
    fs::write(out.join("templates-catalog.json"), &catalog_bytes)?;
    fs::write(out.join("templates-catalog.json.sig"), &sig_bytes)?;

    let mut starter_files = BTreeMap::new();
    collect(&templates_dir, &templates_dir, &mut starter_files)?;
    starter_files.remove("catalog.json");
    starter_files.remove("catalog.json.sig");

    let mut source = String::from(
        "pub(super) const EMBEDDED_CATALOG_JSON: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/templates-catalog.json\"));\n\
         pub(super) const EMBEDDED_CATALOG_SIG: &str = include_str!(concat!(env!(\"OUT_DIR\"), \"/templates-catalog.json.sig\"));\n\
         pub(super) const EMBEDDED_TEMPLATE_FILES: &[(&str, &[u8])] = &[\n",
    );
    for (index, (path, bytes)) in starter_files.iter().enumerate() {
        let out_name = format!("template-file-{index}");
        fs::write(out.join(&out_name), bytes)?;
        source.push_str(&format!(
            "({path:?}, include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{out_name}\"))),\n"
        ));
    }
    source.push_str("];\n");
    fs::write(out.join("embedded_templates.rs"), source)?;
    Ok(())
}

fn put(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn collect(
    root: &Path,
    current: &Path,
    files: &mut BTreeMap<String, Vec<u8>>,
) -> Result<(), Box<dyn Error>> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "dashboard asset path is not UTF-8")?;
        let path = current.join(&name);
        if entry.file_type()?.is_dir() {
            collect(root, &path, files)?;
            continue;
        }
        if !entry.file_type()?.is_file() {
            return Err(
                format!("dashboard asset is not a regular file: {}", path.display()).into(),
            );
        }
        let relative = path
            .strip_prefix(root)?
            .to_str()
            .ok_or("dashboard asset path is not UTF-8")?
            .replace('\\', "/");
        let bytes = read_bounded(&path, MAX_FILE_BYTES)?;
        files.insert(relative, bytes);
    }
    Ok(())
}

fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, Box<dyn Error>> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err(format!("dashboard asset exceeds its size bound: {}", path.display()).into());
    }
    Ok(fs::read(path)?)
}
