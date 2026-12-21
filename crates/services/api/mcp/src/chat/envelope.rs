//! One-time post-quantum envelope for Studio-supplied provider credentials.
//!
//! The envelope protects credentials while they travel from Studio to this
//! server. The server and the selected model provider still necessarily see
//! the credential and any prompt sent to that provider.

use base64::Engine as _;
use ml_kem::{
    kem::{Decapsulate, Kem, KeyExport},
    Ciphertext, MlKem768,
};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use serde::Deserialize;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

const MAX_PENDING: usize = 16;
const KEY_TTL: Duration = Duration::from_secs(180);
const AAD_PREFIX: &str = "aikoql-studio-chat-key:v1:";

type PendingKeys = HashMap<String, (Instant, ml_kem::DecapsulationKey768)>;
static PENDING: std::sync::OnceLock<std::sync::Mutex<PendingKeys>> = std::sync::OnceLock::new();

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SealedCredential {
    key_id: String,
    kem_ciphertext: String,
    nonce: String,
    ciphertext: String,
}

pub(crate) fn issue_key() -> Result<serde_json::Value, String> {
    let pending = PENDING.get_or_init(Default::default);
    let mut keys = pending.lock().unwrap_or_else(|error| error.into_inner());
    keys.retain(|_, (created, _)| created.elapsed() < KEY_TTL);
    if keys.len() >= MAX_PENDING {
        return Err("chat credential envelope capacity reached; retry shortly".into());
    }
    let (private, public) = MlKem768::generate_keypair();
    let id = random_id()?;
    let public_key = base64::engine::general_purpose::STANDARD.encode(public.to_bytes());
    keys.insert(id.clone(), (Instant::now(), private));
    Ok(
        serde_json::json!({"algorithm":"ML-KEM-768 + AES-256-GCM","key_id":id,"public_key":public_key,"expires_in_seconds":180}),
    )
}

pub(crate) fn open_credential(envelope_json: &str) -> Result<zeroize::Zeroizing<String>, String> {
    let sealed: SealedCredential = serde_json::from_str(envelope_json)
        .map_err(|_| "invalid chat credential envelope".to_string())?;
    if sealed.key_id.len() != 32
        || sealed.kem_ciphertext.len() != 1452
        || sealed.nonce.len() != 16
        || sealed.ciphertext.is_empty()
        || sealed.ciphertext.len() > 5484
    {
        return Err("invalid chat credential envelope".into());
    }
    let private = take_key(&sealed.key_id)?;
    decrypt(private, sealed)
}

fn take_key(key_id: &str) -> Result<ml_kem::DecapsulationKey768, String> {
    let pending = PENDING.get_or_init(Default::default);
    let mut keys = pending.lock().unwrap_or_else(|error| error.into_inner());
    keys.retain(|_, (created, _)| created.elapsed() < KEY_TTL);
    keys.remove(key_id)
        .map(|(_, private)| private)
        .ok_or_else(|| "chat credential envelope expired or already used".into())
}

fn decrypt(
    private: ml_kem::DecapsulationKey768,
    sealed: SealedCredential,
) -> Result<zeroize::Zeroizing<String>, String> {
    let kem_ciphertext = decode_kem_ciphertext(&sealed.kem_ciphertext)?;
    let shared = private.decapsulate(&kem_ciphertext);
    let nonce = decode_nonce(&sealed.nonce)?;
    let ciphertext = zeroize::Zeroizing::new(decode_base64(&sealed.ciphertext)?);
    decrypt_payload(shared.as_slice(), &sealed.key_id, nonce, ciphertext)
}

fn decode_kem_ciphertext(encoded: &str) -> Result<Ciphertext<MlKem768>, String> {
    Ciphertext::<MlKem768>::try_from_iter(decode_base64(encoded)?)
        .map_err(|_| "invalid chat credential envelope".into())
}

fn decode_nonce(encoded: &str) -> Result<[u8; 12], String> {
    decode_base64(encoded)?
        .try_into()
        .map_err(|_| "invalid chat credential envelope".into())
}

fn decode_base64(encoded: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| "invalid chat credential envelope".into())
}

