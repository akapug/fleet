use super::*;

fn composed(template: &str, seat: &str) -> String {
    folded(&template.replace("{seat}", seat).replace("{purpose}", "Hold the fold.").replace("{tree}", "").replace("{held}", "2").replace("{width}", "4"))
}

#[test]
fn a_start_first_turn_is_fleets_from_its_template_and_nothing_else_is() {
    for shipped in fleetd_seats::duty::FIRST_TURN_LINES {
        assert_eq!(fleetd_infra::programtext::typed_part(&composed(shipped, "seat-a")), None, "the record's proof knows the shipped first turn");
    }
    let none = Settings::new();
    for template in fleetd_seats::duty::FIRST_TURN_LINES {
        let line = composed(template, "demo-expert");
        assert!(upkeep_prompt(&line, &none), "{line}");
        assert!(upkeep_prompt(&format!("{line}\n\nSTANDING GRANTS: x"), &none), "a card after it");
        assert!(upkeep_prompt(&format!("[from fleet] {line}"), &none), "a poster label before it");
        assert!(!upkeep_prompt(&format!("he wrote: {line}"), &none), "quoted inside his words");
    }
    assert!(!upkeep_prompt("restart the seat after a restart of your process", &none));
    assert!(!upkeep_prompt("You are starting fresh as seat ", &none), "a seat name is one word, never empty");
    let boot = fleetd_seats::panewake_watches::boot_line("fleet-worker-2");
    assert!(upkeep_prompt(&boot, &none), "the boot watch's typed line is fleet's: {boot}");
    assert!(upkeep_prompt(&format!("[from fleet] {boot}"), &none), "a poster label before it");
    assert!(!upkeep_prompt(&format!("he wrote: {boot}"), &none), "quoted inside his words");
    assert!(!upkeep_prompt("Hold the fold. hi", &none));
}
