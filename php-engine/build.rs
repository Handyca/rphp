//! Build script for r-php.
//!
//! Link model (native propagation, not rustc-link-arg):
//!   1. The C shim is compiled by `cc` into a static archive and announced with
//!      `cargo:rustc-link-lib=static=rphp_shim`. This directive is emitted BEFORE
//!      libphp, so the shim's references to PHP symbols are resolved by libphp.
//!   2. libphp.a (embed SAPI, NTS) is declared as `static=php` with its search
//!      path. Only the archive is linked; no individual .o files are injected.
//!   3. System libraries that libphp depends on follow, as dynamic libs.
//!
//! PHP root: `RPHP_PHP_ROOT` overrides the default install prefix. The default is
//! `../../php-lsapi/install` relative to this crate (the universe-reverse install).
//! Build against a PHP install with `php-config --includes` / `--libs` that match.

use std::env;
use std::path::PathBuf;

/// Default PHP install, relative to this crate: rphp/php-engine -> ../../php-lsapi/install.
const DEFAULT_PHP_ROOT_REL: &str = "../../php-lsapi/install";

fn main() {
    println!("cargo:rerun-if-env-changed=RPHP_PHP_ROOT");
    println!("cargo:rerun-if-changed=src/php_rust_shim.c");
    println!("cargo:rerun-if-changed=src/rphp_shim.h");
    println!("cargo:rerun-if-changed=build.rs");

    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let php_root = match env::var("RPHP_PHP_ROOT") {
        Ok(v) => PathBuf::from(v),
        Err(_) => manifest.join(DEFAULT_PHP_ROOT_REL),
    };
    let php_root = php_root.canonicalize().unwrap_or(php_root);
    let lib_file = php_root.join("lib").join("libphp.a");
    if !lib_file.is_file() {
        panic!(
            "r-php: libphp.a not found at {} (set RPHP_PHP_ROOT to the PHP install prefix)",
            lib_file.display()
        );
    }
    let inc = php_root.join("include").join("php");
    println!("cargo:rerun-if-changed={}", lib_file.display());
    println!("cargo:rerun-if-changed={}", inc.display());
    let includes = [
        inc.clone(),
        inc.join("main"),
        inc.join("TSRM"),
        inc.join("Zend"),
        inc.join("ext"),
        inc.join("ext").join("date").join("lib"),
    ];

    // 1. static shim (cc emits rustc-link-lib=static=rphp_shim + search path)
    let mut build = cc::Build::new();
    build.file("src/php_rust_shim.c").warnings(true);
    for d in &includes {
        build.include(d);
    }
    build.compile("rphp_shim");

    // 2. libphp as a static archive, after the shim
    println!("cargo:rustc-link-search=native={}", php_root.join("lib").display());
    println!("cargo:rustc-link-lib=static=php");
    println!("cargo:rustc-link-arg=-Wl,--export-dynamic");

    // 3. runtime dependencies of libphp (as reported by php-config --libs)
    for lib in ["rt", "m", "ssl", "crypto", "z", "onig", "dl", "pthread"] {
        println!("cargo:rustc-link-lib=dylib={}", lib);
    }
}
