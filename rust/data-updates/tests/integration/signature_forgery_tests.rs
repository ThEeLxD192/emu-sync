//! `signed_sha256` against signatures and keys that a lenient Ed25519 verifier or base64
//! decoder would let through: altered bits, a malleable S, keys of small order and other
//! encodings of the same bytes. Only the one standard signature of the exact manifest,
//! in standard padded base64, is accepted.

use crate::common::signed_release::{sign_with_test_key, test_release_key};
use base64::{Engine, engine::general_purpose::STANDARD};
use emusync_data_updates::{ReleaseKey, UpdateError, signed_sha256};

const MSI: &str = "EmuSync-x86_64.msi";
/// A valid manifest of v2.0.0 listing "abc" (FIPS 180-2 test vector) as the MSI.
const MANIFEST: &str = "EmuSync release v2.0.0\n\
     ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  EmuSync-x86_64.msi\n";
const ABC_SHA256: [u8; 32] = [
    0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae, 0x22, 0x23,
    0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61, 0xf2, 0x00, 0x15, 0xad,
];

/// The order L of the Ed25519 base point, little-endian (RFC 8032, section 5.1):
/// 2^252 + 27742317777372353535851937790883648493.
const ED25519_GROUP_ORDER: [u8; 32] = [
    0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10,
];

/// The public key built into EmuSync, as `cargo xtask release-public-key` prints it.
const EMUSYNC_RELEASE_KEY_BASE64: &str = "AgMChY3jo4CXUcsj1jp2CgTV/4mjULKivus59JBuzEc=";

/// The standard base64 alphabet of RFC 4648, section 4.
const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// The test key's signature of [`MANIFEST`], as raw bytes and as the base64 text a
/// release carries (without the line break).
fn genuine_signature() -> (Vec<u8>, String) {
    let text = String::from_utf8(sign_with_test_key(MANIFEST.as_bytes())).expect("base64 text");
    let text = text.trim().to_owned();
    let bytes = STANDARD
        .decode(&text)
        .expect("the test signature is base64");
    assert_eq!(bytes.len(), 64, "an Ed25519 signature is 64 bytes");
    (bytes, text)
}

fn check(key: &ReleaseKey, signature: &[u8]) -> Result<[u8; 32], UpdateError> {
    signed_sha256(key, "v2.0.0", MSI, MANIFEST.as_bytes(), signature)
}

fn assert_refused(result: Result<[u8; 32], UpdateError>, case: &str) {
    match result {
        Err(UpdateError::Verification(_)) => {}
        other => panic!("{case}: expected a verification error, got {other:?}"),
    }
}

/// `scalar + multiple * L`, little-endian; the caller keeps the sum below 2^256.
fn add_group_order(scalar: &[u8], multiple: u16) -> [u8; 32] {
    let mut sum = [0u8; 32];
    let mut carry = 0u32;
    for i in 0..32 {
        let total =
            u32::from(scalar[i]) + u32::from(multiple) * u32::from(ED25519_GROUP_ORDER[i]) + carry;
        sum[i] = total as u8;
        carry = total >> 8;
    }
    assert_eq!(carry, 0, "S + {multiple}L does not fit in 32 bytes");
    sum
}

#[test]
fn the_genuine_signature_of_the_manifest_yields_its_hash() {
    let (_, signature) = genuine_signature();

    assert_eq!(
        check(&test_release_key(), signature.as_bytes()).expect("the genuine signature"),
        ABC_SHA256
    );
}

#[test]
fn a_valid_signature_with_any_single_bit_flipped_is_refused() {
    let (signature, _) = genuine_signature();

    for bit in 0..signature.len() * 8 {
        let mut altered_signature = signature.clone();
        altered_signature[bit / 8] ^= 1 << (bit % 8);
        assert_refused(
            check(
                &test_release_key(),
                STANDARD.encode(&altered_signature).as_bytes(),
            ),
            &format!("bit {bit} of the signature flipped"),
        );
    }
}

