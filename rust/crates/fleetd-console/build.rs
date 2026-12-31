#[path = "src/write_routes.rs"]
pub mod routes;

fn main() {
    let catalog: serde_json::Value = serde_json::from_str(include_str!("../fleetd-store/src/settings/shipped_fleet.json")).unwrap();
    let mut shipped: Vec<String> = serde_json::from_value(catalog["keys"]["console.write_routes"]["default"].clone()).unwrap();
    let mut inline = routes::INLINE.concat();
    shipped.sort_unstable();
    inline.sort_unstable();
    assert_eq!(shipped, inline, "console.write_routes must match write_routes.rs");
}
