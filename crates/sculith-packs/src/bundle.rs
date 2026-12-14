//! Immutable edition archives built from one bounded source snapshot.
//! ZIP members use the stored method, fixed dates and sorted UTF-8 names.

use std::{collections::BTreeMap, fs, io::Read, path::Path, sync::Arc};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zip::ZipArchive;

use crate::{BedrockManifest, ConversionReport, TextureMap, protection::BedrockEncryption};

pub const MAX_PACK_BYTES: usize = 32 * 1_048_576;
const MAX_FILES: usize = 512;
const MAX_ENTRIES: usize = 1024;
const MAX_DEPTH: usize = 16;
const MAX_FILE_BYTES: u64 = 16 * 1_048_576;

#[derive(Clone)]
pub struct Archive {
    pub bytes: Arc<[u8]>,
    pub sha1: String,
    pub sha256: [u8; 32],
}

pub struct Bundle {
    pub bedrock_id: Uuid,
    pub bedrock_version: String,
    pub java_id: Uuid,
    pub bedrock: Archive,
    pub java: Archive,
    pub report: ConversionReport,
    content_key: String,
}

/// A change to a member of the authored Bedrock pack.
pub enum PackEdit {
    Put { path: String, bytes: Vec<u8> },
    Remove { path: String },
}

/// Frozen Bedrock files and their Java bindings.
#[derive(Clone)]
pub struct PackSource {
    files: BTreeMap<String, Arc<[u8]>>,
    mapping: Option<Arc<TextureMap>>,
    java_override: Option<Archive>,
    external_java: bool,
}

impl PackSource {
    pub fn read(input: &Path, mapping: &Path) -> Result<Self> {
        let root = input
            .canonicalize()
            .context("missing Bedrock pack source")?;
        if root.is_dir() {
            let mut files = snapshot(&root)?;
            let embedded = files.remove("mapping.json");
            let mapping = if mapping.as_os_str().is_empty() {
                embedded
                    .map(|bytes| {
                        ensure!(
                            bytes.len() as u64 <= crate::MAX_JSON_BYTES,
                            "mapping.json exceeds 1 MiB"
                        );
                        crate::parse_json(&bytes).context("invalid mapping.json")
                    })
                    .transpose()?
            } else {
                Some(crate::read_json(mapping)?)
            };
            return Ok(Self {
                files,
                mapping: mapping.map(Arc::new),
                java_override: None,
                external_java: false,
            });
        }
        ensure!(
            root.is_file(),
            "Bedrock pack source must be a directory or regular ZIP archive"
        );
        Self::read_archive(&root, mapping)
            .with_context(|| format!("invalid pack archive {}", root.display()))
    }

