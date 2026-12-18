/* php_rust_shim.c - embedded PHP SAPI for r-php (NTS, single worker thread).
 *
 * Lifecycle (all calls on the one worker thread):
 *   rphp_module_init()   sapi_startup + php_module_startup (MINIT), no request
 *   rphp_execute()       per request: request_startup -> script/eval -> headers
 *                        flush -> request_shutdown. Bailouts are caught by
 *                        zend_try; no Rust code runs inside a bailout.
 *   rphp_module_shutdown php_module_shutdown + sapi_shutdown
 *
 * Callbacks in this file are C only and touch only the static request context.
 */
#include "rphp_shim.h"

#include <main/php.h>
#include <main/php_main.h>
#include <main/php_variables.h>
#include <main/php_output.h>
#include <main/php_content_types.h>
#include <main/SAPI.h>
#include <zend_ini.h>
#include <zend_stream.h>
#include <zend_llist.h>
#include <zend_signal.h>

#include <signal.h>
#include <stdlib.h>
#include <string.h>

typedef struct rbuf {
    unsigned char *p;
    size_t len;
    size_t cap;
} rbuf;

typedef struct rctx {
    int active;
    size_t max_out;
    size_t max_hdr;
    size_t max_log;
    rbuf out;
    rbuf log;
    rphp_bytes *hdrs;
    size_t nhdrs;
    size_t caphdrs;
    size_t hdr_bytes;
    unsigned int flags;
    int status;
    const unsigned char *body;
    size_t body_len;
    size_t body_off;
    const rphp_kv *vars;
    size_t nvars;
    const char *cookie;
} rctx;

/* Single NTS runtime: one static context is sufficient and never shared. */
static rctx g_ctx;
static sapi_module_struct rphp_module;
static void (*php_prev_error_cb)(int type, zend_string *error_filename,
                                 const uint32_t error_lineno, zend_string *message);
/* Set when the previous request ended in a fatal-class outcome (bailout,
 * non-bail fatal, startup or shutdown failure). Used to tag the next clean
 * request with RPHP_F_RECOVERED; the worker thread is the only caller, so no
 * synchronization is needed. */
static int g_prev_fatal;

/* Fatal classes. Every one of them poisons the runtime: uncaught exceptions
 * (E_ERROR|E_DONT_BAIL) and ParseError (E_PARSE|E_DONT_BAIL) do not longjmp,
 * but the request is failed and the runtime is not trusted afterwards.
 * Exception: the max_execution_time timeout IS an E_ERROR bailout, but like
 * every PHP SAPI it is a per-request failure; request shutdown cleans up and
 * the runtime stays usable (see RPHP_F_TIMEOUT). */
#define RPHP_FATAL_MASK (E_ERROR | E_CORE_ERROR | E_COMPILE_ERROR | E_USER_ERROR | E_PARSE)

/*zend_error_noreturn(E_ERROR, "Maximum execution time of %ld second%s exceeded")
 * is raised by zend_timeout() when the SIGPROF soft timeout is observed by the
 * VM. The hard-timeout path never calls zend_error (it _exit()s the process). */
#define RPHP_TIMEOUT_MSG "Maximum execution time"

/* Observes errors before PHP's handler. PHP's bailout for a fatal error is caught
 * inside php_execute_script, so the fatal state has to be recorded here. */
static void r_error_cb(int type, zend_string *error_filename,
                       const uint32_t error_lineno, zend_string *message) {
    rctx *c = &g_ctx;
    if (c->active && (type & RPHP_FATAL_MASK)) {
        if (type & E_DONT_BAIL) {
            c->flags |= RPHP_F_FATAL_NONBAIL;
        } else {
            c->flags |= RPHP_F_BAILOUT;
            if (message && strstr(ZSTR_VAL(message), RPHP_TIMEOUT_MSG) != NULL) {
                c->flags |= RPHP_F_TIMEOUT;
            }
        }
    }
    if (php_prev_error_cb) {
        php_prev_error_cb(type, error_filename, error_lineno, message);
    }
}

/* ---- growable buffers (malloc; OOM is reported as a limit flag) ---- */

