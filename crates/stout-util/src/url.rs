//! URL helpers shared by crates that log request URLs.

/// Mask the `userinfo` section of a URL.
///
/// Tap and mirror URLs may embed credentials (for example a private index at
/// `https://user:token@host/`), and log lines end up in terminals, CI logs and
/// bug reports. Only the authority's userinfo is replaced; the scheme, host,
/// path and query are returned verbatim so the message still identifies the
/// server.
///
/// ```
/// # use stout_util::redact_url;
/// assert_eq!(
///     redact_url("https://user:token@example.com/index.db"),
///     "https://***@example.com/index.db"
/// );
/// assert_eq!(redact_url("https://example.com/index.db"), "https://example.com/index.db");
/// assert_eq!(redact_url("not a url"), "not a url");
/// ```
pub fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };

    // Only the authority can carry userinfo; an `@` in the path is not a
    // credential.
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let Some(at) = authority.rfind('@') else {
        return url.to_string();
    };

    format!("{scheme}://***{}", &rest[at..])
}

#[cfg(test)]
mod tests {
    use super::redact_url;

    #[test]
    fn redacts_user_and_password() {
        assert_eq!(
            redact_url("https://user:token@mirror.example.com/base"),
            "https://***@mirror.example.com/base"
        );
        assert_eq!(
            redact_url("http://user@127.0.0.1:8080/index.db"),
            "http://***@127.0.0.1:8080/index.db"
        );
    }

    #[test]
    fn leaves_urls_without_userinfo_alone() {
        assert_eq!(
            redact_url("https://example.com/a@b"),
            "https://example.com/a@b"
        );
        assert_eq!(redact_url("file:///tmp/index"), "file:///tmp/index");
        assert_eq!(redact_url("not a url"), "not a url");
    }
}
