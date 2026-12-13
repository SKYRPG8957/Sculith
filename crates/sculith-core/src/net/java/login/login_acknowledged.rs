#[allow(clippy::wildcard_imports)]
use super::*;
use sculith_util::version::JavaMinecraftVersion;

impl PendingConnection {
    #[expect(
        clippy::too_many_lines,
        reason = "configure the connection before offering its resource pack"
    )]
    pub async fn handle_login_acknowledged(
        &mut self,
        server: &Server,
    ) -> Option<PacketHandlerResult> {
        debug!("Handling login acknowledgement");
        // Only valid once `CLoginSuccess` went out. Without this the claimed
        // profile from `SLoginStart` reaches the config phase, and from there the
        // play phase, without ever being authenticated.
        if !self.login_success_sent {
            self.kick(TextComponent::text("Unexpected login acknowledgement"))
                .await;
            return Some(PacketHandlerResult::Stop);
        }
        let compression = &server.advanced_config.networking.java.compression;
        if self.version.load() == JavaMinecraftVersion::V_26_4 && compression.enabled {
            self.set_compression(&compression.info);
        }
        self.connection_state.store(ConnectionState::Config);
        self.send_packet_now(&server.get_branding()).await;

        if server.advanced_config.server_links.enabled {
            let mut links: Vec<Link> = Vec::new();

            let bug_report = &server.advanced_config.server_links.bug_report;
            if !bug_report.is_empty() {
                links.push(Link::new(Label::BuiltIn(LinkType::BugReport), bug_report));
            }

            let support = &server.advanced_config.server_links.support;
            if !support.is_empty() {
                links.push(Link::new(Label::BuiltIn(LinkType::Support), support));
            }

            let status = &server.advanced_config.server_links.status;
            if !status.is_empty() {
                links.push(Link::new(Label::BuiltIn(LinkType::Status), status));
            }

            let feedback = &server.advanced_config.server_links.feedback;
            if !feedback.is_empty() {
                links.push(Link::new(Label::BuiltIn(LinkType::Feedback), feedback));
            }

            let community = &server.advanced_config.server_links.community;
            if !community.is_empty() {
                links.push(Link::new(Label::BuiltIn(LinkType::Community), community));
            }

            let website = &server.advanced_config.server_links.website;
            if !website.is_empty() {
                links.push(Link::new(Label::BuiltIn(LinkType::Website), website));
            }

            let forums = &server.advanced_config.server_links.forums;
            if !forums.is_empty() {
                links.push(Link::new(Label::BuiltIn(LinkType::Forums), forums));
            }

            let news = &server.advanced_config.server_links.news;
            if !news.is_empty() {
                links.push(Link::new(Label::BuiltIn(LinkType::News), news));
            }

            let announcements = &server.advanced_config.server_links.announcements;
            if !announcements.is_empty() {
                links.push(Link::new(
                    Label::BuiltIn(LinkType::Announcements),
                    announcements,
                ));
            }

            for (key, value) in &server.advanced_config.server_links.custom {
                links.push(Link::new(
                    Label::TextComponent(TextComponent::text(key.clone()).into()),
                    value,
                ));
            }

            self.send_packet_now(&CConfigServerLinks::new(&links)).await;
        }

        let resource_config = &server.advanced_config.resource_pack.java;
        if resource_config.enabled {
            let (uuid, url, sha1) = if let Some(shared) = server
                .shared_resources
                .as_ref()
                .filter(|shared| !shared.external_java)
            {
                let pack = shared.snapshot();
                let url = if server.advanced_config.networking.proxy.enabled {
                    pack.java_proxy_url(&resource_config.url)
                } else {
                    pack.java_url(&self.server_address, self.server_port)
                };
                let url = match url {
                    Ok(url) => url,
                    Err(error) => {
                        tracing::warn!("Cannot construct shared resource URL: {error}");
                        self.kick(TextComponent::text(
                            "Cannot deliver the server resource pack.",
                        ))
                        .await;
                        return None;
                    }
                };
                let result = (pack.bundle.java_id, url, pack.bundle.java.sha1.clone());
                self.shared_pack = Some(pack);
                result
            } else {
                (
                    Uuid::new_v3(&uuid::Uuid::NAMESPACE_DNS, resource_config.url.as_bytes()),
                    resource_config.url.clone(),
                    resource_config.sha1.clone(),
                )
            };
            let resource_pack = CConfigAddResourcePack::new(
                &uuid,
                &url,
                &sha1,
                resource_config.force,
                if resource_config.prompt_message.is_empty() {
                    None
                } else {
                    Some(TextComponent::text(resource_config.prompt_message.clone()))
                },
            );

            self.configuration_stage =
                crate::net::java::pending::ConfigurationStage::ResourcePack {
                    id: uuid,
                    since: std::time::Instant::now(),
                };
            self.send_packet_now(&resource_pack).await;
        } else {
            self.start_known_packs(server).await;
        }
        debug!("login acknowledged");
        None
    }

    /// Starts the known packs exchange. Clients before 1.20.5 have no known packs, so
    /// the registries follow right away.
    pub async fn start_known_packs(&mut self, server: &Server) {
        if matches!(
            self.configuration_stage,
            crate::net::java::pending::ConfigurationStage::KnownPacks
                | crate::net::java::pending::ConfigurationStage::Finished
        ) {
            return;
        }
        self.configuration_stage = crate::net::java::pending::ConfigurationStage::KnownPacks;
        if self.version.load() >= JavaMinecraftVersion::V_1_20_5 {
            self.send_known_packs(server).await;
        } else {
            let features = server.get_enabled_features();
            self.send_packet_now(&CFeatureFlags::new(&features)).await;
            self.handle_known_packs(server, false).await;
        }
    }

    pub async fn send_known_packs(&mut self, server: &Server) {
        let features = server.get_enabled_features();
        self.send_packet_now(&CFeatureFlags::new(&features)).await;
        let version_str = self.version.load().native_codec().to_string();
        let loaded_packs = server.datapack_manager.get_loaded_packs();
        let known_packs = server.get_known_packs(&version_str, &loaded_packs);
        self.send_packet_now(&CKnownPacks::new(&known_packs)).await;
    }
}
