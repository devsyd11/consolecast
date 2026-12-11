// Compiles the C shim and links libchiaki + its dependencies.
// Run the deps script once before the first `cargo build`:
//   Windows: scripts\build-deps.ps1     macOS: scripts/build-deps.sh

use std::path::{Path, PathBuf};
use std::process::Command;

const WIN_TRIPLET: &str = "x64-windows-static-md";

/// Static libraries in a CMake build tree. On Windows (Visual Studio
/// generator) they are `…/Release/foo.lib`; on macOS (Ninja/Makefiles) `libfoo.a`.
fn find_libs(dir: &Path, windows: bool, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        // CMake object-library outputs (…/foo.dir/…) duplicate the real libs,
        // and CMakeFiles holds compiler-check leftovers.
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        if name.ends_with(".dir") || name == "CMakeFiles" {
            continue;
        }
        if p.is_dir() {
            find_libs(&p, windows, out);
        } else if windows {
            if p.extension().is_some_and(|x| x == "lib")
                && p.parent().and_then(|d| d.file_name()).is_some_and(|n| n == "Release")
            {
                out.push(p);
            }
        } else if p.extension().is_some_and(|x| x == "a") && name.starts_with("lib") {
            out.push(p);
        }
    }
}

fn link_static_file(lib: &Path) {
    let stem = lib.file_stem().unwrap().to_string_lossy();
    let name = stem.strip_prefix("lib").filter(|_| lib.extension().is_some_and(|x| x == "a")).unwrap_or(&stem);
    println!("cargo:rustc-link-search=native={}", lib.parent().unwrap().display());
    println!("cargo:rustc-link-lib=static={name}");
}

fn brew_prefix(formula: &str) -> PathBuf {
    let out = Command::new("brew").args(["--prefix", formula]).output();
    match out {
        Ok(o) if o.status.success() => PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()),
        _ => {
            let base = if cfg!(target_arch = "aarch64") { "/opt/homebrew" } else { "/usr/local" };
            PathBuf::from(base).join("opt").join(formula)
        }
    }
}

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap();
    let windows = target_os == "windows";
    let macos = target_os == "macos";
    let tp = root.join("third_party");
    let chiaki_src = tp.join("chiaki-ng");
    let chiaki_build = tp.join("build").join("chiaki");

    println!("cargo:rerun-if-changed=csrc/lb_shim.c");
    println!("cargo:rerun-if-changed=csrc/lb_shim.h");
    println!("cargo:rerun-if-changed=build.rs");

    let mut shim = cc::Build::new();
    shim.file("csrc/lb_shim.c")
        .include("csrc")
        .include(chiaki_src.join("lib").join("include"))
        .include(chiaki_build.join("lib").join("include"));

    // Where the C dependencies (OpenSSL, json-c, libevent, miniupnpc, opus) live.
    let dep_dirs: Vec<PathBuf> = if windows {
        println!("cargo:rerun-if-changed=assets/consolecast.rc");
        println!("cargo:rerun-if-changed=assets/consolecast.ico");
        // App icon + name for consolecast.exe (Explorer, taskbar, Task Manager).
        embed_resource::compile("assets/consolecast.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("embedding the Windows icon resource failed");
        shim.static_crt(false);
        vec![tp.join("vcpkg").join("installed").join(WIN_TRIPLET)]
    } else if macos {
        ["openssl@3", "json-c", "libevent", "miniupnpc", "opus"].map(brew_prefix).to_vec()
    } else {
        panic!("ConsoleCast builds on Windows and macOS only");
    };
    for d in &dep_dirs {
        shim.include(d.join("include"));
    }
    shim.compile("lb_shim");

    // libchiaki and the libraries it builds itself (nanopb, jerasure, curl…).
    let mut libs = Vec::new();
    find_libs(&chiaki_build, windows, &mut libs);
    if libs.is_empty() {
        let script = if windows { "scripts\\build-deps.ps1" } else { "scripts/build-deps.sh" };
        println!("cargo:warning=libchiaki isn't built yet: run {script} (linking will fail until then)");
    }
    for lib in &libs {
        link_static_file(lib);
    }

    if windows {
        let vcpkg = &dep_dirs[0];
        println!("cargo:rustc-link-search=native={}", vcpkg.join("lib").display());
        for l in ["libssl", "libcrypto", "json-c", "event_core", "event_extra", "libminiupnpc", "opus"] {
            println!("cargo:rustc-link-lib=static={l}");
        }
        // Windows system libraries used by libchiaki, curl and OpenSSL.
        for l in [
            "ws2_32", "wsock32", "bcrypt", "iphlpapi", "crypt32", "advapi32", "user32", "secur32",
            "normaliz", "wldap32", "shell32", "ole32",
        ] {
            println!("cargo:rustc-link-lib=dylib={l}");
        }
    } else {
        // Link Homebrew's static archives, not its dylibs, so the app runs on
        // Macs without Homebrew. The archives are copied to a folder of their
        // own because ld64 prefers libfoo.dylib to libfoo.a in the same folder.
        let static_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("static-deps");
        std::fs::create_dir_all(&static_dir).unwrap();
        for (dir, names) in dep_dirs.iter().zip([
            &["libssl.a", "libcrypto.a"][..],
            &["libjson-c.a"],
            &["libevent_core.a", "libevent_extra.a"],
            &["libminiupnpc.a"],
            &["libopus.a"],
        ]) {
            for n in names {
                let lib = dir.join("lib").join(n);
                if !lib.is_file() {
                    panic!("{} is missing: run scripts/build-deps.sh", lib.display());
                }
                let copy = static_dir.join(n);
                // Homebrew's archives are read-only and copies keep that, so
                // remove the last build's copy instead of overwriting it.
                let _ = std::fs::remove_file(&copy);
                std::fs::copy(&lib, &copy).expect("copying a static library");
                link_static_file(&copy);
            }
        }
        // System libraries and frameworks used by libchiaki, curl and OpenSSL.
        println!("cargo:rustc-link-lib=dylib=z");
        println!("cargo:rustc-link-lib=dylib=resolv");
        for f in ["CoreFoundation", "Security", "SystemConfiguration", "CoreServices"] {
            println!("cargo:rustc-link-lib=framework={f}");
        }
    }
}
