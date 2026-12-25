//! NeoForge's configuration, the connection's side (fork-only: see
//! [`crate::net::java::loader`]; the payloads and the negotiation are in
//! [`crate::net::java::loader::neoforge`]).
//!
//! The order is NeoForge 26.3.0.119's (`ServerConfigurationPacketListenerImpl` patched,
//! `ConfigurationInitialization`, `NetworkRegistry`):
//!
//! 1. after the login acknowledgement: `minecraft:unregister`, `minecraft:register`, the
//!    empty query, ping 0;
//! 2. the client's query answer: the negotiation, then `neoforge:network` and
//!    `minecraft:register`, or the failure reasons and the disconnect;
//! 3. the pong: a client that never answered is refused if a channel is required, else
//!    told the optional configuration channels; then vanilla's configuration (brand,
//!    links, features) and the tasks: the frozen registry sync (waits for its echo), known
//!    packs, registry data, tags, `c:version`, `c:register` (each waits for the answer),
//!    the config files, the data maps (waits), the extensible enums (waits), the feature
//!    flags (waits), then the end of configuration;
//! 4. the switch to play: `minecraft:unregister` and `minecraft:register` for play.
//!
//! The client's ad-hoc channels (`minecraft:register`, kept in `client_channels`) are what
//! `hasChannel` falls back on: a NeoForge client sends its first list before the query
//! answer, so the `c:version` / `c:register` tasks run (milestone 102).
#![expect(clippy::doc_markdown, reason = "NeoForge is a name, not code")]
#[allow(clippy::wildcard_imports)]
use super::*;

use pumpkin_protocol::java::client::config::{CConfigPing, CPluginMessage};
use pumpkin_protocol::java::client::play::CCustomPayload;
use tracing::warn;

use crate::net::java::loader::neoforge::{self, Protocol};
use crate::net::java::loader::neoforge_play;

/// The ping NeoForge's server sends after its query.
const QUERY_PING: i32 = 0;

/// The task a connection waits on, in NeoForge's order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NeoForgeStep {
    /// Not a NeoForge-mode connection, or not started.
    #[default]
    NotStarted,
    /// The query and the ping went out; waiting for the query answer or the pong.
    AwaitingPong,
    /// The frozen registry snapshots went out; waiting for the echo.
    FrozenEcho,
    /// The known packs went out; waiting for the answer (vanilla's handler).
    KnownPacks,
    CommonVersion,
    CommonRegister,
    /// The synced config files (no answer awaited).
    ConfigFiles,
    DataMaps,
    Enums,
    FeatureFlags,
    /// Configuration finished on the server's side.
    Done,
}

/// What a NeoForge-mode connection negotiated.
#[derive(Default)]
pub struct NeoForgeConnection {
    pub step: NeoForgeStep,
    /// Whether the client answered the query (`ConnectionType.NEOFORGE`).
    pub is_neoforge: bool,
    /// The negotiated channels per protocol (empty for another client).
    pub negotiated: Vec<(Protocol, neoforge::Negotiated)>,
    /// The client's `c:register` channels (play).
    pub common_channels: Vec<String>,
    /// The data maps the client knows, per registry (its data map reply).
    pub known_data_maps: Vec<(String, Vec<String>)>,
}

impl NeoForgeConnection {
    /// What the play phase keeps (`hasChannel`, the connection type, the known data maps).
    #[must_use]
    pub fn play(&self) -> neoforge_play::PlayConnection {
        let mut channels: Vec<String> = self
            .negotiated_ids(Protocol::Play)
            .map(str::to_owned)
            .collect();
        for c in &self.common_channels {
            if !channels.contains(c) {
                channels.push(c.clone());
            }
        }
        neoforge_play::PlayConnection::new(
            self.is_neoforge,
            channels,
            self.known_data_maps.clone(),
        )
    }

    fn negotiated_ids(&self, protocol: Protocol) -> impl Iterator<Item = &str> {
        self.negotiated
            .iter()
            .filter(move |(p, _)| *p == protocol)
            .flat_map(|(_, channels)| channels.iter().map(|(id, _)| id.as_str()))
    }
}

impl PendingConnection {
    async fn send_neoforge_payload(&mut self, channel: &str, body: &[u8]) {
        self.send_packet_now(&CPluginMessage::new(channel, body)).await;
    }

