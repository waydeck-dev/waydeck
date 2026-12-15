use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use openssl::x509::X509;
use tracing::{info, warn};

use crate::crypto::{
    aes_ecb_decrypt, aes_ecb_encrypt, hex_decode, hex_encode, random_bytes, rsa_sign_sha256,
    rsa_verify_sha256, sha256, x509_signature_bytes,
};
use crate::identity::ServerIdentity;

#[derive(Debug, Clone)]
pub struct PendingPinRequest {
    pub unique_id: String,
    pub client_name: String,
    pub created_at: Instant,
}

struct PairingSession {
    unique_id: String,
    client_cert: X509,
    aes_key: [u8; 16],
    server_secret: [u8; 16],
    server_challenge: [u8; 16],
    client_hash: Option<[u8; 32]>,
    created_at: Instant,
}

struct PinBroker {
    pending: Option<PendingPinRequest>,
    submitted_pin: Option<String>,
}

/// Manages Moonlight's 5-phase GameStream/Sunshine pairing handshake.
pub struct PairingManager {
    identity: Arc<ServerIdentity>,
    auto_pin: Option<String>,
    sessions: Mutex<HashMap<String, PairingSession>>,
    pin_broker: Mutex<PinBroker>,
    pin_cv: Condvar,
}

impl PairingManager {
    pub fn new(identity: Arc<ServerIdentity>, auto_pin: Option<String>) -> Self {
        Self {
            identity,
            auto_pin,
            sessions: Mutex::new(HashMap::new()),
            pin_broker: Mutex::new(PinBroker {
                pending: None,
                submitted_pin: None,
            }),
            pin_cv: Condvar::new(),
        }
    }

    /// Returns any currently pending PIN pairing request (for the local admin UI / CLI).
    pub fn pending_request(&self) -> Option<PendingPinRequest> {
        self.pin_broker.lock().unwrap().pending.clone()
    }

