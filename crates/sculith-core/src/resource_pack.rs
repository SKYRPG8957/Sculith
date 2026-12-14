//! Delivery of immutable editions compiled from the authored Bedrock source.

pub(crate) mod java;

use self::java::{JavaArchive, JavaHost};

use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    fs::File,
    io,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock, TryLockError, Weak},
    time::Duration,
};

use bytes::Bytes;
use sculith_config::{AdvancedConfiguration, resource_pack::BedrockPack};
use sculith_nbt::{Nbt, NbtCompound, deserializer::NbtReadHelperBedrock, tag::NbtTag};
pub use sculith_packs::bundle::PackEdit;
use sculith_packs::{
    ModelMapping, SoundMapping,
    bundle::{Bundle, PackSource},
    protection::BedrockEncryption,
};
use sculith_protocol::bedrock::{
    SubClient, client::VANILLA_ACTOR_IDENTIFIERS, packet_encoder::BedrockBatchEncoder,
};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{OnceCell, Semaphore},
    time::timeout,
};

use crate::server::Server;

const MAX_HTTP_HEADERS: usize = 16 * 1024;
const HTTP_CONNECTIONS: usize = 32;
const HEADER_TIMEOUT: Duration = Duration::from_secs(5);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_LIVE_REVISIONS: usize = 4;
// One cold download advances by a window of at most fourteen NetherNet segments.
pub(crate) const BEDROCK_PACK_CHUNK_SIZE: u32 = 128 * 1024;

struct PackFrame {
    digest: [u8; 32],
    encoder: BedrockBatchEncoder,
    bytes: Arc<OnceCell<Bytes>>,
}

pub struct SharedPack {
    pub bundle: Bundle,
    pub(crate) bedrock: BedrockPack,
    java_path: String,
    frames: Mutex<VecDeque<PackFrame>>,
}

struct Revisions<P = SharedPack, S = PackSource> {
    source: S,
    active: Arc<P>,
    retired: Vec<Weak<P>>,
}

impl<P: JavaArchive, S> Revisions<P, S> {
    fn resolve(&self, path: Option<&str>) -> Option<Arc<P>> {
        let Some(path) = path else {
            return Some(self.active.clone());
        };
        if path == self.active.path() {
            return Some(self.active.clone());
        }
        self.retired
            .iter()
            .filter_map(Weak::upgrade)
            .find(|pack| path == pack.path())
    }

    fn publish(&mut self, pack: Arc<P>) -> io::Result<()> {
        self.retired.retain(|pack| pack.strong_count() > 0);
        if Arc::strong_count(&self.active) > 1 {
            if self.retired.len() >= MAX_LIVE_REVISIONS - 1 {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "too many pack revisions in use",
                ));
            }
            self.retired.push(Arc::downgrade(&self.active));
        }
        self.active = pack;
        Ok(())
    }
}

fn try_edit(editing: &Mutex<()>) -> io::Result<std::sync::MutexGuard<'_, ()>> {
    match editing.try_lock() {
        Ok(guard) => Ok(guard),
        Err(TryLockError::Poisoned(error)) => Ok(error.into_inner()),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "pack edit in progress",
        )),
    }
}

pub struct SharedResources {
    encryption: Option<BedrockEncryption>,
    pub(crate) external_java: bool,
    revisions: RwLock<Revisions>,
    editing: Mutex<()>,
    // The authored files can change. Bindings stay stable for clients with older packs.
    models: Vec<ModelMapping>,
    sounds: Vec<SoundMapping>,
    form_icons: BTreeMap<String, String>,
    pub actor_identifiers: Bytes,
    http_slots: Semaphore,
}

const BEDROCK_KEY_FILE: &str = "data/bedrock-pack.key";

fn load_shared_source(
    shared: &sculith_config::resource_pack::SharedResourcePackConfig,
    external_java: bool,
) -> io::Result<PackSource> {
    let root = shared.source.canonicalize()?;
    if shared.encrypt {
        std::fs::create_dir_all("data")?;
    }
    // Switching encryption off must never publish a key left by a previous run.
    if (shared.encrypt || Path::new(BEDROCK_KEY_FILE).try_exists()?)
        && Path::new("data").canonicalize()?.starts_with(&root)
    {
        return Err(io::Error::other(
            "pack source cannot contain the server data directory",
        ));
    }
    if !shared.java_pack.as_os_str().is_empty()
        && shared.java_pack.canonicalize()?.starts_with(&root)
    {
        return Err(io::Error::other(
            "place the Java ZIP outside the Bedrock pack directory",
        ));
    }
    let source = PackSource::read(&root, &shared.mapping).map_err(invalid_pack)?;
    if external_java {
        Ok(source.with_external_java())
    } else {
        source
            .with_java_pack(&shared.java_pack)
            .map_err(invalid_pack)
    }
}

