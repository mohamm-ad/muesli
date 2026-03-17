use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=swift-helper/Package.swift");
    println!("cargo:rerun-if-changed=swift-helper/Sources");
    println!("cargo:rerun-if-changed=swift-helper/Tests");

    let target = env::var("TARGET").unwrap_or_default();
    if !target.contains("apple-darwin") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let package_path = manifest_dir.join("swift-helper");
    let scratch_path = PathBuf::from(env::var("OUT_DIR").expect("out dir")).join("swift-helper");
    let home_path = scratch_path.join("home");
    let xdg_cache_path = scratch_path.join("xdg-cache");
    let module_cache_path = scratch_path.join("module-cache");
    let clang_module_cache_path = scratch_path.join("clang-module-cache");
    let configuration = if env::var("PROFILE").as_deref() == Ok("release") {
        "release"
    } else {
        "debug"
    };

    if scratch_path.exists() {
        std::fs::remove_dir_all(&scratch_path).expect("reset helper scratch path");
    }
    std::fs::create_dir_all(&home_path).expect("create helper home");
    std::fs::create_dir_all(&xdg_cache_path).expect("create xdg cache");
    std::fs::create_dir_all(&module_cache_path).expect("create swift module cache");
    std::fs::create_dir_all(&clang_module_cache_path).expect("create clang module cache");

    run_swift(
        &package_path,
        &scratch_path,
        &home_path,
        &xdg_cache_path,
        &module_cache_path,
        &clang_module_cache_path,
        &[
            "build",
            "--configuration",
            configuration,
            "--product",
            "museli-capture-macos-helper",
        ],
    );

    let bin_path = run_swift(
        &package_path,
        &scratch_path,
        &home_path,
        &xdg_cache_path,
        &module_cache_path,
        &clang_module_cache_path,
        &["build", "--show-bin-path", "--configuration", configuration],
    );
    let helper_path = Path::new(bin_path.trim()).join("museli-capture-macos-helper");
    println!(
        "cargo:rustc-env=MEETING_CAPTURE_MACOS_HELPER_BUILT_PATH={}",
        helper_path.display()
    );
}

fn run_swift(
    package_path: &Path,
    scratch_path: &Path,
    home_path: &Path,
    xdg_cache_path: &Path,
    module_cache_path: &Path,
    clang_module_cache_path: &Path,
    args: &[&str],
) -> String {
    let output = Command::new("xcrun")
        .arg("swift")
        .args(args)
        .arg("--package-path")
        .arg(package_path)
        .arg("--scratch-path")
        .arg(scratch_path)
        .env("HOME", home_path)
        .env("XDG_CACHE_HOME", xdg_cache_path)
        .env("SWIFTPM_MODULECACHE_OVERRIDE", module_cache_path)
        .env("CLANG_MODULE_CACHE_PATH", clang_module_cache_path)
        .output()
        .expect("failed to run xcrun swift");

    if !output.status.success() {
        panic!(
            "swift helper build failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    String::from_utf8(output.stdout).expect("swift output is utf8")
}
