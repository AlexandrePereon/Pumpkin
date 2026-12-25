//! NeoForge's play-phase payloads, the server's side (fork-only: see [`super`]).
//!
//! NeoForge 26.3.0.119 sends, on its own optional play channels:
//!
//! - `neoforge:registry_data_map_sync`, one per registry, when a player joins
//!   (`NeoForgeEventHandler.onDpSync`, posted by the patched `PlayerList.placeNewPlayer`
//!   after the held slot): the values of each data map the client said it knows
//!   (`known_registry_data_maps_reply`) and that has a network codec, read from the enabled
//!   packs' `data/<ns>/data_maps/<registry>/<path>.json` as `DataMapLoader` merges them, each
//!   value written as JSON text through the map's network codec;
//! - `neoforge:recipe_content` right after `ClientboundUpdateRecipesPacket`
//!   (`CommonHooks.sendRecipes`, NeoForge clients only): the recipe types mods ask to sync
//!   and their recipes, none for every mod served so far;
//! - `neoforge:sync_attachments`: an entity's synced data attachments
//!   (`AttachmentSync`), a player's own at the end of `placeNewPlayer`, and on every change.
//!   What an entity holds comes from the ports ([`set_entity_attachments`]);
//! - `neoforge:auxiliary_light_data` with every chunk, in one bundle
//!   (`LevelChunkAuxiliaryLightManager.sendLightDataTo`): NeoForge's per-position block light
//!   (`IBlockExtension.getLightEmission` with a position); Pumpkin has none, so the map is
//!   always empty, as the reference's is for the blocks of every mod served so far.
//!
//! Their order and channels are NeoForge's; what they carry is NeoForge's and the mods'
//! data (LGPL-2.1 for NeoForge's constants).
#![expect(clippy::doc_markdown, reason = "NeoForge is a name, not code")]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::OnceLock;

use pumpkin_protocol::ser::{NetworkReadExt, NetworkWriteExt, ReadingError, WritingError};
use pumpkin_protocol::java::client::play::CCustomPayload;
use serde_json::Value;
use tracing::warn;

use super::neoforge;

pub const DATA_MAP_SYNC: &str = "neoforge:registry_data_map_sync";
pub const RECIPE_CONTENT: &str = "neoforge:recipe_content";
pub const SYNC_ATTACHMENTS: &str = "neoforge:sync_attachments";
pub const AUXILIARY_LIGHT: &str = "neoforge:auxiliary_light_data";

/// What the play phase needs from a NeoForge-mode connection's configuration.
#[derive(Debug, Default, Clone)]
pub struct PlayConnection {
    /// The client answered the channel query (`ConnectionType.NEOFORGE`).
    pub is_neoforge: bool,
    /// `hasChannel` in play: the negotiated play channels, then the client's ad-hoc ones
    /// (`c:register`).
    channels: Vec<String>,
    /// The data maps the client knows, per registry (`known_registry_data_maps_reply`).
    pub known_data_maps: Vec<(String, Vec<String>)>,
}

impl PlayConnection {
    #[must_use]
    pub const fn new(
        is_neoforge: bool,
        channels: Vec<String>,
        known_data_maps: Vec<(String, Vec<String>)>,
    ) -> Self {
        Self {
            is_neoforge,
            channels,
            known_data_maps,
        }
    }

    /// The channels `hasChannel` finds in play.
    #[must_use]
    pub fn channels(&self) -> &[String] {
        &self.channels
    }

    #[must_use]
    pub fn has_channel(&self, id: &str) -> bool {
        self.channels.iter().any(|c| c == id)
    }
}

/// `KnownRegistryDataMapsReplyPayload`: per registry, the data maps the client knows.
pub fn read_data_maps_reply(mut data: &[u8]) -> Result<Vec<(String, Vec<String>)>, ReadingError> {
    let registries = data.get_var_int()?.0;
    let mut out = Vec::new();
    for _ in 0..registries {
        let registry = data.get_str()?.into_string();
        let maps = data.get_var_int()?.0;
        let mut ids = Vec::new();
        for _ in 0..maps {
            ids.push(data.get_str()?.into_string());
        }
        out.push((registry, ids));
    }
    Ok(out)
}

