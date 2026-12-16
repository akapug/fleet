use super::{retirement_policy_path, validated_inactive_binding};

const INACTIVE_BINDING: &[u8] =
    br#"{"schema":1,"enabled":false,"words":[],"ratchet_file":null,"baseline":null}"#;

#[test]
fn retirement_footprint_matches_source_policy_and_exact_ledger() {
    let ledger = ".fab/custom-retired-words.json";
    for path in [
        "fab/retired_word.py",
        "fleet/retired_word.py",
        "fab/defaults/settings.d/retired_word.ratchet_file.json",
        "fleet/defaults/settings.d/retired_word.words.json",
        ledger,
    ] {
        assert!(retirement_policy_path(path, ledger), "missed {path}");
    }
    assert!(retirement_policy_path(
        ".fab/retired-words.json",
        ".fab/retired-words.json"
    ));

    for path in [
        "fab/retired_word.py.bak",
        "fleet/tools/retired_word.py",
        "other/retired_word.py",
        "fab/defaults/settings.d/retired_words.json",
        "fleet/defaults/settings.d-old/retired_word.words.json",
        "other/defaults/settings.d/retired_word.words.json",
        ".fab/retired-words.json",
        ".fab/custom-retired-words.json.bak",
        ".fab/custom-retired-words.json/child",
    ] {
        assert!(!retirement_policy_path(path, ledger), "counted {path}");
    }
}

#[test]
fn accepts_complete_inactive_binding() {
    validated_inactive_binding(INACTIVE_BINDING).expect("complete disabled schema 1 binding");
}

#[test]
fn rejects_binding_missing_any_required_field() {
    let binding: serde_json::Value = serde_json::from_slice(INACTIVE_BINDING).unwrap();
    for field in ["schema", "enabled", "words", "ratchet_file", "baseline"] {
        let mut incomplete = binding.clone();
        assert!(incomplete.as_object_mut().unwrap().remove(field).is_some());
        assert!(
            validated_inactive_binding(&serde_json::to_vec(&incomplete).unwrap()).is_err(),
            "accepted a binding without {field}"
        );
    }
}

#[test]
fn rejects_bindings_that_do_not_prove_inactivity() {
    use serde_json::json;

    let binding: serde_json::Value = serde_json::from_slice(INACTIVE_BINDING).unwrap();
    for (field, value) in [
        ("enabled", json!(true)),
        ("enabled", json!("false")),
        ("schema", json!(2)),
        ("schema", json!("1")),
        ("schema", json!(1.0)),
        ("words", json!(["legacy"])),
        ("ratchet_file", json!(".fab/retired-words.json")),
        ("baseline", json!({})),
        ("unknown", serde_json::Value::Null),
    ] {
        let mut changed = binding.clone();
        let _ = changed
            .as_object_mut()
            .unwrap()
            .insert(field.to_owned(), value.clone());
        assert!(
            validated_inactive_binding(&serde_json::to_vec(&changed).unwrap()).is_err(),
            "accepted {field} = {value}"
        );
    }
}

#[test]
fn rejects_malformed_binding_data() {
    for raw in [b"".as_slice(), br#"{"schema":1,"enabled":false"#, b"\xff"] {
        assert!(validated_inactive_binding(raw).is_err(), "accepted {raw:?}");
    }
}
