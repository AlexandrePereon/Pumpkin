//! NeoForge's configuration handshake, the server's side (fork-only: see [`super`]).
//!
//! A NeoForge server (26.3.0.119, the patched `ServerConfigurationPacketListenerImpl` and
//! `net.neoforged.neoforge.network`) starts configuration by resetting the client's
//! ad-hoc channels (`minecraft:unregister`), announcing its built-in channels
//! (`minecraft:register`), asking the client for its channels (`neoforge:register`, an
//! empty query) and sending ping 0. A NeoForge client answers the query with every channel
//! it registered (`ModdedNetworkQueryPayload`); the server negotiates them against its own
//! (`NetworkComponentNegotiator`) and sends the result (`neoforge:network`) or the reasons it
//! failed and a disconnect. The pong starts vanilla's configuration; a client that never
//! answered the query is refused there when a channel is not optional.
//!
//! Then come the frozen registry sync (`SyncRegistries`: every entry of 35 registries, ids
//! dictated by the server), vanilla's tasks, `c:version` / `c:register`, the synced config
//! files, the data map negotiation, the extensible enum and feature flag checks.
//!
//! The order of several payloads is the iteration order of a `java.util.HashMap` keyed by
//! `Identifier` (the server's payload registrations, the registry snapshots):
//! [`java_hash_order`] reproduces it, so that the bytes match the reference's.
//!
//! What this module needs per server comes from two files: the Extractor dump's
//! `registries.json` (every built-in registry's entries) and the set's NeoForge file
//! (`neoforge.json`: the mods' channels, known packs, synced config files, the entries the
//! mods add to NeoForge's own registries), written from `scripts/mods.lock.json` by
//! `scripts/lock.py neoforge-server <set>`. NeoForge's own channels, registries and entries
//! below are NeoForge's constants (LGPL-2.1).
#![expect(clippy::doc_markdown, reason = "NeoForge is a name, not code")]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::ser::{NetworkReadExt, NetworkWriteExt, ReadingError, WritingError};
use pumpkin_util::text::TextComponent;
use serde::Deserialize;
use tracing::{info, warn};

use crate::net::java::known_packs::ExtraKnownPack;

pub const REGISTER: &str = "minecraft:register";
pub const UNREGISTER: &str = "minecraft:unregister";
pub const QUERY: &str = "neoforge:register";
pub const NETWORK: &str = "neoforge:network";
pub const SETUP_FAILED: &str = "neoforge:modded_network_setup_failed";
pub const COMMON_VERSION: &str = "c:version";
pub const COMMON_REGISTER: &str = "c:register";
pub const CONFIG_FILE: &str = "neoforge:config_file";
pub const SYNC_START: &str = "neoforge:frozen_registry_sync_start";
pub const FROZEN: &str = "neoforge:frozen_registry";
pub const SYNC_COMPLETED: &str = "neoforge:frozen_registry_sync_completed";
pub const DATA_MAPS: &str = "neoforge:known_registry_data_maps";
pub const DATA_MAPS_REPLY: &str = "neoforge:known_registry_data_maps_reply";
pub const ENUMS: &str = "neoforge:extensible_enum_data";
pub const ENUMS_ACK: &str = "neoforge:extensible_enum_ack";
pub const FLAGS: &str = "neoforge:feature_flags";
pub const FLAGS_ACK: &str = "neoforge:feature_flags_ack";
pub const SPLIT: &str = "neoforge:split";

/// `NetworkRegistry.BUILTIN_PAYLOADS`, in its (`ImmutableMap.of`) order: what a NeoForge side
/// listens on before negotiation.
pub const BUILTIN: [&str; 7] = [
    REGISTER,
    UNREGISTER,
    QUERY,
    NETWORK,
    SETUP_FAILED,
    COMMON_VERSION,
    COMMON_REGISTER,
];

/// `NetworkRegistry.SUPPORTED_COMMON_NETWORKING_VERSIONS`.
const COMMON_NETWORKING_VERSION: i32 = 1;

/// The two protocols NeoForge negotiates, with `ConnectionProtocol`'s ordinals.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Protocol {
    Play = 1,
    Configuration = 4,
}

impl Protocol {
    /// The order `NetworkRegistry.PAYLOAD_REGISTRATIONS` (an `ImmutableMap.of`) walks them.
    pub const NEGOTIATED: [Self; 2] = [Self::Configuration, Self::Play];

    const fn from_ordinal(ordinal: i32) -> Option<Self> {
        match ordinal {
            1 => Some(Self::Play),
            4 => Some(Self::Configuration),
            _ => None,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Play => "play",
            Self::Configuration => "configuration",
        }
    }
}

/// `PacketFlow`, with its ordinals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Serverbound = 0,
    Clientbound = 1,
}

impl Flow {
    const fn from_ordinal(ordinal: i32) -> Option<Self> {
        match ordinal {
            0 => Some(Self::Serverbound),
            1 => Some(Self::Clientbound),
            _ => None,
        }
    }

    /// `PacketFlow.toString()`, as the negotiation failure reasons print it.
    const fn java_name(self) -> &'static str {
        match self {
            Self::Serverbound => "SERVERBOUND",
            Self::Clientbound => "CLIENTBOUND",
        }
    }
}

/// One channel of one protocol: a `PayloadRegistration` on the server, a
/// `ModdedNetworkQueryComponent` from the client.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Channel {
    #[serde(deserialize_with = "protocol_by_name")]
    pub protocol: Protocol,
    pub id: String,
    pub version: String,
    #[serde(default, deserialize_with = "flow_by_name")]
    pub flow: Option<Flow>,
    pub optional: bool,
}

