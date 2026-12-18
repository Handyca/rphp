/* rphp_shim.h - C ABI between r-php (Rust) and the embedded PHP shim.
 *
 * Ownership rules:
 *  - rphp_req and everything it points to is BORROWED by the shim and only
 *    needs to stay alive for the duration of rphp_execute().
 *  - rphp_result buffers are OWNED by the caller after rphp_execute() returns
 *    and must be released with rphp_result_free().
 *  - All PHP entry points run on the single worker thread that called
 *    rphp_module_init(). This runtime is NTS: never call it from two threads.
 *  - No Rust callback is ever invoked from C. Every PHP call that may longjmp
 *    (bailout on fatal error or aborted output) is wrapped in zend_try here, so
 *    no Rust frame is crossed by a longjmp.
 */
#ifndef RPHP_SHIM_H
#define RPHP_SHIM_H

#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Result flags. */
#define RPHP_F_BAILOUT       0x01u /* fatal error / uncaught bailout (poisons runtime) */
#define RPHP_F_OUT_LIMIT     0x02u /* output cap exceeded (request failed, runtime fine) */
#define RPHP_F_HDR_LIMIT     0x04u /* header cap exceeded (request failed, runtime fine) */
#define RPHP_F_LOG_TRUNC     0x08u /* log cap reached; log truncated (informational) */
#define RPHP_F_STARTUP_FAIL  0x10u /* php_request_startup failed or bailed (poisons) */
#define RPHP_F_SHUTDOWN_FAIL 0x20u /* php_request_shutdown bailed (poisons) */
#define RPHP_F_FATAL_NONBAIL 0x40u /* fatal-class error that did not bail out (uncaught exception, parse error); also poisons */
#define RPHP_F_TIMEOUT       0x80u /* max_execution_time exceeded (per-request failure; runtime recovers) */
#define RPHP_F_RECOVERED     0x100u /* clean request that followed a fatal-class request (informational) */

#define RPHP_KIND_FILE 0
#define RPHP_KIND_EVAL 1

typedef struct rphp_kv {
    const char *k;   /* NUL-terminated name */
    const char *v;   /* NUL-terminated value */
    size_t vlen;     /* strlen(v) */
} rphp_kv;

typedef struct rphp_req {
    int kind;                    /* RPHP_KIND_FILE or RPHP_KIND_EVAL */
    const char *script;          /* file path (FILE) or code bytes (EVAL) */
    size_t script_len;           /* code length (EVAL); unused for FILE */
    const char *method;          /* NUL-terminated */
    const char *uri;             /* REQUEST_URI, NUL-terminated */
    const char *query;           /* QUERY_STRING, NUL-terminated (may be "") */
    const char *content_type;    /* NULL when absent */
    const char *cookie;          /* raw Cookie value, NULL when absent */
    const char *open_basedir;    /* NULL = unrestricted; else per-request confinement */
    const unsigned char *body;   /* request body bytes (may contain NUL) */
    size_t body_len;
    int head_only;               /* HEAD request */
    int proto_num;               /* 1000 = HTTP/1.0, 1001 = HTTP/1.1 */
    const rphp_kv *vars;         /* $_SERVER entries */
    size_t nvars;
} rphp_req;

typedef struct rphp_limits {
    size_t max_out;   /* response body bytes */
    size_t max_hdr;   /* sum of header line bytes */
    size_t max_log;   /* log bytes */
    unsigned int max_execution_time; /* seconds, 0 disables; locked against scripts */
} rphp_limits;

typedef struct rphp_bytes {
    unsigned char *p;
    size_t n;
} rphp_bytes;

typedef struct rphp_result {
    unsigned int flags;
    int status;              /* final HTTP status (200 default) */
    int exit_status;         /* EG(exit_status) */
    unsigned char *out;      /* body bytes */
    size_t out_len;
    unsigned char *log;      /* log bytes */
    size_t log_len;
    rphp_bytes *hdrs;        /* raw "Name: value" lines, in send order */
    size_t nhdrs;
} rphp_result;

/* Module startup (call once, on the worker thread). ini_entries and
 * executable_location must stay valid for the life of the process.
 * Returns 0 on success, nonzero on failure. */
int rphp_module_init(const char *ini_entries, const char *executable_location);

/* Module shutdown. Only after the last request. */
void rphp_module_shutdown(void);

/* Run one request (file script or eval). Returns 0 when the call completed
 * (even if flags report failure), nonzero only on invalid arguments. */
int rphp_execute(const rphp_req *req, const rphp_limits *lim, rphp_result *res);

/* Release every buffer owned by a result. Safe on a zeroed result. */
void rphp_result_free(rphp_result *res);

#ifdef __cplusplus
}
#endif

#endif /* RPHP_SHIM_H */
