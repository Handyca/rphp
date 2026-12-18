/* php_rust_shim.c - C shim wrapping PHP embed for Rust FFI */
#include <sapi/embed/php_embed.h>
#include <main/php_main.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static char *output_buf = NULL;
static size_t output_cap = 0;
static size_t output_len = 0;

static size_t shim_ub_write(const char *str, size_t len) {
    if (output_len + len + 1 > output_cap) {
        size_t new_cap = output_cap ? output_cap * 2 : 4096;
        while (new_cap < output_len + len + 1) new_cap *= 2;
        char *nb = realloc(output_buf, new_cap);
        if (!nb) return 0;
        output_buf = nb;
        output_cap = new_cap;
    }
    memcpy(output_buf + output_len, str, len);
    output_len += len;
    output_buf[output_len] = '\0';
    return len;
}

int php_rust_init(int argc, char **argv) {
    output_len = 0;
    if (output_buf) { free(output_buf); output_buf = NULL; output_cap = 0; }
    php_embed_module.ub_write = shim_ub_write;
    zend_first_try {
        php_embed_init(argc, argv);
    } zend_end_try();
    return 0;
}

const char *php_rust_eval(const char *code, size_t code_len, size_t *out_len) {
    output_len = 0;
    if (output_buf) { output_buf[0] = '\0'; }
    zend_first_try {
        zend_eval_stringl((char *)code, code_len, NULL, "rust_embed");
    } zend_end_try();
    if (out_len) *out_len = output_len;
    return output_buf ? output_buf : "";
}

const char *php_rust_run_file(const char *path, size_t *out_len, int *status) {
    output_len = 0;
    if (output_buf) output_buf[0] = '\0';
    zend_file_handle file_handle;
    zend_stream_init_filename(&file_handle, path);
    bool ok = false;
    zend_first_try {
        ok = php_execute_script(&file_handle);
    } zend_end_try();
    zend_destroy_file_handle(&file_handle);
    if (out_len) *out_len = output_len;
    if (status) *status = ok ? 0 : -1;
    return output_buf ? output_buf : "";
}

void php_rust_shutdown(void) {
    php_embed_shutdown();
    if (output_buf) { free(output_buf); output_buf = NULL; output_cap = 0; output_len = 0; }
}
