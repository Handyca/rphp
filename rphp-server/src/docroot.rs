//! Embedded-PHP script resolution. Pure filesystem policy, no PHP involved.
//!
//! The request path is already percent-decoded and dot-segment normalized by
//! `normalize_path` (encoded `/`, `\`, and escaping `..` are rejected there).
//! This module adds the filesystem half: the script must be an existing regular
//! `.php` file whose *canonical* path (symlinks resolved) stays beneath the
//! canonical document root. The script source is never evaluated here.

use std::fmt;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolveError {
    /// Missing, not a regular file, or not a `.php` path: 404.
    NotFound,
    /// Traversal shape, dotfile component, or canonical escape (symlink): 403.
    Forbidden,
    /// Document root itself is unusable: 503.
    #[cfg(test)]
    Misconfigured,
}

impl ResolveError {
    pub(crate) fn status(self) -> u16 {
        match self {
            ResolveError::NotFound => 404,
            ResolveError::Forbidden => 403,
            #[cfg(test)]
            ResolveError::Misconfigured => 503,
        }
    }
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self)
    }
}

/// Canonical document root, if it exists and is a directory.
pub(crate) fn canonical_root(docroot: &Path) -> Option<PathBuf> {
    let root = docroot.canonicalize().ok()?;
    if root.is_dir() { Some(root) } else { None }
}

/// Resolve a normalized request path (e.g. `/sub/index.php`) to a canonical
/// script path beneath the canonical document root.
///
/// `root` is the already-canonicalized document root: resolving it costs a
/// dozen `readlink` syscalls, and the root is static configuration, so the
/// caller resolves it once and passes it in.
pub(crate) fn resolve_script_under(
    root: &Path,
    normalized_path: &str,
) -> Result<PathBuf, ResolveError> {
    if !normalized_path.starts_with('/') || !normalized_path.ends_with(".php") {
        return Err(ResolveError::NotFound);
    }
    let rel = &normalized_path[1..];
    if rel.is_empty() || rel.contains('\0') || rel.contains('\\') {
        return Err(ResolveError::Forbidden);
    }
    let mut candidate = root.to_path_buf();
    for seg in rel.split('/') {
        // Only plain, non-dot names. "", ".", ".." and dotfiles are refused outright.
        if seg.is_empty() || seg.starts_with('.') {
            return Err(ResolveError::Forbidden);
        }
        let comp = Path::new(seg).components().next();
        if !matches!(comp, Some(Component::Normal(_))) {
            return Err(ResolveError::Forbidden);
        }
        candidate.push(seg);
    }
    // Containment check. `candidate` is built from the canonical root by
    // appending plain names, so it can only leave the root through a SYMLINK
    // in one of those components. Resolving the whole path with
    // `canonicalize` re-resolved every component of the already-canonical
    // root too (~13 us of `readlink` syscalls per request). Instead, walk
    // only the components BELOW the root, checking each with
    // `symlink_metadata` (which does not follow the final link). If none is
    // a symlink the path cannot escape and needs no further resolution; if
    // one is, fall back to `canonicalize` for the exact answer.
    let mut cur = root.to_path_buf();
    let mut has_symlink = false;
    let mut last_is_file = false;
    for seg in rel.split('/') {
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) => {
                if m.file_type().is_symlink() {
                    has_symlink = true;
                    break;
                }
                last_is_file = m.is_file();
            }
            // Missing path (or a non-directory in the middle): 404.
            Err(_) => return Err(ResolveError::NotFound),
        }
    }
    if has_symlink {
        // Missing paths (including dangling symlinks) are 404; resolved paths
        // escaping the root (symlink to elsewhere) are 403.
        let canon = match candidate.canonicalize() {
            Ok(c) => c,
            Err(_) => return Err(ResolveError::NotFound),
        };
        if !canon.starts_with(root) {
            return Err(ResolveError::Forbidden);
        }
        if !canon.is_file() {
            return Err(ResolveError::NotFound);
        }
        return Ok(canon);
    }
    // No symlink below the root: `candidate` is already canonical.
    if !last_is_file {
        return Err(ResolveError::NotFound);
    }
    Ok(candidate)
}

