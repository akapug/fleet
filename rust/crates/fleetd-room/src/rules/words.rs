/// Prepare a search once, then test each visible message independently.
pub struct SearchWords(Vec<String>);

impl SearchWords {
    /// Unquoted words can stand anywhere. Inside double quotes the text stays together.
    pub fn parse(query: &str) -> Self {
        let mut terms = Vec::new();
        for (i, part) in query.split('"').enumerate() {
            if i % 2 == 1 {
                if !part.trim().is_empty() {
                    terms.push(part.trim().to_lowercase());
                }
            } else {
                for word in part.split_whitespace() {
                    let word = word.trim_matches(|c: char| !c.is_alphanumeric());
                    if !word.is_empty() {
                        terms.push(word.to_lowercase());
                    }
                }
            }
        }
        Self(terms)
    }

    /// Already separated by the caller (voice), or one literal pattern after `--`.
    pub fn literal(terms: &[&str]) -> Self {
        Self(terms.iter().filter(|s| !s.is_empty()).map(|s| s.to_lowercase()).collect())
    }

    /// Where a reader can center a short excerpt.
    pub fn first(&self) -> Option<&str> {
        self.0.first().map(String::as_str)
    }

    /// Each term is a case-insensitive substring, including within identifiers.
    pub fn matches(&self, text: &str) -> bool {
        let lower = text.to_lowercase();
        !self.0.is_empty() && self.0.iter().all(|term| lower.contains(term))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_words_keep_phrases_and_internal_signs() {
        let words = SearchWords::parse("(task/42), \"Blue sky\"!");
        assert!(words.matches("BLUE SKY over task/42."));
        assert!(!words.matches("task/42: blue evening sky"));
        assert!(!words.matches("task 42: blue sky"));
        assert!(!SearchWords::parse("... \"\"").matches("anything"));
        assert!(!SearchWords::literal(&["-flag"]).matches("flag"));
    }
}