fn validate_external_java(
    java: &sculith_config::resource_pack::JavaResourcePackConfig,
    local_pack: &Path,
) -> io::Result<()> {
    if !local_pack.as_os_str().is_empty() {
        return Err(io::Error::other(
            "choose a local Java ZIP or an external Java URL",
        ));
    }
    let url = reqwest::Url::parse(&java.url).map_err(invalid_pack)?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || (!java.sha1.is_empty()
            && (java.sha1.len() != 40 || !java.sha1.bytes().all(|b| b.is_ascii_hexdigit())))
    {
        return Err(io::Error::other("invalid external Java pack URL or SHA-1"));
    }
    Ok(())
}

async fn filter_optional_packs(
    bedrock: &mut sculith_config::resource_pack::BedrockResourcePackConfig,
) -> io::Result<()> {
    if bedrock.enabled && !bedrock.force && !bedrock.packs.is_empty() {
        // Pack info, downloads, and the stack must use the same offer list.
        let mut packs = std::mem::take(&mut bedrock.packs);
        bedrock.packs = tokio::task::spawn_blocking(move || {
            packs.retain_mut(|pack| {
                if !pack.download_url.is_empty() {
                    return true;
                }
                match open_local_bedrock_pack(pack) {
                    Ok((path, _)) => {
                        // Do not substitute another fallback after the offer is made.
                        pack.path = Some(path);
                        true
                    }
                    Err(error) => {
                        tracing::warn!(
                            pack_id = %pack.uuid, version = %pack.version, %error,
                            "Skipping unavailable optional Bedrock resource pack"
                        );
                        false
                    }
                }
            });
            packs
        })
        .await
        .map_err(io::Error::other)?;
    }
    Ok(())
}

/// Prepare Bedrock offers and compile shared packs before listeners or worlds are opened.
///
/// # Errors
/// Returns an error for conflicting edition settings, an invalid proxy pack origin,
/// invalid source assets, or a failed compiler task.
pub async fn prepare(
    config: &mut AdvancedConfiguration,
) -> io::Result<Option<Arc<SharedResources>>> {
    let Some(shared) = config.resource_pack.shared.clone() else {
        filter_optional_packs(&mut config.resource_pack.bedrock).await?;
        return Ok(None);
    };
    if config.resource_pack.bedrock.enabled {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "choose either shared or manual Bedrock resource packs",
        ));
    }
    let java = &mut config.resource_pack.java;
    let external_java = java.enabled;
    if external_java {
        validate_external_java(java, &shared.java_pack)?;
    } else if config.networking.proxy.enabled && config.networking.java.enabled {
        proxy_java_pack_origin(&java.url)?;
    }
    let required = shared.required;
    let (source, bundle, encryption) = tokio::task::spawn_blocking(move || {
        let source = load_shared_source(&shared, external_java)?;
        let encryption = shared
            .encrypt
            .then(|| BedrockEncryption::open_or_create(Path::new(BEDROCK_KEY_FILE)))
            .transpose()
            .map_err(invalid_pack)?;
        let bundle = source
            .compile_for_delivery(encryption.as_ref())
            .map_err(invalid_pack)?;
        Ok::<_, io::Error>((source, bundle, encryption))
    })
    .await
    .map_err(io::Error::other)??;
    let pack = Arc::new(SharedPack::new(bundle));
    if !external_java {
        java.enabled = true;
        java.force = required;
        java.sha1.clone_from(&pack.bundle.java.sha1);
    }
    let bedrock = &mut config.resource_pack.bedrock;
    bedrock.enabled = true;
    bedrock.force = required;
    bedrock.packs = vec![pack.bedrock.clone()];
    let report = &pack.bundle.report;
    tracing::info!(
        encrypted = encryption.is_some(),
        java_override = report.java_override,
        player_animations = report.animations.player_clips.len(),
        flipbooks = report.animations.flipbooks.len(),
        skipped_animations = report.animations.skipped.len(),
        textures = report.converted_textures,
        sounds = report.converted_sounds.len(),
        models = report.converted_models.len(),
        "Loaded shared resource pack"
    );
    for reason in &report.animations.skipped {
        tracing::warn!("Resource pack conversion: {reason}");
    }
    let actor_identifiers = actor_identifiers(&report.converted_models)?;
    Ok(Some(Arc::new(SharedResources {
        encryption,
        external_java,
        models: report.converted_models.clone(),
        sounds: report.converted_sounds.clone(),
        form_icons: report.form_icons.clone(),
        revisions: RwLock::new(Revisions {
            source,
            active: pack,
            retired: Vec::new(),
        }),
        editing: Mutex::new(()),
        actor_identifiers,
        http_slots: Semaphore::new(HTTP_CONNECTIONS),
    })))
}

fn resolve_pack_path(pack: &BedrockPack) -> Option<PathBuf> {
    pack.path.as_ref().map_or_else(
        || {
            [
                format!("resource_packs/{}_{}.zip", pack.uuid, pack.version),
                format!("resource_packs/{}_{}.mcpack", pack.uuid, pack.version),
                format!("resource_packs/{}.zip", pack.uuid),
                format!("resource_packs/{}.mcpack", pack.uuid),
            ]
            .into_iter()
            .map(PathBuf::from)
            .find(|path| path.is_file())
        },
        |path| path.is_file().then(|| path.clone()),
    )
}

