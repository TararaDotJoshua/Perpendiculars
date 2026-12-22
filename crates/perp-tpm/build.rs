//! Compiles the TPM 2.0 part of libtpms, without its own build system and what that would need.

use std::fs;
use std::path::{Path, PathBuf};

const VERSION: &str = "0.10.3";
/// Left over in the source: the one that counts is in the `openssl` folder.
const UNUSED: &[&str] = &["crypto/CryptRsa.c"];

fn sources(folder: &Path, found: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(folder).expect("the source of libtpms can be read");
    for entry in entries {
        let path = entry.expect("the source of libtpms can be read").path();
        if path.is_dir() {
            sources(&path, found);
        } else if path.extension().is_some_and(|extension| extension == "c") {
            found.push(path);
        }
    }
}

fn main() {
    println!("cargo::rerun-if-env-changed=LIBTPMS_DIR");
    println!("cargo::rerun-if-env-changed=OPENSSL_DIR");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let source = std::env::var_os("LIBTPMS_DIR").map_or_else(
        || root.join("target").join(format!("libtpms-{VERSION}")),
        PathBuf::from,
    );
    println!("cargo::rerun-if-changed={}", source.display());
    let code = source.join("src");
    if !code.is_dir() {
        println!("cargo::error=The source of libtpms is missing. Run scripts/fetch-libtpms.sh");
        return;
    }
    let openssl = std::env::var_os("OPENSSL_DIR")
        .map_or_else(|| "/opt/homebrew/opt/openssl@3".into(), PathBuf::from);
    let crypto = openssl.join("lib/libcrypto.a");
    if !crypto.is_file() {
        println!(
            "cargo::error=OpenSSL 3 is missing. Run brew install openssl@3, or set OPENSSL_DIR"
        );
        return;
    }

    let mut files = Vec::new();
    sources(&code.join("tpm2"), &mut files);
    files.retain(|file| !UNUSED.iter().any(|unused| file.ends_with(unused)));
    for name in [
        "tpm_tpm2_interface",
        "tpm_tpm2_tis",
        "disabled_interface",
        "tpm_debug",
        "tpm_library",
        "tpm_memory",
        "tpm_nvfile",
    ] {
        files.push(code.join(name).with_extension("c"));
    }

    // Its own build system would put the settings below into this file.
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    fs::write(out.join("config.h"), "").expect("the output folder can be written to");
    let mut build = cc::Build::new();
    build
        .files(files)
        .flag("-include")
        .flag("tpm_library_conf.h")
        .include(&out)
        .include(&code)
        .include(source.join("include/libtpms"))
        .include(source.join("include"))
        .include(code.join("tpm2"))
        .include(code.join("tpm2/crypto"))
        .include(code.join("tpm2/crypto/openssl"))
        .include(openssl.join("include"))
        .flag("-fstack-protector-strong")
        .flag("-fno-common")
        .define("_FORTIFY_SOURCE", "2")
        // Its own checks stay on, but not the slow ones for its developers.
        .opt_level(2)
        .warnings(false);
    for name in ["WITH_TPM2", "USE_OPENSSL_CRYPTO_LIBRARY"] {
        build.define(name, "1");
    }
    for name in [
        "TPM_LIBTPMS_CALLBACKS",
        "TPM_NV_DISK",
        "TPM_POSIX",
        "_POSIX_",
        "OPENSSL_SUPPRESS_DEPRECATED",
    ] {
        build.define(name, None);
    }
    for name in ["SYMMETRIC", "EC", "ECDSA", "RSA", "SSKDF"] {
        build.define(&format!("USE_OPENSSL_FUNCTIONS_{name}"), "1");
    }
    build.define("USE_EC_POINT_GET_AFFINE_COORDINATES_API", "1");
    build.compile("tpms");

    // By its path, because the linker would prefer the dynamic one next to it.
    println!("cargo::rustc-link-arg={}", crypto.display());
}
