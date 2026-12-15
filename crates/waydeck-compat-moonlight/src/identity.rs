use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use anyhow::{Context, Result};
use openssl::asn1::Asn1Time;
use openssl::bn::{BigNum, MsbOption};
use openssl::hash::MessageDigest;
use openssl::pkey::{PKey, Private};
use openssl::rsa::Rsa;
use openssl::x509::{X509NameBuilder, X509};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::crypto::{random_bytes, x509_fingerprint_hex};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedClientRecord {
    pub unique_id: String,
    pub fingerprint: String,
    pub cert_pem: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PairedStoreFile {
    #[serde(default)]
    clients: Vec<PairedClientRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
struct IdentityMetaFile {
    unique_id: String,
}

pub struct ServerIdentity {
    pub state_dir: PathBuf,
    pub unique_id: String,
    pub cert: X509,
    pub cert_pem: Vec<u8>,
    pub pkey: PKey<Private>,
    /// Keyed by X.509 certificate SHA-256 **fingerprint** (NOT `unique_id`),
    /// because multiple Moonlight clients (e.g. iPhone & macOS) frequently send
    /// the placeholder `uniqueid=0123456789ABCDEF` during pairing.
    paired_by_fp: RwLock<HashMap<String, PairedClientRecord>>,
}

impl ServerIdentity {
    pub fn default_state_dir() -> PathBuf {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join("waydeck/moonlight");
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home).join(".config/waydeck/moonlight");
        }
        PathBuf::from("/tmp/waydeck-moonlight")
    }

    pub fn load_or_generate(state_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(state_dir)
            .with_context(|| format!("failed creating state dir {}", state_dir.display()))?;

        let cert_path = state_dir.join("server.crt");
        let key_path = state_dir.join("server.key");
        let meta_path = state_dir.join("identity.toml");
        let paired_path = state_dir.join("paired_clients.toml");

        let (cert, pkey, cert_pem) = if cert_path.exists() && key_path.exists() {
            let cert_pem = std::fs::read(&cert_path)?;
            let key_pem = std::fs::read(&key_path)?;
            let cert = X509::from_pem(&cert_pem)?;
            let pkey = PKey::private_key_from_pem(&key_pem)?;
            (cert, pkey, cert_pem)
        } else {
            let (cert, pkey) = generate_self_signed_cert()?;
            let cert_pem = cert.to_pem()?;
            let key_pem = pkey.private_key_to_pem_pkcs8()?;
            std::fs::write(&cert_path, &cert_pem)?;
            std::fs::write(&key_path, &key_pem)?;
            info!(dir = %state_dir.display(), "generated new Moonlight server RSA-2048 identity");
            (cert, pkey, cert_pem)
        };

        let unique_id = if meta_path.exists() {
            let raw = std::fs::read_to_string(&meta_path)?;
            toml::from_str::<IdentityMetaFile>(&raw)
                .map(|m| m.unique_id)
                .unwrap_or_else(|_| generate_uuid_v4())
        } else {
            let uid = generate_uuid_v4();
            let raw = toml::to_string_pretty(&IdentityMetaFile {
                unique_id: uid.clone(),
            })?;
            std::fs::write(&meta_path, raw)?;
            uid
        };

        let mut fp_map = HashMap::new();
        if paired_path.exists()
            && let Ok(raw) = std::fs::read_to_string(&paired_path)
            && let Ok(store) = toml::from_str::<PairedStoreFile>(&raw)
        {
            for rec in store.clients {
                fp_map.insert(rec.fingerprint.clone(), rec);
            }
        }

        info!(
            unique_id = %unique_id,
            paired_clients = fp_map.len(),
            dir = %state_dir.display(),
            "loaded Moonlight server identity"
        );

        Ok(Self {
            state_dir: state_dir.to_path_buf(),
            unique_id,
            cert,
            cert_pem,
            pkey,
            paired_by_fp: RwLock::new(fp_map),
        })
    }

    pub fn is_cert_paired(&self, cert: &X509) -> bool {
        let Ok(fp) = x509_fingerprint_hex(cert) else {
            return false;
        };
        self.paired_by_fp
            .read()
            .map(|m| m.contains_key(&fp))
            .unwrap_or(false)
    }

    pub fn add_paired_client(&self, unique_id: String, cert: &X509) -> Result<()> {
        let fp = x509_fingerprint_hex(cert)?;
        let cert_pem = String::from_utf8(cert.to_pem()?)?;
        let display_id = if unique_id == "0123456789ABCDEF" || unique_id.is_empty() {
            format!("client-{}", &fp[..8])
        } else {
            unique_id
        };
        let rec = PairedClientRecord {
            unique_id: display_id.clone(),
            fingerprint: fp.clone(),
            cert_pem,
        };
        {
            let mut fm = self.paired_by_fp.write().unwrap();
            fm.insert(fp.clone(), rec);
        }
        info!(
            client_id = %display_id,
            fingerprint = %&fp[..16],
            total_paired = self.paired_count(),
            "saved paired Moonlight client (keyed by certificate fingerprint)"
        );
        self.save_paired_store()
    }

    /// Remove a paired client by certificate fingerprint OR by its `unique_id`.
    pub fn remove_paired_client(&self, id_or_fp: &str) -> Result<bool> {
        let removed = {
            let mut fm = self.paired_by_fp.write().unwrap();
            if fm.remove(id_or_fp).is_some() {
                true
            } else {
                let target_fp = fm
                    .values()
                    .find(|r| r.unique_id == id_or_fp)
                    .map(|r| r.fingerprint.clone());
                if let Some(fp) = target_fp {
                    fm.remove(&fp).is_some()
                } else {
                    false
                }
            }
        };
        if removed {
            self.save_paired_store()?;
        }
        Ok(removed)
    }

    pub fn paired_count(&self) -> usize {
        self.paired_by_fp.read().map(|m| m.len()).unwrap_or(0)
    }

    pub fn list_paired_clients(&self) -> Vec<PairedClientRecord> {
        let mut list: Vec<PairedClientRecord> = self
            .paired_by_fp
            .read()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();
        list.sort_by(|a, b| a.unique_id.cmp(&b.unique_id).then_with(|| a.fingerprint.cmp(&b.fingerprint)));
        list
    }

    fn save_paired_store(&self) -> Result<()> {
        let clients: Vec<PairedClientRecord> = self
            .paired_by_fp
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect();
        let raw = toml::to_string_pretty(&PairedStoreFile { clients })?;
        std::fs::write(self.state_dir.join("paired_clients.toml"), raw)?;
        Ok(())
    }
}