fn count(len: usize) -> Result<pumpkin_protocol::codec::var_int::VarInt, WritingError> {
    i32::try_from(len)
        .map(pumpkin_protocol::codec::var_int::VarInt)
        .map_err(|_| WritingError::Message(format!("{len} entries exceed i32")))
}

// --- data maps ---------------------------------------------------------------------

/// One registry's synced data maps: map id → entry id → the value's network JSON.
type RegistryMaps = BTreeMap<String, BTreeMap<String, String>>;

static DATA_MAPS: OnceLock<Vec<(String, RegistryMaps)>> = OnceLock::new();

/// The folder of a registry's data maps (`DataMapLoader.getFolderLocation`).
fn folder(registry: &str) -> String {
    match registry.split_once(':') {
        Some(("minecraft", path)) => path.to_owned(),
        Some((ns, path)) => format!("{ns}/{path}"),
        None => registry.to_owned(),
    }
}

/// The data maps of every registry, read once from the enabled packs.
fn data_maps(server: &crate::server::Server) -> &'static [(String, RegistryMaps)] {
    DATA_MAPS.get_or_init(|| {
        let packs = server.datapack_manager.get_loaded_packs();
        let mut out = Vec::new();
        for (registry, maps) in neoforge::synced_data_map_types() {
            let mut registry_maps = RegistryMaps::new();
            for map in *maps {
                let values = load_data_map(server, &packs, registry, map);
                registry_maps.insert((*map).to_owned(), values);
            }
            out.push(((*registry).to_owned(), registry_maps));
        }
        out
    })
}

/// `DataMapLoader`: every pack's file for `map`, in pack order. A `replace` file clears
/// what came before; values (a tag stands for its members) override; removals remove.
fn load_data_map(
    server: &crate::server::Server,
    packs: &[crate::data::datapack::LoadedDatapack],
    registry: &str,
    map: &str,
) -> BTreeMap<String, String> {
    let (ns, path) = map.split_once(':').unwrap_or(("minecraft", map));
    let relative = format!("data/{ns}/data_maps/{}/{path}.json", folder(registry));
    let category = registry.strip_prefix("minecraft:").unwrap_or(registry);
    let mut values: BTreeMap<String, String> = BTreeMap::new();
    for pack in packs {
        let file = pack.root_path.join(&relative);
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let json: Value = match serde_json::from_str(&text) {
            Ok(json) => json,
            Err(error) => {
                warn!("Could not read the data map file {}: {error}", file.display());
                continue;
            }
        };
        if json.get("replace").and_then(Value::as_bool) == Some(true) {
            values.clear();
        }
        if let Some(entries) = json.get("values").and_then(Value::as_object) {
            for (key, entry) in entries {
                let Some(value) = entry_value(entry) else {
                    continue;
                };
                let Some(encoded) = network_json(map, value) else {
                    warn!("Data map {map}: an entry of {key} has a value its codec refuses");
                    continue;
                };
                for id in expand(server, category, key) {
                    values.insert(id, encoded.clone());
                }
            }
        }
        if let Some(removals) = json.get("remove").and_then(Value::as_array) {
            for removal in removals {
                let key = removal
                    .as_str()
                    .or_else(|| removal.get("key").and_then(Value::as_str));
                if let Some(key) = key {
                    for id in expand(server, category, key) {
                        values.remove(&id);
                    }
                }
            }
        }
    }
    values
}

/// A file entry's value (`DataMapEntry.codec`: `{"value", "replace"}` or the value itself),
/// `None` when its conditions fail.
fn entry_value(entry: &Value) -> Option<&Value> {
    if let Some(conditions) = entry.get("neoforge:conditions")
        && !conditions_hold(conditions)
    {
        return None;
    }
    entry.get("value").map_or(Some(entry), Some)
}

