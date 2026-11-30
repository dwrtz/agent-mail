use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use ed25519_dalek::SigningKey;
use hkdf::Hkdf;
use hpke::{
    aead::AesGcm128, kdf::HkdfSha256, kem::X25519HkdfSha256, Deserializable, Kem, OpModeR, OpModeS,
    Serializable,
};
use rand_core::OsRng;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};

const INFO: &[u8] = b"agent-mail/0.1 note";
pub fn b64url(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}
pub fn unb64url(s: &str) -> Result<Vec<u8>> {
    Ok(URL_SAFE_NO_PAD.decode(s)?)
}
pub fn content_digest(data: &[u8]) -> String {
    format!("sha-256=:{}:", STANDARD.encode(Sha256::digest(data)))
}
pub fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut buf = [0; N];
    getrandom::getrandom(&mut buf).map_err(|e| anyhow!("randomness unavailable: {e}"))?;
    Ok(buf)
}
fn derived(seed: &str, salt: &[u8], info: &str) -> Result<[u8; 32]> {
    let ikm = unb64url(seed)?;
    ensure!(ikm.len() >= 32, "SIGNING_SEED must be at least 32 bytes");
    let mut out = [0; 32];
    Hkdf::<Sha256>::new(Some(salt), &ikm)
        .expand(info.as_bytes(), &mut out)
        .map_err(|_| anyhow!("key derivation failed"))?;
    Ok(out)
}
pub fn derive_signing_key(seed: &str, handle: &str, version: u32) -> Result<([u8; 32], [u8; 32])> {
    let sk = derived(seed, b"agent-mail/0.1", &format!("sig:{handle}:{version}"))?;
    Ok((sk, SigningKey::from_bytes(&sk).verifying_key().to_bytes()))
}
pub fn multikey_encode(kind: &str, key: &[u8]) -> Result<String> {
    ensure!(key.len() == 32, "public key must be 32 bytes");
    let prefix = match kind {
        "ed25519" => 0xed,
        "x25519" => 0xec,
        _ => bail!("unknown key type"),
    };
    Ok(format!(
        "z{}",
        bs58::encode([[prefix, 1].as_slice(), key].concat()).into_string()
    ))
}
pub fn multikey_decode(s: &str) -> Result<(String, Vec<u8>)> {
    let raw =
        bs58::decode(s.strip_prefix('z').context("expected base58btc multikey")?).into_vec()?;
    ensure!(raw.len() == 34 && raw[1] == 1, "invalid multikey");
    Ok((
        match raw[0] {
            0xed => "ed25519",
            0xec => "x25519",
            _ => bail!("unknown multikey type"),
        }
        .into(),
        raw[2..].to_vec(),
    ))
}
fn aead(key: &[u8], iv: &[u8], aad: &[u8], bytes: &[u8], encrypt: bool) -> Result<Vec<u8>> {
    ensure!(iv.len() == 12, "invalid AES-GCM nonce length");
    let cipher =
        Aes256Gcm::new_from_slice(key).map_err(|_| anyhow!("invalid AES-256-GCM key length"))?;
    let payload = Payload { msg: bytes, aad };
    let nonce = Nonce::from_slice(iv);
    (if encrypt {
        cipher.encrypt(nonce, payload)
    } else {
        cipher.decrypt(nonce, payload)
    })
    .map_err(|_| anyhow!("AES-GCM authentication failed"))
}
pub fn wrap_server_key(seed: &str, key_id: &str, private: &[u8]) -> Result<String> {
    ensure!(private.len() == 32, "expected private key of 32 bytes");
    let iv = random_bytes::<12>()?;
    let key = derived(
        seed,
        b"agent-mail/0.2 server-key",
        &format!("wrap:{key_id}"),
    )?;
    Ok(format!(
        "{}.{}",
        b64url(&iv),
        b64url(&aead(&key, &iv, key_id.as_bytes(), private, true)?)
    ))
}
pub fn unwrap_server_key(seed: &str, key_id: &str, wrapped: &str) -> Result<Vec<u8>> {
    let (iv, ct) = wrapped.split_once('.').context("invalid wrapped key")?;
    let key = derived(
        seed,
        b"agent-mail/0.2 server-key",
        &format!("wrap:{key_id}"),
    )?;
    aead(
        &key,
        &unb64url(iv)?,
        key_id.as_bytes(),
        &unb64url(ct)?,
        false,
    )
}
pub struct EncryptedFile {
    pub stored: Vec<u8>,
    pub key: String,
    pub iv: String,
    pub digest: String,
}
pub fn encrypt_file(plain: &[u8]) -> Result<EncryptedFile> {
    let key = random_bytes::<32>()?;
    let iv = random_bytes::<12>()?;
    let stored = aead(&key, &iv, &[], plain, true)?;
    Ok(EncryptedFile {
        digest: content_digest(&stored),
        stored,
        key: b64url(&key),
        iv: b64url(&iv),
    })
}
pub fn decrypt_file(stored: &[u8], key: &str, iv: &str) -> Result<Vec<u8>> {
    aead(&unb64url(key)?, &unb64url(iv)?, &[], stored, false)
}
pub fn new_key_file(address: &str, actor: &str, key_id: &str) -> Result<Value> {
    let sk = StaticSecret::from(random_bytes::<32>()?);
    let pk = PublicKey::from(&sk);
    Ok(
        json!({"type":"agent-mail-key","v":1,"address":address,"actor":actor,"keyId":key_id,
        "privateKey":b64url(&sk.to_bytes()),"publicKey":b64url(pk.as_bytes())}),
    )
}
pub fn check_key_file(key: &Value) -> Result<()> {
    ensure!(
        key["type"] == "agent-mail-key" && key["v"] == 1 && key["keyId"].is_string(),
        "not an Agent Mail key file"
    );
    let raw: [u8; 32] = unb64url(field(key, "privateKey")?)?
        .try_into()
        .map_err(|_| anyhow!("invalid X25519 key length"))?;
    ensure!(
        b64url(PublicKey::from(&StaticSecret::from(raw)).as_bytes()) == field(key, "publicKey")?,
        "key file public and private halves do not match"
    );
    Ok(())
}
pub fn field<'a>(v: &'a Value, name: &str) -> Result<&'a str> {
    v[name].as_str().with_context(|| format!("missing {name}"))
}
fn hpke_seal<R: rand_core::CryptoRng + rand_core::RngCore>(
    pk: &[u8],
    aad: &[u8],
    plain: &[u8],
    rng: &mut R,
) -> Result<Value> {
    let pk = <X25519HkdfSha256 as Kem>::PublicKey::from_bytes(pk)
        .map_err(|_| anyhow!("invalid HPKE public key"))?;
    let (enc, mut ctx) = hpke::setup_sender::<AesGcm128, HkdfSha256, X25519HkdfSha256, _>(
        &OpModeS::Base,
        &pk,
        INFO,
        rng,
    )
    .map_err(|_| anyhow!("HPKE setup failed"))?;
    let ct = ctx
        .seal(plain, aad)
        .map_err(|_| anyhow!("HPKE seal failed"))?;
    Ok(json!({"enc":b64url(&enc.to_bytes()),"ct":b64url(&ct)}))
}
fn hpke_open(sk: &[u8], info: &[u8], aad: &[u8], enc: &[u8], ct: &[u8]) -> Result<Vec<u8>> {
    let sk = <X25519HkdfSha256 as Kem>::PrivateKey::from_bytes(sk)
        .map_err(|_| anyhow!("invalid HPKE private key"))?;
    let enc = <X25519HkdfSha256 as Kem>::EncappedKey::from_bytes(enc)
        .map_err(|_| anyhow!("invalid HPKE encapsulation"))?;
    let mut ctx = hpke::setup_receiver::<AesGcm128, HkdfSha256, X25519HkdfSha256>(
        &OpModeR::Base,
        &sk,
        &enc,
        info,
    )
    .map_err(|_| anyhow!("HPKE setup failed"))?;
    ctx.open(ct, aad)
        .map_err(|_| anyhow!("HPKE authentication failed"))
}
pub fn seal_note(pk: &[u8], note: &str, actor: &str, payload: &Value) -> Result<Value> {
    hpke_seal(
        pk,
        format!("{note}\n{actor}").as_bytes(),
        &serde_json::to_vec(payload)?,
        &mut OsRng,
    )
}
pub fn open_note(sk: &[u8], note: &str, actor: &str, sealed: &Value) -> Result<Value> {
    let pt = hpke_open(
        sk,
        INFO,
        format!("{note}\n{actor}").as_bytes(),
        &unb64url(field(sealed, "enc")?)?,
        &unb64url(field(sealed, "ct")?)?,
    )?;
    let payload: Value = serde_json::from_slice(&pt)?;
    ensure!(
        payload["v"] == 1 && payload["content"].is_string() && payload["attachments"].is_array(),
        "bad note payload"
    );
    Ok(payload)
}
pub fn seal_payloads(prepared: &Value, payload: &Value) -> Result<Value> {
    let id = field(prepared, "noteId")?;
    let for_target = |target: &Value| -> Result<Value> {
        let actor = field(target, "actor")?;
        let seal = |key: &Value| -> Result<Value> {
            let mut val = seal_note(&unb64url(field(key, "publicKey")?)?, id, actor, payload)?;
            val["keyId"] = Value::String(field(key, "keyId")?.into());
            Ok(val)
        };
        let mut main = seal(target)?;
        main["recipient"] = Value::String(actor.into());
        if let Some(keys) = target["alsoKeys"].as_array().filter(|a| !a.is_empty()) {
            main["copies"] = Value::Array(keys.iter().map(seal).collect::<Result<_>>()?);
        }
        Ok(main)
    };
    let recipients = prepared["recipients"]
        .as_array()
        .context("missing recipients")?;
    Ok(
        json!({"noteId":id,"payloads":recipients.iter().map(for_target).collect::<Result<Vec<_>>>()?,
        "selfPayload":for_target(&prepared["self"])?}),
    )
}
pub fn decrypt_activity(keys: &[Value], activity: &Value) -> Result<Value> {
    let note = &activity["object"];
    let main = &note["am:encrypted"];
    let actor = field(main, "recipient")?;
    for block in std::iter::once(main).chain(note["am:copies"].as_array().into_iter().flatten()) {
        if let Some(key) = keys.iter().find(|k| k["keyId"] == block["keyId"]) {
            return open_note(
                &unb64url(field(key, "privateKey")?)?,
                field(note, "id")?,
                actor,
                block,
            );
        }
    }
    bail!("no matching recipient key")
}