    /// `hasChannel` in configuration: negotiated, then the client's ad-hoc channels.
    fn neoforge_has_channel(&self, id: &str) -> bool {
        self.neoforge
            .negotiated_ids(Protocol::Configuration)
            .any(|c| c == id)
            || self.client_channels.iter().any(|c| c == id)
    }

    /// Step 1.
    pub async fn start_neoforge_exchange(&mut self, server: &'static neoforge::Server) {
        let unregister = neoforge::channel_list(&server.initial_unregister());
        self.send_neoforge_payload(neoforge::UNREGISTER, &unregister)
            .await;
        self.send_neoforge_payload(
            neoforge::REGISTER,
            &neoforge::channel_list(&neoforge::BUILTIN),
        )
        .await;
        self.send_neoforge_payload(neoforge::QUERY, &neoforge::empty_query())
            .await;
        self.send_packet_now(&CConfigPing::new(QUERY_PING)).await;
        self.neoforge.step = NeoForgeStep::AwaitingPong;
    }

    /// A configuration custom payload of NeoForge's handshake; `true` if it was one.
    pub async fn handle_neoforge_payload(
        &mut self,
        server: &Server,
        neo: &'static neoforge::Server,
        channel: &str,
        data: &[u8],
    ) -> bool {
        match channel {
            neoforge::REGISTER => {
                for c in neoforge::read_channel_list(data) {
                    if !self.client_channels.contains(&c) {
                        self.client_channels.push(c);
                    }
                }
            }
            neoforge::UNREGISTER => {
                let gone = neoforge::read_channel_list(data);
                self.client_channels.retain(|c| !gone.contains(c));
            }
            neoforge::QUERY if self.neoforge.step == NeoForgeStep::AwaitingPong => {
                match neoforge::read_query(data) {
                    Ok(channels) => self.negotiate_neoforge(neo, &channels).await,
                    Err(error) => {
                        self.kick(TextComponent::text(format!("Invalid channel query: {error}")))
                            .await;
                    }
                }
            }
            neoforge::SYNC_COMPLETED if self.neoforge.step == NeoForgeStep::FrozenEcho => {
                self.send_neoforge_known_packs(server, neo).await;
            }
            neoforge::COMMON_VERSION if self.neoforge.step == NeoForgeStep::CommonVersion => {
                if neoforge::read_common_version(data).unwrap_or(false) {
                    self.next_neoforge_task(neo, NeoForgeStep::CommonRegister)
                        .await;
                } else {
                    self.kick(TextComponent::text(
                        "Unsupported common network version. This installation of NeoForge only supports: 1",
                    ))
                    .await;
                }
            }
            neoforge::COMMON_REGISTER if self.neoforge.step == NeoForgeStep::CommonRegister => {
                self.neoforge.common_channels =
                    neoforge::read_common_register(data).unwrap_or_default();
                self.next_neoforge_task(neo, NeoForgeStep::ConfigFiles).await;
            }
            neoforge::DATA_MAPS_REPLY if self.neoforge.step == NeoForgeStep::DataMaps => {
                // NeoForge's maps are all optional: nothing a client can lack. The
                // known ones are synced in play (`ATTRIBUTE_KNOWN_DATA_MAPS`).
                self.neoforge.known_data_maps =
                    neoforge_play::read_data_maps_reply(data).unwrap_or_default();
                self.next_neoforge_task(neo, NeoForgeStep::Enums).await;
            }
            neoforge::ENUMS_ACK if self.neoforge.step == NeoForgeStep::Enums => {
                self.next_neoforge_task(neo, NeoForgeStep::FeatureFlags)
                    .await;
            }
            neoforge::FLAGS_ACK if self.neoforge.step == NeoForgeStep::FeatureFlags => {
                self.next_neoforge_task(neo, NeoForgeStep::Done).await;
            }
            _ => return false,
        }
        true
    }