    fn read_archive(path: &Path, mapping: &Path) -> Result<Self> {
        let input = fs::File::open(path)?;
        ensure!(
            input.metadata()?.len() <= MAX_PACK_BYTES as u64,
            "archive exceeds 32 MiB"
        );
        let mut archive = ZipArchive::new(input)?;
        ensure!(!archive.has_duplicate_names(), "duplicate ZIP member names");
        ensure!(
            archive.len() <= MAX_ENTRIES,
            "archive exceeds {MAX_ENTRIES} entries"
        );
        let plain = archive.index_for_name("manifest.json").is_some();
        let bundle = archive.index_for_name("bedrock/manifest.json").is_some();
        ensure!(
            plain != bundle,
            "archive must contain one resource pack manifest"
        );
        let use_embedded = mapping.as_os_str().is_empty();

        let mut files = BTreeMap::new();
        let mut embedded_mapping = None;
        let mut total = 0usize;
        for index in 0..archive.len() {
            let mut member = archive.by_index(index)?;
            let name = std::str::from_utf8(member.name_raw())?;
            let directory = member.is_dir();
            ensure!(
                !member.encrypted()
                    && !member.is_symlink()
                    && member.unix_mode().is_none_or(|mode| {
                        let kind = mode & 0o170_000;
                        kind == 0
                            || if directory {
                                kind == 0o040_000
                            } else {
                                kind == 0o100_000
                            }
                    }),
                "pack ZIP members must be unencrypted regular files or directories: {name}"
            );
            let name = if directory {
                name.strip_suffix('/').unwrap_or(name)
            } else {
                name
            };
            if bundle && directory && name == "bedrock" {
                continue;
            }
            if !directory && name == "mapping.json" {
                if use_embedded {
                    let data = read_archive_member(&mut member, crate::MAX_JSON_BYTES)
                        .context("cannot read mapping.json from pack")?;
                    embedded_mapping =
                        Some(crate::parse_json(&data).context("invalid JSON in mapping.json")?);
                }
                continue;
            }
            let name = if bundle {
                name.strip_prefix("bedrock/")
                    .context("bundle entries must be inside bedrock/ or mapping.json")?
            } else {
                name
            };
            validate_member_path(name)?;
            if directory {
                continue;
            }
            ensure!(files.len() < MAX_FILES, "pack exceeds {MAX_FILES} files");
            let name = name.to_owned();
            let limit = MAX_FILE_BYTES.min((MAX_PACK_BYTES - total) as u64);
            let data = read_archive_member(&mut member, limit)
                .with_context(|| format!("cannot read archive member {name}"))?;
            total += data.len();
            files.insert(name, data.into());
        }
        let mapping = if use_embedded {
            embedded_mapping
        } else {
            Some(crate::read_json(mapping)?)
        };
        Ok(Self {
            files,
            mapping: mapping.map(Arc::new),
            java_override: None,
            external_java: false,
        })
    }

    /// Apply edits to a copy. Compile it before using it for delivery.
    pub fn with_edits(&self, edits: Vec<PackEdit>) -> Result<Self> {
        ensure!(edits.len() <= MAX_FILES, "too many pack edits");
        let mut candidate = self.clone();
        for edit in edits {
            let path = match &edit {
                PackEdit::Put { path, .. } | PackEdit::Remove { path } => path,
            };
            validate_member_path(path)?;
            match edit {
                PackEdit::Put { path, bytes } => {
                    ensure!(
                        bytes.len() as u64 <= MAX_FILE_BYTES,
                        "pack member is too large: {path}"
                    );
                    candidate.files.insert(path, bytes.into());
                }
                PackEdit::Remove { path } => {
                    ensure!(
                        candidate.files.remove(&path).is_some(),
                        "missing pack member: {path}"
                    );
                }
            }
        }
        ensure!(
            candidate.files.len() <= MAX_FILES,
            "pack exceeds {MAX_FILES} files"
        );
        let size = candidate
            .files
            .values()
            .fold(0usize, |size, bytes| size.saturating_add(bytes.len()));
        ensure!(size <= MAX_PACK_BYTES, "pack exceeds 32 MiB");
        Ok(candidate)
    }

    /// Freeze a Java pack alongside this Bedrock revision. Never rewrite operator ZIPs.
    pub fn with_java_pack(mut self, path: &Path) -> Result<Self> {
        if !path.as_os_str().is_empty() {
            self.java_override = Some(Archive::read_java(path)?);
        }
        Ok(self)
    }

    /// The server will offer an external Java URL. Do not auto-convert Bedrock files.
    #[must_use]
    pub const fn with_external_java(mut self) -> Self {
        self.external_java = true;
        self
    }

    pub fn compile(&self) -> Result<Bundle> {
        self.compile_for_delivery(None)
    }