fn protocol_by_name<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Protocol, D::Error> {
    match String::deserialize(d)?.as_str() {
        "play" => Ok(Protocol::Play),
        "configuration" => Ok(Protocol::Configuration),
        other => Err(serde::de::Error::custom(format!("unknown protocol {other}"))),
    }
}

fn flow_by_name<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Flow>, D::Error> {
    match Option::<String>::deserialize(d)?.as_deref() {
        None => Ok(None),
        Some("serverbound") => Ok(Some(Flow::Serverbound)),
        Some("clientbound") => Ok(Some(Flow::Clientbound)),
        Some(other) => Err(serde::de::Error::custom(format!("unknown flow {other}"))),
    }
}

impl Channel {
    /// `PayloadRegistration.matchesFlow`: no flow matches both directions.
    #[must_use]
    pub fn matches_flow(&self, flow: Flow) -> bool {
        self.flow.is_none_or(|f| f == flow)
    }
}

/// NeoForge's own channels, all optional, version `"1"`, in registration order
/// (`NetworkInitialization.register`, then `GenericPacketSplitter.register`).
fn neoforge_channels() -> Vec<Channel> {
    let c = |protocol, id: &str, flow| Channel {
        protocol,
        id: id.to_owned(),
        version: "1".to_owned(),
        flow,
        optional: true,
    };
    let (play, config) = (Protocol::Play, Protocol::Configuration);
    let (to_client, to_server) = (Some(Flow::Clientbound), Some(Flow::Serverbound));
    let mut out = vec![
        c(play, CONFIG_FILE, to_client),
        c(config, CONFIG_FILE, to_client),
        c(config, SYNC_START, to_client),
        c(config, FROZEN, to_client),
        c(config, SYNC_COMPLETED, None),
        c(config, DATA_MAPS, to_client),
        c(config, ENUMS, to_client),
        c(config, FLAGS, to_client),
        c(config, DATA_MAPS_REPLY, to_server),
        c(config, ENUMS_ACK, to_server),
        c(config, FLAGS_ACK, to_server),
    ];
    for id in [
        "neoforge:advanced_add_entity",
        "neoforge:advanced_open_screen",
        "neoforge:auxiliary_light_data",
        "neoforge:registry_data_map_sync",
        "neoforge:advanced_container_set_data",
        "neoforge:recipe_content",
        "neoforge:sync_attachments",
    ] {
        out.push(c(play, id, to_client));
    }
    out.push(c(play, SPLIT, None));
    out.push(c(config, SPLIT, None));
    out
}

/// `NeoForgeRegistriesSetup.VANILLA_SYNC_REGISTRIES`: the vanilla registries NeoForge marks
/// as synced.
const VANILLA_SYNC_REGISTRIES: [&str; 29] = [
    "minecraft:sound_event",
    "minecraft:mob_effect",
    "minecraft:block",
    "minecraft:entity_type",
    "minecraft:item",
    "minecraft:fluid",
    "minecraft:particle_type",
    "minecraft:block_entity_type",
    "minecraft:menu",
    "minecraft:command_argument_type",
    "minecraft:stat_type",
    "minecraft:villager_type",
    "minecraft:villager_profession",
    "minecraft:data_component_type",
    "minecraft:recipe_serializer",
    "minecraft:attribute",
    "minecraft:potion",
    "minecraft:number_format_type",
    "minecraft:custom_stat",
    "minecraft:position_source_type",
    "minecraft:map_decoration_type",
    "minecraft:consume_effect_type",
    "minecraft:recipe_display",
    "minecraft:slot_display",
    "minecraft:recipe_book_category",
    "minecraft:recipe_type",
    "minecraft:point_of_interest_type",
    "minecraft:game_event",
    "minecraft:debug_subscription",
];

/// NeoForge's own synced registries, in registration order (`NewRegistryEvent`, after
/// vanilla's), each with NeoForge's entries. `entity_data_serializers` holds only the mods'
/// serializers: Fabric API's `tracked_data_handler` on a Fabric server, read from the dump.
const NEOFORGE_REGISTRIES: [(&str, &[&str]); 6] = [
    ("neoforge:entity_data_serializers", &[]),
    ("neoforge:fluid_type", &["minecraft:empty", "minecraft:water", "minecraft:lava"]),
    (
        "neoforge:holder_set_type",
        &["neoforge:any", "neoforge:and", "neoforge:or", "neoforge:not"],
    ),
    (
        "neoforge:ingredient_serializer",
        &[
            "neoforge:compound",
            "neoforge:components",
            "neoforge:difference",
            "neoforge:intersection",
            "neoforge:block_tag",
            "neoforge:custom_display",
        ],
    ),
    (
        "neoforge:fluid_ingredient_type",
        &[
            "neoforge:simple",
            "neoforge:compound",
            "neoforge:components",
            "neoforge:difference",
            "neoforge:intersection",
            "neoforge:custom_display",
        ],
    ),
    ("neoforge:synced_attachment_types", &[]),
];

/// The registry Fabric API keeps a mod's entity data serializers in: NeoForge's
/// `entity_data_serializers` on a NeoForge server.
const FABRIC_TRACKED_DATA: &str = "fabric-object-builder-api-v1:tracked_data_handler";

/// What NeoForge adds to vanilla registries. Appended after the vanilla and mod entries the
/// server numbers itself: the frozen sync dictates every id, so the client maps them where
/// the server says, and the ids Pumpkin writes in packets stay its own.
const NEOFORGE_VANILLA_ADDITIONS: [(&str, &[&str]); 3] = [
    (
        "minecraft:attribute",
        &["neoforge:swim_speed", "neoforge:creative_flight", "neoforge:gliding_flight"],
    ),
    (
        "minecraft:slot_display",
        &["neoforge:fluid", "neoforge:fluid_stack", "neoforge:fluid_tag"],
    ),
    ("minecraft:command_argument_type", &["neoforge:enum", "neoforge:modid"]),
];