#[test]
fn a_signature_whose_s_has_the_group_order_added_is_refused() {
    // R || S verifies; R || (S + L) satisfies the same equation modulo L, and only a
    // verifier that requires S < L refuses it (RFC 8032, section 5.1.7).
    let (signature, _) = genuine_signature();
    let (commitment, scalar) = signature.split_at(32);

    for multiple in [1, 2] {
        let malleated_signature = [commitment, &add_group_order(scalar, multiple)].concat();
        assert_ne!(malleated_signature, signature);
        assert_refused(
            check(
                &test_release_key(),
                STANDARD.encode(&malleated_signature).as_bytes(),
            ),
            &format!("S + {multiple}L"),
        );
    }
}

#[test]
fn a_signature_in_another_encoding_of_the_same_bytes_is_refused() {
    let (signature_bytes, signature) = genuine_signature();
    assert!(
        signature.ends_with("==") && !signature[..signature.len() - 2].contains('='),
        "64 bytes end in two padding characters: {signature}"
    );
    let last_symbol = signature.as_bytes()[signature.len() - 3];
    let last_symbol_index = BASE64_ALPHABET
        .iter()
        .position(|symbol| *symbol == last_symbol)
        .expect("a base64 symbol");
    assert_eq!(
        last_symbol_index & 0b1111,
        0,
        "the unused bits of the last symbol are zero in canonical base64"
    );
    let mut nonzero_unused_bits = signature.clone().into_bytes();
    nonzero_unused_bits[signature.len() - 3] = BASE64_ALPHABET[last_symbol_index | 1];

    let mut cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "no padding",
            signature.trim_end_matches('=').as_bytes().to_vec(),
        ),
        (
            "one padding character",
            signature.as_bytes()[..signature.len() - 1].to_vec(),
        ),
        (
            "three padding characters",
            format!("{signature}=").into_bytes(),
        ),
        (
            "nonzero unused bits in the last symbol",
            nonzero_unused_bits,
        ),
        (
            "line break inside",
            format!("{}\n{}", &signature[..44], &signature[44..]).into_bytes(),
        ),
        (
            "CRLF inside",
            format!("{}\r\n{}", &signature[..44], &signature[44..]).into_bytes(),
        ),
        (
            "padding in the middle",
            format!("{}=={}", &signature[..44], &signature[44..]).into_bytes(),
        ),
        (
            "the signature twice",
            STANDARD
                .encode([signature_bytes.as_slice(), &signature_bytes].concat())
                .into_bytes(),
        ),
        (
            "PEM armour",
            format!("-----BEGIN SIGNATURE-----\n{signature}\n-----END SIGNATURE-----\n")
                .into_bytes(),
        ),
    ];
    // The URL-safe alphabet only differs where the standard one has `+` or `/`.
    if signature.contains(['+', '/']) {
        cases.push((
            "URL-safe alphabet",
            signature.replace('+', "-").replace('/', "_").into_bytes(),
        ));
    }

    for (case, signature) in cases {
        assert_refused(check(&test_release_key(), &signature), case);
    }
}

#[test]
fn a_release_key_in_another_encoding_of_the_same_bytes_is_refused() {
    assert_eq!(
        ReleaseKey::from_base64(EMUSYNC_RELEASE_KEY_BASE64).expect("the printed key"),
        ReleaseKey::emusync()
    );
    // 32 bytes: 43 symbols and one `=`; the last symbol `c` (28) carries two unused bits.
    let key = EMUSYNC_RELEASE_KEY_BASE64;
    let key_bytes = STANDARD.decode(key).expect("the printed key is base64");

    for (case, text) in [
        ("URL-safe alphabet", key.replace('/', "_")),
        ("no padding", key.trim_end_matches('=').to_owned()),
        ("two padding characters", format!("{key}=")),
        (
            "nonzero unused bits in the last symbol",
            key.replacen("Ec=", "Ed=", 1),
        ),
        ("space inside", format!("{} {}", &key[..20], &key[20..])),
        (
            "line break inside",
            format!("{}\n{}", &key[..20], &key[20..]),
        ),
        (
            "padding in the middle",
            format!("{}={}", &key[..20], &key[20..]),
        ),
        (
            "the key twice",
            STANDARD.encode([key_bytes.as_slice(), &key_bytes].concat()),
        ),
    ] {
        match ReleaseKey::from_base64(&text) {
            Err(UpdateError::Verification(_)) => {}
            other => panic!("{case}: expected a verification error, got {other:?}"),
        }
    }
}