/// RFC 9530 permits multiple dictionary members. Agent Mail requires SHA-256.
pub fn digest_matches(header: &str, body: &[u8]) -> bool {
    let Ok(fields) = sfv::Parser::parse_dictionary(header.as_bytes()) else {
        return false;
    };
    matches!(fields.get("sha-256"),Some(sfv::ListEntry::Item(item)) if item.params.is_empty() && matches!(&item.bare_item,sfv::BareItem::ByteSeq(d) if d.as_slice()==Sha256::digest(body).as_slice()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand_core::{CryptoRng, RngCore};
    fn bytes(v: &Value, field: &str) -> Vec<u8> {
        let text = v[field].as_str().unwrap();
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }
    /// The vector supplies the RFC 9180 input to DeriveKeyPair. Keep deterministic inputs out of the public sealing API.
    struct TestIkm(Option<Vec<u8>>);
    impl CryptoRng for TestIkm {}
    impl RngCore for TestIkm {
        fn next_u32(&mut self) -> u32 {
            unreachable!()
        }
        fn next_u64(&mut self) -> u64 {
            unreachable!()
        }
        fn fill_bytes(&mut self, b: &mut [u8]) {
            b.copy_from_slice(&self.0.take().unwrap())
        }
        fn try_fill_bytes(&mut self, b: &mut [u8]) -> std::result::Result<(), rand_core::Error> {
            self.fill_bytes(b);
            Ok(())
        }
    }
    #[test]
    fn published_ciphertexts_match_byte_for_byte() -> Result<()> {
        let v: Value = serde_json::from_str(include_str!("../../../spec/test-vectors.json"))?;
        for h in [&v["hpke"], &v["agent_keys"]["copy"]] {
            let actual = hpke_seal(
                &bytes(h, "recipient_public"),
                field(h, "aad_utf8")?.as_bytes(),
                field(h, "plaintext_utf8")?.as_bytes(),
                &mut TestIkm(Some(bytes(h, "ikmE"))),
            )?;
            assert_eq!(actual["enc"], h["enc_b64url"]);
            assert_eq!(actual["ct"], h["ct_b64url"]);
        }
        let r = &v["rfc_vectors"]["rfc9180_a11"];
        assert_eq!(
            hpke_open(
                &bytes(r, "skRm"),
                &bytes(r, "info"),
                &bytes(r, "aad"),
                &bytes(r, "enc"),
                &bytes(r, "ct")
            )?,
            field(r, "pt_utf8")?.as_bytes()
        );
        Ok(())
    }
}