fn open_local_bedrock_pack(pack: &BedrockPack) -> io::Result<(PathBuf, File)> {
    let path = resolve_pack_path(pack)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "pack file not found on disk"))?;
    let file = File::open(&path)
        .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pack path is not a file",
        ));
    }
    if metadata.len() == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pack file is empty",
        ));
    }
    Ok((path, file))
}

#[expect(
    clippy::verbose_file_reads,
    reason = "read from the same file handle that was validated"
)]
pub(crate) async fn read_local_bedrock_pack(pack: BedrockPack) -> io::Result<(Arc<[u8]>, Vec<u8>)> {
    tokio::task::spawn_blocking(move || {
        use std::io::Read;

        let (_, mut file) = open_local_bedrock_pack(&pack)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        if bytes.is_empty() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let hash = Sha256::digest(&bytes).to_vec();
        Ok((bytes.into(), hash))
    })
    .await
    .map_err(io::Error::other)?
}

fn invalid_pack(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("shared resource pack: {error:#}"),
    )
}

fn proxy_java_pack_origin(value: &str) -> io::Result<reqwest::Url> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "shared packs with a Java proxy require engine.resource_pack.java.url \
             to be an HTTP(S) origin such as https://packs.example.org",
        )
    };
    let (_, authority) = value.split_once("://").ok_or_else(invalid)?;
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    if authority.contains(['/', '\\', '@', '?', '#'])
        || value
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(invalid());
    }
    let url = reqwest::Url::parse(value).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || url.port() == Some(0)
    {
        return Err(invalid());
    }
    Ok(url)
}

fn actor_identifiers(models: &[sculith_packs::ModelMapping]) -> io::Result<Bytes> {
    if models.is_empty() {
        return Ok(Bytes::from_static(VANILLA_ACTOR_IDENTIFIERS));
    }
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid actor registry");
    let mut reader = NbtReadHelperBedrock::new(io::Cursor::new(VANILLA_ACTOR_IDENTIFIERS));
    let mut registry = Nbt::read(&mut reader).map_err(io::Error::other)?;
    let Some(NbtTag::List(actors)) = registry.root_tag.child_tags.get_mut("idlist") else {
        return Err(invalid());
    };
    let mut names: HashSet<String> = actors
        .iter()
        .filter_map(NbtTag::extract_compound)
        .filter_map(|actor| actor.get_string("id").map(str::to_owned))
        .collect();
    // Geyser reserves this range for custom actors; vanilla actor IDs stay intact.
    let mut runtime_id = actors
        .iter()
        .filter_map(NbtTag::extract_compound)
        .filter_map(|actor| actor.get_int("rid"))
        .max()
        .unwrap_or(0)
        .max(99_999);
    for model in models {
        if !names.insert(model.bedrock.clone()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Duplicate actor identifier: {}", model.bedrock),
            ));
        }
        runtime_id = runtime_id.checked_add(1).ok_or_else(invalid)?;
        let mut actor = NbtCompound::new();
        actor.put_string("id", model.bedrock.clone());
        actor.put_string("bid", String::new());
        actor.put_int("rid", runtime_id);
        actor.put_bool("hasspawnegg", false);
        actor.put_bool("summonable", true);
        actor.put_bool("experimental", false);
        actors.push(NbtTag::Compound(actor));
    }
    Ok(registry.write_bedrock())
}

impl SharedResources {
    pub fn snapshot(&self) -> Arc<SharedPack> {
        self.revisions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .clone()
    }

    fn apply_edits(&self, edits: Vec<PackEdit>) -> io::Result<Arc<SharedPack>> {
        self.replace_source(|| {
            self.revisions
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .source
                .with_edits(edits)
                .map_err(invalid_pack)
        })
    }

    fn replace_source(
        &self,
        load: impl FnOnce() -> io::Result<PackSource>,
    ) -> io::Result<Arc<SharedPack>> {
        let _editing = try_edit(&self.editing)?;
        let source = load()?;
        let bundle = source
            .compile_for_delivery(self.encryption.as_ref())
            .map_err(invalid_pack)?;
        if bundle.report.converted_models != self.models
            || bundle.report.converted_sounds != self.sounds
            || bundle.report.form_icons != self.form_icons
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "resource pack bindings changed; restart to apply model, sound or form icon bindings",
            ));
        }
        let mut revisions = self
            .revisions
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if bundle.bedrock_id == revisions.active.bundle.bedrock_id
            && bundle.java_id == revisions.active.bundle.java_id
        {
            revisions.source = source;
            return Ok(revisions.active.clone());
        }
        let pack = Arc::new(SharedPack::new(bundle));
        revisions.publish(pack.clone())?;
        revisions.source = source;
        Ok(pack)
    }

    pub fn model(&self, name: &str) -> Option<&ModelMapping> {
        self.models.iter().find(|mapping| mapping.java == name)
    }

    pub(crate) fn form_icon(&self, path: &str) -> Option<&str> {
        self.form_icons
            .get(path.strip_suffix(".png").unwrap_or(path))
            .map(String::as_str)
    }

    /// Resolve a shared Java sound identifier to its authored Bedrock event name.
    pub fn bedrock_sound_name<'a>(&'a self, sound_name: &'a str) -> &'a str {
        self.sounds
            .iter()
            .find(|mapping| mapping.java == sound_name)
            .map_or(sound_name, |mapping| mapping.bedrock.as_str())
    }
}

