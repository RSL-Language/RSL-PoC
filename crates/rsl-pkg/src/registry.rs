//! URL → registry-name normalization.
//!
//! Examples:
//!   https://github.com/acme/foo        → github.com/acme/foo
//!   https://github.com/acme/foo.git    → github.com/acme/foo
//!   git@github.com:acme/foo.git        → github.com/acme/foo
//!   file:///tmp/foo.git                → file/tmp/foo
//!   /tmp/foo                           → file/tmp/foo

pub fn derive_registry_from_url(url: &str) -> String {
    // ssh: `git@host:path`
    if let Some(rest) = url.strip_prefix("git@") {
        if let Some((host, path)) = rest.split_once(':') {
            return strip_git_suffix(&format!("{}/{}", host, path));
        }
    }
    // file://… form: drop protocol then keep path under a `file/` prefix.
    if let Some(rest) = url.strip_prefix("file://") {
        let path = rest.trim_start_matches('/');
        return strip_git_suffix(&format!("file/{}", path));
    }
    // Any other URL with `://`: strip protocol.
    if let Some((_, rest)) = url.split_once("://") {
        return strip_git_suffix(rest);
    }
    // Bare local filesystem path.
    let path = url.trim_start_matches('/');
    strip_git_suffix(&format!("file/{}", path))
}

fn strip_git_suffix(s: &str) -> String {
    s.strip_suffix(".git").unwrap_or(s).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_github() {
        assert_eq!(
            derive_registry_from_url("https://github.com/acme/foo.git"),
            "github.com/acme/foo"
        );
        assert_eq!(
            derive_registry_from_url("https://github.com/acme/foo"),
            "github.com/acme/foo"
        );
    }

    #[test]
    fn ssh_form() {
        assert_eq!(
            derive_registry_from_url("git@github.com:acme/foo.git"),
            "github.com/acme/foo"
        );
    }

    #[test]
    fn file_url() {
        assert_eq!(
            derive_registry_from_url("file:///tmp/foo.git"),
            "file/tmp/foo"
        );
    }

    #[test]
    fn bare_path() {
        assert_eq!(derive_registry_from_url("/tmp/foo"), "file/tmp/foo");
    }
}
