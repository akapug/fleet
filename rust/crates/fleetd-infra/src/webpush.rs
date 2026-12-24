//! Web Push wire crypto: RFC 8291 `aes128gcm` content encryption and RFC 8292 VAPID.
//!
//! The console's owner-device push (fleetd-console `push`) stores each browser's subscription
//! (`p256dh`/`auth`), seals a small JSON body to it here, and POSTs it with a VAPID-signed
//! `Authorization` header. This module is ONLY the crypto and the JWT: endpoint policy,
//! subscription storage, pruning and transport live in the console.

use base64ct::{Base64UrlUnpadded, Encoding};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_128_GCM};
use ring::agreement::{agree_ephemeral, EphemeralPrivateKey, UnparsedPublicKey, ECDH_P256};
use ring::hkdf::{Salt, HKDF_SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use std::io;

/// The VAPID contact claim (`sub`) is the caller's, never a constant: a `mailto:` or `https:`
/// URI the push service can reach the operator at. Apple answers `400 BadJwtToken` to a
/// loopback contact like `mailto:…@localhost`, so the console passes its live
/// `console.push_subject` (the shipped default is the project's public https page). The
/// claim exists so a push service can attribute abuse, and every fleet push goes to
/// endpoints the owner's own devices subscribed.
/// VAPID `exp` is `now + 12h` (the sibling project's vapid.ts; RFC 8292 allows at most 24h).
const VAPID_TTL_S: i64 = 12 * 3600;
/// The aes128gcm single-record size field: plaintexts here are far under it, and the receiver
/// refuses a record size smaller than the record sent.
const RECORD_SIZE: u32 = 4096;

/// base64url, unpadded — the wire form subscription keys and the VAPID public key travel in.
pub fn b64u(data: &[u8]) -> String {
    Base64UrlUnpadded::encode_string(data)
}

/// base64url, unpadded, to bytes; `None` on any character outside the alphabet or bad padding.
pub fn b64u_decode(text: &str) -> Option<Vec<u8>> {
    Base64UrlUnpadded::decode_vec(text).ok()
}

fn unspecified() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "web push crypto refused the inputs")
}

/// The application server's VAPID key pair (RFC 8292): an ES256 P-256 key, kept as its PKCS#8
/// DER so the console can store it in one private file and reload it across restarts.
pub struct Vapid {
    pair: EcdsaKeyPair,
    /// The PKCS#8 DER document this key was built from (or generated as) — what the console's
    /// key file stores and `from_pkcs8` reads back.
    pkcs8: Vec<u8>,
    /// The uncompressed SEC1 point, base64url — the `k=` authorization parameter and the
    /// `applicationServerKey` the browser subscribes with.
    public_b64: String,
}

impl Vapid {
    /// A fresh key pair; `pkcs8()` serializes it for storage.
    pub fn generate() -> Result<Self, io::Error> {
        let rng = SystemRandom::new();
        let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).map_err(|_| unspecified())?;
        Self::from_pkcs8(doc.as_ref())
    }

    /// The key pair a stored PKCS#8 DER document names.
    pub fn from_pkcs8(der: &[u8]) -> Result<Self, io::Error> {
        let rng = SystemRandom::new();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, der, &rng).map_err(|_| unspecified())?;
        let public = pair.public_key().as_ref().to_vec();
        Ok(Self { pair, pkcs8: der.to_vec(), public_b64: b64u(&public) })
    }

    /// The PKCS#8 DER `from_pkcs8` reads back — what the console writes to its key file.
    pub fn pkcs8(&self) -> &[u8] {
        &self.pkcs8
    }

    /// The public key as the page's `data-push-key` and the JWT's `k=` carry it: base64url,
    /// unpadded, of the 65-byte uncompressed point.
    pub fn public_key_b64(&self) -> &str {
        &self.public_b64
    }

    /// The `Authorization: vapid t=<jwt>,k=<public>` header value for one push endpoint.
    /// `audience` is the endpoint's origin (`scheme://host[:port]`), `now_unix` the send time,
    /// and `subject` the VAPID `sub` contact URI — `mailto:` or `https:`, non-localhost.
    pub fn authorization(&self, audience: &str, now_unix: i64, subject: &str) -> Result<String, io::Error> {
        let header = b64u(br#"{"typ":"JWT","alg":"ES256"}"#);
        let claims = serde_json::json!({"aud": audience, "exp": now_unix + VAPID_TTL_S, "sub": subject});
        let payload = b64u(claims.to_string().as_bytes());
        let signing_input = format!("{header}.{payload}");
        let rng = SystemRandom::new();
        let sig = self.pair.sign(&rng, signing_input.as_bytes()).map_err(|_| unspecified())?;
        // ECDSA_P256_SHA256_FIXED_SIGNING yields the raw r||s pair, exactly JOSE's ES256.
        Ok(format!("vapid t={signing_input}.{},k={}", b64u(sig.as_ref()), self.public_b64))
    }
}

