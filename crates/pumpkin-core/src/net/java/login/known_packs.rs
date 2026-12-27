#[allow(clippy::wildcard_imports)]
use super::*;

use pumpkin_protocol::java::client::config::CPluginMessage;
use tracing::warn;

use crate::net::java::loader::client_loader::ClientLoader;
use crate::net::java::loader::fabric;

impl PendingConnection {
    /// Registries and tags are sent in the 26.3 format; for older clients the multiversion
    /// plugin rewrites them in `JavaConnectionPacketSentEvent`.
    pub async fn handle_known_packs(&mut self, server: &Server) {
        let neoforge = self.neoforge_mode();
        let forge = self.forge_mode();
        // Fabric's registry sync goes first. Tag packets reference registry
        // entries by integer id, so the client has to agree on those ids before
        // anything that uses them arrives. (NeoForge's frozen sync already ran.)
        if neoforge.is_none() && forge.is_none() {
            match fabric::extension_registry_sync_payload() {
                Ok(Some(payload)) => {
                    self.send_packet_now(&CPluginMessage::new(
                        fabric::REGISTRY_SYNC_CHANNEL,
                        &payload,
                    ))
                    .await;
                }
                // No extension block or item installed, so there are no ids to dictate.
                Ok(None) => {}
                Err(error) => warn!("Could not build the Fabric registry sync payload: {error}"),
            }
        }

        let version = CURRENT_MC_VERSION;
        let mut synced = server.datapack_manager.get_all_synced_registries();
        if neoforge.is_some() || forge.is_some() {
            // A NeoForge (or Forge) server sends vanilla's synchronised registries only (and the mods'
            // synced datapack registries, none here); Pumpkin also syncs every registry a
            // pack's folders name, which a NeoForge client would be sent as unknown data.
            synced.retain(|reg| {
                server
                    .datapack_manager
                    .is_base_synced_registry(&reg.registry_id)
            });
            // Fork (milestone 118): on a server serving several loaders, a NeoForge or Forge
            // client is not told the entries another loader's own packs add (NeoForge's
            // `neoforge:poison` damage type to a Forge client).
            if crate::net::java::loader::client_loader::detects() {
                let own = if neoforge.is_some() {
                    ClientLoader::NeoForge
                } else {
                    ClientLoader::Forge
                };
                drop_other_loaders_entries(server, &mut synced, own);
            }
        } else if crate::net::java::loader::client_loader::detects() {
            // Fork (milestone 111): a Fabric client on a server serving both loaders is not
            // told the entries only NeoForge's packs add (numbered last: no other id moves).
            for reg in &mut synced {
                let only = server
                    .datapack_manager
                    .loader_only_entries(&reg.registry_id);
                if !only.is_empty() {
                    reg.registry_entries.retain(|e| {
                        !only.contains(&e.entry_id)
                            && !only.contains(&format!("minecraft:{}", e.entry_id))
                    });
                }
            }
            synced.retain(|reg| {
                !reg.registry_entries.is_empty()
                    || server
                        .datapack_manager
                        .is_base_synced_registry(&reg.registry_id)
            });
        }
        for reg in &synced {
            self.send_packet_now(&CRegistryData::new(&reg.registry_id, &reg.registry_entries))
                .await;
        }
        let mut tags = Vec::new();
        for &key in pumpkin_data::tag::RegistryKey::NETWORK_KEYS {
            if pumpkin_data::tag::get_registry_key_tags(version, key)
                .is_some_and(|map| !map.is_empty())
            {
                tags.push(key);
            }
        }
        // Fork (milestone 111): on a server serving both loaders, NeoForge's clients get
        // their own tags (NeoForge's pack, its convention tags).
        let view = if forge.is_some() {
            crate::data::datapack::tag_extension_loader::loader_tags_body(
                crate::net::java::loader::client_loader::ClientLoader::Forge,
            )
        } else {
            neoforge.and(
                crate::data::datapack::tag_extension_loader::loader_tags_body(
                    crate::net::java::loader::client_loader::ClientLoader::NeoForge,
                ),
            )
        };
        match view {
            Some(body) => {
                self.send_raw_packet_now(
                    pumpkin_data::packet::clientbound::config::UPDATE_TAGS.to_id(version),
                    body,
                )
                .await;
            }
            None => self.send_packet_now(&CUpdateTags::new(&tags)).await,
        }
        if forge.is_some() {
            // Fork (milestone 115): a Forge server's brand and feature flags come here.
            self.finish_forge_configuration(server).await;
            return;
        }
        if let Some(neo) = neoforge {
            // NeoForge's tasks follow vanilla's; the last one ends configuration.
            self.next_neoforge_task(neo, super::neoforge_exchange::NeoForgeStep::CommonVersion)
                .await;
            return;
        }
        self.send_configuration_mod_packets().await;
        self.send_packet_now(&CFinishConfig).await;
    }
}

/// Removes from `synced` the entries that loaders other than `own` add through their own packs.
fn drop_other_loaders_entries(
    server: &Server,
    synced: &mut [pumpkin_data::registry::Registry],
    own: ClientLoader,
) {
    for reg in synced {
        let others = server
            .datapack_manager
            .other_loaders_entries(&reg.registry_id, own);
        if !others.is_empty() {
            reg.registry_entries.retain(|e| {
                !others.contains(&e.entry_id)
                    && !others.contains(&format!("minecraft:{}", e.entry_id))
            });
        }
    }
}
