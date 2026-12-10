// Compiles the C shim and links libchiaki + its dependencies.
// Run scripts\build-deps.ps1 once before the first `cargo build`.

use std::path::{Path, PathBuf};

const TRIPLET: &str = "x64-windows-static-md";

fn find_libs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            find_libs(&p, out);
        } else if p.extension().is_some_and(|x| x == "lib")
            && p.parent().and_then(|d| d.file_name()).is_some_and(|n| n == "Release")
            // CMake object-library outputs (…/foo.dir/Release/foo.lib) duplicate the real libs.
            && !p.components().any(|c| c.as_os_str().to_string_lossy().ends_with(".dir"))
        {
            out.push(p);
        }
    }
}

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let tp = root.join("third_party");
    let chiaki_src = tp.join("chiaki-ng");
    let chiaki_build = tp.join("build").join("chiaki");
    let vcpkg = tp.join("vcpkg").join("installed").join(TRIPLET);

    println!("cargo:rerun-if-changed=csrc/lb_shim.c");
    println!("cargo:rerun-if-changed=csrc/lb_shim.h");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/consolecast.rc");
    println!("cargo:rerun-if-changed=assets/consolecast.ico");

    // App icon + name for consolecast.exe (Explorer, taskbar, Task Manager).
    embed_resource::compile("assets/consolecast.rc", embed_resource::NONE)
        .manifest_optional()
        .expect("embedding the Windows icon resource failed");

    cc::Build::new()
        .file("csrc/lb_shim.c")
        .include("csrc")
        .include(chiaki_src.join("lib").join("include"))
        .include(chiaki_build.join("lib").join("include"))
        .include(vcpkg.join("include"))
        .static_crt(false)
        .compile("lb_shim");

    // libchiaki and the libraries it builds itself (nanopb, jerasure, curl…).
    let mut libs = Vec::new();
    find_libs(&chiaki_build, &mut libs);
    if libs.is_empty() {
        println!(
            "cargo:warning=libchiaki isn't built yet: run scripts\\build-deps.ps1 (linking will fail until then)"
        );
    }
    for lib in &libs {
        println!("cargo:rustc-link-search=native={}", lib.parent().unwrap().display());
        println!("cargo:rustc-link-lib=static={}", lib.file_stem().unwrap().to_string_lossy());
    }

    // Dependencies from vcpkg.
    println!("cargo:rustc-link-search=native={}", vcpkg.join("lib").display());
    for l in [
        "libssl",
        "libcrypto",
        "json-c",
        "event_core",
        "event_extra",
        "libminiupnpc",
        "opus",
    ] {
        println!("cargo:rustc-link-lib=static={l}");
    }

    // Windows system libraries used by libchiaki, curl and OpenSSL.
    for l in [
        "ws2_32", "wsock32", "bcrypt", "iphlpapi", "crypt32", "advapi32", "user32", "secur32",
        "normaliz", "wldap32", "shell32", "ole32",
    ] {
        println!("cargo:rustc-link-lib=dylib={l}");
    }
}