impl Server {
    /// Re-read the configured Bedrock pack and publish both archives for future joins.
    ///
    /// # Errors
    /// Returns an error when the source is invalid, its runtime bindings changed,
    /// the shared pack is disabled, or the revision limit has been reached.
    pub async fn reload_shared_resources(&self) -> io::Result<Arc<SharedPack>> {
        let configuration = self.advanced_config.resource_pack.shared.clone();
        let (Some(resources), Some(configuration)) = (self.shared_resources.clone(), configuration)
        else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "shared resource pack is not configured",
            ));
        };
        self.runtime
            .spawn_blocking(move || {
                resources
                    .replace_source(|| load_shared_source(&configuration, resources.external_java))
            })
            .await
            .map_err(io::Error::other)?
    }

    /// Compile a batch of Bedrock file edits for future joins.
    ///
    /// Edits are in memory and retain the configured Java bindings. Connections
    /// already negotiating finish with their original revision.
    ///
    /// # Errors
    /// Rejects a missing shared pack, invalid edits, or too many revisions in use.
    pub async fn edit_shared_resources(&self, edits: Vec<PackEdit>) -> io::Result<Arc<SharedPack>> {
        let resources = self.shared_resources.clone().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "shared resource pack is not configured",
            )
        })?;
        // Native plugins can be linked to a separate copy of Tokio.
        self.runtime
            .spawn_blocking(move || resources.apply_edits(edits))
            .await
            .map_err(io::Error::other)?
    }
}

impl SharedPack {
    fn new(bundle: Bundle) -> Self {
        Self {
            bedrock: BedrockPack {
                uuid: bundle.bedrock_id,
                version: bundle.bedrock_version.clone(),
                size: bundle.bedrock.bytes.len() as u64,
                download_url: String::new(),
                path: None,
                content_key: bundle.bedrock_content_key().to_owned(),
                sub_pack_name: String::new(),
                content_id: if bundle.bedrock_content_key().is_empty() {
                    String::new()
                } else {
                    bundle.bedrock_id.to_string()
                },
                has_scripts: false,
                addon_pack: false,
                rtx_enabled: false,
            },
            java_path: java::download_path(bundle.java_id, &bundle.java),
            frames: Mutex::default(),
            bundle,
        }
    }

    /// Share identical, translated pack chunks between simultaneous downloads.
    /// The key covers the actual packet body and the negotiated wire encoding.
    pub(crate) async fn chunk_frame(
        &self,
        encoder: BedrockBatchEncoder,
        body: &Bytes,
    ) -> io::Result<Bytes> {
        let digest = Sha256::digest(body).into();
        let cell = {
            let mut frames = self
                .frames
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let cached = frames
                .iter()
                .find(|f| f.digest == digest && f.encoder == encoder)
                .map(|frame| frame.bytes.clone());
            cached.unwrap_or_else(|| {
                // At most 8 MiB of chunk contents per immutable pack revision.
                if frames.len() == 64 {
                    frames.pop_front();
                }
                let bytes = Arc::new(OnceCell::new());
                frames.push_back(PackFrame {
                    digest,
                    encoder,
                    bytes: bytes.clone(),
                });
                bytes
            })
        };
        cell.get_or_try_init(|| async {
            let body = body.clone();
            tokio::task::spawn_blocking(move || {
                let mut data = Vec::new();
                encoder.write_game_packet(
                    sculith_data::bedrock_packet::RESOURCE_PACK_CHUNK_DATA as u16,
                    SubClient::Main,
                    SubClient::Main,
                    &body,
                    &mut data,
                )?;
                Ok::<_, io::Error>(Bytes::from(data).slice(1..))
            })
            .await
            .map_err(io::Error::other)?
        })
        .await
        .cloned()
    }

    /// Derive the download address from the address used to join this server.
    ///
    /// # Errors
    /// Rejects invalid or forwarded host fields instead of emitting an unrelated URL.
    pub fn java_url(&self, address: &str, port: u16) -> io::Result<String> {
        self::java_url(&self.java_path, address, port)
    }
}

fn java_url(path: &str, address: &str, port: u16) -> io::Result<String> {
    if port == 0
        || address.is_empty()
        || address.len() > 255
        || address.chars().any(|c| c.is_control() || c.is_whitespace())
        || address.contains(['/', '\\', '@', '?', '#'])
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid resource pack host",
        ));
    }
    let host = match address.parse::<IpAddr>() {
        Ok(IpAddr::V6(ip)) => format!("[{ip}]"),
        _ => address.to_owned(),
    };
    let url = reqwest::Url::parse(&format!("http://{host}:{port}{path}"))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    if url.host_str().is_none() || !url.username().is_empty() || url.password().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid resource pack host",
        ));
    }
    Ok(url.to_string())
}