fn decrypt_payload(
    shared_secret: &[u8],
    key_id: &str,
    nonce: [u8; 12],
    mut ciphertext: zeroize::Zeroizing<Vec<u8>>,
) -> Result<zeroize::Zeroizing<String>, String> {
    let key = LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, shared_secret)
            .map_err(|_| "invalid chat credential envelope".to_string())?,
    );
    let plaintext = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(format!("{AAD_PREFIX}{key_id}").as_bytes()),
            &mut ciphertext,
        )
        .map_err(|_| "invalid chat credential envelope".to_string())?;
    String::from_utf8(plaintext.to_vec())
        .map(zeroize::Zeroizing::new)
        .map_err(|_| "invalid chat credential envelope".to_string())
}

fn random_id() -> Result<String, String> {
    let mut raw = [0u8; 24];
    getrandom::getrandom(&mut raw)
        .map_err(|_| "could not create chat credential envelope".to_string())?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ml_kem::{kem::Encapsulate, TryKeyInit};
    use ring::aead::Aad;
    use std::io::Write;

    #[test]
    fn one_time_post_quantum_envelope_round_trips_and_rejects_replay() {
        let issued = issue_key().unwrap();
        let key_id = issued["key_id"].as_str().unwrap();
        let public_bytes = base64::engine::general_purpose::STANDARD
            .decode(issued["public_key"].as_str().unwrap())
            .unwrap();
        let public = ml_kem::EncapsulationKey::<MlKem768>::new_from_slice(&public_bytes).unwrap();
        let (kem_ciphertext, shared) = public.encapsulate();
        let nonce = [17u8; 12];
        let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, shared.as_slice()).unwrap());
        let mut ciphertext = b"hf_test_token_with_personal_access".to_vec();
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(format!("{AAD_PREFIX}{key_id}").as_bytes()),
            &mut ciphertext,
        )
        .unwrap();
        let b64 = |value: &[u8]| base64::engine::general_purpose::STANDARD.encode(value);
        let sealed = serde_json::json!({
            "key_id": key_id,
            "kem_ciphertext": b64(kem_ciphertext.as_slice()),
            "nonce": b64(&nonce),
            "ciphertext": b64(&ciphertext),
        })
        .to_string();

        assert_eq!(
            open_credential(&sealed).unwrap().as_str(),
            "hf_test_token_with_personal_access"
        );
        assert!(open_credential(&sealed)
            .unwrap_err()
            .contains("expired or already used"));
        assert!(!issued.to_string().contains("hf_test_token"));
    }

    #[test]
    fn webcrypto_ml_kem_envelope_decrypts_in_rust() {
        let Ok(mut child) = std::process::Command::new("node")
            .args(["-e", WEBCRYPTO_SEAL_SCRIPT])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            eprintln!("skipped WebCrypto interoperability: Node.js is not installed");
            return;
        };
        let (private, public) = MlKem768::generate_keypair();
        let input = serde_json::json!({
            "key_id": "webcrypto-test-key-000000000000",
            "public_key": base64::engine::general_purpose::STANDARD.encode(public.to_bytes()),
            "secret": "browser_encrypted_test_credential"
        });
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "WebCrypto test helper failed");
        let sealed: SealedCredential = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(sealed.key_id, input["key_id"]);
        assert_eq!(
            decrypt(private, sealed).unwrap().as_str(),
            "browser_encrypted_test_credential"
        );
    }

    const WEBCRYPTO_SEAL_SCRIPT: &str = r#"
const {webcrypto}=require('node:crypto');
let input='';process.stdin.setEncoding('utf8');process.stdin.on('data',d=>input+=d);
process.stdin.on('end',async()=>{
  const data=JSON.parse(input),decode=s=>Uint8Array.from(Buffer.from(s,'base64'));
  const publicKey=await webcrypto.subtle.importKey('raw-public',decode(data.public_key),{name:'ML-KEM-768'},false,['encapsulateKey']);
  const result=await webcrypto.subtle.encapsulateKey('ML-KEM-768',publicKey,'AES-GCM',false,['encrypt']);
  const nonce=webcrypto.getRandomValues(new Uint8Array(12));
  const aad=new TextEncoder().encode('aikoql-studio-chat-key:v1:'+data.key_id);
  const ciphertext=await webcrypto.subtle.encrypt({name:'AES-GCM',iv:nonce,additionalData:aad,tagLength:128},result.sharedKey,new TextEncoder().encode(data.secret));
  process.stdout.write(JSON.stringify({key_id:data.key_id,kem_ciphertext:Buffer.from(result.ciphertext).toString('base64'),nonce:Buffer.from(nonce).toString('base64'),ciphertext:Buffer.from(ciphertext).toString('base64')}));
});
"#;
}
