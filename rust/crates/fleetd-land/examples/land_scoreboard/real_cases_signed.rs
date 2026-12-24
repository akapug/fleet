// For commits whose front signs the orders it hands to the standing process.

/// The door of a front that holds a key, and a process that stands behind it.
fn signed_door(w: &World) -> LandDuty {
    let public = hex_encode(&ed25519_public_key(&[7; 32]));
    fs::write(w.0.join("fleet/_global/fleetd-front/machine-keys.json"), json!({"keys": [{"pk_hex": public, "state": "current"}]}).to_string()).unwrap();
    let seal: Arc<Seal> = Arc::new(|text| Ok(hex_encode(&ed25519_sign(&[7; 32], text))));
    w.duty().with_seal(seal)
}