impl SharedResources {
    /// Serve pack HTTP on the Java port, or return the consumed Minecraft prefix.
    ///
    /// # Errors
    /// Returns transport errors and bounded header/response timeouts.
    pub async fn route_http(&self, stream: &mut TcpStream) -> io::Result<Option<[u8; 4]>> {
        (self as &dyn JavaHost).route_http(stream).await
    }
}

impl dyn JavaHost + '_ {
    pub(crate) async fn route_http(&self, stream: &mut TcpStream) -> io::Result<Option<[u8; 4]>> {
        let mut prefix = [0; 4];
        timeout(HEADER_TIMEOUT, stream.read_exact(&mut prefix)).await??;
        if &prefix != b"GET " && &prefix != b"HEAD" {
            return Ok(Some(prefix));
        }
        timeout(RESPONSE_TIMEOUT, self.serve_http(stream, prefix)).await??;
        Ok(None)
    }

    async fn serve_http(&self, stream: &mut TcpStream, prefix: [u8; 4]) -> io::Result<()> {
        let Ok(_permit) = self.slots().try_acquire() else {
            return Self::empty_response(stream, "503 Service Unavailable").await;
        };
        let header = timeout(HEADER_TIMEOUT, async {
            let mut header = Vec::from(prefix);
            while !header.windows(4).any(|window| window == b"\r\n\r\n") {
                if header.len() == MAX_HTTP_HEADERS {
                    return Ok::<_, io::Error>(None);
                }
                let mut chunk = [0; 1024];
                let limit = chunk.len().min(MAX_HTTP_HEADERS - header.len());
                let count = stream.read(&mut chunk[..limit]).await?;
                if count == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                header.extend_from_slice(&chunk[..count]);
            }
            Ok(Some(header))
        })
        .await??;
        let Some(header) = header else {
            return Self::empty_response(stream, "431 Request Header Fields Too Large").await;
        };
        let Ok(header) = std::str::from_utf8(&header) else {
            return Self::empty_response(stream, "400 Bad Request").await;
        };
        let mut fields = header
            .split("\r\n")
            .next()
            .unwrap_or_default()
            .split_ascii_whitespace();
        let (Some(method), Some(path), Some(version), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Self::empty_response(stream, "400 Bad Request").await;
        };
        if !matches!(method, "GET" | "HEAD") || !matches!(version, "HTTP/1.0" | "HTTP/1.1") {
            return Self::empty_response(stream, "400 Bad Request").await;
        }
        let Some(pack) = self.resolve(Some(path)) else {
            return Self::empty_response(stream, "404 Not Found").await;
        };
        let archive = pack.archive();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Length: {}\r\nETag: \"{}\"\r\nCache-Control: public, max-age=31536000, immutable\r\nConnection: close\r\n\r\n",
            archive.bytes.len(),
            archive.sha1
        );
        stream.write_all(response.as_bytes()).await?;
        if method == "GET" {
            stream.write_all(&archive.bytes).await?;
        }
        stream.shutdown().await
    }

    async fn empty_response(stream: &mut TcpStream, status: &str) -> io::Result<()> {
        stream
            .write_all(
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await?;
        stream.shutdown().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tokio::net::TcpListener;

    fn manual_pack(path: PathBuf) -> BedrockPack {
        BedrockPack {
            uuid: uuid::Uuid::new_v4(),
            version: "1.0.0".into(),
            size: 12,
            download_url: String::new(),
            path: Some(path),
            content_key: String::new(),
            sub_pack_name: String::new(),
            content_id: String::new(),
            has_scripts: false,
            addon_pack: false,
            rtx_enabled: false,
        }
    }

    #[tokio::test]
    async fn preparation_filters_only_unavailable_optional_local_packs() -> io::Result<()> {
        let temporary = tempfile::tempdir()?;
        let local_file = temporary.path().join("available.mcpack");
        let missing_file = temporary.path().join("missing.mcpack");
        let empty_file = temporary.path().join("empty.mcpack");
        tokio::fs::write(&local_file, b"test archive").await?;
        tokio::fs::write(&empty_file, b"").await?;
        let local = manual_pack(local_file.clone());
        let missing = manual_pack(missing_file.clone());
        let empty = manual_pack(empty_file);
        let cdn = BedrockPack {
            download_url: "https://example.com/pack.mcpack".into(),
            ..manual_pack(missing_file)
        };
        let pack_ids = [&missing, &empty, &local, &cdn].map(|pack| pack.uuid);
        let mut config = AdvancedConfiguration::default();
        config.resource_pack.bedrock.enabled = true;
        config.resource_pack.bedrock.force = true;
        config.resource_pack.bedrock.packs = vec![missing, empty, local, cdn];

        assert!(prepare(&mut config).await?.is_none());
        let ids = |config: &AdvancedConfiguration| {
            config
                .resource_pack
                .bedrock
                .packs
                .iter()
                .map(|pack| pack.uuid)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&config), pack_ids);

        config.resource_pack.bedrock.force = false;
        assert!(prepare(&mut config).await?.is_none());
        assert_eq!(ids(&config), pack_ids[2..]);
        let local = &config.resource_pack.bedrock.packs[0];
        assert_eq!(local.path.as_ref(), Some(&local_file));
        let (bytes, _) = read_local_bedrock_pack(local.clone()).await?;
        assert_eq!(bytes.as_ref(), b"test archive");

        tokio::fs::remove_file(local_file).await?;
        assert!(matches!(
            read_local_bedrock_pack(local.clone()).await,
            Err(error) if error.kind() == io::ErrorKind::NotFound
        ));
        Ok(())
    }

    fn fixture_config() -> AdvancedConfiguration {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../sculith-packs/tests/fixtures");
        let mut config = AdvancedConfiguration::default();
        config.resource_pack.shared =
            Some(sculith_config::resource_pack::SharedResourcePackConfig {
                source: root.join("pack"),
                mapping: root.join("textures.json"),
                encrypt: false,
                java_pack: PathBuf::new(),
                required: true,
            });
        config
    }

    async fn resources() -> Arc<SharedResources> {
        let mut config = fixture_config();
        let prepared = prepare(&mut config).await.unwrap().unwrap();
        let pack = prepared.snapshot();
        assert!(config.resource_pack.java.force);
        assert_eq!(config.resource_pack.java.sha1, pack.bundle.java.sha1);
        assert_eq!(
            config.resource_pack.bedrock.packs[0].uuid,
            pack.bundle.bedrock_id
        );
        assert_eq!(
            config.resource_pack.bedrock.packs[0].size,
            pack.bundle.bedrock.bytes.len() as u64
        );
        prepared
    }

    fn java_only(path: PathBuf) -> AdvancedConfiguration {
        let mut config = AdvancedConfiguration::default();
        config.resource_pack.shared =
            Some(sculith_config::resource_pack::SharedResourcePackConfig {
                source: PathBuf::new(),
                mapping: PathBuf::new(),
                encrypt: false,
                java_pack: path,
                required: false,
            });
        config
    }

    #[tokio::test]
    async fn standalone_zip_pins_the_offered_file_and_keeps_bedrock_disabled() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("local.zip");
        let shared = resources().await;
        let original = shared.snapshot();
        std::fs::write(&path, &original.bundle.java.bytes)?;
        let mut config = java_only(path.clone());
        let (shared, local) = java::prepare_server(&mut config).await?;
        assert!(shared.is_none());
        let local = local.ok_or_else(|| io::Error::other("missing Java host"))?;
        assert!(!config.resource_pack.bedrock.enabled);
        assert!(config.resource_pack.bedrock.packs.is_empty());
        assert!(config.resource_pack.java.enabled && !config.resource_pack.java.force);
        let offered = local
            .resolve(None)
            .ok_or_else(|| io::Error::other("no Java ZIP"))?;
        assert_eq!(offered.archive().bytes, original.bundle.java.bytes);
        assert_eq!(config.resource_pack.java.sha1, offered.archive().sha1);
        assert_eq!(offered.id(), local.reload()?);
        assert!(local.resolve(Some("/pack.mcmeta")).is_none());

        std::fs::write(&path, b"invalid")?;
        assert!(local.reload().is_err());
        assert_eq!(local.resolve(None).map(|p| p.id()), Some(offered.id()));

        // Add a ZIP comment without changing the members.
        let mut updated = original.bundle.java.bytes.to_vec();
        assert!(updated.ends_with(&[0, 0]));
        updated.truncate(updated.len() - 2);
        updated.extend_from_slice(&[1, 0, b'x']);
        std::fs::write(&path, &updated)?;
        let id = local.reload()?;
        assert_ne!(id, offered.id());
        let new = local
            .resolve(None)
            .ok_or_else(|| io::Error::other("missing replacement"))?;
        assert_eq!(new.archive().bytes.as_ref(), updated);
        let old_path = offered.path().to_owned();
        assert_eq!(
            local.resolve(Some(&old_path)).map(|p| p.id()),
            Some(offered.id())
        );
        drop(offered);
        assert!(local.resolve(Some(&old_path)).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn standalone_zip_rejects_ambiguous_settings_and_keeps_manual_bedrock() -> io::Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("pack.zip");
        std::fs::write(&path, &resources().await.snapshot().bundle.java.bytes)?;
        let mut config = java_only(path.clone());
        config.resource_pack.java.enabled = true;
        assert!(java::prepare_server(&mut config).await.is_err());
        config.resource_pack.java.enabled = false;
        config.networking.java.enabled = true;
        config.networking.proxy.enabled = true;
        assert!(java::prepare_server(&mut config).await.is_err());
        config.resource_pack.java.url = "https://packs.example.org/".into();
        let shared = config
            .resource_pack
            .shared
            .as_mut()
            .ok_or_else(|| io::Error::other("missing options"))?;
        shared.encrypt = true;
        assert!(java::prepare_server(&mut config).await.is_err());
        if let Some(settings) = &mut config.resource_pack.shared {
            settings.encrypt = false;
            settings.mapping = path.clone();
        }
        assert!(java::prepare_server(&mut config).await.is_err());
        if let Some(settings) = &mut config.resource_pack.shared {
            settings.mapping.clear();
        }
        let manual = manual_pack(tmp.path().join("manual.mcpack"));
        let expected = manual.uuid;
        config.resource_pack.bedrock.enabled = true;
        config.resource_pack.bedrock.force = true;
        config.resource_pack.bedrock.packs.push(manual);
        let (both, local) = java::prepare_server(&mut config).await?;
        assert!(both.is_none() && local.is_some());
        assert!(config.resource_pack.bedrock.force);
        assert_eq!(config.resource_pack.bedrock.packs[0].uuid, expected);
        assert!(
            java::prepare_server(&mut java_only(PathBuf::new()))
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn external_java_pack_preserves_the_operators_offer() -> io::Result<()> {
        let mut config = fixture_config();
        let java = &mut config.resource_pack.java;
        java.enabled = true;
        java.url = "https://packs.example.org/game.zip".into();
        java.sha1 = "a".repeat(40);
        java.force = false;
        let prepared = prepare(&mut config)
            .await?
            .ok_or_else(|| io::Error::other("missing shared pack"))?;
        assert!(prepared.external_java);
        assert_eq!(
            config.resource_pack.java.url,
            "https://packs.example.org/game.zip"
        );
        assert_eq!(config.resource_pack.java.sha1, "a".repeat(40));
        assert!(config.resource_pack.bedrock.force && !config.resource_pack.java.force);
        assert!(
            prepared
                .resolve(Some(&prepared.snapshot().java_path))
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn invalid_or_ambiguous_java_sources_fail_before_publication() {
        let mut config = fixture_config();
        config.resource_pack.java.enabled = true;
        for url in [
            "",
            "file:///test.zip",
            "https://user@packs.example.org/test.zip",
        ] {
            config.resource_pack.java.url = url.to_owned();
            assert!(prepare(&mut config).await.is_err());
        }
        config.resource_pack.java.url = "https://packs.example.org/test.zip".into();
        config.resource_pack.java.sha1 = "g".repeat(40);
        assert!(prepare(&mut config).await.is_err());
        config.resource_pack.java.sha1.clear();
        if let Some(shared) = &mut config.resource_pack.shared {
            shared.java_pack = shared.source.join("manifest.json");
        }
        assert!(prepare(&mut config).await.is_err());
        config.resource_pack.java.enabled = false;
        assert!(prepare(&mut config).await.is_err());
        assert!(!config.resource_pack.bedrock.enabled);
    }

    #[test]
    fn proxy_origins_allow_only_http_authorities() -> io::Result<()> {
        for value in ["https://packs.example.org", "http://[::1]:25567/"] {
            assert_eq!(proxy_java_pack_origin(value)?.path(), "/");
        }
        for value in [
            "",
            "ftp://packs.example.org",
            "https:packs.example.org",
            "https:///packs.example.org",
            "https://user:secret@packs.example.org",
            "https://@packs.example.org",
            "https://packs.example.org:0",
            "https://packs.example.org/custom/..",
            "https://packs.example.org?query",
            "https://packs.example.org/#fragment",
            "https://packs.example.org\\",
            "https://packs.example.org\r\n",
        ] {
            assert!(
                matches!(proxy_java_pack_origin(value), Err(error) if error.kind() == io::ErrorKind::InvalidInput),
                "{value:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn proxied_shared_packs_require_an_origin_only_for_java() -> io::Result<()> {
        let mut config = fixture_config();
        config.networking.proxy.enabled = true;
        config.networking.java.enabled = true;
        assert!(matches!(
            prepare(&mut config).await,
            Err(error) if error.kind() == io::ErrorKind::InvalidInput
                && error.to_string().contains("engine.resource_pack.java.url")
        ));

        config.resource_pack.java.url = "https://packs.example.org:8443/".into();
        let resources = prepare(&mut config)
            .await?
            .ok_or_else(|| io::Error::other("missing shared resources"))?;
        let pack = resources.snapshot();
        assert_eq!(
            pack.java_proxy_url(&config.resource_pack.java.url)?,
            format!("https://packs.example.org:8443{}", pack.java_path)
        );
        assert_eq!(config.resource_pack.java.sha1, pack.bundle.java.sha1);
        assert_eq!(
            config.resource_pack.bedrock.packs[0].uuid,
            pack.bundle.bedrock_id
        );
        assert!(config.resource_pack.java.force && config.resource_pack.bedrock.force);

        let mut bedrock_only = fixture_config();
        bedrock_only.networking.proxy.enabled = true;
        bedrock_only.networking.java.enabled = false;
        assert!(prepare(&mut bedrock_only).await?.is_some());
        Ok(())
    }

    async fn request(resources: Arc<SharedResources>, bytes: &[u8]) -> Vec<u8> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert!(resources.route_http(&mut stream).await.unwrap().is_none());
        });
        let mut client = TcpStream::connect(address).await.unwrap();
        // Make the initial HTTP discriminator span separate writes.
        client.write_all(&bytes[..1]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        client.write_all(&bytes[1..]).await.unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        server.await.unwrap();
        response
    }

    #[tokio::test]
    async fn a_reloaded_pack_cannot_change_registered_model_bindings() {
        let resources = resources().await;
        let original = resources.snapshot();
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../sculith-packs/tests/fixtures");
        let temporary = tempfile::tempdir().unwrap();
        let mapping_file = temporary.path().join("mapping.json");
        let mut mapping: serde_json::Value =
            sculith_packs::read_json(&root.join("textures.json")).unwrap();
        mapping["models"][0]["java"] = serde_json::Value::String("sculith:renamed_statue".into());
        std::fs::write(&mapping_file, serde_json::to_vec(&mapping).unwrap()).unwrap();

        let error = resources
            .replace_source(|| {
                PackSource::read(&root.join("pack"), &mapping_file).map_err(invalid_pack)
            })
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(Arc::ptr_eq(&original, &resources.snapshot()));
    }

    #[tokio::test]
    async fn identical_pack_frames_share_storage_per_wire_encoding() {
        let pack = resources().await.snapshot();
        let body = Bytes::from(vec![0x61; 4096]);
        let mut encoder = BedrockBatchEncoder::new();
        encoder.set_compression((256, 4));
        let (first, second) = tokio::join!(
            pack.chunk_frame(encoder, &body),
            pack.chunk_frame(encoder, &body)
        );
        let first = first.unwrap();
        assert_eq!(first.as_ptr(), second.unwrap().as_ptr());
        assert_eq!(first[0], 0);
        let different = pack
            .chunk_frame(encoder, &Bytes::from(vec![0x62; 4096]))
            .await
            .unwrap();
        assert_ne!(first, different);
        encoder.set_compression((0, 4));
        let plain = pack.chunk_frame(encoder, &body).await.unwrap();
        assert_eq!(plain[0], 0xff);
        assert!(plain.ends_with(&body));
        encoder.set_prefixed_compression(false);
        let legacy = pack.chunk_frame(encoder, &body).await.unwrap();
        assert_eq!(legacy, plain.slice(1..));
    }

    #[tokio::test]
    async fn same_port_get_head_and_unknown_paths_serve_only_the_frozen_archive() {
        let resources = resources().await;
        let pack = resources.snapshot();
        let path = &pack.java_path;
        let response = request(
            resources.clone(),
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes(),
        )
        .await;
        let boundary = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let header = std::str::from_utf8(&response[..boundary]).unwrap();
        assert!(header.starts_with("HTTP/1.1 200 OK"));
        assert!(header.contains(&format!("Content-Length: {}", pack.bundle.java.bytes.len())));
        assert_eq!(&response[boundary + 4..], pack.bundle.java.bytes.as_ref());
        let head = request(
            resources.clone(),
            format!("HEAD {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes(),
        )
        .await;
        assert!(head.starts_with(b"HTTP/1.1 200 OK"));
        assert!(head.ends_with(b"\r\n\r\n"));
        assert!(!head.windows(2).any(|w| w == b"PK"));
        let missing = request(
            resources,
            b"GET /../level.dat HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(missing.starts_with(b"HTTP/1.1 404 Not Found"));
    }

    #[tokio::test]
    async fn routing_preserves_a_fragmented_minecraft_prefix_and_following_bytes() {
        let resources = resources().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let prefix = resources.route_http(&mut stream).await.unwrap().unwrap();
            let (read, mut write) = stream.into_split();
            let mut read = std::io::Cursor::new(prefix).chain(read);
            let mut bytes = [0; 7];
            read.read_exact(&mut bytes).await.unwrap();
            write.write_all(&bytes).await.unwrap();
        });
        let mut client = TcpStream::connect(address).await.unwrap();
        let packet = [16, 0, 137, 6, 1, 2, 3];
        client.write_all(&packet[..1]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        client.write_all(&packet[1..]).await.unwrap();
        let mut echoed = [0; 7];
        client.read_exact(&mut echoed).await.unwrap();
        assert_eq!(echoed, packet);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn urls_use_the_join_host_and_port_without_accepting_forwarded_or_injected_hosts() {
        let resources = resources().await.snapshot();
        assert!(
            resources
                .java_url("example.org", 25566)
                .unwrap()
                .starts_with("http://example.org:25566/sculith/packs/")
        );
        assert!(
            resources
                .java_url("::1", 25565)
                .unwrap()
                .starts_with("http://[::1]:25565/sculith/packs/")
        );
        for host in [
            "",
            "bad\0forwarded",
            "a@other",
            "a/other",
            "a#other",
            "a?other",
            "a\r\nHost:b",
            "a:123",
        ] {
            assert!(resources.java_url(host, 25565).is_err(), "{host:?}");
        }
        assert!(resources.java_url("localhost", 0).is_err());
    }
}