    /// Submit a 4-digit PIN entered by the user (or via `waydeck-server moonlight-pin <PIN>`).
    pub fn submit_pin(&self, pin: &str) -> Result<()> {
        let trimmed = pin.trim();
        if trimmed.len() != 4 || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
            bail!("Moonlight pairing PIN must be exactly 4 digits");
        }
        let mut broker = self.pin_broker.lock().unwrap();
        broker.submitted_pin = Some(trimmed.to_owned());
        self.pin_cv.notify_all();
        info!("accepted Moonlight pairing PIN");
        Ok(())
    }

    fn wait_for_pin(&self, unique_id: &str, client_name: &str, timeout: Duration) -> Result<String> {
        if let Some(ref pin) = self.auto_pin {
            info!(unique_id, client = client_name, "using configured --moonlight-auto-pin for pairing");
            return Ok(pin.clone());
        }

        let mut broker = self.pin_broker.lock().unwrap();
        // If user already pre-submitted a PIN before clicking Pair, consume it right away!
        if let Some(pin) = broker.submitted_pin.take() {
            broker.pending = None;
            return Ok(pin);
        }

        broker.pending = Some(PendingPinRequest {
            unique_id: unique_id.to_owned(),
            client_name: client_name.to_owned(),
            created_at: Instant::now(),
        });

        info!(
            unique_id,
            client = client_name,
            "Moonlight pairing requested! Submit the 4-digit PIN shown in Moonlight via `waydeck-server moonlight-pin <PIN>` or the local PIN web page"
        );

        let deadline = Instant::now() + timeout;
        loop {
            if let Some(pin) = broker.submitted_pin.take() {
                broker.pending = None;
                return Ok(pin);
            }
            let now = Instant::now();
            if now >= deadline {
                broker.pending = None;
                bail!("timed out waiting for Moonlight pairing PIN");
            }
            let (guard, _) = self.pin_cv.wait_timeout(broker, deadline - now).unwrap();
            broker = guard;
        }
    }

    /// Handle HTTP `/pair?...` phases 1–4. Returns XML response body.
    pub fn handle_http_pair(&self, params: &HashMap<String, String>) -> String {
        let unique_id = params
            .get("uniqueid")
            .cloned()
            .unwrap_or_else(|| "0123456789ABCDEF".into());

        // Phase 1: getservercert
        if params.get("phrase").map(String::as_str) == Some("getservercert")
            || params.get("getservercert").map(String::as_str) == Some("1")
        {
            match self.phase1_get_server_cert(&unique_id, params) {
                Ok(plaincert_hex) => {
                    return format!(
                        "<?xml version=\"1.0\" encoding=\"utf-8\"?><root status_code=\"200\"><paired>1</paired><plaincert>{plaincert_hex}</plaincert></root>"
                    );
                }
                Err(e) => {
                    warn!(error = %e, unique_id, "Moonlight pairing phase 1 failed");
                    return pair_fail_xml();
                }
            }
        }

        // Phase 2: clientchallenge
        if let Some(challenge_hex) = params.get("clientchallenge") {
            match self.phase2_client_challenge(&unique_id, challenge_hex) {
                Ok(resp_hex) => {
                    return format!(
                        "<?xml version=\"1.0\" encoding=\"utf-8\"?><root status_code=\"200\"><paired>1</paired><challengeresponse>{resp_hex}</challengeresponse></root>"
                    );
                }
                Err(e) => {
                    warn!(error = %e, unique_id, "Moonlight pairing phase 2 failed");
                    return pair_fail_xml();
                }
            }
        }

        // Phase 3: serverchallengeresp
        if let Some(resp_hex) = params.get("serverchallengeresp") {
            match self.phase3_server_challenge_resp(&unique_id, resp_hex) {
                Ok(secret_hex) => {
                    return format!(
                        "<?xml version=\"1.0\" encoding=\"utf-8\"?><root status_code=\"200\"><paired>1</paired><pairingsecret>{secret_hex}</pairingsecret></root>"
                    );
                }
                Err(e) => {
                    warn!(error = %e, unique_id, "Moonlight pairing phase 3 failed");
                    return pair_fail_xml();
                }
            }
        }

        // Phase 4: clientpairingsecret
        if let Some(secret_hex) = params.get("clientpairingsecret") {
            match self.phase4_client_pairing_secret(&unique_id, secret_hex) {
                Ok(()) => {
                    info!(unique_id, "Moonlight client pairing phase 4 succeeded");
                    return "<?xml version=\"1.0\" encoding=\"utf-8\"?><root status_code=\"200\"><paired>1</paired></root>".into();
                }
                Err(e) => {
                    warn!(error = %e, unique_id, "Moonlight pairing phase 4 failed");
                    return pair_fail_xml();
                }
            }
        }

        pair_fail_xml()
    }

    /// Handle HTTPS `/pair?phrase=pairchallenge` (Phase 5).
    pub fn handle_https_pair_challenge(&self, peer_cert: Option<&X509>) -> String {
        let paired = peer_cert
            .map(|c| self.identity.is_cert_paired(c))
            .unwrap_or(false);
        let flag = if paired { 1 } else { 0 };
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><root status_code=\"200\"><paired>{flag}</paired></root>"
        )
    }

    fn phase1_get_server_cert(
        &self,
        unique_id: &str,
        params: &HashMap<String, String>,
    ) -> Result<String> {
        let salt_hex = params
            .get("salt")
            .ok_or_else(|| anyhow!("missing salt in getservercert"))?;
        let client_cert_hex = params
            .get("clientcert")
            .ok_or_else(|| anyhow!("missing clientcert in getservercert"))?;
        let client_name = params
            .get("devicename")
            .cloned()
            .unwrap_or_else(|| "Moonlight".into());

        let salt = hex_decode(salt_hex)?;
        let client_cert_pem = hex_decode(client_cert_hex)?;
        let client_cert = X509::from_pem(&client_cert_pem)?;

        let pin = self.wait_for_pin(unique_id, &client_name, Duration::from_secs(120))?;

        // AES key = SHA-256(salt || pin)[0..16] (GameStream v7+ / Sunshine)
        let mut key_material = Vec::with_capacity(salt.len() + pin.len());
        key_material.extend_from_slice(&salt);
        key_material.extend_from_slice(pin.as_bytes());
        let digest = sha256(&key_material);
        let mut aes_key = [0u8; 16];
        aes_key.copy_from_slice(&digest[..16]);

        let server_secret: [u8; 16] = random_bytes(16)?.try_into().unwrap();
        let server_challenge: [u8; 16] = random_bytes(16)?.try_into().unwrap();

        let mut sessions = self.sessions.lock().unwrap();
        // Prune stale sessions older than 5 minutes
        let now = Instant::now();
        sessions.retain(|_, s| now.duration_since(s.created_at) < Duration::from_secs(300));
        sessions.insert(
            unique_id.to_owned(),
            PairingSession {
                unique_id: unique_id.to_owned(),
                client_cert,
                aes_key,
                server_secret,
                server_challenge,
                client_hash: None,
                created_at: now,
            },
        );

        Ok(hex_encode(&self.identity.cert_pem))
    }

    fn phase2_client_challenge(&self, unique_id: &str, challenge_hex: &str) -> Result<String> {
        let encrypted_challenge = hex_decode(challenge_hex)?;
        let sessions = self.sessions.lock().unwrap();
        let sess = sessions
            .get(unique_id)
            .ok_or_else(|| anyhow!("no active pairing session for {unique_id}"))?;

        let decrypted_challenge = aes_ecb_decrypt(&sess.aes_key, &encrypted_challenge)?;
        if decrypted_challenge.len() < 16 {
            bail!("decrypted clientchallenge too short");
        }

        // SHA-256(decrypted_client_challenge[0..16] || server_cert_sig || server_secret)
        let server_sig = x509_signature_bytes(&self.identity.cert);
        tracing::debug!(
            server_sig_len = server_sig.len(),
            decrypted_challenge_len = decrypted_challenge.len(),
            "Moonlight pairing phase 2"
        );
        let mut hash_input = Vec::with_capacity(16 + server_sig.len() + 16);
        hash_input.extend_from_slice(&decrypted_challenge[..16]);
        hash_input.extend_from_slice(&server_sig);
        hash_input.extend_from_slice(&sess.server_secret);
        let response_hash = sha256(&hash_input);

        let mut plaintext = Vec::with_capacity(48);
        plaintext.extend_from_slice(&response_hash);
        plaintext.extend_from_slice(&sess.server_challenge);

        let encrypted_resp = aes_ecb_encrypt(&sess.aes_key, &plaintext)?;
        Ok(hex_encode(&encrypted_resp))
    }

    fn phase3_server_challenge_resp(&self, unique_id: &str, resp_hex: &str) -> Result<String> {
        let encrypted_resp = hex_decode(resp_hex)?;
        let mut sessions = self.sessions.lock().unwrap();
        let sess = sessions
            .get_mut(unique_id)
            .ok_or_else(|| anyhow!("no active pairing session for {unique_id}"))?;

        let decrypted = aes_ecb_decrypt(&sess.aes_key, &encrypted_resp)?;
        if decrypted.len() < 32 {
            bail!("decrypted serverchallengeresp too short ({})", decrypted.len());
        }
        let mut client_hash = [0u8; 32];
        client_hash.copy_from_slice(&decrypted[..32]);
        sess.client_hash = Some(client_hash);

        let sig = rsa_sign_sha256(&self.identity.pkey, &sess.server_secret)?;
        let mut pairing_secret = Vec::with_capacity(16 + sig.len());
        pairing_secret.extend_from_slice(&sess.server_secret);
        pairing_secret.extend_from_slice(&sig);
        Ok(hex_encode(&pairing_secret))
    }

    fn phase4_client_pairing_secret(&self, unique_id: &str, secret_hex: &str) -> Result<()> {
        let raw = hex_decode(secret_hex)?;
        if raw.len() <= 16 {
            bail!("clientpairingsecret too short");
        }
        let client_secret = &raw[..16];
        let client_sig = &raw[16..];

        let sess = {
            let mut sessions = self.sessions.lock().unwrap();
            sessions
                .remove(unique_id)
                .ok_or_else(|| anyhow!("no active pairing session for {unique_id}"))?
        };

        let expected_hash = sess
            .client_hash
            .ok_or_else(|| anyhow!("pairing phase 3 was not completed"))?;

        // 1. Verify RSA signature over client_secret using client's certificate public key
        let client_pubkey = sess.client_cert.public_key()?;
        if !rsa_verify_sha256(&client_pubkey, client_secret, client_sig)? {
            bail!("clientpairingsecret RSA signature verification failed");
        }

        // 2. Verify SHA-256(server_challenge || client_cert_sig || client_secret) == client_hash
        let client_cert_sig = x509_signature_bytes(&sess.client_cert);
        let mut hash_input = Vec::with_capacity(16 + client_cert_sig.len() + 16);
        hash_input.extend_from_slice(&sess.server_challenge);
        hash_input.extend_from_slice(&client_cert_sig);
        hash_input.extend_from_slice(client_secret);
        let computed = sha256(&hash_input);
        if computed != expected_hash {
            bail!("client pairing hash mismatch (wrong PIN?)");
        }

        self.identity
            .add_paired_client(sess.unique_id, &sess.client_cert)?;
        Ok(())
    }
}

fn pair_fail_xml() -> String {
    "<?xml version=\"1.0\" encoding=\"utf-8\"?><root status_code=\"200\"><paired>0</paired></root>"
        .into()
}