    pub fn compile_for_delivery(&self, encryption: Option<&BedrockEncryption>) -> Result<Bundle> {
        let manifest_bytes = self
            .files
            .get("manifest.json")
            .context("missing manifest.json")?;
        ensure!(manifest_bytes.len() <= 1_048_576, "manifest exceeds 1 MiB");
        let manifest: BedrockManifest = crate::bedrock_json::parse(manifest_bytes)
            .context("invalid JSON in Bedrock pack manifest.json")?;
        let original = Uuid::parse_str(&manifest.header.uuid)?;
        ensure!(
            manifest.header.name.len() <= 256,
            "pack name exceeds 256 bytes"
        );
        let version = manifest
            .header
            .version
            .map(|part| part.to_string())
            .join(".");
        let source_hash = snapshot_hash(&self.files);
        let revision =
            encryption.map_or(Ok(source_hash), |cipher| cipher.revision(&source_hash))?;
        let bedrock_id = content_uuid(original, &revision);

        let stage = tempfile::tempdir()?;
        let frozen = stage.path().join("bedrock");
        fs::create_dir(&frozen)?;
        let mut native = self.files.clone();
        native.insert(
            "manifest.json".into(),
            delivery_manifest(manifest_bytes, bedrock_id)?.into(),
        );
        for (name, bytes) in &native {
            let path = frozen.join(name);
            fs::create_dir_all(path.parent().context("missing member parent")?)?;
            fs::write(path, bytes)?;
        }
        let java_root = stage.path().join("java");
        let override_java = self.external_java || self.java_override.is_some();
        let auto;
        let mapping = if let Some(mapping) = &self.mapping {
            mapping.as_ref()
        } else {
            auto = if override_java {
                TextureMap::default()
            } else {
                crate::migration::discover_textures(native.keys())?
            };
            &auto
        };
        let report =
            crate::convert_with_mapping(&frozen, mapping, &java_root, 97, 1, override_java)?;
        let java = match &self.java_override {
            Some(archive) => archive.clone(),
            None => archive(&snapshot(&java_root)?)?,
        };
        let content_key = if let Some(cipher) = encryption {
            cipher.protect(bedrock_id, &mut native)?
        } else {
            String::new()
        };
        let bedrock = archive(&native)?;
        let java_id = content_uuid(original, &java.sha256);
        Ok(Bundle {
            bedrock_id,
            content_key,
            bedrock_version: version,
            java_id,
            bedrock,
            java,
            report,
        })
    }
}

fn delivery_manifest(manifest_bytes: &[u8], bedrock_id: Uuid) -> Result<Vec<u8>> {
    let mut normalized: Value = crate::bedrock_json::parse(manifest_bytes)?;
    ensure!(
        normalized
            .get("dependencies")
            .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty)),
        "pack dependencies are not supported by the single-pack delivery"
    );
    ensure!(
        normalized
            .get("subpacks")
            .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty)),
        "subpack selection is not supported"
    );
    normalized
        .get_mut("header")
        .and_then(Value::as_object_mut)
        .context("missing pack header")?
        .insert("uuid".into(), Value::String(bedrock_id.to_string()));
    let modules = normalized
        .get_mut("modules")
        .and_then(Value::as_array_mut)
        .context("missing pack modules")?;
    for (index, module) in modules.iter_mut().enumerate() {
        // Generated module IDs belong to this immutable generated pack;
        // authored manifests on disk are never rewritten.
        module
            .as_object_mut()
            .context("invalid pack module")?
            .insert(
                "uuid".into(),
                Value::String(content_uuid(bedrock_id, &(index as u64).to_be_bytes()).to_string()),
            );
    }
    Ok(serde_json::to_vec_pretty(&normalized)?)
}

impl Bundle {
    #[must_use]
    pub fn bedrock_content_key(&self) -> &str {
        &self.content_key
    }

    /// Freeze the disk source and compile both editions from that snapshot.
    pub fn prepare(input: &Path, mapping: &Path) -> Result<Self> {
        PackSource::read(input, mapping)?.compile()
    }

