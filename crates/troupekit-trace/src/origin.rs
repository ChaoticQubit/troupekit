/// Splits a URL cleaned by `url_for_trace` into its origin (scheme and
/// authority) and the rest, at the first `/` or `\\` after the authority.
/// `//` marks an authority only at the start or right after a scheme; any
/// other input has an empty origin, so a relative path stays withheld.
pub fn split_origin(clean: &str) -> (&str, &str) {
    let Some(at) = clean
        .find("//")
        .filter(|&at| at == 0 || is_scheme(&clean[..at]))
    else {
        return ("", clean);
    };
    let start = at + 2;
    let end = clean[start..]
        .find(['/', '\\'])
        .map_or(clean.len(), |at| start + at);
    assert!(start <= end && end <= clean.len());
    clean.split_at(end)
}

/// Reports whether `text`, the text before `//`, is a URL scheme with its
/// colon: an ASCII letter, then letters, digits, `+`, `-` or `.`, then `:`.
fn is_scheme(text: &str) -> bool {
    let Some(name) = text.strip_suffix(':') else {
        return false;
    };
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

#[cfg(test)]
mod tests {
    use super::split_origin;

    #[test]
    fn split_origin_cuts_after_the_authority() {
        assert_eq!(split_origin("https://h:1/a/b"), ("https://h:1", "/a/b"));
        assert_eq!(split_origin("https://h"), ("https://h", ""));
        assert_eq!(split_origin("/rel/p"), ("", "/rel/p"));
        assert_eq!(
            split_origin("http://[::1]:8080/p"),
            ("http://[::1]:8080", "/p")
        );
        assert_eq!(split_origin("https://h/"), ("https://h", "/"));
    }

    #[test]
    fn split_origin_keeps_relative_paths_out_of_the_origin() {
        assert_eq!(
            split_origin("/services//tok-secret"),
            ("", "/services//tok-secret")
        );
        assert_eq!(split_origin("/a/x://tok-secret"), ("", "/a/x://tok-secret"));
        assert_eq!(
            split_origin("services/tok-secret"),
            ("", "services/tok-secret")
        );
        assert_eq!(split_origin("tok-secret"), ("", "tok-secret"));
        assert_eq!(split_origin("//h/p"), ("//h", "/p"));
        assert_eq!(split_origin("git+ssh://h/p"), ("git+ssh://h", "/p"));
    }
}
