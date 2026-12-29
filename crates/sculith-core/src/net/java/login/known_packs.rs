#[allow(clippy::wildcard_imports)]
use super::*;

impl PendingConnection {
    /// Registry IDs in tags follow the negotiated codec, including plugin translation.
    pub async fn handle_known_packs(&mut self, server: &Server, known_core: bool) {
        let version = self.version.load().native_codec();
        let mut synced = server.datapack_manager.get_all_synced_registries();
        sculith_data::java_network::prepare(&mut synced, version, known_core);
        // Retain the exact entry order sent to this connection across pack reloads.
        self.biome_registry = Some(
            crate::net::java::chunk_data::biomes::BiomeRegistry::from_synced(version, &synced),
        );
        // prepare() keeps the negotiated vanilla songs at their stable IDs.
        // Only the suffix of pack songs varies, including across reloads.
        self.jukebox_song_count = synced
            .iter()
            .find(|reg| reg.registry_id == "minecraft:jukebox_song")
            .and_then(|reg| u32::try_from(reg.registry_entries.len()).ok())
            .unwrap_or_default();
        for reg in &synced {
            self.send_packet_now(&CRegistryData::new(&reg.registry_id, &reg.registry_entries))
                .await;
        }
        let mut tags = Vec::new();
        for &key in sculith_data::tag::RegistryKey::NETWORK_KEYS {
            if sculith_data::tag::get_registry_key_tags(version, key)
                .is_some_and(|map| !map.is_empty())
            {
                tags.push(key);
            }
        }
        self.send_packet_now(&CUpdateTags::new(&tags).with_registries(&synced))
            .await;
        self.send_packet_now(&CFinishConfig).await;
        self.configuration_stage = crate::net::java::pending::ConfigurationStage::Finished;
    }
}