static int rbuf_put(rbuf *b, const char *s, size_t n) {
    if (n == 0) return 0;
    if (n > (size_t)-1 - b->len) return -1;
    if (b->len + n > b->cap) {
        size_t cap = b->cap ? b->cap : 4096;
        while (cap < b->len + n) {
            if (cap > ((size_t)-1) / 2) return -1;
            cap *= 2;
        }
        unsigned char *np = realloc(b->p, cap);
        if (!np) return -1;
        b->p = np;
        b->cap = cap;
    }
    memcpy(b->p + b->len, s, n);
    b->len += n;
    return 0;
}

/* ---- SAPI callbacks (C only) ---- */

static int r_startup(sapi_module_struct *m) {
    return php_module_startup(m, NULL);
}

/* A cap discards the response, not engine cleanup. Do not longjmp from this
 * callback: the script still runs to completion and shutdown must always run. */
static size_t r_ub_write(const char *str, size_t len) {
    rctx *c = &g_ctx;
    if (!c->active) return len;
    size_t room = c->max_out > c->out.len ? c->max_out - c->out.len : 0;
    if (len <= room && rbuf_put(&c->out, str, len) == 0) {
        return len;
    }
    if (len > room) {
        if (room) (void)rbuf_put(&c->out, str, room);
    }
    c->flags |= RPHP_F_OUT_LIMIT;
    return len;
}

static void r_flush(void *server_context) {
    (void)server_context;
}

static void r_log_message(const char *message, int syslog_type_int) {
    rctx *c = &g_ctx;
    (void)syslog_type_int;
    if (!c->active) return;
    size_t n = strlen(message);
    size_t room = c->max_log > c->log.len ? c->max_log - c->log.len : 0;
    size_t take = n < room ? n : room;
    if (take) (void)rbuf_put(&c->log, message, take);
    if (room > take && rbuf_put(&c->log, "\n", 1) != 0) {
        c->flags |= RPHP_F_LOG_TRUNC;
    }
    if (take < n) c->flags |= RPHP_F_LOG_TRUNC;
}

static size_t r_read_post(char *buf, size_t count) {
    rctx *c = &g_ctx;
    if (!c->body) return 0;
    size_t avail = c->body_len - c->body_off;
    size_t n = count < avail ? count : avail;
    if (n) memcpy(buf, c->body + c->body_off, n);
    c->body_off += n;
    return n;
}

static char *r_read_cookies(void) {
    return (char *)g_ctx.cookie;
}

static void r_register_variables(zval *track_vars_array) {
    rctx *c = &g_ctx;
    for (size_t i = 0; i < c->nvars; i++) {
        php_register_variable_safe(c->vars[i].k, c->vars[i].v, c->vars[i].vlen, track_vars_array);
    }
}

static void r_collect_header(void *elem, void *arg) {
    rctx *c = (rctx *)arg;
    sapi_header_struct *sh = (sapi_header_struct *)elem;
    size_t n = sh->header_len;
    if (c->flags & RPHP_F_HDR_LIMIT) return;
    if (n > c->max_hdr - c->hdr_bytes) {
        c->flags |= RPHP_F_HDR_LIMIT;
        return;
    }
    if (c->nhdrs == c->caphdrs) {
        size_t ncap = c->caphdrs ? c->caphdrs * 2 : 8;
        rphp_bytes *nh = realloc(c->hdrs, ncap * sizeof(rphp_bytes));
        if (!nh) {
            c->flags |= RPHP_F_HDR_LIMIT;
            return;
        }
        c->hdrs = nh;
        c->caphdrs = ncap;
    }
    unsigned char *copy = malloc(n ? n : 1);
    if (!copy) {
        c->flags |= RPHP_F_HDR_LIMIT;
        return;
    }
    memcpy(copy, sh->header, n);
    c->hdrs[c->nhdrs].p = copy;
    c->hdrs[c->nhdrs].n = n;
    c->nhdrs++;
    c->hdr_bytes += n;
}

/* Called by sapi_send_headers(). Captures status and the full header list in
 * send order (duplicate Set-Cookie lines are separate entries). */
