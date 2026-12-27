use minisign_verify::{PublicKey, Signature};

const PUBLIC_KEY_TEXT: &str =
    include_str!("../../tests/fixtures/minisign2/public.key");

const SIGNATURE_TEXT: &str =
    include_str!("../../tests/fixtures/minisign2/message.txt.minisig2");

const MESSAGE: &[u8] =
    include_bytes!("../../tests/fixtures/minisign2/message.txt");

const DIFFERENT_PUBLIC_KEY: &str =
    "U0ydTozIP3s57PgrY/1q9ZDA1h28+6Yg2Omth5KCXI18cSA/YcLZe3ks";

fn public_key() -> PublicKey {
    PublicKey::decode(PUBLIC_KEY_TEXT)
        .expect("fixture public key must decode")
}

fn signature() -> Signature {
    Signature::decode(SIGNATURE_TEXT)
        .expect("fixture signature must decode")
}

#[test]
fn valid_slh_dsa_signature_is_accepted() {
    public_key()
        .verify(MESSAGE, &signature(), false)
        .expect("valid SLH-DSA signature must verify");
}

#[test]
fn modified_message_is_rejected() {
    let mut modified_message = MESSAGE.to_vec();
    modified_message[0] ^= 1;

    assert!(
        public_key()
            .verify(&modified_message, &signature(), false)
            .is_err(),
        "modified message must not verify"
    );
}

#[test]
fn modified_signature_is_rejected() {
    let lines: Vec<&str> = SIGNATURE_TEXT.lines().collect();
    assert_eq!(lines.len(), 3, "expected a three-line SLH-DSA signature");

    let mut encoded = lines[1].as_bytes().to_vec();
    let index = 100;

    assert!(index < encoded.len());
    encoded[index] = if encoded[index] == b'A' { b'B' } else { b'A' };

    let modified_payload =
        String::from_utf8(encoded).expect("Base64 payload must remain ASCII");

    let modified_signature = format!(
        "{}\n{}\n{}",
        lines[0],
        modified_payload,
        lines[2]
    );

    let decoded = Signature::decode(&modified_signature)
        .expect("modified Base64 should remain structurally decodable");

    assert!(
        public_key().verify(MESSAGE, &decoded, false).is_err(),
        "modified signature must not verify"
    );
}

#[test]
fn modified_trusted_comment_is_rejected() {
    let lines: Vec<&str> = SIGNATURE_TEXT.lines().collect();
    assert_eq!(lines.len(), 3);

    let modified_signature = format!(
        "{}\n{}\n{} modified",
        lines[0],
        lines[1],
        lines[2]
    );

    let decoded = Signature::decode(&modified_signature)
        .expect("modified trusted comment should remain decodable");

    assert!(
        public_key().verify(MESSAGE, &decoded, false).is_err(),
        "modified trusted comment must not verify"
    );
}

#[test]
fn modified_untrusted_comment_does_not_break_signature() {
    let lines: Vec<&str> = SIGNATURE_TEXT.lines().collect();
    assert_eq!(lines.len(), 3);

    let modified_signature = format!(
        "untrusted comment: changed\n{}\n{}",
        lines[1],
        lines[2]
    );

    let decoded = Signature::decode(&modified_signature)
        .expect("changed untrusted comment should remain decodable");

    public_key()
        .verify(MESSAGE, &decoded, false)
        .expect("untrusted comment is not part of the authenticated payload");
}

#[test]
fn different_public_key_is_rejected() {
    let different_key = PublicKey::from_base64(DIFFERENT_PUBLIC_KEY)
        .expect("test public key must decode");

    assert!(
        different_key.verify(MESSAGE, &signature(), false).is_err(),
        "signature from another key must not verify"
    );
}

#[test]
fn malformed_public_key_is_rejected() {
    assert!(
        PublicKey::decode("not a valid public key").is_err()
    );
}

#[test]
fn malformed_signature_is_rejected() {
    assert!(
        Signature::decode("not a valid signature").is_err()
    );
}

#[test]
fn streaming_verification_succeeds() {
    let key = public_key();
    let sig = signature();

    let mut verifier = key
        .verify_stream(&sig)
        .expect("stream verifier must initialize");

    for chunk in MESSAGE.chunks(7) {
        verifier.update(chunk);
    }

    verifier
        .finalize()
        .expect("streaming verification must succeed");
}
