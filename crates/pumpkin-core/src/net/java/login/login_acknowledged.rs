#[allow(clippy::wildcard_imports)]
use super::*;
use pumpkin_util::version::JavaMinecraftVersion;

impl PendingConnection {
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
        self.connection_state.store(ConnectionState::Config);
        // Fork: the loader's handshake (milestone 111: on a server serving Fabric and
        // NeoForge, at the client's brand, its first configuration packet; 115: a Forge
        // client is known from its host name already).
        if crate::net::java::loader::client_loader::waits_for_brand()
            && !(crate::net::java::loader::client_loader::serves_forge()
                && crate::net::java::loader::forge::host_marker(&self.server_address).is_some())
        {
            self.awaiting_brand = true;
            debug!("login acknowledged (waiting for the client's brand)");
            return None;
        }
        self.start_loader_handshake(server).await;
        debug!("login acknowledged");
        None
    }

    /// The brand, then the server links when they are enabled.
    pub async fn send_brand_and_links(&mut self, server: &Server) {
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
    }

    /// The configuration tasks: the resource pack if one is set, else the known packs.
    pub async fn start_configuration_tasks(&mut self, server: &Server) {
        let resource_config = &server.advanced_config.resource_pack.java;
        if resource_config.enabled {
            let uuid = Uuid::new_v3(&uuid::Uuid::NAMESPACE_DNS, resource_config.url.as_bytes());
            let resource_pack = CConfigAddResourcePack::new(
                &uuid,
                &resource_config.url,
                &resource_config.sha1,
                resource_config.force,
                if resource_config.prompt_message.is_empty() {
                    None
                } else {
                    Some(TextComponent::text(resource_config.prompt_message.clone()))
                },
            );

            self.send_packet_now(&resource_pack).await;
        } else {
            self.start_known_packs(server).await;
        }
    }

    /// Starts the known packs exchange. Clients before 1.20.5 have no known packs, so
    /// the registries follow right away.
    pub async fn start_known_packs(&mut self, server: &Server) {
        if self.version.load() >= JavaMinecraftVersion::V_1_20_5 {
            self.send_known_packs(server).await;
        } else {
            let features = server.get_enabled_features();
            self.send_packet_now(&CFeatureFlags::new(&features)).await;
            self.handle_known_packs(server).await;
        }
    }

    pub async fn send_known_packs(&mut self, server: &Server) {
        let features = server.get_enabled_features();
        self.send_packet_now(&CFeatureFlags::new(&features)).await;
        // Fork: NeoForge's frozen registry sync runs first, the known packs after its echo.
        if let Some(neo) = self.neoforge_mode() {
            self.send_neoforge_early_tasks(server, neo).await;
            return;
        }
        let version_str = CURRENT_MC_VERSION.to_string();
        let loaded_packs = server.datapack_manager.get_loaded_packs();
        let mut known_packs = server.get_known_packs(&version_str, &loaded_packs);
        let extra = crate::net::java::known_packs::extra();
        crate::net::java::known_packs::append_extra(&mut known_packs, &extra);
        self.send_packet_now(&CKnownPacks::new(&known_packs)).await;
    }
}