    /// Export inspectable artifacts into a new directory without changing source.
    pub fn write(&self, output: &Path) -> Result<()> {
        ensure!(
            self.content_key.is_empty(),
            "encrypted packs require negotiated Bedrock delivery"
        );
        ensure!(!output.try_exists()?, "bundle output already exists");
        let parent = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let stage = tempfile::tempdir_in(parent)?;
        fs::write(stage.path().join("bedrock.mcpack"), &self.bedrock.bytes)?;
        fs::write(stage.path().join("java.zip"), &self.java.bytes)?;
        fs::write(
            stage.path().join("bundle.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "schema_version": 1,
                "bedrock_id": self.bedrock_id.to_string(),
                "bedrock_version": self.bedrock_version,
                "java_id": self.java_id.to_string(),
                "java_sha1": self.java.sha1,
                "bedrock_sha256": hex(&self.bedrock.sha256),
                "java_sha256": hex(&self.java.sha256),
                "conversion": self.report,
            }))?,
        )?;
        fs::rename(stage.path(), output).context("cannot commit pack bundle")?;
        Ok(())
    }
}

impl Archive {
    fn from_bytes(bytes: Vec<u8>) -> Self {
        Self {
            sha1: hex::encode(Sha1::digest(&bytes)),
            sha256: Sha256::digest(&bytes).into(),
            bytes: bytes.into(),
        }
    }

    /// Validate a Java archive without modifying the ZIP bytes.
    ///
    /// # Errors
    /// Rejects unreadable or oversized archives and invalid pack metadata.
    pub fn read_java(path: &Path) -> Result<Self> {
        let bytes = crate::read_bounded(path, MAX_PACK_BYTES as u64)?;
        let mut archive =
            ZipArchive::new(std::io::Cursor::new(&bytes)).context("invalid Java ZIP")?;
        ensure!(
            archive.len() <= MAX_ENTRIES && !archive.has_duplicate_names(),
            "invalid Java pack entries"
        );
        let mut metadata = false;
        let mut total = 0u64;
        for index in 0..archive.len() {
            let mut file = archive.by_index(index)?;
            ensure!(
                !file.encrypted() && !file.is_symlink(),
                "encrypted or linked Java ZIP member"
            );
            let name = std::str::from_utf8(file.name_raw())?;
            let name = name.strip_suffix('/').unwrap_or(name);
            validate_member_path(name)?;
            if file.is_dir() {
                continue;
            }
            let is_metadata = name == "pack.mcmeta";
            let limit = if is_metadata {
                crate::MAX_JSON_BYTES
            } else {
                MAX_FILE_BYTES
            };
            total = total.saturating_add(file.size());
            ensure!(
                total <= crate::MAX_TOTAL_BYTES as u64,
                "Java pack exceeds extracted size limit"
            );
            let data = read_archive_member(&mut file, limit)?;
            if is_metadata {
                let meta: Value = crate::parse_json(&data).context("invalid Java pack.mcmeta")?;
                let pack = meta["pack"]
                    .as_object()
                    .context("missing pack section in pack.mcmeta")?;
                let description = pack.get("description");
                ensure!(
                    matches!(
                        description,
                        Some(Value::String(_) | Value::Object(_) | Value::Array(_))
                    ),
                    "Java pack must declare a description"
                );
                validate_java_format(pack)?;
                metadata = true;
            }
        }
        ensure!(metadata, "Java ZIP needs pack.mcmeta at its root");
        drop(archive);
        Ok(Self::from_bytes(bytes))
    }
}

fn format_version(value: &Value, default_minor: u64) -> Option<(u64, u64)> {
    let pair = match value {
        Value::Number(n) => (n.as_u64()?, default_minor),
        Value::Array(parts) => match parts.as_slice() {
            [major] => (major.as_u64()?, default_minor),
            [major, minor] => (major.as_u64()?, minor.as_u64()?),
            _ => return None,
        },
        _ => return None,
    };
    (pair.0 > 0 && i32::try_from(pair.0).is_ok() && i32::try_from(pair.1).is_ok()).then_some(pair)
}

