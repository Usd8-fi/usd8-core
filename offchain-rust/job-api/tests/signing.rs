use usd8_tee_job_api::{ethereum_address, sign_digest};

#[test]
fn secp256k1_signature_is_low_s_recoverable_and_ethereum_canonical() {
    let private_key = [0u8; 31].into_iter().chain([1]).collect::<Vec<_>>();
    let digest = [0x42u8; 32];
    let signed = sign_digest(&private_key, &digest).unwrap();
    assert_eq!(signed.signer, "0x7e5f4552091a69125d5dfcb7b8c2659029395bdf");
    assert_eq!(signed.signature.len(), 132);
    assert!(signed.signature.starts_with("0x"));
    assert!(matches!(&signed.signature[130..], "1b" | "1c"));
    assert_eq!(signed.digest, format!("0x{}", hex::encode(digest)));
}

#[test]
fn signer_rejects_invalid_key_or_digest_and_derives_expected_address() {
    assert!(sign_digest(&[0u8; 32], &[1u8; 32]).is_err());
    assert!(sign_digest(&[1u8; 32], &[1u8; 31]).is_err());
    assert_eq!(
        ethereum_address(&[0u8; 31].into_iter().chain([1]).collect::<Vec<_>>()).unwrap(),
        "0x7e5f4552091a69125d5dfcb7b8c2659029395bdf"
    );
}

#[test]
fn signatures_match_an_independent_rfc6979_low_s_implementation() {
    // Golden vectors from eth_account (eth-keys, RFC 6979, low-S). They pin the
    // signer's bytes across secp256k1 library upgrades.
    let private_key =
        hex::decode("4c0883a69102937d6231471b5dbb6204fe5129617082792ae468d01a3f362318").unwrap();
    for (digest, expected) in [
        (
            "00".repeat(32),
            "0xb4d8aa580d8befeda7a73aed101e34ff8385da94fd4c2dfbadb11f3ef62edcd36c5263eba18b60349b39a96bfba0ebc57ae5ca0676e3a5c4b37dd6d92080f8cc1b",
        ),
        (
            "11".repeat(32),
            "0x004375c2180a2a322c6b22b43ca111dadb74ddb0a2f96e427eac82982fd68b4e3dfee5991d071b74211a070b6660783820a15fdd5355fabb31702dac53e62c721b",
        ),
        (
            format!("{}fe", "ff".repeat(31)),
            "0x6d93bfbd120f48e49850e5138a4ba69ab68c36f1dd8654ad353820f194fab1fe0d3fb46d82de6c93a46ba8306fe3fe48f18779a7f7ae2a64d50a98be298c265c1c",
        ),
    ] {
        let signed = sign_digest(&private_key, &hex::decode(digest).unwrap()).unwrap();
        assert_eq!(signed.signature, expected);
        assert_eq!(signed.signer, "0x2c7536e3605d9c16a7a3d7b1898e529396a65c23");
    }
}
