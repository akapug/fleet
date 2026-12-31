#[test]
fn a_citation_names_the_row_and_no_legacy_script() {
    let line = super::cite("c7cafe67-c90f-498f-b5ca-e78910fe221a");
    assert!(line.starts_with("reopen: row c7cafe67 of the owner's record"), "{line}");
    assert!(line.contains("fleet chat ack c7cafe67 done --sha S|--task T|--reply TEXT"), "{line}");
    for gone in ["ownerwords.py", "python3", "--state-root", "fleetd/hooks/"] {
        assert!(!line.contains(gone), "the citation names a legacy script reader ({gone:?}): {line}");
    }
}