/// One RFC 5869 HKDF-Expand step to `len` bytes. `Salt::extract` is HKDF-Extract; expand's
/// `Algorithm` key type asks for one digest's length, and RFC 5869's counter construction makes
/// the first `len` octets of a longer expansion identical to a `len`-octet one, so a 32-byte
/// fill truncated to 16 (the CEK) or 12 (the nonce) IS the short expansion.
fn hkdf_expand(prk: &ring::hkdf::Prk, info: &[&[u8]], len: usize) -> Result<Vec<u8>, io::Error> {
    let mut out = vec![0u8; 32];
    prk.expand(info, HKDF_SHA256)
        .map_err(|_| unspecified())?
        .fill(&mut out)
        .map_err(|_| unspecified())?;
    out.truncate(len);
    Ok(out)
}

/// Seal `plaintext` for one subscription into the aes128gcm body `receive.mjs` opens.
///
/// `subscription_pub` is the browser's `keys.p256dh`: the 65-byte uncompressed P-256 point,
/// base64url-decoded by the caller. `auth_secret` is `keys.auth`, the subscription's auth
/// secret. The body is one record: `salt || rs || 65 || sender_pub || ciphertext || tag`,
/// the plaintext carrying the RFC's last-record delimiter `0x02`.
pub fn seal(subscription_pub: &[u8], auth_secret: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, io::Error> {
    if subscription_pub.len() != 65 || subscription_pub[0] != 0x04 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "p256dh is not a 65-byte uncompressed P-256 point"));
    }
    if auth_secret.is_empty() || auth_secret.len() > 255 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "auth secret is empty or over 255 bytes"));
    }
    let rng = SystemRandom::new();
    let mut salt = [0u8; 16];
    rng.fill(&mut salt).map_err(|_| unspecified())?;

    // RFC 8291 §3.1: ECDH with the subscription's public key; the shared secret is the IKM
    // input of the first HKDF, under salt = the auth secret, info = "WebPush: info\0" ||
    // receiver pub || sender pub — the step the broken sender skipped.
    let ephemeral = EphemeralPrivateKey::generate(&ECDH_P256, &rng).map_err(|_| unspecified())?;
    let sender_pub = ephemeral.compute_public_key().map_err(|_| unspecified())?;
    let peer = UnparsedPublicKey::new(&ECDH_P256, subscription_pub);
    let shared = agree_ephemeral(ephemeral, &peer, |secret| secret.to_vec()).map_err(|_| unspecified())?;

    seal_with(&shared, &salt, sender_pub.as_ref(), subscription_pub, auth_secret, plaintext)
}