fn validate_java_format(pack: &serde_json::Map<String, Value>) -> Result<()> {
    if let Some(old) = pack.get("pack_format") {
        ensure!(
            old.as_u64()
                .is_some_and(|n| (1..=i32::MAX as u64).contains(&n)),
            "invalid Java pack_format"
        );
    }
    if pack.contains_key("min_format") || pack.contains_key("max_format") {
        let min = pack
            .get("min_format")
            .and_then(|v| format_version(v, 0))
            .context("invalid Java min_format")?;
        let max = pack
            .get("max_format")
            .and_then(|v| format_version(v, i32::MAX as u64))
            .context("invalid Java max_format")?;
        ensure!(min <= max, "reversed Java pack format range");
    } else {
        ensure!(
            pack.contains_key("pack_format"),
            "Java pack must declare its format"
        );
    }
    Ok(())
}

fn read_archive_member<R: Read>(
    member: &mut zip::read::ZipFile<'_, R>,
    limit: u64,
) -> Result<Vec<u8>> {
    let size = member.size();
    ensure!(size <= limit, "pack member exceeds {limit} bytes");
    let mut bytes = Vec::new();
    member.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 == size, "inconsistent ZIP member size");
    Ok(bytes)
}

fn validate_member_path(path: &str) -> Result<()> {
    ensure!(
        path.len() <= 240
            && path.split('/').enumerate().all(|(depth, part)| {
                depth <= MAX_DEPTH
                    && !matches!(part, "" | "." | "..")
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            }),
        "pack paths require portable ASCII names, at most 240 bytes"
    );
    Ok(())
}

fn snapshot(root: &Path) -> Result<BTreeMap<String, Arc<[u8]>>> {
    fn visit(
        root: &Path,
        dir: &Path,
        depth: usize,
        files: &mut BTreeMap<String, Arc<[u8]>>,
        total: &mut usize,
        entries: &mut usize,
    ) -> Result<()> {
        ensure!(
            depth <= MAX_DEPTH,
            "pack directory nesting exceeds {MAX_DEPTH}"
        );
        for entry in fs::read_dir(dir)? {
            *entries += 1;
            ensure!(
                *entries <= MAX_ENTRIES,
                "pack exceeds {MAX_ENTRIES} directory entries"
            );
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            ensure!(!kind.is_symlink(), "pack source cannot contain symlinks");
            let relative_path = path.strip_prefix(root)?;
            let relative = relative_path
                .components()
                .map(|part| part.as_os_str().to_str().context("pack path is not UTF-8"))
                .collect::<Result<Vec<_>>>()?
                .join("/");
            validate_member_path(&relative)?;
            if kind.is_dir() {
                visit(root, &path, depth + 1, files, total, entries)?;
            } else {
                ensure!(kind.is_file(), "pack members must be regular files");
                ensure!(files.len() < MAX_FILES, "pack exceeds {MAX_FILES} files");
                let data = crate::read_bounded(&path, MAX_FILE_BYTES)?;
                *total += data.len();
                ensure!(*total <= MAX_PACK_BYTES, "pack exceeds 32 MiB");
                ensure!(
                    files.insert(relative, data.into()).is_none(),
                    "duplicate pack path"
                );
            }
        }
        Ok(())
    }
    let mut files = BTreeMap::new();
    visit(root, root, 0, &mut files, &mut 0, &mut 0)?;
    Ok(files)
}

fn snapshot_hash(files: &BTreeMap<String, Arc<[u8]>>) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(b"sculith-pack-snapshot-v1\0");
    for (name, data) in files {
        digest.update((name.len() as u64).to_be_bytes());
        digest.update(name.as_bytes());
        digest.update((data.len() as u64).to_be_bytes());
        digest.update(data);
    }
    digest.finalize().into()
}

fn content_uuid(namespace: Uuid, content: &[u8]) -> Uuid {
    // RFC 9562 UUIDv5: SHA-1(namespace bytes || name), with version/variant bits.
    let mut digest = Sha1::new();
    digest.update(namespace.as_bytes());
    digest.update(content);
    let hash = digest.finalize();
    let mut id = [0; 16];
    id.copy_from_slice(&hash[..16]);
    id[6] = (id[6] & 15) | 0x50;
    id[8] = (id[8] & 63) | 0x80;
    Uuid::from_bytes(id)
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes
        .iter()
        .flat_map(|byte| {
            [
                DIGITS[(byte >> 4) as usize] as char,
                DIGITS[(byte & 15) as usize] as char,
            ]
        })
        .collect()
}

