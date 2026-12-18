//! Build script for rphp-php.
//! Compiles php_rust_shim.c and links against the static libphp.a (embed SAPI).

fn main() {
    let php_root = std::env::var("RPHP_PHP_ROOT")
        .unwrap_or_else(|_| "/var/www/vhosts/universe-reverse/php-lsapi/install".to_string());

    let shim = format!("{}/src/php_rust_shim.c", std::env::var("CARGO_MANIFEST_DIR").unwrap());

    println!("cargo:rustc-link-arg=-Wl,--whole-archive");
    println!("cargo:rustc-link-arg={}/lib/libphp.a", php_root);
    println!("cargo:rustc-link-arg=-Wl,--no-whole-archive");

    // libs needed AFTER libphp.a (order matters for static linking)
    for arg in ["-lm", "-lgcc", "-lgcc_s", "-lrt", "-lpthread", "-ldl", "-lssl", "-lcrypto", "-lz", "-lonig", "-lutil", "-lc"] {
        println!("cargo:rustc-link-arg={}", arg);
    }

    // include dirs for the C shim
    for inc in [
        format!("{}/include/php", php_root),
        format!("{}/include/php/main", php_root),
        format!("{}/include/php/TSRM", php_root),
        format!("{}/include/php/Zend", php_root),
    ] {
        println!("cargo:include={}", inc);
    }

    println!("cargo:rerun-if-changed={}", shim);
    println!("cargo:rerun-if-changed={}/include/php", php_root);

    cc::Build::new()
        .file(&shim)
        .include(format!("{}/include/php", php_root))
        .include(format!("{}/include/php/main", php_root))
        .include(format!("{}/include/php/TSRM", php_root))
        .include(format!("{}/include/php/Zend", php_root))
        .compile("php_rust_shim");
}