/// NeoForge's data map types with a network codec, per registry, none mandatory
/// (`NeoForgeDataMaps`), in the reference's order. `minecraft:item` keeps an empty list:
/// its maps (compostables, furnace fuels) are vanilla's own since 26.x.
const DATA_MAP_TYPES: [(&str, &[&str]); 7] = [
    ("minecraft:item", &[]),
    (
        "minecraft:block",
        &[
            "neoforge:transformables",
            "neoforge:oxidizables",
            "neoforge:waxables",
            "neoforge:flammable",
        ],
    ),
    (
        "minecraft:entity_type",
        &[
            "neoforge:acceptable_villager_distances",
            "neoforge:monster_room_mobs",
            "neoforge:parrot_imitations",
        ],
    ),
    ("minecraft:worldgen/biome", &["neoforge:villager_types"]),
    ("minecraft:game_event", &["neoforge:vibration_frequencies"]),
    ("minecraft:villager_profession", &["neoforge:raid_hero_gifts"]),
    ("minecraft:block_transformer", &["neoforge:block_transform_appenders"]),
];

/// NeoForge's data map types with a network codec, per registry (the data maps sent in
/// play, [`super::neoforge_play`]).
#[must_use]
pub const fn synced_data_map_types() -> &'static [(&'static str, &'static [&'static str])] {
    &DATA_MAP_TYPES
}

/// The vanilla enums NeoForge makes extensible and networked (`@NetworkedEnum`), with
/// their network check, none extended, in the order of the `HashMap<String, …>` NeoForge
/// writes them from.
const EXTENSIBLE_ENUMS: [(&str, &str); 10] = [
    ("net.minecraft.world.item.ItemUseAnimation", "BIDIRECTIONAL"),
    ("net.minecraft.world.damagesource.DamageScaling", "CLIENTBOUND"),
    (
        "net.minecraft.world.item.component.FireworkExplosion$Shape",
        "BIDIRECTIONAL",
    ),
    (
        "net.minecraft.world.level.biome.BiomeSpecialEffects$GrassColorModifier",
        "CLIENTBOUND",
    ),
    ("net.minecraft.world.damagesource.DamageEffects", "CLIENTBOUND"),
    ("net.minecraft.world.damagesource.DeathMessageType", "CLIENTBOUND"),
    ("net.minecraft.world.inventory.RecipeBookType", "CLIENTBOUND"),
    ("net.minecraft.world.level.biome.Biome$TemperatureModifier", "CLIENTBOUND"),
    ("net.minecraft.world.item.ItemDisplayContext", "CLIENTBOUND"),
    ("net.minecraft.world.item.Rarity", "BIDIRECTIONAL"),
];

// ------------------------------------------------------------------ the server's data

/// The set's NeoForge file (`neoforge.json`).
#[derive(Deserialize)]
struct SetFile {
    /// NeoForge's version (`NeoForgeVersion.getVersion()`), shown in refusals.
    version: String,
    /// The mods' channels (the lock's `neoforge_channels`), in the set's mod order.
    #[serde(default)]
    channels: Vec<Channel>,
    /// The known packs beyond `minecraft:core`, in the reference's order, NeoForge's own
    /// last.
    #[serde(default)]
    known_packs: Vec<SetPack>,
    /// The `SERVER` config files NeoForge syncs, in its order, read from `config/`.
    #[serde(default)]
    config_files: Vec<String>,
    /// Entries the mods add to NeoForge's own registries (`synced_attachment_types`).
    #[serde(default)]
    registry_entries: BTreeMap<String, Vec<String>>,
    /// Mod id → display name, for the negotiation failure reasons.
    #[serde(default)]
    mod_names: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct SetPack {
    namespace: String,
    id: String,
    version: String,
    name: String,
    #[serde(default)]
    required: bool,
}

/// What a NeoForge-mode server runs.
pub struct Server {
    pub version: String,
    /// NeoForge's channels and the mods', in registration order.
    pub channels: Vec<Channel>,
    pub known_packs: Vec<ExtraKnownPack>,
    pub config_files: Vec<String>,
    config_dir: PathBuf,
    registry_entries: BTreeMap<String, Vec<String>>,
    mod_names: BTreeMap<String, String>,
    /// The dump's `registries.json`, in registration order.
    dumped: Vec<(String, Vec<String>)>,
}

static SERVER: OnceLock<Server> = OnceLock::new();

/// The NeoForge server data when this server serves NeoForge clients (alone or beside Fabric's:
/// milestone 111, a connection's own handshake is `PendingConnection::loader`), else `None`.
#[must_use]
pub fn active() -> Option<&'static Server> {
    SERVER.get()
}

/// A JSON object read pair by pair, keeping the file's order.
struct InOrder(Vec<(String, Vec<String>)>);

impl<'de> Deserialize<'de> for InOrder {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Pairs;
        impl<'de> serde::de::Visitor<'de> for Pairs {
            type Value = InOrder;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object of registries")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<InOrder, A::Error> {
                let mut out = Vec::new();
                while let Some(pair) = map.next_entry::<String, Vec<String>>()? {
                    out.push(pair);
                }
                Ok(InOrder(out))
            }
        }
        deserializer.deserialize_map(Pairs)
    }
}

/// The dump's `registries.json`: every built-in registry's entries in raw-id order, in
/// registration order (also read by Forge's handshake). Empty, with a warning, when absent.
pub(super) fn read_registry_tables(path: &Path) -> Vec<(String, Vec<String>)> {
    match fs::read_to_string(path)
        .map_err(|e| e.to_string())
        .and_then(|t| serde_json::from_str::<InOrder>(&t).map_err(|e| e.to_string()))
    {
        Ok(tables) => tables.0,
        Err(error) => {
            warn!(
                "No registry tables ({}): {error}; the loaders' registry syncs lack the registries Pumpkin does not model",
                path.display()
            );
            Vec::new()
        }
    }
}

