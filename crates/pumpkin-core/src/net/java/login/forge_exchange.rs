//! Forge's configuration, the connection's side (fork-only: see
//! [`crate::net::java::loader`]; the messages and the server's data are in
//! [`crate::net::java::loader::forge`]).
//!
//! The order is MinecraftForge 66.1.13's (`ForgeNetworkConfigurationHandler`'s tasks, then
//! vanilla's), for a client that marked its host name:
//!
//! 1. after the login acknowledgement: `minecraft:register`, then `ModVersions`;
//! 2. the client's `ModVersions`: `ChannelVersions`;
//! 3. the client's `ChannelVersions`: `MismatchData` and the connection closed, or
//!    `RegistryList` (token 0);
//! 4. each acknowledgement: the next `RegistryData`; after the last one's, every `ConfigData`,
//!    then vanilla's known packs (`minecraft:core` only);
//! 5. the known packs' answer: registry data and tags (`login::known_packs`), the brand and
//!    the feature flags, the end of configuration.
//!
//! A client without the marker (a vanilla client, on a server serving Forge alone whose
//! channels all accept one) gets vanilla's part only, from step 4's known packs.
#![expect(clippy::doc_markdown, reason = "Forge's class names are names, not code")]
#[allow(clippy::wildcard_imports)]
use super::*;

use pumpkin_protocol::java::client::config::CPluginMessage;
use tracing::{info, warn};

use crate::net::java::loader::forge::{self, ClientMessage};

/// The task a Forge-mode connection waits on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ForgeStep {
    /// Not a Forge-mode connection, or not started.
    #[default]
    NotStarted,
    /// `ModVersions` went out; waiting for the client's.
    ModVersions,
    /// `ChannelVersions` went out; waiting for the client's.
    ChannelVersions,
    /// `RegistryList` or a `RegistryData` went out; waiting for its acknowledgement.
    Registries,
    /// The known packs went out; waiting for the answer (vanilla's handler).
    KnownPacks,
}

/// What a Forge-mode connection keeps.
#[derive(Default)]
pub struct ForgeConnection {
    pub step: ForgeStep,
    /// Whether the client marked its host name (`ConnectionType.MODDED`).
    pub modded: bool,
    /// `ForgePacketHandler.nextAckId`.
    next_token: i32,
    /// The token the last message asked to be acknowledged.
    expected_token: i32,
    /// The registry snapshots still to send, in order.
    pending: std::collections::VecDeque<(String, Vec<(String, u32)>)>,
    /// The client's `ModVersions` (informational, as on Forge).
    pub client_mods: Vec<forge::ModEntry>,
    /// The client's `ChannelVersions`.
    pub client_channels: Vec<(String, i32)>,
}

impl PendingConnection {
    async fn send_forge_message(&mut self, body: Result<Vec<u8>, pumpkin_protocol::ser::WritingError>) {
        match body {
            Ok(body) => {
                self.send_packet_now(&CPluginMessage::new(forge::HANDSHAKE, &body))
                    .await;
            }
            Err(error) => warn!("Could not write a Forge handshake message: {error}"),
        }
    }

    /// Closes the connection the way Forge's `Connection.disconnect` does in configuration:
    /// no packet, the reason only logged.
    fn close_forge(&self, reason: &str) {
        info!("Disconnecting Forge client {}: {reason}", self.id);
        self.close();
    }

    /// Step 1.
    pub async fn start_forge_exchange(&mut self, server: &Server, forge: &'static forge::Server) {
        self.forge.modded = forge::host_marker(&self.server_address).is_some();
        if !self.forge.modded {
            self.send_forge_known_packs(server).await;
            return;
        }
        let register = forge.register_list().join("\0");
        let mut body = register.into_bytes();
        body.push(0);
        self.send_packet_now(&CPluginMessage::new(forge::REGISTER, &body))
            .await;
        self.send_forge_message(forge::mod_versions_payload(&forge.mod_versions()))
            .await;
        self.forge.step = ForgeStep::ModVersions;
    }

    /// A configuration custom payload of Forge's handshake; `true` if it was one.
    pub async fn handle_forge_payload(
        &mut self,
        server: &Server,
        forge: &'static forge::Server,
        channel: &str,
        data: &[u8],
    ) -> bool {
        match channel {
            forge::REGISTER => {
                for c in crate::net::java::loader::neoforge::read_channel_list(data) {
                    if !self.client_channels.contains(&c) {
                        self.client_channels.push(c);
                    }
                }
                true
            }
            forge::HANDSHAKE => {
                match forge::read_client_message(data) {
                    Ok(message) => self.handle_forge_message(server, forge, message).await,
                    Err(error) => {
                        self.close_forge(&format!("unreadable forge:handshake message: {error}"));
                    }
                }
                true
            }
            _ => false,
        }
    }