/// NeoForge's load conditions, the kinds data maps use; another kind fails.
fn conditions_hold(conditions: &Value) -> bool {
    conditions
        .as_array()
        .is_none_or(|all| all.iter().all(condition_holds))
}

fn condition_holds(condition: &Value) -> bool {
    match condition.get("type").and_then(Value::as_str) {
        Some("neoforge:true") => true,
        Some("neoforge:not") => condition.get("value").is_some_and(|c| !condition_holds(c)),
        Some("neoforge:and") => condition
            .get("values")
            .and_then(Value::as_array)
            .is_some_and(|all| all.iter().all(condition_holds)),
        Some("neoforge:or") => condition
            .get("values")
            .and_then(Value::as_array)
            .is_some_and(|any| any.iter().any(condition_holds)),
        Some("neoforge:mod_loaded") => condition
            .get("modid")
            .and_then(Value::as_str)
            .is_some_and(|id| neoforge::active().is_some_and(|s| s.has_mod(id))),
        _ => false,
    }
}

/// A key of a data map file: an entry id, or `#tag` for the tag's members.
fn expand(server: &crate::server::Server, category: &str, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = Vec::new();
    expand_into(server, category, key, &mut out, &mut seen);
    out
}

fn expand_into(
    server: &crate::server::Server,
    category: &str,
    key: &str,
    out: &mut Vec<String>,
    seen: &mut Vec<String>,
) {
    let Some(tag) = key.strip_prefix('#') else {
        out.push(qualified(key));
        return;
    };
    let tag = qualified(tag);
    if seen.contains(&tag) {
        return;
    }
    seen.push(tag.clone());
    for member in server
        .datapack_manager
        .get_tag_values(category, &tag)
        .unwrap_or_default()
    {
        let member = member.trim_end_matches('?');
        expand_into(server, category, member, out, seen);
    }
}

fn qualified(id: &str) -> String {
    if id.contains(':') {
        id.to_owned()
    } else {
        format!("minecraft:{id}")
    }
}

/// A data map value as its network codec writes it (`Codec.encodeStart` with `JsonOps`,
/// then Gson's `toJson`): NeoForge's own maps' network codecs (`NeoForgeDataMaps`). A
/// map of another kind passes the file's value through, compacted.
fn network_json(map: &str, value: &Value) -> Option<String> {
    // The full form of a map whose network codec is the compact one.
    let field = |name: &str| value.get(name).unwrap_or(value);
    let encoded = match map {
        "neoforge:acceptable_villager_distances" => {
            let distance = field("acceptable_villager_distance").as_f64()?;
            #[expect(clippy::cast_possible_truncation, reason = "Codec.FLOAT")]
            return Some(java_float(distance as f32));
        }
        "neoforge:monster_room_mobs" => {
            Value::from(field("weight").as_i64().filter(|w| *w >= 0)?)
        }
        "neoforge:vibration_frequencies" => {
            Value::from(field("frequency").as_i64().filter(|f| (1..=15).contains(f))?)
        }
        "neoforge:parrot_imitations" => Value::from(qualified(field("sound").as_str()?)),
        "neoforge:raid_hero_gifts" => Value::from(qualified(field("loot_table").as_str()?)),
        "neoforge:villager_types" => Value::from(qualified(field("villager_type").as_str()?)),
        "neoforge:flammable" => {
            let mut out = serde_json::Map::new();
            out.insert("ignite_odds".into(), value.get("ignite_odds")?.as_i64()?.into());
            out.insert("burn_odds".into(), value.get("burn_odds")?.as_i64()?.into());
            Value::Object(out)
        }
        "neoforge:oxidizables" | "neoforge:waxables" => {
            let target = if map == "neoforge:oxidizables" {
                "next_oxidation_stage"
            } else {
                "waxed"
            };
            let mut out = serde_json::Map::new();
            out.insert(target.into(), qualified(value.get(target)?.as_str()?).into());
            // `optionalFieldOf("generate_block_transform", true)`: the default is left out.
            if value.get("generate_block_transform").and_then(Value::as_bool) == Some(false) {
                out.insert("generate_block_transform".into(), false.into());
            }
            Value::Object(out)
        }
        _ => value.clone(),
    };
    let mut out = String::new();
    gson(&encoded, &mut out);
    Some(out)
}