/// A vanilla registry's entries and ids as the server numbers them: Pumpkin's own table when
/// it models the registry (checked against the dump), else the dump's.
pub(super) fn registry_entries(
    id: &str,
    modelled: &[(&'static str, Vec<(&'static str, u16)>)],
    dumped: Option<&Vec<String>>,
) -> Vec<(String, u32)> {
    match modelled.iter().find(|(r, e)| *r == id && !e.is_empty()) {
        Some((_, table)) => {
            let mut table: Vec<(String, u32)> = table
                .iter()
                .map(|&(name, raw)| (qualified(name), u32::from(raw)))
                .collect();
            table.sort_by_key(|(_, raw)| *raw);
            if let Some(dump) = dumped {
                check_against_dump(id, &table, dump);
            }
            table
        }
        None => dumped.map_or_else(Vec::new, |names| names.iter().cloned().zip(0u32..).collect()),
    }
}

/// Switches this server to NeoForge's handshake.
///
/// Reads the set's NeoForge file and the dump's `registries.json`. Call once at startup,
/// before connections are accepted. On an error the server stays on Fabric's handshake,
/// with a warning.
pub fn install(set_file: &Path, dump: Option<&Path>) {
    let set: SetFile = match fs::read_to_string(set_file)
        .map_err(|e| e.to_string())
        .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
    {
        Ok(set) => set,
        Err(error) => {
            warn!(
                "NeoForge handshake not enabled: could not read {}: {error}",
                set_file.display()
            );
            return;
        }
    };
    let dumped = dump.map_or_else(Vec::new, |dir| read_registry_tables(&dir.join("registries.json")));
    let mut channels = neoforge_channels();
    channels.extend(set.channels);
    let known_packs = set
        .known_packs
        .into_iter()
        .map(|p| ExtraKnownPack {
            namespace: p.namespace,
            id: p.id,
            version: p.version,
            name: p.name,
            required: p.required,
        })
        .collect();
    let server = Server {
        version: set.version,
        channels,
        known_packs,
        config_files: set.config_files,
        config_dir: PathBuf::from("config"),
        registry_entries: set.registry_entries,
        mod_names: set.mod_names,
        dumped,
    };
    info!(
        "NeoForge {} handshake: {} channels, {} known packs, {} synced config files, {} registry tables",
        server.version,
        server.channels.len(),
        server.known_packs.len(),
        server.config_files.len(),
        server.dumped.len()
    );
    let _ = SERVER.set(server);
}

impl Server {
    /// Whether a mod of the served set (or NeoForge, or Minecraft) is `id`: NeoForge's
    /// `mod_loaded` condition.
    #[must_use]
    pub fn has_mod(&self, id: &str) -> bool {
        matches!(id, "minecraft" | "neoforge") || self.mod_names.contains_key(id)
    }

    /// An attachment type's id in `neoforge:synced_attachment_types`, as the frozen sync
    /// numbers it: NeoForge's own (none), then the mods', in order.
    #[must_use]
    pub fn synced_attachment_id(&self, name: &str) -> Option<u32> {
        let mut entries: Vec<(String, u32)> = Vec::new();
        if let Some((_, own)) = NEOFORGE_REGISTRIES
            .iter()
            .find(|(id, _)| *id == "neoforge:synced_attachment_types")
        {
            append(&mut entries, own.iter().map(|s| (*s).to_owned()));
        }
        if let Some(names) = self.registry_entries.get("neoforge:synced_attachment_types") {
            append(&mut entries, names.iter().cloned());
        }
        entries.iter().find(|(n, _)| n == name).map(|(_, id)| *id)
    }

    /// The server's channels of `protocol`, in the iteration order of
    /// `PAYLOAD_REGISTRATIONS.get(protocol)` (a `HashMap<Identifier, …>` filled in
    /// registration order).
    #[must_use]
    pub fn channels_of(&self, protocol: Protocol) -> Vec<&Channel> {
        java_hash_order(
            self.channels
                .iter()
                .filter(|c| c.protocol == protocol)
                .collect(),
            |c| identifier_hash(&c.id),
        )
    }

    /// `getInitialServerUnregisterChannels`: register, unregister and the optional play
    /// channels the client may send.
    #[must_use]
    pub fn initial_unregister(&self) -> Vec<&str> {
        let mut out = vec![REGISTER, UNREGISTER];
        out.extend(
            self.channels_of(Protocol::Play)
                .into_iter()
                .filter(|c| c.matches_flow(Flow::Serverbound) && c.optional)
                .map(|c| c.id.as_str()),
        );
        dedup_keep_first(out)
    }

    /// `getCommonPlayChannels(SERVERBOUND)`, a `HashSet` (`Collectors.toSet`).
    #[must_use]
    pub fn common_play_channels(&self) -> Vec<&str> {
        let set: Vec<&str> = dedup_keep_first(
            self.channels_of(Protocol::Play)
                .into_iter()
                .filter(|c| c.matches_flow(Flow::Serverbound) && c.optional)
                .map(|c| c.id.as_str())
                .collect(),
        );
        java_hash_order(set, |id| identifier_hash(id))
    }

    /// Whether any channel is not optional: a client that is not NeoForge is then refused.
    #[must_use]
    pub fn has_required_channel(&self) -> bool {
        self.channels.iter().any(|c| !c.optional)
    }

    /// The optional configuration channels the server receives, after the built-ins: what
    /// `initializeOtherConnection` announces to a client that is not NeoForge.
    #[must_use]
    pub fn other_connection_channels(&self) -> Vec<&str> {
        let mut out: Vec<&str> = BUILTIN.to_vec();
        out.extend(
            self.channels_of(Protocol::Configuration)
                .into_iter()
                .filter(|c| c.matches_flow(Flow::Serverbound) && c.optional)
                .map(|c| c.id.as_str()),
        );
        dedup_keep_first(out)
    }

