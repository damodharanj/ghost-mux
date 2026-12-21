//! Web Push: VAPID (RFC 8292) and `aes128gcm` payload encryption (RFC 8291).
//!
//! Messages are encrypted end to end for the subscribing browser, so the push
//! service (Apple, Google, Mozilla) relays them without being able to read them.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Nonce};
use hkdf::Hkdf;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::{PublicKey, SecretKey};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::crypto::{b64_decode, b64url, random_bytes};

/// Record size advertised in the header; one record always holds our payload.
const RECORD_SIZE: u32 = 4096;
const PUSH_TTL_SECS: u64 = 24 * 60 * 60;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Subscription {
    pub endpoint: String,
    /// The browser's P-256 public key (base64url, uncompressed point).
    pub p256dh: String,
    /// The browser's 16-byte auth secret (base64url).
    pub auth: String,
    /// Short description of the device, shown in the UI.
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub created_at: u64,
}

pub struct Vapid {
    key: SigningKey,
    subject: String,
}

impl Vapid {
    /// `private` is the 32-byte secret scalar, base64url.
    pub fn from_private(private: &str, subject: String) -> Option<Self> {
        let bytes = b64_decode(private)?;
        let secret = SecretKey::from_slice(&bytes).ok()?;
        Some(Self { key: SigningKey::from(secret), subject })
    }

    pub fn generate_private() -> String {
        let secret = SecretKey::random(&mut p256::elliptic_curve::rand_core::OsRng);
        b64url(&secret.to_bytes())
    }

    /// The application server key the browser subscribes with (base64url).
    pub fn public_key(&self) -> String {
        b64url(self.key.verifying_key().to_encoded_point(false).as_bytes())
    }