fn generate_self_signed_cert() -> Result<(X509, PKey<Private>)> {
    let rsa = Rsa::generate(2048)?;
    let pkey = PKey::from_rsa(rsa)?;

    let mut name = X509NameBuilder::new()?;
    name.append_entry_by_text("CN", "NVIDIA GameStream Client")?;
    let name = name.build();

    let mut builder = X509::builder()?;
    builder.set_version(2)?;
    let mut serial = BigNum::new()?;
    serial.rand(128, MsbOption::MAYBE_ZERO, false)?;
    let serial_asn1 = serial.to_asn1_integer()?;
    builder.set_serial_number(&serial_asn1)?;
    builder.set_subject_name(&name)?;
    builder.set_issuer_name(&name)?;
    builder.set_pubkey(&pkey)?;
    let not_before = Asn1Time::days_from_now(0)?;
    let not_after = Asn1Time::days_from_now(3650)?;
    builder.set_not_before(&not_before)?;
    builder.set_not_after(&not_after)?;
    builder.sign(&pkey, MessageDigest::sha256())?;

    Ok((builder.build(), pkey))
}

pub fn generate_uuid_v4() -> String {
    let mut b = random_bytes(16).unwrap_or_else(|_| vec![0x55; 16]);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiple_clients_with_placeholder_unique_id_do_not_overwrite() {
        let dir = std::env::temp_dir().join(format!(
            "waydeck-id-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let id = ServerIdentity::load_or_generate(&dir).unwrap();
        let (iphone_cert, _) = generate_self_signed_cert().unwrap();
        let (mac_cert, _) = generate_self_signed_cert().unwrap();

        id.add_paired_client("0123456789ABCDEF".into(), &iphone_cert)
            .unwrap();
        id.add_paired_client("0123456789ABCDEF".into(), &mac_cert)
            .unwrap();

        assert_eq!(id.paired_count(), 2);
        assert!(id.is_cert_paired(&iphone_cert));
        assert!(id.is_cert_paired(&mac_cert));

        let reloaded = ServerIdentity::load_or_generate(&dir).unwrap();
        assert_eq!(reloaded.paired_count(), 2);
        assert!(reloaded.is_cert_paired(&iphone_cert));
        assert!(reloaded.is_cert_paired(&mac_cert));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