static int r_send_headers(sapi_headers_struct *sapi_headers) {
    rctx *c = &g_ctx;
    (void)sapi_headers;
    int code = SG(sapi_headers).http_response_code;
    c->status = (code >= 100 && code <= 999) ? code : 200;
    zend_llist_apply_with_argument(&SG(sapi_headers).headers, r_collect_header, c);
    return SAPI_HEADER_SENT_SUCCESSFULLY;
}

static sapi_module_struct rphp_module = {
    "rphp-embed",                 /* name */
    "rphp embedded PHP",          /* pretty name */
    r_startup,                    /* startup */
    php_module_shutdown_wrapper,  /* shutdown */
    NULL,                         /* activate (SAPI activate hook not needed) */
    NULL,                         /* deactivate */
    r_ub_write,                   /* unbuffered write */
    r_flush,                      /* flush */
    NULL,                         /* get uid */
    NULL,                         /* getenv: process environment is not exposed */
    php_error,                    /* error handler */
    NULL,                         /* header handler (default) */
    r_send_headers,               /* send headers */
    NULL,                         /* send header (headers captured above) */
    r_read_post,                  /* read POST data */
    r_read_cookies,               /* read cookies */
    r_register_variables,         /* register server variables */
    r_log_message,                /* log message */
    NULL,                         /* request time */
    NULL,                         /* child terminate */
    STANDARD_SAPI_MODULE_PROPERTIES
};

/* ---- module lifecycle ---- */

int rphp_module_init(const char *ini_entries, const char *executable_location) {
    volatile int rc = -1;
    volatile int bailed = 0;
    if (!ini_entries) return -1;

    /* ignore SIGPIPE: a closed socket must not kill the process */
    signal(SIGPIPE, SIG_IGN);
    zend_signal_startup();
    /* sapi_startup copies the module struct; set per-process fields afterwards */
    sapi_startup(&rphp_module);
    rphp_module.ini_entries = (char *)ini_entries;
    rphp_module.php_ini_ignore = 1;
    rphp_module.executable_location = (char *)executable_location;
    /* Standard post readers: without a default_post_reader, bodies with a
     * content type that has no registered post entry (JSON, octet-stream, ...)
     * produce "Unsupported content type" warnings and are never read. The
     * multipart/form-data entry (rfc1867) is registered by sapi_startup itself;
     * it only runs when file_uploads=1. */
    if (!rphp_module.default_post_reader) {
        rphp_module.default_post_reader = php_default_post_reader;
    }

    zend_try {
        rc = (rphp_module.startup(&rphp_module) == SUCCESS) ? 0 : -1;
        if (rc == 0) {
            /* Execution timers ARE armed per request (php_request_startup calls
             * zend_set_timeout with EG(timeout_seconds), disarmed again in
             * php_request_shutdown). The value itself comes from the Rust side
             * via the INI text and rphp_limits.max_execution_time. The lock
             * makes it ZEND_INI_SYSTEM: ini_set()/set_time_limit() in a script
             * cannot raise, disable or otherwise change it. */
            zend_ini_entry *timeout = zend_hash_str_find_ptr(EG(ini_directives),
                "max_execution_time", sizeof("max_execution_time") - 1);
            zend_ini_entry *input_timeout = zend_hash_str_find_ptr(EG(ini_directives),
                "max_input_time", sizeof("max_input_time") - 1);
            if (!timeout || !input_timeout) {
                rc = -1;
            } else {
                timeout->modifiable = ZEND_INI_SYSTEM;
                input_timeout->modifiable = ZEND_INI_SYSTEM;
            }
        }
    } zend_catch {
        bailed = 1;
    } zend_end_try();
    if (bailed) rc = -1;
    if (rc == 0) {
        /* zend_startup installed PHP's handler; wrap it to observe fatal errors. */
        php_prev_error_cb = zend_error_cb;
        zend_error_cb = r_error_cb;
    }
    return rc;
}

void rphp_module_shutdown(void) {
    if (php_prev_error_cb) {
        zend_error_cb = php_prev_error_cb;
        php_prev_error_cb = NULL;
    }
    zend_try {
        php_module_shutdown();
        sapi_shutdown();
    } zend_catch {
        /* The runtime is never reinitialized. Do not unwind into Rust. */
    } zend_end_try();
}

/* ---- per request ---- */

