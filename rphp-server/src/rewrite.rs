//! URL rewrite rules (opt-in). Pure string/path logic, no I/O.
//!
//! Rules are `(pattern, replacement)` pairs evaluated in order; the first
//! match wins. Pattern syntax:
//!
//! - `path`    — exact match (default): `/old` matches only `/old`
//! - `prefix*` — trailing `*`: prefix match on everything before the `*`
//! - `~regex`  — leading `~`: regular expression (requires the `rewrites`
//!   feature / `regex` crate; without it regex rules are silently skipped).
//!   The replacement may reference capture groups (`$1`, `$name`).
//!
//! Replacement semantics:
//!
//! - starting with `http://` or `https://` — external redirect (301 by
//!   default; prefix the replacement with `"302 "` for a temporary redirect)
//! - otherwise — internal path rewrite: the request target is replaced before
//!   dispatch and the original query string is preserved
//!
//! Nothing here is active unless `ServerConfig::rewrite_rules` is non-empty:
//! an empty rule list is a no-op. When rules are configured, a request whose
//! file does not exist in the document root is additionally routed to the
//! front controller (`/index.php`).

/// Apply rewrite rules to a request path. Returns the rewritten value (an
/// internal path, or an external redirect URL) for the first matching rule,
/// or `None` when no rule matches.
pub fn apply_rewrites(path: &str, rules: &[(String, String)]) -> Option<String> {
    for (pattern, replacement) in rules {
        if let Some(rx) = pattern.strip_prefix('~') {
            if let Some(v) = regex_replace(rx, path, replacement) {
                return Some(v);
            }
        } else if let Some(prefix) = pattern.strip_suffix('*') {
            if path.starts_with(prefix) {
                return Some(replacement.clone());
            }
        } else if path == pattern {
            return Some(replacement.clone());
        }
    }
    None
}

/// Regex-backed rule evaluation. Without the `rewrites` feature this is a
/// no-op stub: regex rules are skipped and exact/prefix rules still apply.
#[cfg(feature = "rewrites")]
fn regex_replace(pattern: &str, path: &str, replacement: &str) -> Option<String> {
    let re = regex::Regex::new(pattern).ok()?;
    if re.is_match(path) {
        Some(re.replace_all(path, replacement).into_owned())
    } else {
        None
    }
}

#[cfg(not(feature = "rewrites"))]
fn regex_replace(_pattern: &str, _path: &str, _replacement: &str) -> Option<String> {
    None
}

/// Front-controller policy: true when `path` does not name an existing regular
/// file under `docroot` (so the request should be routed to the front
/// controller, e.g. `/index.php`). Traversal-shaped, non-absolute or
/// NUL-containing paths are never claimed by the front controller.
/// Whether a request path has no file under the document root, so it should
/// be routed to the front controller.
///
/// `docroot` must be the canonical document root.
pub fn is_front_controller_path(docroot: &std::path::Path, path: &str) -> bool {
    if !path.starts_with('/')
        || path.contains("..")
        || path.contains('\\')
        || path.contains('\0')
    {
        return false;
    }
    let rel = path.trim_start_matches('/');
    !docroot.join(rel).is_file()
}

/// External redirect detection: a replacement starting with `http://` or
/// `https://` is answered as a redirect (301 by default; an explicit
/// `"302 "` / `"301 "` prefix selects the status). Returns `(status, location)`
/// or `None` when the value is not an external URL.
pub fn redirect_target(value: &str) -> Option<(u16, &str)> {
    for (prefix, code) in [("301 ", 301u16), ("302 ", 302u16)] {
        if let Some(rest) = value.strip_prefix(prefix) {
            if is_external(rest) {
                return Some((code, rest));
            }
        }
    }
    if is_external(value) {
        return Some((301, value));
    }
    None
}

fn is_external(value: &str) -> bool {
    value.starts_with("http://") || value.starts_with("https://")
}

/// Parse a comma-separated rule list (`"pattern=replacement,..."`) as supplied
/// via `RPHP_REWRITE_RULES`. The separator is the first `=` in each entry, so
/// replacements may contain `=` (e.g. query strings) but patterns may not.
/// Malformed entries (no `=` or an empty side) are skipped silently.
pub fn parse_rules(spec: &str) -> Vec<(String, String)> {
    spec.split(',')
        .filter_map(|entry| {
            let entry = entry.trim();
            if entry.is_empty() {
                return None;
            }
            let (pattern, replacement) = entry.split_once('=')?;
            let pattern = pattern.trim();
            let replacement = replacement.trim();
            if pattern.is_empty() || replacement.is_empty() {
                return None;
            }
            Some((pattern.to_string(), replacement.to_string()))
        })
        .collect()
}