    /// Step 2, `initializeNeoForgeConnection`.
    async fn negotiate_neoforge(&mut self, neo: &'static neoforge::Server, client: &[neoforge::Channel]) {
        self.neoforge.is_neoforge = true;
        let mut setup = Vec::new();
        for protocol in Protocol::NEGOTIATED {
            let ours = neo.channels_of(protocol);
            let theirs: Vec<neoforge::Channel> = client
                .iter()
                .filter(|c| c.protocol == protocol)
                .cloned()
                .collect();
            match neoforge::negotiate(neo, &ours, &theirs) {
                Ok(agreed) => setup.push((protocol, agreed)),
                Err(reasons) => {
                    debug!(
                        "NeoForge negotiation failed ({}): {:?}",
                        protocol.name(),
                        reasons.iter().map(|(id, _)| id).collect::<Vec<_>>()
                    );
                    if !reasons.is_empty() {
                        match neoforge::setup_failed_payload(&reasons) {
                            Ok(body) => {
                                self.send_neoforge_payload(neoforge::SETUP_FAILED, &body)
                                    .await;
                            }
                            Err(error) => warn!("Could not write the setup failure: {error}"),
                        }
                    }
                    self.kick(neo.incompatible()).await;
                    return;
                }
            }
        }
        match neoforge::network_payload(&setup) {
            Ok(body) => self.send_neoforge_payload(neoforge::NETWORK, &body).await,
            Err(error) => warn!("Could not write the negotiated network: {error}"),
        }
        self.neoforge.negotiated = setup;
        let mut listening: Vec<&str> = neoforge::BUILTIN.to_vec();
        for id in self.neoforge.negotiated_ids(Protocol::Configuration) {
            if !listening.contains(&id) {
                listening.push(id);
            }
        }
        let body = neoforge::channel_list(&listening);
        self.send_neoforge_payload(neoforge::REGISTER, &body).await;
    }

    /// Step 3: the pong to [`QUERY_PING`].
    pub async fn handle_neoforge_pong(&mut self, server: &Server, neo: &'static neoforge::Server, id: i32) {
        if id != QUERY_PING || self.neoforge.step != NeoForgeStep::AwaitingPong {
            return;
        }
        if !self.neoforge.is_neoforge {
            // `initializeOtherConnection`.
            if neo.has_required_channel() {
                self.kick(neo.other_client_refusal()).await;
                return;
            }
            let body = neoforge::channel_list(&neo.other_connection_channels());
            self.send_neoforge_payload(neoforge::REGISTER, &body).await;
        }
        // `runConfiguration`: the brand and the links come here on NeoForge.
        self.neoforge.step = NeoForgeStep::KnownPacks;
        self.send_brand_and_links(server).await;
        self.start_configuration_tasks(server).await;
    }

    /// NeoForge's early task, before vanilla's known packs: the frozen registry sync, when
    /// the client takes it; else the known packs right away.
    pub async fn send_neoforge_early_tasks(&mut self, server: &Server, neo: &'static neoforge::Server) {
        if [neoforge::SYNC_START, neoforge::FROZEN, neoforge::SYNC_COMPLETED]
            .iter()
            .all(|c| self.neoforge_has_channel(c))
        {
            let modelled = crate::net::java::loader::fabric::modelled_registries();
            let registries = neo.frozen_registries(&modelled);
            let ids: Vec<&str> = registries.iter().map(|(id, _)| id.as_str()).collect();
            match neoforge::sync_start_payload(&ids) {
                Ok(body) => self.send_neoforge_payload(neoforge::SYNC_START, &body).await,
                Err(error) => warn!("Could not write the frozen sync start: {error}"),
            }
            for (id, entries) in &registries {
                match neoforge::frozen_payload(id, entries, &neoforge::frozen_aliases(id)) {
                    Ok(body) => self.send_neoforge_payload(neoforge::FROZEN, &body).await,
                    Err(error) => warn!("Could not write the frozen registry {id}: {error}"),
                }
            }
            self.send_neoforge_payload(neoforge::SYNC_COMPLETED, &[])
                .await;
            self.neoforge.step = NeoForgeStep::FrozenEcho;
        } else {
            self.send_neoforge_known_packs(server, neo).await;
        }
    }

    /// Vanilla's `SynchronizeRegistriesTask` start, with NeoForge's packs.
    async fn send_neoforge_known_packs(&mut self, server: &Server, neo: &'static neoforge::Server) {
        let version_str = CURRENT_MC_VERSION.to_string();
        let loaded_packs = server.datapack_manager.get_loaded_packs();
        let mut known_packs = server.get_known_packs(&version_str, &loaded_packs);
        crate::net::java::known_packs::append_extra(&mut known_packs, &neo.known_packs);
        self.send_packet_now(&CKnownPacks::new(&known_packs)).await;
        self.neoforge.step = NeoForgeStep::KnownPacks;
    }