    /// A mod's display name (`ModList…getDisplayName()`), empty for an unknown mod.
    fn mod_name(&self, namespace: &str) -> &str {
        if namespace == "neoforge" {
            return "NeoForge";
        }
        self.mod_names.get(namespace).map_or("", String::as_str)
    }

    /// The text a client that is not NeoForge is refused with (`initializeOtherConnection`).
    #[must_use]
    pub fn other_client_refusal(&self) -> TextComponent {
        TextComponent::translate_with_fallback(
            "neoforge.network.negotiation.failure.vanilla.client.not_supported",
            "You are trying to connect to a server that is running NeoForge, but you are not. Please install NeoForge Version: %s to connect to this server.",
            vec![TextComponent::text(self.version.clone())],
        )
    }

    /// The disconnect after a failed negotiation (`multiplayer.disconnect.incompatible`).
    #[must_use]
    #[expect(deprecated, reason = "a NeoForge key, unknown to the compile-time checked macro")]
    pub fn incompatible(&self) -> TextComponent {
        TextComponent::translate(
            "multiplayer.disconnect.incompatible",
            vec![TextComponent::text(format!("NeoForge {}", self.version))],
        )
    }

    /// The config file `name`'s bytes, as `ConfigSync` reads the file.
    pub fn config_file(&self, name: &str) -> std::io::Result<Vec<u8>> {
        fs::read(self.config_dir.join(name))
    }

    /// Every registry the frozen sync sends, in the order of the snapshot `HashMap`, each
    /// with its entries and ids. `modelled` are Pumpkin's own tables (the ids it writes in
    /// packets); the other registries come from the dump.
    #[must_use]
    pub fn frozen_registries(
        &self,
        modelled: &[(&'static str, Vec<(&'static str, u16)>)],
    ) -> Vec<(String, Vec<(String, u32)>)> {
        let dumped = |id: &str| self.dumped.iter().find(|(r, _)| r == id).map(|(_, e)| e);
        // Registration order: vanilla's (the dump lists `BuiltInRegistries.REGISTRY` in
        // order), then NeoForge's.
        let mut vanilla: Vec<&str> = VANILLA_SYNC_REGISTRIES.to_vec();
        let position = |id: &str| self.dumped.iter().position(|(r, _)| r == id);
        vanilla.sort_by_key(|id| position(id).unwrap_or(usize::MAX));
        let mut out: Vec<(String, Vec<(String, u32)>)> = Vec::new();
        for id in vanilla {
            let mut entries = registry_entries(id, modelled, dumped(id));
            if let Some((_, extra)) = NEOFORGE_VANILLA_ADDITIONS.iter().find(|(r, _)| *r == id) {
                append(&mut entries, extra.iter().map(|s| (*s).to_owned()));
            }
            out.push((id.to_owned(), entries));
        }
        for (id, own) in NEOFORGE_REGISTRIES {
            let mut entries: Vec<(String, u32)> = Vec::new();
            append(&mut entries, own.iter().map(|s| (*s).to_owned()));
            if id == "neoforge:entity_data_serializers"
                && let Some(names) = dumped(FABRIC_TRACKED_DATA)
            {
                append(&mut entries, names.iter().cloned());
            }
            if let Some(names) = self.registry_entries.get(id) {
                append(&mut entries, names.iter().cloned());
            }
            out.push((id.to_owned(), entries));
        }
        java_hash_order(out, |(id, _)| identifier_hash(id))
    }
}

/// Appends names not already present, numbering them after the last id.
pub(super) fn append(entries: &mut Vec<(String, u32)>, names: impl IntoIterator<Item = String>) {
    for name in names {
        if entries.iter().any(|(n, _)| *n == name) {
            continue;
        }
        let next = entries.iter().map(|(_, raw)| raw + 1).max().unwrap_or(0);
        entries.push((name, next));
    }
}

/// Pumpkin stores vanilla names unprefixed.
pub(super) fn qualified(name: &str) -> String {
    if name.contains(':') {
        name.to_owned()
    } else {
        format!("minecraft:{name}")
    }
}

/// Warns when Pumpkin's own table and the dump disagree: the client would be told ids the
/// server does not write.
fn check_against_dump(id: &str, table: &[(String, u32)], dump: &[String]) {
    let differing = table
        .iter()
        .filter(|(name, raw)| dump.get(*raw as usize) != Some(name))
        .count();
    if differing > 0 || table.len() != dump.len() {
        warn!(
            "{id}: Pumpkin's table ({} entries) and the dump ({} entries) differ on {differing} ids",
            table.len(),
            dump.len()
        );
    }
}

