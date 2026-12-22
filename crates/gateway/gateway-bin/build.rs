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
    let manifests = files
        .iter()
        .map(fs::read_to_string)
        .collect::<io::Result<Vec<_>>>()?;
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("extensions.json");
    fs::write(output, format!("[{}]", manifests.join(",")))
}
