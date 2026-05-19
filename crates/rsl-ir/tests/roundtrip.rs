//! `.rir` round-trip: write -> read -> compare.

use ed25519_dalek::SigningKey;
use rand_core::OsRng;
use rsl_crypto::AstHash;
use rsl_ir::{read_rir, write_rir, RirBody};

#[test]
fn round_trip_source_body() {
    let key = SigningKey::generate(&mut OsRng);
    let ah = AstHash::from_bytes([7u8; 32]);
    let body = RirBody::Source("print(42)\n".to_string());

    let bytes = write_rir(ah, body.clone(), &key);
    let read = read_rir(&bytes).expect("read");
    assert_eq!(read.envelope.ast_hash.0, ah.0);
    match (&read.body, &body) {
        (RirBody::Source(a), RirBody::Source(b)) => assert_eq!(a, b),
    }
}

#[test]
fn tampered_body_is_rejected() {
    let key = SigningKey::generate(&mut OsRng);
    let ah = AstHash::from_bytes([1u8; 32]);
    let body = RirBody::Source("print(1)\n".to_string());
    let mut bytes = write_rir(ah, body, &key);
    // Flip a byte well inside the body region.
    let len = bytes.len();
    let mid = len / 2;
    bytes[mid] ^= 0x01;
    let err = read_rir(&bytes).err();
    assert!(err.is_some(), "tampered bytes must be rejected");
}