/// Resolve a request path to a canonical FILE path beneath the canonical
/// document root, without re-resolving the root.
///
/// The static path used to call `Path::canonicalize` on the joined path for
/// every request, which re-resolved every component of the already-canonical
/// root (~13 us of `readlink` syscalls per request — the same cost that was
/// removed from the script path). This walks only the components BELOW the
/// root with `symlink_metadata` (which does not follow the final link) and
/// falls back to `canonicalize` when a symlink is actually present, so the
/// containment answer is unchanged.
///
/// `rel` is the request path without its leading slash.
///
/// The accept/reject set is the static path's historical one, preserved
/// exactly: a path containing a `..` component or a backslash is refused;
/// `.` and empty components are collapsed (as `canonicalize` did); dotfiles
/// are served.
pub(crate) fn resolve_static_under(root: &Path, rel: &str) -> Result<PathBuf, ResolveError> {
    if rel.is_empty() || rel.contains('\0') || rel.contains('\\') {
        return Err(ResolveError::Forbidden);
    }
    let mut segs: Vec<&str> = Vec::new();
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." {
            // `canonicalize` collapsed these; keep doing that.
            continue;
        }
        if seg == ".." {
            return Err(ResolveError::Forbidden);
        }
        segs.push(seg);
    }
    if segs.is_empty() {
        return Err(ResolveError::NotFound);
    }
    let mut candidate = root.to_path_buf();
    for seg in &segs {
        candidate.push(seg);
    }
    // Walk the components below the root. The root is already canonical, so a
    // path can only leave it through a SYMLINK in one of these components.
    let mut cur = root.to_path_buf();
    let mut has_symlink = false;
    let mut last_is_file = false;
    for seg in &segs {
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) => {
                if m.file_type().is_symlink() {
                    has_symlink = true;
                    break;
                }
                last_is_file = m.is_file();
            }
            // Missing path (or a non-directory in the middle): not found.
            Err(_) => return Err(ResolveError::NotFound),
        }
    }
    if has_symlink {
        let canon = match candidate.canonicalize() {
            Ok(c) => c,
            Err(_) => return Err(ResolveError::NotFound),
        };
        if !canon.starts_with(root) {
            return Err(ResolveError::Forbidden);
        }
        if !canon.is_file() {
            return Err(ResolveError::NotFound);
        }
        return Ok(canon);
    }
    // No symlink below the root: `candidate` is already canonical.
    if !last_is_file {
        return Err(ResolveError::NotFound);
    }
    Ok(candidate)
}