    async fn handle_forge_message(
        &mut self,
        server: &Server,
        forge: &'static forge::Server,
        message: ClientMessage,
    ) {
        match (self.forge.step, message) {
            (ForgeStep::ModVersions, ClientMessage::ModVersions(mods)) => {
                debug!(
                    "Forge client {} mods: {:?}",
                    self.id,
                    mods.iter().map(|m| &m.id).collect::<Vec<_>>()
                );
                self.forge.client_mods = mods;
                self.send_forge_message(forge::channel_versions_payload(
                    &forge.channel_versions(),
                ))
                .await;
                self.forge.step = ForgeStep::ChannelVersions;
            }
            (ForgeStep::ChannelVersions, ClientMessage::ChannelVersions(channels)) => {
                if let Some(mismatch) = forge.validate(&channels) {
                    debug!("Forge client {} channel mismatch: {mismatch:?}", self.id);
                    self.send_forge_message(forge::mismatch_payload(&mismatch))
                        .await;
                    self.close_forge(forge::MISMATCH_TEXT);
                    return;
                }
                self.forge.client_channels = channels;
                let modelled = crate::net::java::loader::fabric::modelled_registries();
                self.forge.pending = forge.snapshots(&modelled).into();
                let token = self.next_forge_token();
                self.send_forge_message(forge::registry_list_payload(
                    token,
                    forge::Server::registry_list(),
                ))
                .await;
                self.forge.step = ForgeStep::Registries;
            }
            (ForgeStep::Registries, ClientMessage::Acknowledge(token)) => {
                if token != self.forge.expected_token {
                    self.close_forge(&format!(
                        "Illegal Acknowledge packet received, unknown token: {token:x}"
                    ));
                    return;
                }
                match self.forge.pending.pop_front() {
                    Some((registry, entries)) => {
                        let token = self.next_forge_token();
                        let aliases = crate::net::java::loader::neoforge::frozen_aliases(&registry);
                        self.send_forge_message(forge::registry_data_payload(
                            token, &registry, &entries, &aliases,
                        ))
                        .await;
                    }
                    None => {
                        self.send_forge_config_files(forge).await;
                        self.send_forge_known_packs(server).await;
                    }
                }
            }
            (_, ClientMessage::Acknowledge(token)) => {
                self.close_forge(&format!(
                    "Illegal Acknowledge packet received, unknown token: {token:x}"
                ));
            }
            (step, message) => {
                debug!("Forge client {}: {message:?} ignored at {step:?}", self.id);
            }
        }
    }

    /// `expectAck`: the next token, now the one awaited.
    const fn next_forge_token(&mut self) -> i32 {
        let token = self.forge.next_token;
        self.forge.next_token += 1;
        self.forge.expected_token = token;
        token
    }

    /// `SyncConfigTask`: each `SERVER` config file.
    async fn send_forge_config_files(&mut self, forge: &'static forge::Server) {
        for name in &forge.config_files {
            match forge.config_file(name) {
                Ok(contents) => {
                    self.send_forge_message(forge::config_data_payload(name, &contents))
                        .await;
                }
                Err(error) => warn!("Synced config file config/{name} not sent: {error}"),
            }
        }
    }

    /// Vanilla's `SynchronizeRegistriesTask` start, as a Forge server runs it: the known
    /// packs first (the feature flags come with the brand, after the tags).
    async fn send_forge_known_packs(&mut self, server: &Server) {
        let version_str = CURRENT_MC_VERSION.to_string();
        let loaded_packs = server.datapack_manager.get_loaded_packs();
        let known_packs = server.get_known_packs(&version_str, &loaded_packs);
        self.send_packet_now(&CKnownPacks::new(&known_packs)).await;
        self.forge.step = ForgeStep::KnownPacks;
    }

    /// After the tags: the brand (and links), the feature flags, the end of configuration.
    pub async fn finish_forge_configuration(&mut self, server: &Server) {
        self.send_brand_and_links(server).await;
        let features = server.get_enabled_features();
        self.send_packet_now(&CFeatureFlags::new(&features)).await;
        self.send_configuration_mod_packets().await;
        self.send_packet_now(&CFinishConfig).await;
    }
}