/// Replace the request target (the second token of the request line) in a raw
/// head buffer, leaving method, version, headers and any body bytes untouched.
/// Degenerate heads (no recognizable request line) are returned unchanged.
pub fn replace_request_target(head: &[u8], new_target: &str) -> Vec<u8> {
    let Some(line_end) = head.windows(2).position(|w| w == b"\r\n") else {
        return head.to_vec();
    };
    let Ok(line) = std::str::from_utf8(&head[..line_end]) else {
        return head.to_vec();
    };
    let tokens: Vec<&str> = line.split_whitespace().collect();
    if tokens.len() < 2 {
        return head.to_vec();
    }
    let mut out = Vec::with_capacity(head.len() + new_target.len());
    out.extend_from_slice(tokens[0].as_bytes());
    out.push(b' ');
    out.extend_from_slice(new_target.as_bytes());
    if let Some(version) = tokens.get(2) {
        out.push(b' ');
        out.extend_from_slice(version.as_bytes());
    }
    out.extend_from_slice(&head[line_end..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(p, r)| (p.to_string(), r.to_string()))
            .collect()
    }

    #[test]
    fn empty_rules_are_a_no_op() {
        assert_eq!(apply_rewrites("/whatever", &[]), None);
    }

    #[test]
    fn exact_match_rewrites_only_that_path() {
        let r = rules(&[("/old", "/new")]);
        assert_eq!(apply_rewrites("/old", &r).as_deref(), Some("/new"));
        assert_eq!(apply_rewrites("/old/sub", &r), None);
        assert_eq!(apply_rewrites("/oldx", &r), None);
        assert_eq!(apply_rewrites("/OLD", &r), None);
    }

    #[test]
    fn prefix_match_needs_trailing_star() {
        let r = rules(&[("/blog/*", "/index.php")]);
        assert_eq!(apply_rewrites("/blog/2026/x", &r).as_deref(), Some("/index.php"));
        assert_eq!(apply_rewrites("/blog/", &r).as_deref(), Some("/index.php"));
        assert_eq!(apply_rewrites("/blogging", &r), None);
        // A star later in the pattern widens the prefix on purpose.
        let r = rules(&[("/blog*", "/elsewhere")]);
        assert_eq!(apply_rewrites("/blogging", &r).as_deref(), Some("/elsewhere"));
    }

    #[test]
    fn first_match_wins() {
        let r = rules(&[("/a", "/first"), ("/a", "/second")]);
        assert_eq!(apply_rewrites("/a", &r).as_deref(), Some("/first"));
    }

    #[cfg(feature = "rewrites")]
    #[test]
    fn regex_rules_match_and_expand_captures() {
        let r = rules(&[("~^/user/(\\d+)$", "/profile/$1")]);
        assert_eq!(apply_rewrites("/user/42", &r).as_deref(), Some("/profile/42"));
        assert_eq!(apply_rewrites("/user/nope", &r), None);
        // Invalid regex rules are skipped, never fatal.
        let bad = rules(&[("~([", "/x")]);
        assert_eq!(apply_rewrites("/anything", &bad), None);
    }

    #[test]
    fn front_controller_claims_missing_files_only() {
        let d = std::env::temp_dir().join(format!("rphp-rewrite-fc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("index.php"), b"<?php ").unwrap();
        std::fs::write(d.join("sub/a.txt"), b"hi").unwrap();
        let root = d.as_path();
        assert!(!is_front_controller_path(root, "/index.php"));
        assert!(!is_front_controller_path(root, "/sub/a.txt"));
        // Directory or absent targets fall to the front controller.
        assert!(is_front_controller_path(root, "/sub"));
        assert!(is_front_controller_path(root, "/missing.php"));
        assert!(is_front_controller_path(root, "/"));
        // Traversal-shaped paths are never claimed.
        assert!(!is_front_controller_path(root, "/../etc/passwd"));
        assert!(!is_front_controller_path(root, "relative"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn redirect_targets_are_absolute_urls() {
        assert_eq!(redirect_target("https://example.com/new").map(|(c, _)| c), Some(301));
        assert_eq!(redirect_target("http://example.com/new").map(|(c, _)| c), Some(301));
        assert_eq!(redirect_target("302 https://example.com/x").map(|(c, _)| c), Some(302));
        assert_eq!(
            redirect_target("302 https://example.com/x").map(|(_, u)| u),
            Some("https://example.com/x")
        );
        assert_eq!(redirect_target("/relative"), None);
        assert_eq!(redirect_target("/index.php"), None);
    }

    #[test]
    fn parse_rules_reads_env_syntax() {
        let r = parse_rules(" /old = /new , /blog/*=/index.php , broken , , /a=/app?q=1 ");
        assert_eq!(
            r,
            vec![
                ("/old".to_string(), "/new".to_string()),
                ("/blog/*".to_string(), "/index.php".to_string()),
                ("/a".to_string(), "/app?q=1".to_string()),
            ]
        );
        assert!(parse_rules("").is_empty());
        assert!(parse_rules("   ").is_empty());
    }

    #[test]
    fn request_target_splice_preserves_method_version_and_headers() {
        let head = b"GET /old?q=1 HTTP/1.1\r\nHost: x\r\n\r\n";
        let out = replace_request_target(head, "/index.php");
        assert_eq!(out, b"GET /index.php HTTP/1.1\r\nHost: x\r\n\r\n".to_vec());

        let head10 = b"POST /a HTTP/1.0\r\nX: y\r\n\r\nbody";
        assert!(replace_request_target(head10, "/b").starts_with(b"POST /b HTTP/1.0\r\n"));

        // Degenerate heads pass through unchanged.
        assert_eq!(replace_request_target(b"NOTARGET", "/x"), b"NOTARGET".to_vec());
        assert_eq!(replace_request_target(b"noline\r\nHost: x", "/x"), b"noline\r\nHost: x".to_vec());
    }
}