    /// `Authorization` header value for a request to `endpoint`.
    fn authorization(&self, endpoint: &str) -> Result<String, String> {
        let audience = origin_of(endpoint).ok_or("push endpoint is not an https URL")?;
        let exp = now_secs() + 12 * 60 * 60;
        let header = b64url(br#"{"typ":"JWT","alg":"ES256"}"#);
        let claims = b64url(
            serde_json::json!({ "aud": audience, "exp": exp, "sub": self.subject })
                .to_string()
                .as_bytes(),
        );
        let signing_input = format!("{header}.{claims}");
        let signature: Signature = self.key.sign(signing_input.as_bytes());
        Ok(format!(
            "vapid t={}.{}, k={}",
            signing_input,
            b64url(&signature.to_bytes()),
            self.public_key()
        ))
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// `https://host[:port]` of a URL.
fn origin_of(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    let host = rest.split(['/', '?', '#']).next()?;
    (!host.is_empty()).then(|| format!("https://{host}"))
}

/// Encrypts `plaintext` for a subscription (RFC 8291), returning the request body.
pub fn encrypt(plaintext: &[u8], p256dh: &str, auth: &str) -> Result<Vec<u8>, String> {
    let ephemeral = SecretKey::random(&mut p256::elliptic_curve::rand_core::OsRng);
    encrypt_with(plaintext, p256dh, auth, &ephemeral, random_bytes::<16>())
}

fn encrypt_with(
    plaintext: &[u8],
    p256dh: &str,
    auth: &str,
    ephemeral: &SecretKey,
    salt: [u8; 16],
) -> Result<Vec<u8>, String> {
    let ua_public_bytes = b64_decode(p256dh).ok_or("bad p256dh")?;
    let ua_public = PublicKey::from_sec1_bytes(&ua_public_bytes).map_err(|_| "bad p256dh point")?;
    let auth_secret = b64_decode(auth).ok_or("bad auth secret")?;
    let as_public = ephemeral.public_key().to_encoded_point(false);
    let as_public = as_public.as_bytes();

    let shared = p256::ecdh::diffie_hellman(ephemeral.to_nonzero_scalar(), ua_public.as_affine());

    // IKM = HKDF(auth_secret, ecdh_secret, "WebPush: info" || 0 || ua_public || as_public)
    let mut key_info = b"WebPush: info\0".to_vec();
    key_info.extend_from_slice(&ua_public_bytes);
    key_info.extend_from_slice(as_public);
    let mut ikm = [0u8; 32];
    Hkdf::<Sha256>::new(Some(&auth_secret), shared.raw_secret_bytes())
        .expand(&key_info, &mut ikm)
        .map_err(|_| "hkdf")?;

    let prk = Hkdf::<Sha256>::new(Some(&salt), &ikm);
    let mut cek = [0u8; 16];
    let mut nonce = [0u8; 12];
    prk.expand(b"Content-Encoding: aes128gcm\0", &mut cek).map_err(|_| "hkdf")?;
    prk.expand(b"Content-Encoding: nonce\0", &mut nonce).map_err(|_| "hkdf")?;

    // A single, final record: the payload followed by the 0x02 delimiter.
    let mut record = plaintext.to_vec();
    record.push(0x02);
    if record.len() + 16 > RECORD_SIZE as usize {
        return Err("push payload too large".into());
    }
    let cipher = Aes128Gcm::new_from_slice(&cek).map_err(|_| "aes key")?;
    let ciphertext = cipher.encrypt(Nonce::from_slice(&nonce), record.as_slice()).map_err(|_| "aes-gcm")?;

    let mut body = Vec::with_capacity(16 + 4 + 1 + as_public.len() + ciphertext.len());
    body.extend_from_slice(&salt);
    body.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    body.push(as_public.len() as u8);
    body.extend_from_slice(as_public);
    body.extend_from_slice(&ciphertext);
    Ok(body)
}

pub enum SendError {
    /// The subscription no longer exists (404/410) and should be forgotten.
    Gone,
    Other(String),
}

/// Delivers one encrypted message. Blocks for the HTTP round trip.
pub fn send(vapid: &Vapid, sub: &Subscription, payload: &[u8], urgency: &str) -> Result<(), SendError> {
    let body = encrypt(payload, &sub.p256dh, &sub.auth).map_err(SendError::Other)?;
    let authorization = vapid.authorization(&sub.endpoint).map_err(SendError::Other)?;
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(15)).build();
    let result = agent
        .post(&sub.endpoint)
        .set("Authorization", &authorization)
        .set("Content-Encoding", "aes128gcm")
        .set("Content-Type", "application/octet-stream")
        .set("TTL", &PUSH_TTL_SECS.to_string())
        .set("Urgency", urgency)
        .send_bytes(&body);
    match result {
        Ok(_) => Ok(()),
        Err(ureq::Error::Status(404 | 410, _)) => Err(SendError::Gone),
        Err(ureq::Error::Status(code, resp)) => {
            let text = resp.into_string().unwrap_or_default();
            Err(SendError::Other(format!("push service answered {code}: {}", text.trim())))
        }
        Err(e) => Err(SendError::Other(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The worked example from RFC 8291, Appendix A.
    #[test]
    fn encrypts_the_rfc_8291_example() {
        let as_private = SecretKey::from_slice(&b64_decode("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw").unwrap()).unwrap();
        let salt: [u8; 16] = b64_decode("DGv6ra1nlYgDCS1FRnbzlw").unwrap().try_into().unwrap();
        let body = encrypt_with(
            b"When I grow up, I want to be a watermelon",
            "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
            "BTBZMqHH6r4Tts7J_aSIgg",
            &as_private,
            salt,
        )
        .unwrap();
        assert_eq!(
            b64url(&body),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        );
    }

    #[test]
    fn vapid_header_is_a_verifiable_es256_jwt() {
        use p256::ecdsa::signature::Verifier;
        use p256::ecdsa::VerifyingKey;

        let vapid = Vapid::from_private(&Vapid::generate_private(), "mailto:test@example.com".into()).unwrap();
        let header = vapid.authorization("https://push.example.net/send/abc?x=1").unwrap();
        let rest = header.strip_prefix("vapid t=").unwrap();
        let (jwt, key) = rest.split_once(", k=").unwrap();
        assert_eq!(key, vapid.public_key());
        let (signing_input, sig) = jwt.rsplit_once('.').unwrap();
        let claims: serde_json::Value =
            serde_json::from_slice(&b64_decode(signing_input.split('.').nth(1).unwrap()).unwrap()).unwrap();
        assert_eq!(claims["aud"], "https://push.example.net");
        assert_eq!(claims["sub"], "mailto:test@example.com");
        let verifying = VerifyingKey::from_sec1_bytes(&b64_decode(key).unwrap()).unwrap();
        let signature = Signature::from_slice(&b64_decode(sig).unwrap()).unwrap();
        verifying.verify(signing_input.as_bytes(), &signature).unwrap();
    }
}