/// Java's `Float.toString` in the range data maps use (Gson writes a `Float` that way).
fn java_float(value: f32) -> String {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 1e7 {
        format!("{value:.1}")
    } else {
        format!("{value}")
    }
}

/// Gson's compact `toJson`: object members in order, strings escaped HTML-safe (Gson's
/// default).
fn gson(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            let _ = write!(out, "{n}");
        }
        Value::String(s) => gson_string(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                gson(item, out);
            }
            out.push(']');
        }
        Value::Object(members) => {
            out.push('{');
            for (i, (key, item)) in members.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                gson_string(key, out);
                out.push(':');
                gson(item, out);
            }
            out.push('}');
        }
    }
}

fn gson_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\u{c}' => out.push_str("\\f"),
            '<' | '>' | '&' | '=' | '\'' | '\u{2028}' | '\u{2029}' => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// The `registry_data_map_sync` payloads a joining player gets: one per registry holding
/// a synced map the client knows (`NeoForgeEventHandler.handleSync`).
#[must_use]
pub fn data_map_payloads(server: &crate::server::Server, connection: &PlayConnection) -> Vec<Vec<u8>> {
    if !connection.has_channel(DATA_MAP_SYNC) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (registry, maps) in data_maps(server) {
        let Some((_, known)) = connection.known_data_maps.iter().find(|(r, _)| r == registry)
        else {
            continue;
        };
        let sent: Vec<(&String, &BTreeMap<String, String>)> =
            maps.iter().filter(|(id, _)| known.contains(id)).collect();
        if sent.is_empty() {
            continue;
        }
        match data_map_payload(registry, &sent) {
            Ok(body) => out.push(body),
            Err(error) => warn!("Could not write the data maps of {registry}: {error}"),
        }
    }
    out
}

fn data_map_payload(
    registry: &str,
    maps: &[(&String, &BTreeMap<String, String>)],
) -> Result<Vec<u8>, WritingError> {
    let mut out = Vec::new();
    out.write_string(registry)?;
    out.write_var_int(&count(maps.len())?)?;
    for (id, values) in maps {
        out.write_string(id)?;
        out.write_var_int(&count(values.len())?)?;
        for (entry, json) in *values {
            out.write_string(entry)?;
            out.write_string(json)?;
        }
    }
    Ok(out)
}

// --- recipes, light ----------------------------------------------------------------

/// `RecipeContentPayload` with no recipe type to sync (`RecipeContentPayload.create`'s fast
/// path: no mod served asks for one).
#[must_use]
pub const fn recipe_content_payload() -> [u8; 2] {
    [0, 0]
}

/// `AuxiliaryLightDataPayload` for a chunk: its position, then no per-position light.
#[must_use]
pub fn auxiliary_light_payload(x: i32, z: i32) -> Vec<u8> {
    let mut out = Vec::with_capacity(9);
    out.extend_from_slice(&x.to_be_bytes());
    out.extend_from_slice(&z.to_be_bytes());
    out.push(0);
    out
}

/// Sends a joining player NeoForge's join payloads: the data maps, then the recipe
/// content (`PlayerList.placeNewPlayer`, after the held slot).
pub fn send_join_payloads(server: &crate::server::Server, player: &crate::entity::player::Player) {
    let crate::net::ClientPlatform::Java(client) = player.client.as_ref() else {
        return;
    };
    let Some(connection) = client.neoforge.as_deref() else {
        return;
    };
    for body in data_map_payloads(server, connection) {
        client.try_send_packet(&CCustomPayload::new(DATA_MAP_SYNC, &body));
    }
    if connection.is_neoforge && connection.has_channel(RECIPE_CONTENT) {
        client.try_send_packet(&CCustomPayload::new(
            RECIPE_CONTENT,
            &recipe_content_payload(),
        ));
    }
}