static void reset_request_info(void) {
    SG(server_context) = NULL;
    SG(request_info).request_method = NULL;
    SG(request_info).query_string = NULL;
    SG(request_info).request_uri = NULL;
    SG(request_info).content_type = NULL;
    SG(request_info).cookie_data = NULL;
    SG(request_info).content_length = 0;
    SG(request_info).path_translated = NULL;
}

/* The volatile fh pointer is set before any zend_try and only read after a
 * longjmp lands back at the setjmp point. -Wclobbered fires on the uses inside
 * zend_try blocks; suppress it at function scope. */
#if defined(__GNUC__)
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wclobbered"
#endif
int rphp_execute(const rphp_req *req, const rphp_limits *lim, rphp_result *res) {
    rctx *c = &g_ctx;
    volatile int startup_ok = 0;
    volatile int startup_bail = 0;
    volatile int exec_bail = 0;
    volatile int shutdown_bail = 0;
    volatile int exit_status = 0;
    int is_file;
    /* Heap storage survives setjmp/longjmp; modified automatic objects do not.
     * PHP may also keep the handle registered until request shutdown. */
    volatile zend_file_handle *fh = NULL;
    volatile int file_initialized = 0;

    if (!req || !lim || !res) return -1;
    memset(res, 0, sizeof *res);
    if (c->active) return -1; /* no re-entrancy */
    if (req->kind != RPHP_KIND_FILE && req->kind != RPHP_KIND_EVAL) return -1;
    is_file = (req->kind == RPHP_KIND_FILE);
    if (is_file && !(fh = calloc(1, sizeof *fh))) return -1;

    memset(c, 0, sizeof *c);
    c->max_out = lim->max_out;
    c->max_hdr = lim->max_hdr;
    c->max_log = lim->max_log;
    c->body = req->body;
    c->body_len = req->body_len;
    c->vars = req->vars;
    c->nvars = req->nvars;
    c->cookie = req->cookie;
    c->status = 200;
    c->active = 1;

    /* server_context must be non-null before startup (activate reads it). */
    SG(server_context) = c;
    SG(request_info).request_method = req->method;
    SG(request_info).request_uri = (char *)req->uri;
    SG(request_info).query_string = (char *)req->query;
    SG(request_info).content_type = req->content_type;
    SG(request_info).content_length = (int64_t)req->body_len;
    SG(request_info).path_translated = NULL;
    SG(request_info).proto_num = req->proto_num;
    SG(request_info).argc = 0;
    SG(request_info).argv = NULL;
    SG(request_info).no_headers = 0;
    SG(sapi_headers).http_response_code = 200;
    EG(exit_status) = 0;

    /* Lock the execution timeout to the value passed from Rust. This runs before
     * php_request_startup, which arms the ITIMER_PROF/SIGPROF timer from
     * EG(timeout_seconds) and disarms it in php_request_shutdown. STARTUP stage
     * only stores the value (OnUpdateTimeout does not arm at startup). The entry
     * is ZEND_INI_SYSTEM-locked, so the alter must use the same level: scripts
     * (ini_set/set_time_limit, ZEND_INI_USER) cannot raise or disable it. */
    {
        char timeout_buf[16];
        int n = snprintf(timeout_buf, sizeof timeout_buf, "%u", lim->max_execution_time);
        if (n > 0 && (size_t)n < sizeof timeout_buf) {
            zend_string *name = zend_string_init("max_execution_time",
                                                 sizeof("max_execution_time") - 1, 0);
            zend_try {
                if (zend_alter_ini_entry_chars(name, timeout_buf, (size_t)n,
                                               ZEND_INI_SYSTEM, ZEND_INI_STAGE_STARTUP) != SUCCESS) {
                    startup_bail = 1;
                }
            } zend_catch {
                startup_bail = 1;
            } zend_end_try();
            zend_string_release(name);
        } else {
            startup_bail = 1;
        }
    }

    zend_try {
        startup_ok = (php_request_startup() == SUCCESS);
    } zend_catch {
        startup_bail = 1;
    } zend_end_try();

    if (startup_ok && !startup_bail) {
        /* HEAD runs the script like GET: PHP's headers_only would suppress the
         * body and make Content-Length 0. The front drops the body for HEAD and
         * keeps the GET representation length. */
        SG(request_info).headers_only = 0;
        zend_try {
            if (is_file) {
                zend_stream_init_filename((zend_file_handle *)fh, req->script);
                file_initialized = 1;
            }
            if (req->open_basedir) {
                zend_string *name = zend_string_init("open_basedir", sizeof("open_basedir") - 1, 0);
                if (zend_alter_ini_entry_chars(name, req->open_basedir, strlen(req->open_basedir),
                                              ZEND_INI_USER, ZEND_INI_STAGE_RUNTIME) != SUCCESS) {
                    zend_string_release(name);
                    zend_bailout();
                }
                zend_string_release(name);
            }
            if (is_file) {
                /* Result is not used: PHP returns false for a clean exit() too.
                 * Fatal and uncaught outcomes are recorded by r_error_cb. */
                (void)php_execute_script((zend_file_handle *)fh);
            } else {
                (void)zend_eval_stringl((char *)req->script, req->script_len, NULL, "rphp");
            }
        } zend_catch {
            exec_bail = 1;
        } zend_end_try();
        if (file_initialized) {
            zend_try {
                zend_destroy_file_handle((zend_file_handle *)fh);
            } zend_catch {
                exec_bail = 1;
            } zend_end_try();
        }
        exit_status = EG(exit_status);

        /* Flush headers even for empty output so status/headers are captured. */
        if (!exec_bail) {
            zend_try {
                if (!SG(headers_sent)) {
                    sapi_send_headers();
                }
            } zend_catch {
                exec_bail = 1;
            } zend_end_try();
        }
    }

    if (startup_ok && !startup_bail) {
        zend_try {
            php_request_shutdown((void *)0);
        } zend_catch {
            shutdown_bail = 1;
        } zend_end_try();
    }

    free((void *)fh);
    reset_request_info();
    c->active = 0;

    unsigned int flags = c->flags;
    if (!startup_ok || startup_bail) flags |= RPHP_F_STARTUP_FAIL;
    if (exec_bail) flags |= RPHP_F_BAILOUT;
    if (flags & RPHP_F_FATAL_NONBAIL) flags |= RPHP_F_BAILOUT;
    if (shutdown_bail) flags |= RPHP_F_SHUTDOWN_FAIL;

    /* Recovery bookkeeping, over fatal-class outcomes only. A timeout bailout
     * is a per-request failure: it neither needs recovery nor proves it, so it
     * leaves the previous state untouched. A clean request after a fatal-class
     * request demonstrates the runtime recovered. */
    {
        unsigned int fatal_class = flags & (RPHP_F_BAILOUT | RPHP_F_FATAL_NONBAIL |
                                            RPHP_F_STARTUP_FAIL | RPHP_F_SHUTDOWN_FAIL);
        if (!(flags & RPHP_F_TIMEOUT)) {
            if (g_prev_fatal && startup_ok && !startup_bail && !fatal_class) {
                flags |= RPHP_F_RECOVERED;
            }
            g_prev_fatal = fatal_class ? 1 : 0;
        }
    }

    res->flags = flags;
    res->status = c->status;
    res->exit_status = exit_status;
    res->out = c->out.p;
    res->out_len = c->out.len;
    res->log = c->log.p;
    res->log_len = c->log.len;
    res->hdrs = c->hdrs;
    res->nhdrs = c->nhdrs;

    /* ownership moved to res */
    memset(&c->out, 0, sizeof c->out);
    memset(&c->log, 0, sizeof c->log);
    c->hdrs = NULL;
    c->nhdrs = 0;
    c->caphdrs = 0;
    c->hdr_bytes = 0;
    c->body = NULL;
    c->vars = NULL;
    c->cookie = NULL;
    return 0;
}
#if defined(__GNUC__)
#pragma GCC diagnostic pop
#endif

void rphp_result_free(rphp_result *res) {
    if (!res) return;
    free(res->out);
    free(res->log);
    for (size_t i = 0; i < res->nhdrs; i++) {
        free(res->hdrs[i].p);
    }
    free(res->hdrs);
    memset(res, 0, sizeof *res);
}
