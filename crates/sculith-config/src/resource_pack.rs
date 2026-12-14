use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Server resource pack configuration for Java and Bedrock clients.
#[derive(Deserialize, Serialize, Default)]
#[serde(default)]
pub struct ResourcePackConfig {
    /// One Bedrock source compiled for both editions at startup.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared: Option<SharedResourcePackConfig>,
    /// Java Edition client resource pack configuration.
    pub java: JavaResourcePackConfig,
    /// Bedrock Edition client resource pack configuration.
    pub bedrock: BedrockResourcePackConfig,
}

/// Shared resource source and its explicit Java compatibility mapping.
#[derive(Deserialize, Serialize, Clone)]
pub struct SharedResourcePackConfig {
    /// Authored Bedrock directory or archive. Omit for a standalone Java ZIP.
    #[serde(default)]
    pub source: std::path::PathBuf,
    /// Optional explicit bindings. Without them the compiler discovers compatible resources.
    #[serde(default)]
    pub mapping: std::path::PathBuf,
    /// Encrypt the generated Bedrock archive and offer its per-revision content key.
    #[serde(default)]
    pub encrypt: bool,
    /// Optional Java ZIP served verbatim instead of the generated conversion.
    #[serde(default)]
    pub java_pack: std::path::PathBuf,
    /// Require clients to accept the shared resources before joining.
    #[serde(default = "required_by_default")]
    pub required: bool,
}

const fn required_by_default() -> bool {
    true
}

/// Java-specific resource pack configuration (Single URL/Hash)
#[derive(Deserialize, Serialize, Default)]
#[serde(default)]
pub struct JavaResourcePackConfig {
    /// Whether the resource pack system is enabled.
    pub enabled: bool,
    /// The URL to an edition-specific pack, or the public HTTP(S) origin for proxied shared packs.
    pub url: String,
    /// The SHA1 hash (40 characters) of the resource pack.
    pub sha1: String,
    /// Custom prompt text component shown to players; leave blank for none.
    pub prompt_message: String,
    /// Whether players are forced to accept the resource pack.
    pub force: bool,
}

/// Bedrock-specific configuration (Supports multiple local/remote packs)
#[derive(Deserialize, Serialize, Default)]
#[serde(default)]
pub struct BedrockResourcePackConfig {
    /// Whether Bedrock resource packs are enabled.
    pub enabled: bool,
    /// If true, players cannot join without accepting packs.
    pub force: bool,
    /// List of packs to be sent to the client.
    pub packs: Vec<BedrockPack>,
}

/// Bedrock resource pack manifest configuration entry.
#[derive(Deserialize, Serialize, Clone)]
pub struct BedrockPack {
    /// Unique identifier for the Bedrock pack.
    pub uuid: Uuid,
    /// Version string of the Bedrock pack.
    pub version: String,
    /// Size of the pack in bytes.
    pub size: u64,
    /// Download URL for remote Bedrock packs.
    pub download_url: String,
    /// Optional filesystem path to the pack file on the server.
    #[serde(default)]
    pub path: Option<std::path::PathBuf>,
    /// Optional encryption content key for encrypted packs.
    #[serde(default)]
    pub content_key: String,
    /// Optional sub-pack name inside the archive.
    #[serde(default)]
    pub sub_pack_name: String,
    /// Optional content identifier.
    #[serde(default)]
    pub content_id: String,
    /// Whether the pack contains client scripts.
    #[serde(default)]
    pub has_scripts: bool,
    /// Whether the pack is marked as an addon pack.
    #[serde(default)]
    pub addon_pack: bool,
    /// Whether Ray Tracing / RTX features are enabled for the pack.
    #[serde(default)]
    pub rtx_enabled: bool,
}
