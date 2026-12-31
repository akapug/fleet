use super::*;

    #[test]
    fn used_as_of_reads_credit_and_strength_from_the_facts_alone() {
        let named = || vec!["none=claude,codex".to_owned(), "say=gemini".to_owned(), "default=brief".to_owned()];
        let prepaid = StrengthFacts { prepaid: true, tier_briefs: named(), ..Default::default() };
        assert_eq!(used_as_of(Some("claude"), &prepaid).used_as, UsedAs::Advisor);
        let shut = StrengthFacts { credit_shut: true, ..prepaid.clone() };
        assert_eq!(used_as_of(Some("claude"), &shut).used_as, UsedAs::None);
        let answers = StrengthFacts { answers_only: true, tier_briefs: named(), ..Default::default() };
        assert_eq!(used_as_of(Some("codex"), &answers).used_as, UsedAs::Advisor);
        let cheap = StrengthFacts { tier_briefs: vec!["default=brief".to_owned()], ..Default::default() };
        assert_eq!(used_as_of(Some("gemini"), &cheap).used_as, UsedAs::Builder);
        let unknown = StrengthFacts { prepaid: true, tier_briefs: named(), ..Default::default() };
        let got = used_as_of(Some("unknown"), &unknown);
        assert_eq!(got.used_as, UsedAs::Builder);
        assert_eq!(got.why, "strength not named");
        // A whole rest is none, whatever the credit says, even when family is unknown.
        let rested = StrengthFacts { rested: true, ..prepaid };
        assert_eq!(used_as_of(Some("claude"), &rested).used_as, UsedAs::None);
        assert_eq!(used_as_of(Some("unknown"), &rested).used_as, UsedAs::None);
        assert_eq!(used_as_of(None, &shut).used_as, UsedAs::None);
        assert_eq!(UsedAs::Advisor.word(), "advisor");
    }
