#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

pub fn galv_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_galv"))
}

pub fn run_galv(cwd: &Path, args: &[&str]) -> Output {
    Command::new(galv_bin())
        .args(args)
        .current_dir(cwd)
        .env("NO_COLOR", "1")
        .output()
        .expect("failed to execute galv binary")
}

/// Creates a minimal standalone Cargo crate with lib + bin + custom `tests/*.rs` files.
pub fn create_fixture(name: &str, extra_toml: &str, test_files: &[(&str, &str)]) -> TempDir {
    let dir = TempDir::new().expect("create temp fixture dir");
    let root = dir.path();

    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("tests")).unwrap();

    fs::write(
        root.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n{extra_toml}\n"
        ),
    )
    .unwrap();

    fs::write(
        root.join("src/lib.rs"),
        "pub fn double(x: i32) -> i32 { x * 2 }\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn unit_double() { assert_eq!(double(21), 42); }\n}\n",
    )
    .unwrap();

    fs::write(
        root.join("src/main.rs"),
        format!("fn main() {{ println!(\"hello-from-{name}\"); }}\n"),
    )
    .unwrap();

    for (rel_path, content) in test_files {
        let full = root.join(rel_path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, content).unwrap();
    }

    dir
}
