//! Fabric's configuration channel exchange and its mod protocol task (fork-only: see
//! [`crate::net::java::loader`]).
//!
//! A Fabric server starts configuration by announcing the channels it receives on
//! (`minecraft:register`) and sending ping `0xFAB71C`, then waits: the client's own
//! `minecraft:register` means a modded client, the pong a vanilla one
//! (`ServerConfigurationNetworkAddon.startConfiguration`). Only then do its configuration
//! tasks run, the mod protocol one first (phase `fabric:mod_protocol`, ordered before
//! registry sync): the protocol list goes to a client that declared the channel, and the
//! server waits for the answer; a client that did not is disconnected if a protocol
//! requires it (`ModProtocolManager.setupClient`). The vanilla tasks follow.
#[allow(clippy::wildcard_imports)]
use super::*;

use pumpkin_protocol::java::client::config::{CConfigPing, CPluginMessage};
use tracing::warn;

use crate::net::java::loader::mod_protocol;

/// The ping Fabric's server sends after its channel list (`0xFAB71C`).
pub const CHANNEL_PING: i32 = 0x00FA_B71C;
const REGISTER: &str = "minecraft:register";

/// Where a connection is in Fabric's configuration start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChannelExchange {
    /// Not started (before the login acknowledgement).
    #[default]
    NotStarted,
    /// The channel list and the ping went out; waiting for the client's list or the pong.
    AwaitingChannels,
    /// The mod protocol list went out; waiting for the client's answer.
    AwaitingModProtocol,
    /// The configuration tasks are running.
    Done,
}

impl PendingConnection {
    /// Announces the channels this server receives on in configuration, then the ping.
    pub async fn start_channel_exchange(&mut self) {
        let channels = [mod_protocol::RESPONSE_CHANNEL].join("\0");
        self.send_packet_now(&CPluginMessage::new(REGISTER, channels.as_bytes()))
            .await;
        self.send_packet_now(&CConfigPing::new(CHANNEL_PING)).await;
        self.channel_exchange = ChannelExchange::AwaitingChannels;
    }

    /// A configuration custom payload that belongs to the exchange; `true` if it did.
    pub async fn handle_exchange_payload(
        &mut self,
        server: &Server,
        channel: &str,
        data: &[u8],
    ) -> bool {
        if channel == REGISTER {
            let declared = std::str::from_utf8(data).unwrap_or_default();
            self.client_channels.extend(
                declared
                    .split('\0')
                    .filter(|c| !c.is_empty())
                    .map(str::to_owned),
            );
            if self.channel_exchange == ChannelExchange::AwaitingChannels {
                self.after_channel_exchange(server).await;
            }
            return true;
        }
        if channel == mod_protocol::RESPONSE_CHANNEL
            && self.channel_exchange == ChannelExchange::AwaitingModProtocol
        {
            // `ServerboundModProtocolResponsePayload`: the versions the client supports; the
            // client already disconnected itself if it found a mismatch.
            debug!("Mod protocol answer ({} bytes)", data.len());
            self.channel_exchange = ChannelExchange::Done;
            self.send_brand_and_links(server).await;
            self.start_configuration_tasks(server).await;
            return true;
        }
        false
    }

    /// The pong to [`CHANNEL_PING`]: a client that sent no channel list (vanilla).
    pub async fn handle_exchange_pong(&mut self, server: &Server, id: i32) {
        if id == CHANNEL_PING && self.channel_exchange == ChannelExchange::AwaitingChannels {
            self.after_channel_exchange(server).await;
        }
    }

    /// `ModProtocolManager.setupClient`, then the vanilla tasks once it is done.
    async fn after_channel_exchange(&mut self, server: &Server) {
        if self
            .client_channels
            .iter()
            .any(|c| c == mod_protocol::REQUEST_CHANNEL)
        {
            match mod_protocol::request_payload(&mod_protocol::protocols()) {
                Ok(payload) => {
                    self.send_packet_now(&CPluginMessage::new(
                        mod_protocol::REQUEST_CHANNEL,
                        &payload,
                    ))
                    .await;
                    self.channel_exchange = ChannelExchange::AwaitingModProtocol;
                    return;
                }
                Err(error) => warn!("Could not build the mod protocol request: {error}"),
            }
        } else if mod_protocol::required_on_client() {
            let message = mod_protocol::incompatible_client_message(self.brand.as_deref());
            self.kick(message).await;
            return;
        }
        self.channel_exchange = ChannelExchange::Done;
        self.send_brand_and_links(server).await;
        self.start_configuration_tasks(server).await;
    }
}