    /// After the tags: NeoForge's tasks from `step` on, each sent when the client can take
    /// it and waiting for its answer when NeoForge's does; then the end of configuration.
    pub async fn next_neoforge_task(&mut self, neo: &'static neoforge::Server, mut step: NeoForgeStep) {
        loop {
            match step {
                NeoForgeStep::CommonVersion => {
                    // `c:version` and `c:register` run together, or not at all.
                    if self.neoforge_has_channel(neoforge::COMMON_VERSION)
                        && self.neoforge_has_channel(neoforge::COMMON_REGISTER)
                        && let Ok(body) = neoforge::common_version_payload()
                    {
                        self.send_neoforge_payload(neoforge::COMMON_VERSION, &body)
                            .await;
                        self.neoforge.step = step;
                        return;
                    }
                    step = NeoForgeStep::ConfigFiles;
                }
                NeoForgeStep::CommonRegister => {
                    let channels = neo.common_play_channels();
                    if let Ok(body) = neoforge::common_register_payload(&channels) {
                        self.send_neoforge_payload(neoforge::COMMON_REGISTER, &body)
                            .await;
                        self.neoforge.step = step;
                        return;
                    }
                    step = NeoForgeStep::ConfigFiles;
                }
                NeoForgeStep::ConfigFiles => {
                    self.send_neoforge_config_files(neo).await;
                    step = NeoForgeStep::DataMaps;
                }
                NeoForgeStep::DataMaps => {
                    // A client without the channel is let through: no map is mandatory.
                    if self.neoforge_has_channel(neoforge::DATA_MAPS)
                        && let Ok(body) = neoforge::data_maps_payload()
                    {
                        self.send_neoforge_payload(neoforge::DATA_MAPS, &body).await;
                        self.neoforge.step = step;
                        return;
                    }
                    step = NeoForgeStep::Enums;
                }
                NeoForgeStep::Enums => {
                    // Another client: no enum is extended, nothing to refuse.
                    if self.neoforge.is_neoforge
                        && let Ok(body) = neoforge::enums_payload()
                    {
                        self.send_neoforge_payload(neoforge::ENUMS, &body).await;
                        self.neoforge.step = step;
                        return;
                    }
                    step = NeoForgeStep::FeatureFlags;
                }
                NeoForgeStep::FeatureFlags => {
                    if self.neoforge.is_neoforge && self.neoforge_has_channel(neoforge::FLAGS) {
                        self.send_neoforge_payload(neoforge::FLAGS, &neoforge::feature_flags_payload())
                            .await;
                        self.neoforge.step = step;
                        return;
                    }
                    step = NeoForgeStep::Done;
                }
                NeoForgeStep::Done => {
                    self.neoforge.step = NeoForgeStep::Done;
                    self.send_configuration_mod_packets().await;
                    self.send_packet_now(&CFinishConfig).await;
                    return;
                }
                NeoForgeStep::NotStarted
                | NeoForgeStep::AwaitingPong
                | NeoForgeStep::FrozenEcho
                | NeoForgeStep::KnownPacks => return,
            }
        }
    }

    /// `SyncConfig`: each synced config file, as `ConfigSync` reads it.
    async fn send_neoforge_config_files(&mut self, neo: &'static neoforge::Server) {
        if !self.neoforge_has_channel(neoforge::CONFIG_FILE) {
            return;
        }
        for name in &neo.config_files {
            match neo.config_file(name) {
                Ok(contents) => match neoforge::config_file_payload(name, &contents) {
                    Ok(body) => self.send_neoforge_payload(neoforge::CONFIG_FILE, &body).await,
                    Err(error) => warn!("Could not write the config file {name}: {error}"),
                },
                Err(error) => warn!("Synced config file config/{name} not sent: {error}"),
            }
        }
    }

    /// Step 4, `onConfigurationFinished`: the play phase's channel lists, before the
    /// player joins.
    pub async fn finish_neoforge_configuration(&mut self, neo: &'static neoforge::Server) {
        let mut forgotten: Vec<&str> = neoforge::BUILTIN.to_vec();
        for id in self.neoforge.negotiated_ids(Protocol::Configuration) {
            if !forgotten.contains(&id) {
                forgotten.push(id);
            }
        }
        let unregister = neoforge::channel_list(&forgotten);
        self.send_packet_now(&CCustomPayload::new(neoforge::UNREGISTER, &unregister))
            .await;
        let mut listening = vec![neoforge::REGISTER, neoforge::UNREGISTER];
        if self.neoforge.is_neoforge {
            listening.push(neoforge::QUERY);
        } else {
            listening.extend(neo.common_play_channels());
        }
        let register = neoforge::channel_list(&listening);
        self.send_packet_now(&CCustomPayload::new(neoforge::REGISTER, &register))
            .await;
    }
}