/// Sends a joined player its own synced attachments (`AttachmentSync.
/// syncInitialPlayerAttachments`, at the end of `placeNewPlayer`).
pub fn send_own_attachments(player: &crate::entity::player::Player) {
    let crate::net::ClientPlatform::Java(client) = player.client.as_ref() else {
        return;
    };
    let Some(connection) = client.neoforge.as_deref() else {
        return;
    };
    if !connection.has_channel(SYNC_ATTACHMENTS) {
        return;
    }
    if let Some(body) = initial_attachments_payload(player.entity_id(), &player.gameprofile.id) {
        client.try_send_packet(&CCustomPayload::new(SYNC_ATTACHMENTS, &body));
    }
}

/// Sends an attachment change of an entity to the players that see it and to the entity
/// itself when it is a player (`AttachmentSync.syncEntityUpdate`); `None` is a removal.
pub fn sync_entity_update(
    world: &crate::world::World,
    entity: &dyn crate::entity::EntityBase,
    attachment: &str,
    value: Option<Vec<u8>>,
) {
    if neoforge::active().is_none() {
        return;
    }
    let Ok(body) = attachments_payload(entity.get_entity().entity_id, &[(attachment.to_owned(), value)])
    else {
        return;
    };
    // Milestone 111: only the clients that ran NeoForge's handshake and negotiated the
    // channel (a server serving both loaders also has Fabric's).
    let packet = CCustomPayload::new(SYNC_ATTACHMENTS, &body);
    let takes = |player: &crate::entity::player::Player| match player.client.as_ref() {
        crate::net::ClientPlatform::Java(client) => client
            .neoforge
            .as_deref()
            .is_some_and(|c| c.has_channel(SYNC_ATTACHMENTS)),
        _ => false,
    };
    world.send_to_tracking_players_filtered(entity.get_entity(), &packet, takes);
    if let Some(player) = world.get_player_by_id(entity.get_entity().entity_id)
        && takes(&player)
    {
        player.try_send_client_packet(&packet);
    }
}

/// Whether `player` ran NeoForge's handshake (milestone 111: per connection on a server
/// serving both loaders).
#[must_use]
pub fn is_neoforge_player(player: &crate::entity::player::Player) -> bool {
    matches!(player.client.as_ref(), crate::net::ClientPlatform::Java(client) if client.neoforge.is_some())
}

/// Sends a chunk's `auxiliary_light_data` right after the chunk, in one bundle with it
/// (`LevelChunkAuxiliaryLightManager.sendLightDataTo`); `false` when the client gets none.
#[must_use]
pub fn wants_auxiliary_light(client: &crate::net::java::JavaClient) -> bool {
    client
        .neoforge
        .as_deref()
        .is_some_and(|c| c.has_channel(AUXILIARY_LIGHT))
}

// --- attachments -------------------------------------------------------------------

/// What a port says an entity holds of its synced attachments: `(attachment type id, the
/// value as its sync handler writes it)`, in the holder's order.
pub type EntityAttachments = dyn Fn(&uuid::Uuid) -> Vec<(String, Vec<u8>)> + Send + Sync;

static ENTITY_ATTACHMENTS: OnceLock<Box<EntityAttachments>> = OnceLock::new();

/// Installs the source of entities' synced attachments (`verse-mods`). Once.
pub fn set_entity_attachments(source: Box<EntityAttachments>) {
    if ENTITY_ATTACHMENTS.set(source).is_err() {
        warn!("NeoForge: the entity attachment source was already installed");
    }
}

