//! Protocol packets a mod adds to the vanilla protocol, as the Extractor saw them.
//!
//! Most mods talk over custom payloads, which Pumpkin already carries. A few register
//! packet types of their own in the game's protocol tables (Create Fly: 50 clientbound and
//! 67 serverbound play packets, one clientbound configuration packet), appended after
//! vanilla's, so a client of the set frames them with ids Pumpkin's generated tables do not
//! know. The Extractor's `packets.json` lists every packet type of the running server by
//! state and direction, a mod's own under its full id (`create:server_speed`) and vanilla's
//! by path; this module keeps the mod entries and their ids.
//!
//! What the table does, and nothing more:
//! - a serverbound play frame with a mod id goes to the handler registered for that packet
//!   type's name, with its body as sent (otherwise it is dropped, as an unknown id was);
//! - code that knows a mod packet's format sends one by name ([`send_play`]); its body is
//!   written by that code, Pumpkin only puts the id in front;
//! - configuration packets registered by code ([`register_configuration_packet`]) are sent
//!   right before configuration finishes, where a Fabric server with the mod sends its own
//!   configuration task's packet (Create's `server_config`, after the tags).
//!
//! Vanilla ids are never touched: a dump whose mod packets are not all past vanilla's in
//! their state is refused whole.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, OnceLock, RwLock};

use bytes::Bytes;
use pumpkin_protocol::ser::NetworkWriteExt;
use pumpkin_protocol::codec::var_int::VarInt;
use serde_json::Value;
use tracing::{info, warn};

use crate::entity::player::Player;
use crate::net::ClientPlatform;
use crate::server::Server;

/// The protocol states a mod packet can belong to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
    Configuration,
    Play,
}

/// The mod packets of one dump: (state, name) → id for clientbound ones, (state, id) → name
/// for serverbound ones.
#[derive(Default)]
struct Table {
    clientbound: BTreeMap<(State, &'static str), i32>,
    serverbound: BTreeMap<(State, i32), &'static str>,
}

static TABLE: OnceLock<Table> = OnceLock::new();

/// A serverbound mod packet's handler: the player, the server and the packet's body.
pub type PlayReceiver = Arc<dyn Fn(&Arc<Player>, &Arc<Server>, &[u8]) + Send + Sync>;

/// A configuration packet's body, built for each client.
pub type ConfigurationPacket = Arc<dyn Fn() -> Vec<u8> + Send + Sync>;

static RECEIVERS: RwLock<BTreeMap<String, PlayReceiver>> = RwLock::new(BTreeMap::new());
static CONFIGURATION: RwLock<Vec<(String, ConfigurationPacket)>> = RwLock::new(Vec::new());

/// The mod packets of one state and direction of `packets.json`, checked to come after
/// every vanilla packet of that state.
fn mod_entries(dump: &Value, direction: &str, state: &str) -> Result<Vec<(String, i32)>, String> {
    let Some(entries) = dump[direction][state].as_object() else {
        return Ok(Vec::new());
    };
    let vanilla = entries.keys().filter(|name| !name.contains(':')).count();
    let mut out = Vec::new();
    for (name, id) in entries {
        if !name.contains(':') {
            continue;
        }
        let id = id
            .as_i64()
            .and_then(|id| i32::try_from(id).ok())
            .ok_or_else(|| format!("{direction} {state} {name}: no id"))?;
        if usize::try_from(id).map_or(true, |id| id < vanilla) {
            return Err(format!(
                "{direction} {state} {name} has id {id}, inside vanilla's {vanilla}"
            ));
        }
        out.push((name.clone(), id));
    }
    Ok(out)
}

fn table_from(dump: &Value) -> Result<Table, String> {
    let mut table = Table::default();
    for (state, key) in [(State::Configuration, "config"), (State::Play, "play")] {
        for (name, id) in mod_entries(dump, "clientbound", key)? {
            table
                .clientbound
                .insert((state, Box::leak(name.into_boxed_str())), id);
        }
        for (name, id) in mod_entries(dump, "serverbound", key)? {
            table
                .serverbound
                .insert((state, id), Box::leak(name.into_boxed_str()));
        }
    }
    Ok(table)
}

/// Reads `packets.json` from an Extractor dump. A dump without mod packets (every set but
/// Create Fly's) installs nothing.
pub fn install_from_dump(dir: &Path) {
    let path = dir.join("packets.json");
    let Ok(text) = fs::read_to_string(&path) else {
        return;
    };
    let table = serde_json::from_str::<Value>(&text)
        .map_err(|e| e.to_string())
        .and_then(|dump| table_from(&dump));
    match table {
        Ok(table) if table.clientbound.is_empty() && table.serverbound.is_empty() => {}
        Ok(table) => {
            info!(
                "Installed {} clientbound and {} serverbound mod protocol packet(s)",
                table.clientbound.len(),
                table.serverbound.len()
            );
            let _ = TABLE.set(table);
        }
        Err(error) => warn!("Mod protocol packets of {} refused: {error}", path.display()),
    }
}

/// The id of a clientbound mod packet, if the dump has it.
#[must_use]
pub fn clientbound_id(state: State, name: &str) -> Option<i32> {
    TABLE.get()?.clientbound.get(&(state, name)).copied()
}

/// The name of a serverbound mod packet id, if the dump has it.
#[must_use]
pub fn serverbound_name(state: State, id: i32) -> Option<&'static str> {
    TABLE.get()?.serverbound.get(&(state, id)).copied()
}

