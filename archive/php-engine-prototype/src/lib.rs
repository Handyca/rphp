//! rphp-php: in-process PHP embedding via libphp.a + C shim.
//! Safe wrappers around php_rust_init / php_rust_eval / php_rust_shutdown.

use libc::{c_char, c_int, size_t};
use std::ffi::CString;
use std::sync::{Mutex, MutexGuard, OnceLock};

static PHP_EMBED_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

extern "C" {
    fn php_rust_init(argc: c_int, argv: *mut *mut c_char) -> c_int;
    fn php_rust_eval(code: *const c_char, code_len: size_t, out_len: *mut size_t) -> *const c_char;
    fn php_rust_run_file(
        path: *const c_char,
        out_len: *mut size_t,
        status: *mut libc::c_int,
    ) -> *const c_char;
    fn php_rust_shutdown();
}

/// A single PHP context running in-process.
/// One context = one php_embed_init / php_embed_shutdown lifecycle.
/// Multiple eval() calls can share the same context (like multiple requests
/// sharing one embedded PHP instance).
pub struct PhpContext {
    initialized: bool,
    // PHP was built non-ZTS. Keep its process-global runtime exclusive and
    // make the context !Send/!Sync by retaining the guard for its lifetime.
    _guard: MutexGuard<'static, ()>,
}

impl PhpContext {
    pub fn new() -> Result<Self, String> {
        let guard = PHP_EMBED_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let argv: Vec<CString> = vec![
            CString::new("rphp").map_err(|e| e.to_string())?,
            CString::new("-n").map_err(|e| e.to_string())?,
        ];
        let mut c_argv: Vec<*mut c_char> = argv.iter().map(|s| s.as_ptr() as *mut c_char).collect();
        let argc = c_argv.len() as c_int;

        let rc = unsafe { php_rust_init(argc, c_argv.as_mut_ptr()) };
        if rc != 0 {
            return Err(format!("php_rust_init returned {}", rc));
        }

        Ok(Self { initialized: true, _guard: guard })
    }

    /// Evaluate a PHP snippet and return captured stdout.
    pub fn eval(&mut self, code: &str) -> Result<String, String> {
        let c_code = CString::new(code).map_err(|e| e.to_string())?;
        let code_len = code.len() as size_t;
        let mut out_len: size_t = 0;
        let ptr = unsafe {
            php_rust_eval(c_code.as_ptr(), code_len, &mut out_len)
        };
        if ptr.is_null() {
            return Err("php_rust_eval returned null".into());
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr as *const u8, out_len) };
        Ok(String::from_utf8_lossy(slice).into_owned())
    }

    /// Execute a PHP file in the active embedded PHP request and return output.
    /// The file is executed by PHP's script executor, not by interpolating its
    /// path into evaluated PHP source.
    pub fn run_file(&mut self, path: &std::path::Path) -> Result<String, String> {
        let path = CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| "PHP script path contains NUL".to_string())?;
        let mut out_len: size_t = 0;
        let mut status: libc::c_int = -1;
        let ptr = unsafe { php_rust_run_file(path.as_ptr(), &mut out_len, &mut status) };
        if status != 0 {
            return Err(format!("PHP script execution failed (status {status})"));
        }
        if ptr.is_null() {
            return Err("php_rust_run_file returned null".into());
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr as *const u8, out_len) };
        Ok(String::from_utf8_lossy(slice).into_owned())
    }
}

impl Drop for PhpContext {
    fn drop(&mut self) {
        if self.initialized {
            unsafe { php_rust_shutdown() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiple_evals_one_context() {
        let mut ctx = PhpContext::new().expect("php init");

        let out = ctx.eval("echo 'hello from php';").expect("eval");
        assert_eq!(out, "hello from php");

        let out = ctx.eval("echo (string)(1 + 2);").expect("eval");
        assert_eq!(out, "3");

        let out = ctx.eval("echo 'a' . 'b';").expect("eval");
        assert_eq!(out, "ab");

        let out = ctx.eval("echo 'x'; echo 'y';").expect("eval");
        assert_eq!(out, "xy");
    }

    #[test]
    fn executes_php_file() {
        let dir = std::env::temp_dir().join(format!("rphp-embed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("hello.php");
        std::fs::write(&script, "<?php echo 'file output';").unwrap();

        let mut ctx = PhpContext::new().expect("php init");
        assert_eq!(ctx.run_file(&script).unwrap(), "file output");

        let _ = std::fs::remove_dir_all(dir);
    }
}