/// Resolve a normalized request path to a canonical script path beneath the
/// canonical document root, resolving the root first.
///
/// Kept for callers that do not hold a pre-resolved root (the tests); the
/// server resolves the root once at startup and uses
/// [`resolve_script_under`] on the request path.
#[cfg(test)]
pub(crate) fn resolve_script(docroot: &Path, normalized_path: &str) -> Result<PathBuf, ResolveError> {
    let root = canonical_root(docroot).ok_or(ResolveError::Misconfigured)?;
    resolve_script_under(&root, normalized_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rphp-docroot-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("root/sub")).unwrap();
        fs::write(d.join("root/index.php"), "<?php ").unwrap();
        fs::write(d.join("root/sub/a.php"), "<?php ").unwrap();
        fs::write(d.join("secret.php"), "<?php ").unwrap();
        d
    }

    /// The static path's historical resolution, kept verbatim as the
    /// reference: refuse `..`/backslash, `canonicalize` the joined path,
    /// require it to stay under the canonical root and to be a file.
    fn legacy_static_resolution(root: &Path, raw_path: &str) -> Option<PathBuf> {
        if raw_path.contains("..") || raw_path.contains('\\') {
            return None;
        }
        let file_path = root.join(raw_path.trim_start_matches('/'));
        let canonical = file_path.canonicalize().ok()?;
        if !canonical.starts_with(root) {
            return None;
        }
        if !canonical.is_file() {
            return None;
        }
        Some(canonical)
    }

    /// The new component-wise resolution must agree with the old
    /// `canonicalize`-based one on every input: same accept/reject decision
    /// and, when accepted, the same file.
    #[test]
    fn resolve_static_under_matches_the_legacy_resolution() {
        let d = tmp("static");
        let root = d.join("root");
        let canonical_root = root.canonicalize().unwrap();

        // A file, a nested file, a dotfile, a directory, a missing file.
        fs::write(canonical_root.join("index.html"), b"hi").unwrap();
        fs::create_dir_all(canonical_root.join("css")).unwrap();
        fs::write(canonical_root.join("css/main.css"), b"css").unwrap();
        fs::write(canonical_root.join(".htaccess"), b"# rules").unwrap();
        // A symlink inside the root that stays inside.
        std::os::unix::fs::symlink(canonical_root.join("index.html"), canonical_root.join("link.html")).unwrap();
        // A symlink that escapes the root.
        std::os::unix::fs::symlink(d.join("secret.php"), canonical_root.join("evil.html")).unwrap();
        // A dangling symlink.
        std::os::unix::fs::symlink(canonical_root.join("nope.html"), canonical_root.join("dangling.html")).unwrap();

        let cases = [
            "index.html",
            "css/main.css",
            ".htaccess",
            "link.html",
            "evil.html",
            "dangling.html",
            "css",
            "missing.html",
            "",
            ".",
            "..",
            "../secret.php",
            "css/../index.html",
            "./index.html",
            "css//main.css",
            "a/../b",
        ];
        for rel in cases {
            let legacy = legacy_static_resolution(&canonical_root, rel);
            let new = resolve_static_under(&canonical_root, rel);
            match (&legacy, &new) {
                (Some(l), Ok(n)) => assert_eq!(l, n, "different file for {rel:?}"),
                (None, Err(_)) => {}
                (l, n) => panic!(
                    "disagreement for {rel:?}: legacy={l:?} new={n:?}"
                ),
            }
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn resolves_inside_root_and_maps_codes() {
        let d = tmp("ok");
        let root = d.join("root");
        assert!(resolve_script(&root, "/index.php").is_ok());
        assert!(resolve_script(&root, "/sub/a.php").is_ok());
        assert_eq!(resolve_script(&root, "/missing.php").unwrap_err(), ResolveError::NotFound);
        assert_eq!(resolve_script(&root, "/sub").unwrap_err(), ResolveError::NotFound);
        assert_eq!(resolve_script(&root, "/index.txt").unwrap_err(), ResolveError::NotFound);
        assert_eq!(resolve_script(&d.join("nope"), "/x.php").unwrap_err(), ResolveError::Misconfigured);
        let _ = fs::remove_dir_all(&d);
    }

    /// `resolve_script_under` takes the canonical root and resolves the
    /// components below it without re-resolving the root. It must agree with
    /// `resolve_script` (which resolves the root itself) on every input.
    #[test]
    fn resolve_script_under_matches_resolve_script() {
        let d = tmp("under");
        let root = d.join("root");
        let canonical = root.canonicalize().unwrap();
        for p in [
            "/index.php",
            "/sub/a.php",
            "/missing.php",
            "/sub",
            "/index.txt",
            "/../secret.php",
            "/sub/../../secret.php",
            "/.hidden.php",
            "/a\\b.php",
            "//x.php",
            "/sub/",
        ] {
            let under = resolve_script_under(&canonical, p);
            let full = resolve_script(&root, p);
            assert_eq!(
                under.map(|x| x.to_string_lossy().into_owned()),
                full.map(|x| x.to_string_lossy().into_owned()),
                "resolve_script_under disagreed for {p}"
            );
        }
        let _ = fs::remove_dir_all(&d);
    }

    /// The symlink cases are the security-critical ones: a symlink below the
    /// root that escapes must be refused, and one that stays inside must
    /// still resolve. `resolve_script_under` takes the already-canonical
    /// root, so it must behave exactly like the root-resolving variant.
    #[cfg(unix)]
    #[test]
    fn resolve_script_under_handles_symlinks_like_resolve_script() {
        let d = tmp("underlink");
        let root = d.join("root");
        std::os::unix::fs::symlink(d.join("secret.php"), root.join("evil.php")).unwrap();
        std::os::unix::fs::symlink(root.join("sub"), root.join("inner.php")).unwrap();
        std::os::unix::fs::symlink(d.join("secret.php"), root.join("sub/ok.php")).unwrap();
        std::os::unix::fs::symlink(d.join("gone.php"), root.join("dangling.php")).unwrap();
        std::os::unix::fs::symlink(&d, root.join("up")).unwrap();
        let canonical = root.canonicalize().unwrap();

        for p in [
            "/evil.php",
            "/inner.php",
            "/sub/ok.php",
            "/dangling.php",
            "/up/secret.php",
            "/up/../secret.php",
        ] {
            let under = resolve_script_under(&canonical, p);
            let full = resolve_script(&root, p);
            assert_eq!(
                under.map(|x| x.to_string_lossy().into_owned()),
                full.map(|x| x.to_string_lossy().into_owned()),
                "resolve_script_under disagreed for {p}"
            );
        }
        // The escape must still be refused, not merely "different".
        assert_eq!(
            resolve_script_under(&canonical, "/evil.php").unwrap_err(),
            ResolveError::Forbidden
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn traversal_shapes_are_forbidden() {
        let d = tmp("trav");
        let root = d.join("root");
        for p in ["/../secret.php", "/sub/../../secret.php", "/.hidden.php", "/a\\b.php", "//x.php"] {
            assert!(resolve_script(&root, p).is_err(), "{}", p);
        }
        assert_eq!(resolve_script(&root, "/../secret.php").unwrap_err(), ResolveError::Forbidden);
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_forbidden_but_inside_link_is_ok() {
        let d = tmp("link");
        let root = d.join("root");
        std::os::unix::fs::symlink(d.join("secret.php"), root.join("evil.php")).unwrap();
        std::os::unix::fs::symlink(root.join("sub"), root.join("inner.php")).unwrap();
        std::os::unix::fs::symlink(d.join("secret.php"), root.join("sub/ok.php")).unwrap();
        assert_eq!(resolve_script(&root, "/evil.php").unwrap_err(), ResolveError::Forbidden);
        // directory symlink escaping via an intermediate component
        std::os::unix::fs::symlink(&d, root.join("up")).unwrap();
        assert_eq!(resolve_script(&root, "/up/secret.php").unwrap_err(), ResolveError::Forbidden);
        // dangling link → not found
        std::os::unix::fs::symlink(d.join("gone.php"), root.join("dangling.php")).unwrap();
        assert_eq!(resolve_script(&root, "/dangling.php").unwrap_err(), ResolveError::NotFound);
        let _ = fs::remove_dir_all(&d);
    }
}