fn dedup_keep_first(list: Vec<&str>) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::with_capacity(list.len());
    for item in list {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

// ------------------------------------------------------------------ Java hash order

/// `String.hashCode()`: over UTF-16 code units, wrapping.
#[must_use]
pub fn java_string_hash(s: &str) -> i32 {
    s.encode_utf16()
        .fold(0i32, |h, unit| h.wrapping_mul(31).wrapping_add(i32::from(unit)))
}

/// `Identifier.hashCode()`: `31 * namespace.hashCode() + path.hashCode()`.
#[must_use]
pub fn identifier_hash(id: &str) -> i32 {
    let (namespace, path) = id.split_once(':').unwrap_or(("minecraft", id));
    java_string_hash(namespace)
        .wrapping_mul(31)
        .wrapping_add(java_string_hash(path))
}

/// The iteration order of a `java.util.HashMap` (or `HashSet`).
///
/// The map is created empty and filled with `items` in order: by bucket (`(h ^ h >>> 16) & (capacity - 1)`, the table doubling from 16
/// past three quarters full), then by insertion within a bucket (a resize keeps the
/// relative order of a bucket's entries). Buckets large enough to become trees (8 entries)
/// are not modelled.
pub fn java_hash_order<T>(items: Vec<T>, hash: impl Fn(&T) -> i32) -> Vec<T> {
    let mut capacity: usize = 16;
    while items.len() * 4 > capacity * 3 {
        capacity *= 2;
    }
    let mut keyed: Vec<(usize, usize, T)> = items
        .into_iter()
        .enumerate()
        .map(|(index, item)| {
            #[expect(clippy::cast_sign_loss)]
            let h = hash(&item) as u32;
            let spread = h ^ (h >> 16);
            (spread as usize & (capacity - 1), index, item)
        })
        .collect();
    keyed.sort_by_key(|(bucket, index, _)| (*bucket, *index));
    keyed.into_iter().map(|(_, _, item)| item).collect()
}

// ------------------------------------------------------------------ negotiation

/// Why one channel failed, as `NetworkComponentNegotiator` words it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The client has a channel the server lacks (`missing.client.server`).
    MissingOnServer,
    /// The server has a channel the client lacks (`missing.server.client`).
    MissingOnClient,
    /// `flow.<side>.missing [flow]`.
    FlowMissing { side: &'static str, flow: Flow },
    /// `flow.<side>.mismatch [left, right]`.
    FlowMismatch {
        side: &'static str,
        left: Flow,
        right: Flow,
    },
    /// `version.mismatch [client, server]`.
    VersionMismatch { client: String, server: String },
}

impl Failure {
    #[expect(deprecated, reason = "NeoForge's keys, unknown to the compile-time checked macro")]
    fn text(&self) -> TextComponent {
        let t = |key: String, with: Vec<TextComponent>| TextComponent::translate(key, with);
        let key = |rest: &str| format!("neoforge.network.negotiation.failure.{rest}");
        match self {
            Self::MissingOnServer => t(key("missing.client.server"), vec![]),
            Self::MissingOnClient => t(key("missing.server.client"), vec![]),
            Self::FlowMissing { side, flow } => t(
                key(&format!("flow.{side}.missing")),
                vec![TextComponent::text(flow.java_name())],
            ),
            Self::FlowMismatch { side, left, right } => t(
                key(&format!("flow.{side}.mismatch")),
                vec![
                    TextComponent::text(left.java_name()),
                    TextComponent::text(right.java_name()),
                ],
            ),
            Self::VersionMismatch { client, server } => t(
                key("version.mismatch"),
                vec![
                    TextComponent::text(client.clone()),
                    TextComponent::text(server.clone()),
                ],
            ),
        }
    }
}

/// A negotiated channel: its id and the version both sides agreed on.
pub type Negotiated = Vec<(String, String)>;

/// `NetworkComponentNegotiator.negotiate`: the agreed channels in the server's order, or
/// each failing channel with its reason (the reasons keyed by id, in a `HashMap`).
#[expect(deprecated, reason = "NeoForge's keys, unknown to the compile-time checked macro")]
pub fn negotiate(
    server: &Server,
    server_side: &[&Channel],
    client_side: &[Channel],
) -> Result<Negotiated, Vec<(String, TextComponent)>> {
    // Optional channels the other side lacks are dropped, the client's first.
    let client: Vec<&Channel> = client_side
        .iter()
        .filter(|c| !c.optional || server_side.iter().any(|s| s.id == c.id))
        .collect();
    let server_kept: Vec<&Channel> = server_side
        .iter()
        .copied()
        .filter(|s| !s.optional || client.iter().any(|c| c.id == s.id))
        .collect();
    let matched = |id: &str| {
        server_kept.iter().any(|s| s.id == id) && client.iter().any(|c| c.id == id)
    };
    let wrap = |id: &str, reason: TextComponent| -> TextComponent {
        let namespace = id.split_once(':').map_or("minecraft", |(n, _)| n);
        let name = server.mod_name(namespace);
        if name.is_empty() {
            reason
        } else {
            TextComponent::translate(
                "neoforge.network.negotiation.failure.mod",
                vec![TextComponent::text(name.to_owned()), reason],
            )
        }
    };
    let unmatched_client: Vec<&Channel> = client.iter().copied().filter(|c| !matched(&c.id)).collect();
    if !unmatched_client.is_empty() {
        return Err(failures(unmatched_client.iter().map(|c| {
            (c.id.clone(), wrap(&c.id, Failure::MissingOnServer.text()))
        })));
    }
    let unmatched_server: Vec<&Channel> = server_kept.iter().copied().filter(|s| !matched(&s.id)).collect();
    if !unmatched_server.is_empty() {
        return Err(failures(unmatched_server.iter().map(|s| {
            (s.id.clone(), wrap(&s.id, Failure::MissingOnClient.text()))
        })));
    }
    let mut agreed = Vec::new();
    let mut failed = Vec::new();
    for s in &server_kept {
        let Some(c) = client.iter().find(|c| c.id == s.id) else {
            continue;
        };
        if let Some(failure) = validate(s, c, "client").or_else(|| validate(c, s, "server")) {
            failed.push((s.id.clone(), wrap(&s.id, failure.text())));
            continue;
        }
        agreed.push((s.id.clone(), s.version.clone()));
    }
    if failed.is_empty() {
        Ok(agreed)
    } else {
        Err(failures(failed.into_iter()))
    }
}

/// The failure reasons in the order of the `HashMap<Identifier, Component>` NeoForge writes.
fn failures(
    reasons: impl Iterator<Item = (String, TextComponent)>,
) -> Vec<(String, TextComponent)> {
    java_hash_order(reasons.collect(), |(id, _)| identifier_hash(id))
}

/// `validateComponent(left, right, requestingSide)`.
fn validate(left: &Channel, right: &Channel, side: &'static str) -> Option<Failure> {
    if let Some(flow) = left.flow {
        match right.flow {
            None => return Some(Failure::FlowMissing { side, flow }),
            Some(other) if other != flow => {
                return Some(Failure::FlowMismatch {
                    side,
                    left: flow,
                    right: other,
                });
            }
            Some(_) => {}
        }
    }
    if left.version != right.version {
        let (client, server) = if side == "client" {
            (right.version.clone(), left.version.clone())
        } else {
            (left.version.clone(), right.version.clone())
        };
        return Some(Failure::VersionMismatch { client, server });
    }
    None
}

// ------------------------------------------------------------------ payloads

fn count(len: usize) -> Result<VarInt, WritingError> {
    i32::try_from(len)
        .map(VarInt)
        .map_err(|_| WritingError::Message(format!("count {len} exceeds i32")))
}

/// `DinnerboneProtocolUtils.CHANNELS_CODEC`: identifiers, each ended by a NUL.
#[must_use]
pub fn channel_list(channels: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    for c in channels {
        out.extend_from_slice(c.as_bytes());
        out.push(0);
    }
    out
}

/// The identifiers of a `minecraft:register` / `minecraft:unregister` payload.
#[must_use]
pub fn read_channel_list(data: &[u8]) -> Vec<String> {
    data.split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

/// The server's query: an empty `ModdedNetworkQueryPayload`.
#[must_use]
pub fn empty_query() -> Vec<u8> {
    vec![0]
}

/// The client's `ModdedNetworkQueryPayload`: protocol ordinal → set of channels.
pub fn read_query(mut data: &[u8]) -> Result<Vec<Channel>, ReadingError> {
    let mut out = Vec::new();
    let protocols = data.get_var_int()?.0;
    for _ in 0..protocols {
        let ordinal = data.get_var_int()?.0;
        let entries = data.get_var_int()?.0;
        for _ in 0..entries {
            let id = data.get_str()?.into_string();
            let version = data.get_str()?.into_string();
            let flow = if data.get_bool()? {
                Some(data.get_var_int()?.0)
            } else {
                None
            };
            let optional = data.get_bool()?;
            // A protocol NeoForge does not negotiate (or a flow it lacks) is kept out.
            let Some(protocol) = Protocol::from_ordinal(ordinal) else {
                continue;
            };
            let flow = match flow {
                None => None,
                Some(ordinal) => match Flow::from_ordinal(ordinal) {
                    Some(flow) => Some(flow),
                    None => continue,
                },
            };
            out.push(Channel {
                protocol,
                id,
                version,
                flow,
                optional,
            });
        }
    }
    Ok(out)
}

/// `ModdedNetworkPayload` (`NetworkPayloadSetup`): per protocol, id → (id, version).
pub fn network_payload(setup: &[(Protocol, Negotiated)]) -> Result<Vec<u8>, WritingError> {
    let mut out = Vec::new();
    out.write_var_int(&count(setup.len())?)?;
    for (protocol, channels) in setup {
        out.write_var_int(&VarInt(*protocol as i32))?;
        out.write_var_int(&count(channels.len())?)?;
        for (id, version) in channels {
            out.write_string(id)?;
            out.write_string(id)?;
            out.write_string(version)?;
        }
    }
    Ok(out)
}

/// `ModdedNetworkSetupFailedPayload`: id → reason (network NBT).
pub fn setup_failed_payload(reasons: &[(String, TextComponent)]) -> Result<Vec<u8>, WritingError> {
    let mut out = Vec::new();
    out.write_var_int(&count(reasons.len())?)?;
    for (id, reason) in reasons {
        out.write_string(id)?;
        out.extend_from_slice(&reason.encode());
    }
    Ok(out)
}

/// `FrozenRegistrySyncStartPayload`: the registries to come.
pub fn sync_start_payload(registries: &[&str]) -> Result<Vec<u8>, WritingError> {
    let mut out = Vec::new();
    out.write_var_int(&count(registries.len())?)?;
    for id in registries {
        out.write_string(id)?;
    }
    Ok(out)
}

/// `FrozenRegistryPayload`: the registry, then its snapshot (id → name sorted by id, no
/// aliases).
pub fn frozen_payload(
    registry: &str,
    entries: &[(String, u32)],
    aliases: &[(String, String)],
) -> Result<Vec<u8>, WritingError> {
    let mut sorted: Vec<&(String, u32)> = entries.iter().collect();
    sorted.sort_by_key(|(_, raw)| *raw);
    let mut out = Vec::new();
    out.write_string(registry)?;
    out.write_var_int(&count(sorted.len())?)?;
    for (name, raw) in sorted {
        let raw = i32::try_from(*raw)
            .map_err(|_| WritingError::Message(format!("raw id {raw} exceeds i32")))?;
        out.write_var_int(&VarInt(raw))?;
        out.write_string(name)?;
    }
    // A `TreeMap` by `Identifier::compareNamespaced`: namespace, then path.
    let mut aliases: Vec<&(String, String)> = aliases.iter().collect();
    aliases.sort_by(|(a, _), (b, _)| {
        let split = |id: &str| -> (String, String) {
            let full = qualified(id);
            let (ns, path) = full.split_once(':').unwrap_or(("minecraft", ""));
            (ns.to_owned(), path.to_owned())
        };
        split(a).cmp(&split(b))
    });
    out.write_var_int(&count(aliases.len())?)?;
    for (from, to) in aliases {
        out.write_string(&qualified(from))?;
        out.write_string(&qualified(to))?;
    }
    Ok(out)
}

/// The aliases a registry's frozen snapshot carries (`BaseMappedRegistry.aliases`): the
/// mods' old block and item ids.
#[must_use]
pub fn frozen_aliases(registry: &str) -> Vec<(String, String)> {
    match registry {
        "minecraft:block" => pumpkin_data::block_extension::aliases(),
        "minecraft:item" => pumpkin_data::item_extension::aliases(),
        _ => Vec::new(),
    }
}

/// `CommonVersionPayload`: the versions this side supports.
pub fn common_version_payload() -> Result<Vec<u8>, WritingError> {
    let mut out = Vec::new();
    out.write_var_int(&VarInt(1))?;
    out.write_var_int(&VarInt(COMMON_NETWORKING_VERSION))?;
    Ok(out)
}

/// Whether the client's `c:version` names a version this side supports.
pub fn read_common_version(mut data: &[u8]) -> Result<bool, ReadingError> {
    let n = data.get_var_int()?.0;
    let mut supported = false;
    for _ in 0..n {
        supported |= data.get_var_int()?.0 == COMMON_NETWORKING_VERSION;
    }
    Ok(supported)
}

/// `CommonRegisterPayload`: version 1, the play protocol, the channels.
pub fn common_register_payload(channels: &[&str]) -> Result<Vec<u8>, WritingError> {
    let mut out = Vec::new();
    out.write_var_int(&VarInt(COMMON_NETWORKING_VERSION))?;
    out.write_string("play")?;
    out.write_var_int(&count(channels.len())?)?;
    for c in channels {
        out.write_string(c)?;
    }
    Ok(out)
}

/// The client's `c:register`: its channels.
pub fn read_common_register(mut data: &[u8]) -> Result<Vec<String>, ReadingError> {
    let _version = data.get_var_int()?;
    let _protocol = data.get_str()?;
    let n = data.get_var_int()?.0;
    (0..n).map(|_| data.get_str().map(str::into_string)).collect()
}

/// `ConfigFilePayload`: the file's name and bytes.
pub fn config_file_payload(name: &str, contents: &[u8]) -> Result<Vec<u8>, WritingError> {
    let mut out = Vec::new();
    out.write_string(name)?;
    out.write_var_int(&count(contents.len())?)?;
    out.extend_from_slice(contents);
    Ok(out)
}

/// `KnownRegistryDataMapsPayload`: per registry, its data maps with a network codec.
pub fn data_maps_payload() -> Result<Vec<u8>, WritingError> {
    let mut out = Vec::new();
    out.write_var_int(&count(DATA_MAP_TYPES.len())?)?;
    for (registry, maps) in DATA_MAP_TYPES {
        out.write_string(registry)?;
        out.write_var_int(&count(maps.len())?)?;
        for id in maps {
            out.write_string(id)?;
            out.write_bool(false)?;
        }
    }
    Ok(out)
}

/// `ExtensibleEnumDataPayload`: the networked extensible enums, none extended.
pub fn enums_payload() -> Result<Vec<u8>, WritingError> {
    let mut out = Vec::new();
    out.write_var_int(&count(EXTENSIBLE_ENUMS.len())?)?;
    for (class, check) in EXTENSIBLE_ENUMS {
        out.write_string(class)?;
        out.write_string(check)?;
        out.write_bool(false)?;
    }
    Ok(out)
}

/// `FeatureFlagDataPayload`: the mods' feature flags (none).
#[must_use]
pub fn feature_flags_payload() -> Vec<u8> {
    vec![0]
}

#[cfg(test)]
mod tests {
    use super::{
        Channel, Flow, Protocol, identifier_hash, java_hash_order, java_string_hash,
        neoforge_channels,
    };

    #[test]
    fn string_hash_matches_java() {
        assert_eq!(java_string_hash(""), 0);
        assert_eq!(java_string_hash("a"), 97);
        // Java's "hello".hashCode(), and a sum that wraps.
        assert_eq!(java_string_hash("hello"), 99_162_322);
        assert_eq!(java_string_hash("minecraft"), 695_073_197);
        assert_eq!(identifier_hash("stone"), identifier_hash("minecraft:stone"));
    }

    /// The configuration channels NeoForge 26.3.0.119 negotiated with the probe, in the
    /// order its `minecraft:register` listed them (milestone 102's recording).
    #[test]
    fn configuration_channels_follow_java_hash_order() {
        let config: Vec<String> = neoforge_channels()
            .into_iter()
            .filter(|c| c.protocol == Protocol::Configuration)
            .map(|c| c.id)
            .collect();
        let ordered = java_hash_order(config, |id| identifier_hash(id));
        assert_eq!(
            ordered,
            [
                "neoforge:split",
                "neoforge:known_registry_data_maps",
                "neoforge:extensible_enum_data",
                "neoforge:frozen_registry_sync_start",
                "neoforge:feature_flags",
                "neoforge:feature_flags_ack",
                "neoforge:frozen_registry_sync_completed",
                "neoforge:frozen_registry",
                "neoforge:known_registry_data_maps_reply",
                "neoforge:extensible_enum_ack",
                "neoforge:config_file",
            ]
        );
    }

    #[test]
    fn a_three_entry_set_follows_its_own_capacity() {
        let set = vec![
            "mutantmonsters:handshake",
            "neoforge:split",
            "puzzleslib:handshake",
        ];
        assert_eq!(
            java_hash_order(set, |id| identifier_hash(id)),
            ["neoforge:split", "puzzleslib:handshake", "mutantmonsters:handshake"]
        );
    }

    #[test]
    fn flows_match_as_neoforge_does() {
        let c = Channel {
            protocol: Protocol::Play,
            id: "a:b".into(),
            version: "1".into(),
            flow: None,
            optional: true,
        };
        assert!(c.matches_flow(Flow::Serverbound) && c.matches_flow(Flow::Clientbound));
    }
}
