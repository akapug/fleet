//! The choice of tests from the outside, for the score. The first line of stdin is {rules, tests, reds, budget_core_ms}; every
//! line after it is a change, {touched, prices: [[test, core_ms]..]}, and gets one line back: [[test, core_ms, why]..].

use fleetd_land::choose::{Before, Chooser, Known, Rules};
use fleetd_land::kinds::{Answer, Oid, Place, TestId, Touched};
use fleetd_land::seams::{Choose, Past};
use serde::Deserialize;
use std::io::BufRead;

#[derive(Deserialize)]
struct Given {
    rules: Rules,
    tests: Vec<Known>,
    reds: Vec<Before>,
    budget_core_ms: u64,
}

#[derive(Deserialize)]
struct Asked {
    touched: Touched,
    #[serde(default)]
    prices: Vec<(TestId, u64)>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut lines = std::io::stdin().lock().lines();
    let given: Given = serde_json::from_str(&lines.next().ok_or("nothing on stdin")??)?;
    let chooser = Chooser::new(given.rules, &given.tests, &given.reds);
    let any = Oid::try_from("1".repeat(40))?;
    let place = Place { commit: any.clone(), tree: any.clone(), parent: any };
    for line in lines {
        let a: Asked = serde_json::from_str(&line?)?;
        let mut past = Past::default();
        for (test, core_ms) in a.prices {
            past.record(&test, &place.commit, &Answer::Passed, core_ms);
        }
        let c = chooser.choose(&place, &a.touched, &past, given.budget_core_ms);
        println!("{}", serde_json::to_string(&c.tests.iter().map(|p| (&p.test, p.core_ms, &p.why)).collect::<Vec<_>>())?);
    }
    Ok(())
}
