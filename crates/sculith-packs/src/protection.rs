//! Bedrock resource-pack encryption. Clients receive the content key with the offer.
//! This keeps loose files out of the downloaded ZIP, but is not access control or DRM.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Write},
    path::Path,
    sync::Arc,
};

use aes::{Aes256, cipher::KeyIvInit};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use serde::Serialize;
use sha2::Sha256;
use uuid::Uuid;

/// Private installation key. Never include it in a manifest, report or packet.
pub struct BedrockEncryption([u8; 32]);

#[derive(Serialize)]
struct Member<'a> {
    path: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<String>,
}

impl BedrockEncryption {
    /// Keep pack IDs stable across restarts and publish a new key atomically on first use.
    /// The key path must be outside any published pack directory.
    pub fn open_or_create(path: &Path) -> Result<Self> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if !path.try_exists()? {
            fs::create_dir_all(parent)?;
            let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
            tmp.write_all(&rand::random::<[u8; 32]>())?;
            tmp.as_file().sync_all()?;
            if let Err(error) = tmp.persist_noclobber(path)
                && error.error.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(error.error.into());
            }
        }
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.is_file() && meta.len() == 32,
            "invalid Bedrock pack key file"
        );
        let mut key = [0u8; 32];
        fs::File::open(path)?.read_exact(&mut key)?;
        Ok(Self(key))
    }

    fn derive(&self, usage: &[u8], identity: &[u8], path: &str) -> Result<[u8; 32]> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0)
            .ok()
            .context("invalid pack encryption key")?;
        mac.update(usage);
        mac.update(identity);
        mac.update(path.as_bytes());
        Ok(mac.finalize().into_bytes().into())
    }

    pub(super) fn revision(&self, source: &[u8; 32]) -> Result<[u8; 32]> {
        self.derive(b"sculith/bedrock/revision/v1\0", source, "")
    }

    // Derive unique 32-byte ASCII keys. Bedrock fixes the IV to the first 16 key
    // bytes, so a change to any input must change both pack and per-file keys.
    fn seal(&self, uuid: Uuid, path: &str, bytes: &mut [u8]) -> Result<String> {
        let material = self.derive(b"sculith/bedrock/member/v1\0", uuid.as_bytes(), path)?;
        let key = URL_SAFE_NO_PAD.encode(&material[..24]);
        let mut cipher =
            cfb8::Encryptor::<Aes256>::new_from_slices(key.as_bytes(), &key.as_bytes()[..16])
                .ok()
                .context("invalid Bedrock pack cipher parameters")?;
        cipher.encrypt(bytes);
        Ok(key)
    }

    pub(super) fn protect(
        &self,
        uuid: Uuid,
        files: &mut BTreeMap<String, Arc<[u8]>>,
    ) -> Result<String> {
        ensure!(
            !files
                .keys()
                .any(|path| path.eq_ignore_ascii_case("contents.json")),
            "contents.json is reserved for generated encrypted packs"
        );
        let mut content = Vec::with_capacity(files.len());
        for (path, bytes) in files.iter_mut() {
            let key = match path.as_str() {
                "manifest.json" | "pack_icon.png" => None,
                _ => Some(self.seal(uuid, path, Arc::make_mut(bytes))?),
            };
            content.push(Member { path, key });
        }
        let mut index =
            serde_json::to_vec(&serde_json::json!({ "version": 1, "content": content }))?;
        let content_key = self.seal(uuid, "contents.json", &mut index)?;
        let mut contents = vec![0; 256];
        // Version zero, magic, eight reserved bytes, Pascal string UUID, then padding.
        contents[4..8].copy_from_slice(&[0xfc, 0xb9, 0xcf, 0x9b]);
        contents[16] = 36;
        contents[17..53].copy_from_slice(uuid.to_string().as_bytes());
        contents.extend(index);
        files.insert("contents.json".into(), contents.into());
        Ok(content_key)
    }
}
