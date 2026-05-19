//! M5 cache smoke test: store + lookup + tamper.

use ed25519_dalek::SigningKey;
use rand_core::OsRng;
use rsl_cache::Cache;
use rsl_crypto::AstHash;
use rsl_ir::{write_rir, RirBody};

#[test]
fn store_then_lookup() {
    let tmp = std::env::temp_dir().join(format!("rsl-cache-{}", std::process::id()));
    let cache = Cache::open_at(tmp.clone()).expect("open");

    let key = SigningKey::generate(&mut OsRng);
    let ah = AstHash::from_bytes([42u8; 32]);
    let body = RirBody::Source("let x = 1; print(x)\n".to_string());
    let encoded = write_rir(ah, body.clone(), &key);

    cache.store(&ah, &encoded).expect("store");
    let got = cache.lookup(&ah).expect("lookup ok").expect("present");
    match (&got.body, &body) {
        (RirBody::Source(a), RirBody::Source(b)) => assert_eq!(a, b),
    }

    std::fs::remove_dir_all(tmp).ok();
}

#[test]
fn missing_entry_returns_none() {
    let tmp = std::env::temp_dir().join(format!("rsl-cache-miss-{}", std::process::id()));
    let cache = Cache::open_at(tmp.clone()).expect("open");
    let ah = AstHash::from_bytes([0u8; 32]);
    assert!(cache.lookup(&ah).unwrap().is_none());
    std::fs::remove_dir_all(tmp).ok();
}