/// A packet as the encoder takes it: its id, then its body.
#[must_use]
pub fn frame(id: i32, body: &[u8]) -> Bytes {
    let mut framed = Vec::with_capacity(5 + body.len());
    // Writing into a `Vec` does not fail.
    let _ = framed.write_var_int(&VarInt(id));
    framed.extend_from_slice(body);
    framed.into()
}

/// Handles the serverbound play mod packet `name` with `receiver` (a later registration
/// replaces an earlier one).
pub fn register_play_receiver(name: &str, receiver: PlayReceiver) {
    if let Ok(mut receivers) = RECEIVERS.write() {
        receivers.insert(name.to_owned(), receiver);
    }
}

/// Sends the clientbound configuration mod packet `name`, its body built by `body` for each
/// client, before configuration finishes (in registration order).
pub fn register_configuration_packet(name: &str, body: ConfigurationPacket) {
    if let Ok(mut packets) = CONFIGURATION.write() {
        packets.retain(|(n, _)| n != name);
        packets.push((name.to_owned(), body));
    }
}

/// The configuration mod packets to send, framed, in registration order; those the dump
/// does not list are left out (logged).
#[must_use]
pub fn configuration_packets() -> Vec<Bytes> {
    let Ok(packets) = CONFIGURATION.read() else {
        return Vec::new();
    };
    packets
        .iter()
        .filter_map(|(name, body)| {
            let Some(id) = clientbound_id(State::Configuration, name) else {
                warn!("Configuration packet {name} is not in the dump's protocol; not sent");
                return None;
            };
            Some(frame(id, &body()))
        })
        .collect()
}

/// Hands a serverbound play frame with a mod packet id to its receiver. `false` when the id
/// is no mod packet of the dump; a mod packet nobody receives is dropped (`true`).
pub fn dispatch_play(player: &Arc<Player>, server: &Arc<Server>, id: i32, body: &[u8]) -> bool {
    let Some(name) = serverbound_name(State::Play, id) else {
        return false;
    };
    let receiver = RECEIVERS
        .read()
        .ok()
        .and_then(|receivers| receivers.get(name).cloned());
    if let Some(receiver) = receiver {
        receiver(player, server, body);
    } else {
        tracing::debug!("Mod packet {name} received; no receiver");
    }
    true
}

/// Queues the clientbound play mod packet `name` for `player`, in order with the packets
/// around it. `false` when the dump does not list it or the player is no Java client.
pub fn send_play(player: &Player, name: &str, body: &[u8]) -> bool {
    let Some(id) = clientbound_id(State::Play, name) else {
        return false;
    };
    let ClientPlatform::Java(client) = player.client.as_ref() else {
        return false;
    };
    client.try_enqueue_packet_data(frame(id, body));
    true
}

#[cfg(test)]
mod tests {
    use super::{State, frame, table_from};
    use serde_json::json;

    #[test]
    fn mod_packets_are_read_past_vanilla_ones() {
        let dump = json!({
            "clientbound": {
                "config": { "finish_configuration": 3, "registry_data": 7, "create:server_config": 2 },
                "play": { "bundle_delimiter": 0, "add_entity": 1, "create:server_speed": 2, "create:open_screen": 3 }
            },
            "serverbound": { "play": { "accept_teleportation": 0, "create:value_settings": 1 } }
        });
        let table = table_from(&dump).unwrap();
        assert_eq!(table.clientbound.get(&(State::Play, "create:server_speed")), Some(&2));
        assert_eq!(table.clientbound.get(&(State::Play, "create:open_screen")), Some(&3));
        assert_eq!(table.serverbound.get(&(State::Play, 1)), Some(&"create:value_settings"));
        // Vanilla packets are not the table's.
        assert!(!table.clientbound.contains_key(&(State::Play, "add_entity")));
        assert_eq!(table.clientbound.get(&(State::Configuration, "create:server_config")), Some(&2));
        // A mod packet at 1 would take a vanilla packet's id (two vanilla packets).
        let bad = json!({ "clientbound": { "config": { "a": 0, "b": 1, "create:x": 1 } } });
        assert!(table_from(&bad).is_err());
    }

    #[test]
    fn a_frame_is_the_id_then_the_body() {
        assert_eq!(&frame(144, &[7, 8])[..], &[0x90, 0x01, 7, 8]);
    }
}
