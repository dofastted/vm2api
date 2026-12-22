use serde_json::Value;
use std::{env, fs, io, path::PathBuf};

fn main() -> io::Result<()> {
    const DIR: &str = "assets/extensions";
    println!("cargo:rerun-if-changed={DIR}");
    let mut files = Vec::new();
    for entry in fs::read_dir(DIR)? {
        let file = entry?.path();
        if file.extension().is_some_and(|ext| ext == "json") {
            files.push(file);
        }
    }
    files.sort();
    let mut manifests = Vec::new();
    for file in files {
        let data = fs::read(&file)?;
        let manifest: Value = serde_json::from_slice(&data).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {err}", file.display()),
            )
        })?;
        if manifest["schema"] != 1 || !manifest["routes"].is_array() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: expected schema 1 and routes array", file.display()),
            ));
        }
        manifests.push(manifest);
    }
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("extensions.json");
    fs::write(output, serde_json::to_vec(&manifests)?)
}