/// [`seal`] after its two random draws, so RFC 8291's own example can be checked byte for byte.
fn seal_with(
    shared: &[u8],
    salt: &[u8; 16],
    sender_pub: &[u8],
    subscription_pub: &[u8],
    auth_secret: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, io::Error> {
    let prk = Salt::new(HKDF_SHA256, auth_secret).extract(shared);
    let ikm = hkdf_expand(&prk, &[b"WebPush: info\0", subscription_pub, sender_pub], 32)?;

    // RFC 8291 §3.3/§3.4: the content-encryption key and nonce derive from the body salt.
    let content_prk = Salt::new(HKDF_SHA256, salt).extract(&ikm);
    let cek = hkdf_expand(&content_prk, &[b"Content-Encoding: aes128gcm\0"], 16)?;
    let nonce = hkdf_expand(&content_prk, &[b"Content-Encoding: nonce\0"], 12)?;

    let mut sealed = plaintext.to_vec();
    sealed.push(0x02);
    let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &cek).map_err(|_| unspecified())?);
    let nonce = Nonce::try_assume_unique_for_key(&nonce).map_err(|_| unspecified())?;
    key.seal_in_place_append_tag(nonce, Aad::empty(), &mut sealed).map_err(|_| unspecified())?;

    let mut body = Vec::with_capacity(16 + 4 + 1 + 65 + sealed.len());
    body.extend_from_slice(salt);
    body.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    body.push(65);
    body.extend_from_slice(sender_pub);
    body.extend_from_slice(&sealed);
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b64url_round_trips_without_padding() {
        let raw: Vec<u8> = (0u8..=255).collect();
        let text = b64u(&raw);
        assert!(!text.contains('=') && !text.contains('+') && !text.contains('/'));
        assert_eq!(b64u_decode(&text).unwrap(), raw);
    }

    #[test]
    fn vapid_generates_and_signs_a_jwt() {
        let key = Vapid::generate().unwrap();
        assert_eq!(b64u_decode(key.public_key_b64()).unwrap().len(), 65);
        let auth = key.authorization("https://fcm.googleapis.com", 1_700_000_000, "mailto:ops@example.com").unwrap();
        assert!(auth.starts_with("vapid t=eyJ") && auth.contains(",k="));
        // header.payload.signature: three dot-separated b64url parts inside t=.
        let jwt = auth.strip_prefix("vapid t=").unwrap().split(',').next().unwrap();
        assert_eq!(jwt.split('.').count(), 3);
    }

    #[test]
    fn seal_refuses_a_bad_subscription_key() {
        assert!(seal(&[0u8; 64], &[1u8; 16], b"{}").is_err());
        assert!(seal(&[4u8; 65], &[], b"{}").is_err());
    }

    #[test]
    #[ignore = "needs node receive.mjs and a generated subscription; run by hand"]
    fn seal_for_receive_mjs() {
        let (Ok(priv_), Ok(pub_), Ok(auth)) = (
            std::env::var("WEBPUSH_PROOF_PRIV"),
            std::env::var("WEBPUSH_PROOF_PUB"),
            std::env::var("WEBPUSH_PROOF_AUTH"),
        ) else {
            eprintln!("set WEBPUSH_PROOF_PRIV/PUB/AUTH (base64url) from a generated subscription");
            return;
        };
        let subscription_pub = b64u_decode(&pub_).expect("pub is base64url");
        let auth_secret = b64u_decode(&auth).expect("auth is base64url");
        // A NUL byte inside the text, as the contract's proof demands.
        let plain = b"{\"card\":\"task/24378\"}\0tail";
        let body = seal(&subscription_pub, &auth_secret, plain).expect("seal");
        println!("RECEIVE_ARGS={priv_} {pub_} {auth} {}", b64u(&body));
    }

    /// RFC 8291 section 5, with the shared secret of its appendix A: the body must match the RFC's octet for octet.
    #[test]
    fn seal_matches_the_rfc_8291_example() {
        let d = |text: &str| b64u_decode(text).unwrap();
        let sender = d("BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8");
        let receiver = d("BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4");
        let body = seal_with(
            &d("kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs"),
            &d("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap(),
            &sender,
            &receiver,
            &d("BTBZMqHH6r4Tts7J_aSIgg"),
            b"When I grow up, I want to be a watermelon",
        )
        .unwrap();
        assert_eq!(
            b64u(&body),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8w\
             EqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        );
    }

    #[test]
    fn a_seal_never_repeats_its_salt_or_sender_key() {
        let peer = b64u_decode(Vapid::generate().unwrap().public_key_b64()).unwrap();
        let (a, b) = (seal(&peer, &[7u8; 16], b"{}").unwrap(), seal(&peer, &[7u8; 16], b"{}").unwrap());
        assert!(a[..16] != b[..16] && a[21..86] != b[21..86]);
    }

    #[test]
    fn seal_builds_the_receiver_layout() {
        // A structurally valid (not on-curve checked here — agree_ephemeral does that) 65-byte
        // point is refused by ring, so use a real generated one: the VAPID public key doubles
        // as a valid P-256 point for the ECDH peer role in this shape test only if curve math
        // accepts it — it does not have to; what is asserted is the refusal path stays a typed
        // error, never a panic. The real decrypt proof is `node receive.mjs` on a live send.
        let key = Vapid::generate().unwrap();
        let peer = b64u_decode(key.public_key_b64()).unwrap();
        // peer IS a valid uncompressed P-256 point (VAPID's own public key), so seal must succeed
        // and produce salt(16) || rs(4) || 65 || pub(65) || ct+tag(16).
        let body = seal(&peer, &[7u8; 16], br#"{"card":"x"}"#).unwrap();
        assert_eq!(&body[16..20], &4096u32.to_be_bytes());
        assert_eq!(body[20], 65);
        assert_eq!(body[21], 0x04);
        assert_eq!(body.len(), 16 + 4 + 1 + 65 + br#"{"card":"x"}"#.len() + 1 + 16);
    }
}
