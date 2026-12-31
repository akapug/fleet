use super::guard_profile;

#[test]
fn profile_matches_git_config_section_parsing() {
    let cases = [
        ("[fab \"guard\"]\n\tProfile = sample\n", Some("sample")),
        (
            "# repo settings\n[fab \"guard\"] ; section note\n\t; profile note\n\tProfile = sample\n",
            Some("sample"),
        ),
        (
            "[fab \"guard\"]\n\tProfile = sample # literal value text\n",
            Some("sample # literal value text"),
        ),
        (
            "[fab \"guard\"]\n\tProfile = first\n[fab \"guard\"] # section note\n\tprofile = sample\n",
            Some("sample"),
        ),
    ];
    for (config, expected) in cases {
        assert_eq!(guard_profile(config).as_deref(), expected, "{config:?}");
    }
}