/// `SyncAttachmentsPayload` for an entity: each type present (`true`, then its value), or
/// absent (`false`) for a removal; types by their `neoforge:synced_attachment_types` id.
pub fn attachments_payload(
    entity_id: i32,
    attachments: &[(String, Option<Vec<u8>>)],
) -> Result<Vec<u8>, WritingError> {
    let server = neoforge::active()
        .ok_or_else(|| WritingError::Message("not a NeoForge-mode server".into()))?;
    let mut out = vec![2u8];
    out.write_var_int(&pumpkin_protocol::codec::var_int::VarInt(entity_id))?;
    let mut data = Vec::new();
    let mut ids = Vec::new();
    for (name, value) in attachments {
        let Some(id) = server.synced_attachment_id(name) else {
            warn!("NeoForge: {name} is not a synced attachment type");
            continue;
        };
        ids.push(id);
        match value {
            Some(bytes) => {
                data.push(1);
                data.extend_from_slice(bytes);
            }
            None => data.push(0),
        }
    }
    out.write_var_int(&count(ids.len())?)?;
    for id in ids {
        out.write_var_int(&count(id as usize)?)?;
    }
    out.write_var_int(&count(data.len())?)?;
    out.extend_from_slice(&data);
    Ok(out)
}

/// The initial `sync_attachments` of an entity, `None` when it holds no synced attachment
/// (`AttachmentSync.syncInitialAttachments`).
#[must_use]
pub fn initial_attachments_payload(entity_id: i32, uuid: &uuid::Uuid) -> Option<Vec<u8>> {
    let source = ENTITY_ATTACHMENTS.get()?;
    let held: Vec<(String, Option<Vec<u8>>)> = source(uuid)
        .into_iter()
        // A sync handler that wrote nothing leaves its type out.
        .filter(|(_, bytes)| !bytes.is_empty())
        .map(|(name, bytes)| (name, Some(bytes)))
        .collect();
    if held.is_empty() {
        return None;
    }
    attachments_payload(entity_id, &held).ok()
}

#[cfg(test)]
mod tests {
    use super::{auxiliary_light_payload, folder, gson, java_float, network_json};
    use serde_json::json;

    #[test]
    fn folders_as_neoforge() {
        assert_eq!(folder("minecraft:block"), "block");
        assert_eq!(folder("minecraft:worldgen/biome"), "worldgen/biome");
        assert_eq!(folder("neoforge:fluid_type"), "neoforge/fluid_type");
    }

    #[test]
    fn values_as_the_reference_writes_them() {
        // From the 107 recording of the NeoForge reference.
        assert_eq!(
            network_json("neoforge:oxidizables", &json!({"generate_block_transform": false, "next_oxidation_stage": "minecraft:weathered_copper_door"})).unwrap(),
            r#"{"next_oxidation_stage":"minecraft:weathered_copper_door","generate_block_transform":false}"#
        );
        assert_eq!(
            network_json("neoforge:acceptable_villager_distances", &json!({"acceptable_villager_distance": 8.0})).unwrap(),
            "8.0"
        );
        assert_eq!(
            network_json("neoforge:vibration_frequencies", &json!({"frequency": 15})).unwrap(),
            "15"
        );
        assert_eq!(
            network_json("neoforge:villager_types", &json!({"villager_type": "minecraft:swamp"})).unwrap(),
            r#""minecraft:swamp""#
        );
        assert_eq!(
            network_json("neoforge:flammable", &json!({"burn_odds": 20, "ignite_odds": 5})).unwrap(),
            r#"{"ignite_odds":5,"burn_odds":20}"#
        );
        assert_eq!(java_float(12.5), "12.5");
        let mut out = String::new();
        gson(&json!("a<b"), &mut out);
        assert_eq!(out, r#""a\u003cb""#);
    }

    #[test]
    fn light_as_the_reference() {
        assert_eq!(auxiliary_light_payload(0, -1), [0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0]);
    }
}
