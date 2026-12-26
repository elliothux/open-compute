//! Track Refinery SQL migration files so cached builds recompile when embedded SQL changes.

use std::env;
use std::error::Error;
use std::fs;
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn Error>> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let refinery_dir = manifest_dir.join("refinery-migrations");
    println!("cargo:rerun-if-changed={}", refinery_dir.display());
    // Refinery's macro reads SQL outside rustc's tracked inputs; cached builds must include it.
    let mut refinery_sql = Vec::new();
    for directory in fs::read_dir(&refinery_dir)? {
        let dir_path = directory?.path();
        println!("cargo:rerun-if-changed={}", dir_path.display());
        for entry in fs::read_dir(dir_path)? {
            let path = entry?.path();
            println!("cargo:rerun-if-changed={}", path.display());
            refinery_sql.push(path);
        }
    }
    refinery_sql.sort();
    let mut generated = String::new();
    for path in refinery_sql {
        generated.push_str(&format!("const _: &str = include_str!({path:?});\n"));
    }
    let out = PathBuf::from(env::var("OUT_DIR")?).join("migration_hashes.rs");
    fs::write(out, generated)?;
    Ok(())
}