fn archive(files: &BTreeMap<String, Arc<[u8]>>) -> Result<Archive> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in files {
        let offset = out.len() as u32;
        let size = data.len() as u32;
        let crc = crc32fast::hash(data);
        // APPNOTE 6.3.10: stored ZIP, UTF-8 flag, DOS 1980-01-01, no extras.
        out.extend_from_slice(&0x04034b50u32.to_le_bytes());
        for value in [20u16, 0x800, 0, 0, 0x21] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        for value in [crc, size, size] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        for value in [name.len() as u16, 0] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        central.extend_from_slice(&0x02014b50u32.to_le_bytes());
        for value in [0x0314u16, 20, 0x800, 0, 0, 0x21] {
            central.extend_from_slice(&value.to_le_bytes());
        }
        for value in [crc, size, size] {
            central.extend_from_slice(&value.to_le_bytes());
        }
        for value in [name.len() as u16, 0, 0, 0, 0] {
            central.extend_from_slice(&value.to_le_bytes());
        }
        for value in [0o100644u32 << 16, offset] {
            central.extend_from_slice(&value.to_le_bytes());
        }
        central.extend_from_slice(name.as_bytes());
        ensure!(
            out.len() + central.len() + 22 <= MAX_PACK_BYTES,
            "archive exceeds 32 MiB"
        );
    }
    let offset = out.len() as u32;
    let size = central.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x06054b50u32.to_le_bytes());
    for value in [0u16, 0, files.len() as u16, files.len() as u16] {
        out.extend_from_slice(&value.to_le_bytes());
    }
    for value in [size, offset] {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    Ok(Archive::from_bytes(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pack")
    }

    #[test]
    fn snapshot_is_deterministic_and_content_changes_invalidate_cache_ids() {
        let mapping = source().parent().unwrap().join("textures.json");
        let before = fs::read(source().join("manifest.json")).unwrap();
        let first = Bundle::prepare(&source(), &mapping).unwrap();
        let second = Bundle::prepare(&source(), &mapping).unwrap();
        assert_eq!(first.bedrock.bytes, second.bedrock.bytes);
        assert_eq!(first.java.bytes, second.java.bytes);
        assert_eq!(first.java_id, second.java_id);
        assert_eq!(first.bedrock_id, second.bedrock_id);
        assert_eq!(fs::read(source().join("manifest.json")).unwrap(), before);
        let copy = tempfile::tempdir().unwrap();
        for (name, bytes) in snapshot(&source()).unwrap() {
            let target = copy.path().join(name);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, bytes).unwrap();
        }
        fs::write(
            copy.path().join("credits.txt"),
            "Authored example; revised credits.",
        )
        .unwrap();
        let changed = Bundle::prepare(copy.path(), &mapping).unwrap();
        assert_ne!(first.bedrock_id, changed.bedrock_id);
        assert_ne!(first.java_id, changed.java_id);
        // Existing immutable archive bytes never change when source changes.
        assert_eq!(first.bedrock.bytes, second.bedrock.bytes);
        let output = copy.path().join("out");
        first.write(&output).unwrap();
        assert!(first.write(&output).is_err());
        assert_eq!(
            fs::read(output.join("java.zip")).unwrap(),
            first.java.bytes.as_ref()
        );
    }

    #[test]
    fn deflated_pack_and_bundle_match_the_directory_archives() {
        use std::io::Write;
        use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

        let root = source();
        let mapping = root.parent().unwrap().join("textures.json");
        let expected = Bundle::prepare(&root, &mapping).unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let original = snapshot(&root).unwrap();
        for packaged in [false, true] {
            let path = scratch.path().join(if packaged {
                "resources.zip"
            } else {
                "plain.mcpack"
            });
            let mut zip = ZipWriter::new(fs::File::create(&path).unwrap());
            let options =
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            for (name, bytes) in &original {
                zip.start_file(
                    if packaged {
                        format!("bedrock/{name}")
                    } else {
                        name.clone()
                    },
                    options,
                )
                .unwrap();
                zip.write_all(bytes).unwrap();
            }
            if packaged {
                zip.start_file("mapping.json", options).unwrap();
                zip.write_all(&fs::read(&mapping).unwrap()).unwrap();
            }
            zip.finish().unwrap();

            let selected_mapping = if packaged { Path::new("") } else { &mapping };
            let result = Bundle::prepare(&path, selected_mapping).unwrap();
            assert_eq!(result.java.bytes, expected.java.bytes);
            assert_eq!(result.bedrock.bytes, expected.bedrock.bytes);
        }
    }

    #[test]
    fn an_archive_rejects_ambiguous_manifests_before_conversion() {
        use zip::{ZipWriter, write::SimpleFileOptions};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ambiguous.zip");
        let mut zip = ZipWriter::new(fs::File::create(&path).unwrap());
        zip.start_file("manifest.json", SimpleFileOptions::default())
            .unwrap();
        zip.start_file("bedrock/manifest.json", SimpleFileOptions::default())
            .unwrap();
        zip.finish().unwrap();
        let error = Bundle::prepare(&path, Path::new("")).err().unwrap();
        assert!(format!("{error:#}").contains("one resource pack manifest"));
    }

    #[test]
    fn uuid_v5_matches_the_rfc_dns_vector() {
        assert_eq!(
            content_uuid(Uuid::NAMESPACE_DNS, b"www.example.com").to_string(),
            "2ed6657d-e927-568b-95e1-2665a8aea6a2"
        );
    }

    #[test]
    fn bom_in_mapping_keeps_the_same_archives() {
        let root = source();
        let mapping = root.parent().unwrap().join("textures.json");
        let original = Bundle::prepare(&root, &mapping).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let authored = dir.path().join("my-mapping.json");
        let mut bytes = b"\xef\xbb\xbf".to_vec();
        bytes.extend(fs::read(&mapping).unwrap());
        fs::write(&authored, bytes).unwrap();
        let converted = Bundle::prepare(&root, &authored).unwrap();
        assert_eq!(original.java.bytes, converted.java.bytes);
        assert_eq!(original.bedrock.bytes, converted.bedrock.bytes);
    }

    #[test]
    fn malformed_mapping_reports_the_authored_path_and_line() {
        let dir = tempfile::tempdir().unwrap();
        let authored = dir.path().join("my-mapping.json");
        fs::write(&authored, "{\n  \"models\": [}\n").unwrap();
        let error = Bundle::prepare(&source(), &authored).err().unwrap();
        let message = format!("{error:#}");
        assert!(message.contains(&format!("invalid JSON in {}", authored.display())));
        assert!(message.contains("line 2 column"));
    }

    #[test]
    fn bounded_source_rejects_special_paths_and_deep_or_large_trees() {
        let dir = tempfile::tempdir().unwrap();
        let mut path = dir.path().to_owned();
        for _ in 0..=MAX_DEPTH {
            path.push("nested");
        }
        fs::create_dir_all(&path).unwrap();
        assert!(snapshot(dir.path()).is_err());
        let oversized = tempfile::tempdir().unwrap();
        fs::File::create(oversized.path().join("large.png"))
            .unwrap()
            .set_len(MAX_FILE_BYTES + 1)
            .unwrap();
        assert!(snapshot(oversized.path()).is_err());
        #[cfg(unix)]
        {
            let linked = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(
                source().join("manifest.json"),
                linked.path().join("manifest.json"),
            )
            .unwrap();
            assert!(snapshot(linked.path()).is_err());
            let invalid = tempfile::tempdir().unwrap();
            fs::write(invalid.path().join("bad\\name"), b"bad").unwrap();
            assert!(snapshot(invalid.path()).is_err());
        }
    }
}
