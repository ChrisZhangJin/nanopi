//! Masking of known secret literals in text that is about to be shown.

/// `text` with every non-empty entry of `secrets` replaced by `mask`, in
/// the order given.
pub fn mask<'a>(text: &str, secrets: impl IntoIterator<Item = &'a str>, mask: &str) -> String {
    secrets
        .into_iter()
        .filter(|s| !s.is_empty())
        .fold(text.to_owned(), |out, s| out.replace(s, mask))
}

/// [`mask`] with the longest secret first, so a secret that contains
/// another is masked whole.
pub fn mask_longest_first<'a>(
    text: &str,
    secrets: impl IntoIterator<Item = &'a str>,
    mask_with: &str,
) -> String {
    let mut ordered: Vec<&str> = secrets.into_iter().collect();
    ordered.sort_by_key(|s| std::cmp::Reverse(s.len()));
    mask(text, ordered, mask_with)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn longest_secret_is_masked_whole() {
        assert_eq!(mask_longest_first("bad abcd (abc)", ["abc", "abcd"], "***"), "bad *** (***)");
        // `mask` keeps the caller's order.
        assert_eq!(mask("bad abcd", ["abc", "abcd"], "***"), "bad ***d");
    }

    #[test]
    fn empty_secrets_and_empty_lists_change_nothing() {
        assert_eq!(mask("keep", ["", "zz"], "***"), "keep");
        assert_eq!(mask("keep", [], "***"), "keep");
    }
}
