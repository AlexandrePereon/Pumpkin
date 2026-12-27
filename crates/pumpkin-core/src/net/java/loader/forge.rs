//! Forge's (MinecraftForge 66.1.13) handshake, the server's side (fork-only: see [`super`]).
//!
//! A Forge client marks the handshake's host name with `\0FORGE`
//! (`NetworkContext.enhanceHostName`; network version 0 adds no number). The server decides
//! there, before login (`ServerLifecycleHooks.handleServerLogin`): a marked client of another
//! network version is refused, and so is an unmarked client when a channel does not accept
//! vanilla clients. Forge sends that refusal as a login disconnect while the connection is
//! still in the handshake protocol, so nothing reaches the client: the connection just closes.
//!
//! In configuration, only for a marked client (`ForgeNetworkConfigurationHandler`), before
//! vanilla's tasks:
//!
//! 1. `minecraft:register`: every payload name the server knows outside `minecraft`, sorted
//!    (`ChannelListManager.addChannels`); the task does not wait;
//! 2. on `forge:handshake` (a `SimpleChannel`: each message is its index as a varint, then the
//!    record) `ModVersions`, answered by the client's own list;
//! 3. `ChannelVersions`, answered by the client's; the server checks them
//!    (`NetworkRegistry.validateChannels`) and sends `MismatchData` and closes the connection
//!    (no disconnect packet: `Connection.disconnect` only closes) when a channel refuses;
//! 4. `RegistryList` (token 0) and one `RegistryData` per synced registry (tokens 1…), each
//!    sent once the client acknowledged the previous token (`SyncRegistriesTask`);
//! 5. `ConfigData` for each `SERVER` config file, read from `config/`.
//!
//! Then vanilla's tasks as a Forge server runs them: known packs (`minecraft:core` only: Forge
//! declares no mod packs), registry data, tags, then the brand and the feature flags.
//!
//! The order of several messages is the iteration order of a Java hash map:
//! `ModVersions` (a `HashMap<String, …>`), `ChannelVersions` (a fastutil
//! `Object2IntOpenHashMap<Identifier>` filled from a `HashMap`), the `RegistryData` messages
//! (a `HashMap<Identifier, Snapshot>`). [`fastutil_open_hash_order`] and
//! [`super::neoforge::java_hash_order`] reproduce them.
//!
//! What this module needs per server comes from the Extractor dump's `registries.json` and
//! the set's Forge file (`forge.json`: the mods' versions, channels, payload names, synced
//! config files), written from `scripts/mods.lock.json` by `scripts/lock.py forge-server
//! <set>`. Forge's own channels, registries and entries below are Forge's constants
//! (LGPL-2.1).
#![expect(
    clippy::doc_markdown,
    reason = "Forge's class names are names, not code"
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::ser::{NetworkReadExt, NetworkWriteExt, ReadingError, WritingError};
use serde::Deserialize;
use tracing::{info, warn};

use super::neoforge::{identifier_hash, java_hash_order, java_string_hash};

pub const REGISTER: &str = "minecraft:register";
pub const HANDSHAKE: &str = "forge:handshake";
pub const LOGIN: &str = "forge:login";
pub const CHANNEL_REGISTRATION: &str = "forge:channel_registration";

/// What a Forge client appends to the handshake's host name, after a NUL.
pub const HOST_MARKER: &str = "FORGE";
/// `NetworkContext.NET_VERSION`.
pub const NET_VERSION: i32 = 0;

/// `forge:handshake`'s messages, numbered in the order `NetworkInitialization.CONFIG` adds
/// them (`SimpleChannel.nextIndex()`).
pub const ACKNOWLEDGE: i32 = 0;
pub const MOD_VERSIONS: i32 = 1;
pub const CHANNEL_VERSIONS: i32 = 2;
pub const REGISTRY_LIST: i32 = 3;
pub const REGISTRY_DATA: i32 = 4;
pub const CONFIG_DATA: i32 = 5;
pub const MISMATCH_DATA: i32 = 6;

/// Forge's own channels (`NetworkInitialization.LOGIN`, `CONFIG`, `ChannelListManager`), in
/// registration order: all `optional()`, network version 0.
const FORGE_CHANNELS: [&str; 3] = [LOGIN, HANDSHAKE, CHANNEL_REGISTRATION];

/// Forge's own payload names outside `minecraft` (a `SimpleChannel`'s payload is named after
/// the channel; `channel_registration`'s are `minecraft:register` / `unregister`).
const FORGE_PAYLOADS: [&str; 2] = [HANDSHAKE, LOGIN];

/// The text a client is closed with after a channel mismatch (logged only: nothing is sent).
pub const MISMATCH_TEXT: &str = "Connection closed - mismatched mod channel list";

/// `RegistryManager.getRegistryNamesForSyncToClient()`: the registries Forge syncs, in the
/// order its `RegistryList` names them (measured on the reference, milestone 113).
const SYNCED_REGISTRIES: [&str; 19] = [
    "minecraft:block",
    "minecraft:fluid",
    "minecraft:item",
    "minecraft:mob_effect",
    "minecraft:sound_event",
    "minecraft:potion",
    "minecraft:entity_type",
    "minecraft:block_entity_type",
    "minecraft:particle_type",
    "minecraft:menu",
    "minecraft:painting_variant",
    "minecraft:recipe_serializer",
    "minecraft:stat_type",
    "minecraft:command_argument_type",
    "minecraft:data_component_type",
    "minecraft:villager_profession",
    "forge:entity_data_serializers",
    "forge:fluid_type",
    "forge:display_contexts",
];

/// Forge's own registries with Forge's entries, in id order. `entity_data_serializers` holds
/// only the mods' serializers: Fabric API's `tracked_data_handler` on a Fabric server, read
/// from the dump.
const FORGE_REGISTRIES: [(&str, &[&str]); 3] = [
    ("forge:entity_data_serializers", &[]),
    (
        "forge:fluid_type",
        &["minecraft:empty", "minecraft:water", "minecraft:lava"],
    ),
    (
        "forge:display_contexts",
        &[
            "minecraft:none",
            "minecraft:thirdperson_lefthand",
            "minecraft:thirdperson_righthand",
            "minecraft:firstperson_lefthand",
            "minecraft:firstperson_righthand",
            "minecraft:head",
            "minecraft:gui",
            "minecraft:ground",
            "minecraft:fixed",
            "minecraft:on_shelf",
        ],
    ),
];

/// The registry Fabric API keeps a mod's entity data serializers in.
const FABRIC_TRACKED_DATA: &str = "fabric-object-builder-api-v1:tracked_data_handler";

/// What Forge adds to vanilla registries. Appended after the server's own entries: Forge's
/// sync dictates every id (`GameData.injectSnapshot`), so the client maps them where the
/// server says, and the ids Pumpkin writes in packets stay its own.
const FORGE_VANILLA_ADDITIONS: [(&str, &[&str]); 2] = [
    (
        "minecraft:command_argument_type",
        &["forge:enum", "forge:modid"],
    ),
    ("minecraft:recipe_serializer", &["forge:conditional"]),
];

// ------------------------------------------------------------------ the server's data

/// The set's Forge file (`forge.json`).
#[derive(Deserialize)]
struct SetFile {
    /// Forge's version (`ModVersions`' `forge` entry).
    version: String,
    /// Minecraft's version, as `ModVersions` lists it.
    #[serde(default = "minecraft_version")]
    minecraft: String,
    /// The mods (nested ones included), in the set's order.
    #[serde(default)]
    mods: Vec<ModEntry>,
    /// The mods' channels.
    #[serde(default)]
    channels: Vec<Channel>,
    /// The mods' payload names (`minecraft:register`).
    #[serde(default)]
    payloads: Vec<String>,
    /// The `SERVER` config files Forge syncs, read from `config/`.
    #[serde(default)]
    config_files: Vec<String>,
    /// Entries the mods add to Forge's own registries.
    #[serde(default)]
    registry_entries: BTreeMap<String, Vec<String>>,
}

fn minecraft_version() -> String {
    pumpkin_data::packet::CURRENT_MC_VERSION.to_string()
}

/// One mod of `ModVersions`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ModEntry {
    pub id: String,
    pub name: String,
    pub version: String,
}

/// One channel (`NetworkInstance`): its network version, and whether a client may lack it.
///
/// That is `clientAcceptedVersions.accepts(MISSING)`; Forge's `optionalServer()` accepts
/// vanilla clients and missing channels together.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Channel {
    pub id: String,
    pub version: i32,
    pub accepts_missing: bool,
}

/// What a Forge-serving server runs.
pub struct Server {
    pub version: String,
    /// Forge's, Minecraft's and the mods' entries, in `ModList` order.
    pub mods: Vec<ModEntry>,
    /// Forge's channels and the mods', in registration order.
    pub channels: Vec<Channel>,
    payloads: Vec<String>,
    pub config_files: Vec<String>,
    config_dir: PathBuf,
    registry_entries: BTreeMap<String, Vec<String>>,
    /// The dump's `registries.json`, in registration order.
    dumped: Vec<(String, Vec<String>)>,
}

static SERVER: OnceLock<Server> = OnceLock::new();

/// The Forge server data when this server serves Forge clients, else `None`.
#[must_use]
pub fn active() -> Option<&'static Server> {
    SERVER.get()
}

/// Enables Forge's handshake.
///
/// Reads the set's Forge file and the dump's `registries.json`. Call once at startup,
/// before connections are accepted. On an error Forge clients are not served, with a
/// warning.
pub fn install(set_file: &Path, dump: Option<&Path>) {
    let set: SetFile = match fs::read_to_string(set_file)
        .map_err(|e| e.to_string())
        .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
    {
        Ok(set) => set,
        Err(error) => {
            warn!(
                "Forge handshake not enabled: could not read {}: {error}",
                set_file.display()
            );
            return;
        }
    };
    let dumped = dump.map_or_else(Vec::new, |dir| {
        super::neoforge::read_registry_tables(&dir.join("registries.json"))
    });
    let mut mods = vec![
        ModEntry {
            id: "minecraft".to_owned(),
            name: "Minecraft".to_owned(),
            version: set.minecraft.clone(),
        },
        ModEntry {
            id: "forge".to_owned(),
            name: "Forge".to_owned(),
            version: set.version.clone(),
        },
    ];
    mods.extend(set.mods);
    let mut channels: Vec<Channel> = FORGE_CHANNELS
        .iter()
        .map(|id| Channel {
            id: (*id).to_owned(),
            version: NET_VERSION,
            accepts_missing: true,
        })
        .collect();
    channels.extend(set.channels);
    let server = Server {
        version: set.version,
        mods,
        channels,
        payloads: set.payloads,
        config_files: set.config_files,
        config_dir: PathBuf::from("config"),
        registry_entries: set.registry_entries,
        dumped,
    };
    info!(
        "Forge {} handshake: {} mods, {} channels, {} synced config files, {} registry tables",
        server.version,
        server.mods.len(),
        server.channels.len(),
        server.config_files.len(),
        server.dumped.len()
    );
    let _ = SERVER.set(server);
}

/// What the handshake's host name says about the client: `None` without Forge's marker,
/// else the network version it announces (`NetworkContext.processIntention`).
#[must_use]
pub fn host_marker(host: &str) -> Option<i32> {
    if !host.contains('\0') {
        return None;
    }
    let mut found = None;
    for part in host.split('\0') {
        if let Some(rest) = part.strip_prefix(HOST_MARKER) {
            // `Integer.valueOf` on what follows; a number Java cannot read throws, which
            // refuses the connection like another version.
            found = Some(if rest.is_empty() {
                NET_VERSION
            } else {
                rest.parse().unwrap_or(-1)
            });
        }
    }
    found
}

impl Server {
    /// Whether every channel accepts a client without Forge
    /// (`NetworkRegistry.acceptsVanillaClientConnections`; no synced datapack registry).
    #[must_use]
    pub fn accepts_vanilla(&self) -> bool {
        self.channels.iter().all(|c| c.accepts_missing)
    }

    /// The `minecraft:register` list: every payload name outside `minecraft`, sorted
    /// (`ChannelListManager.addChannels`: `toSend.stream().sorted()`).
    #[must_use]
    pub fn register_list(&self) -> Vec<&str> {
        let mut out: Vec<&str> = FORGE_PAYLOADS
            .iter()
            .copied()
            .chain(self.payloads.iter().map(String::as_str))
            .filter(|p| !p.starts_with("minecraft:"))
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    /// `ModVersions.create()`: a `HashMap` filled in `ModList` order.
    #[must_use]
    pub fn mod_versions(&self) -> Vec<&ModEntry> {
        java_hash_order(self.mods.iter().collect(), |m| java_string_hash(&m.id))
    }

    /// `NetworkRegistry.buildChannelVersions()`: `instances` (a `HashMap`) copied into an
    /// `Object2IntOpenHashMap` sized for it.
    #[must_use]
    pub fn channel_versions(&self) -> Vec<&Channel> {
        let instances = java_hash_order(self.channels.iter().collect(), |c| identifier_hash(&c.id));
        let hashes: Vec<i32> = instances.iter().map(|c| identifier_hash(&c.id)).collect();
        fastutil_open_hash_order(&hashes, instances.len())
            .into_iter()
            .map(|i| instances[i])
            .collect()
    }

    /// `NetworkRegistry.validateChannels(incoming, fromClient = true)`: the channels the
    /// client lacks that refuse a missing client, and those it has at another version
    /// (with its version and ours). `None` when every channel accepts.
    #[must_use]
    pub fn validate(&self, incoming: &[(String, i32)]) -> Option<Mismatch> {
        let mut mismatch = Mismatch::default();
        for channel in java_hash_order(self.channels.iter().collect(), |c| identifier_hash(&c.id)) {
            match incoming.iter().find(|(id, _)| *id == channel.id) {
                None if !channel.accepts_missing => mismatch.missing.push(channel.id.clone()),
                Some((_, version)) if *version != channel.version => mismatch.mismatched.push((
                    channel.id.clone(),
                    version.to_string(),
                    channel.version.to_string(),
                )),
                _ => {}
            }
        }
        (!mismatch.missing.is_empty() || !mismatch.mismatched.is_empty()).then_some(mismatch)
    }

    /// The config file `name`'s bytes (`Files.readAllBytes`).
    pub fn config_file(&self, name: &str) -> std::io::Result<Vec<u8>> {
        fs::read(self.config_dir.join(name))
    }

    /// The `RegistryList` registries, in Forge's order.
    #[must_use]
    pub const fn registry_list() -> &'static [&'static str] {
        &SYNCED_REGISTRIES
    }

    /// Every synced registry with its entries and ids, in the order of the snapshot
    /// `HashMap` (`RegistryManager.takeSnapshot`). `modelled` are Pumpkin's own tables (the
    /// ids it writes in packets); the other registries come from the dump.
    #[must_use]
    pub fn snapshots(
        &self,
        modelled: &[(&'static str, Vec<(&'static str, u16)>)],
    ) -> Vec<(String, Vec<(String, u32)>)> {
        let dumped = |id: &str| self.dumped.iter().find(|(r, _)| r == id).map(|(_, e)| e);
        let mut out: Vec<(String, Vec<(String, u32)>)> = Vec::new();
        for id in SYNCED_REGISTRIES {
            let mut entries: Vec<(String, u32)> = Vec::new();
            if let Some((_, own)) = FORGE_REGISTRIES.iter().find(|(r, _)| *r == id) {
                super::neoforge::append(&mut entries, own.iter().map(|s| (*s).to_owned()));
                if id == "forge:entity_data_serializers"
                    && let Some(names) = dumped(FABRIC_TRACKED_DATA)
                {
                    super::neoforge::append(&mut entries, names.iter().cloned());
                }
            } else {
                entries = super::neoforge::registry_entries(id, modelled, dumped(id));
            }
            if let Some((_, extra)) = FORGE_VANILLA_ADDITIONS.iter().find(|(r, _)| *r == id) {
                super::neoforge::append(&mut entries, extra.iter().map(|s| (*s).to_owned()));
            }
            if let Some(names) = self.registry_entries.get(id) {
                super::neoforge::append(&mut entries, names.iter().cloned());
            }
            out.push((id.to_owned(), entries));
        }
        java_hash_order(out, |(id, _)| identifier_hash(id))
    }
}

/// What `validateChannels` found wrong.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mismatch {
    /// Channels the client lacks.
    pub missing: Vec<String>,
    /// Channel, the client's version, ours.
    pub mismatched: Vec<(String, String, String)>,
}

// ------------------------------------------------------------------ fastutil order

/// fastutil's `HashCommon.mix`.
const fn fastutil_mix(x: i32) -> i32 {
    let h = x.wrapping_mul(0x9E37_79B9u32.cast_signed());
    h ^ (h.cast_unsigned() >> 16).cast_signed()
}

/// The order a fastutil open hash map created for `expected` keys iterates keys inserted in
/// the order given, as indices into `hashes` (each key's `hashCode()`).
///
/// A key goes to `mix(hash) & mask`, else the next free slot up (linear probing, wrapping);
/// once `size` reaches `maxFill` (three quarters) an insertion rehashes into
/// `arraySize(size + 1, 0.75)` slots, moving the keys from the old table's last slot down.
/// Iteration runs from the last slot down. Keys are taken as distinct.
#[must_use]
pub fn fastutil_open_hash_order(hashes: &[i32], expected: usize) -> Vec<usize> {
    fn array_size(expected: usize) -> usize {
        // `nextPowerOfTwo(ceil(expected / 0.75))`, at least 2.
        expected
            .saturating_mul(4)
            .div_ceil(3)
            .next_power_of_two()
            .max(2)
    }
    const fn place(table: &mut [Option<usize>], hashes: &[i32], key: usize) {
        let mask = table.len() - 1;
        let mut pos = fastutil_mix(hashes[key]).cast_unsigned() as usize & mask;
        while table[pos].is_some() {
            pos = (pos + 1) & mask;
        }
        table[pos] = Some(key);
    }
    let mut table: Vec<Option<usize>> = vec![None; array_size(expected)];
    let mut size = 0;
    for key in 0..hashes.len() {
        place(&mut table, hashes, key);
        // `if (size++ >= maxFill) rehash(arraySize(size + 1, f))`.
        let max_fill = (table.len() * 3).div_ceil(4).min(table.len() - 1);
        let before = size;
        size += 1;
        if before >= max_fill {
            let mut grown = vec![None; array_size(size + 1)];
            for old in table.iter().rev().flatten() {
                place(&mut grown, hashes, *old);
            }
            table = grown;
        }
    }
    table.iter().rev().filter_map(|k| *k).collect()
}

// ------------------------------------------------------------------ payloads

fn count(len: usize) -> Result<VarInt, WritingError> {
    i32::try_from(len)
        .map(VarInt)
        .map_err(|_| WritingError::Message(format!("count {len} exceeds i32")))
}

fn message(index: i32) -> Result<Vec<u8>, WritingError> {
    let mut out = Vec::new();
    out.write_var_int(&VarInt(index))?;
    Ok(out)
}

/// `ModVersions`: mod id → (display name, version).
pub fn mod_versions_payload(mods: &[&ModEntry]) -> Result<Vec<u8>, WritingError> {
    let mut out = message(MOD_VERSIONS)?;
    out.write_var_int(&count(mods.len())?)?;
    for m in mods {
        out.write_string_bounded(&m.id, 256)?;
        out.write_string_bounded(&m.name, 256)?;
        out.write_string_bounded(&m.version, 256)?;
    }
    Ok(out)
}

/// `ChannelVersions`: channel → network version.
pub fn channel_versions_payload(channels: &[&Channel]) -> Result<Vec<u8>, WritingError> {
    let mut out = message(CHANNEL_VERSIONS)?;
    out.write_var_int(&count(channels.len())?)?;
    for c in channels {
        out.write_string(&c.id)?;
        out.write_var_int(&VarInt(c.version))?;
    }
    Ok(out)
}

/// `RegistryList(token, normal, datapacks)`: no synced datapack registry.
pub fn registry_list_payload(token: i32, registries: &[&str]) -> Result<Vec<u8>, WritingError> {
    let mut out = message(REGISTRY_LIST)?;
    out.write_var_int(&VarInt(token))?;
    out.write_var_int(&count(registries.len())?)?;
    for id in registries {
        out.write_string(id)?;
    }
    out.write_var_int(&VarInt(0))?;
    Ok(out)
}

/// `Identifier::compareNamespaced`: namespace, then path.
fn namespaced_key(id: &str) -> (String, String) {
    let full = super::neoforge::qualified(id);
    let (ns, path) = full.split_once(':').unwrap_or(("minecraft", ""));
    (ns.to_owned(), path.to_owned())
}

/// `RegistryData(token, name, snapshot)`: the snapshot's ids (name → id, sorted by name),
/// aliases (sorted by name), no overrides, no blocked ids.
pub fn registry_data_payload(
    token: i32,
    registry: &str,
    entries: &[(String, u32)],
    aliases: &[(String, String)],
) -> Result<Vec<u8>, WritingError> {
    let mut out = message(REGISTRY_DATA)?;
    out.write_var_int(&VarInt(token))?;
    out.write_string(registry)?;
    let mut sorted: Vec<(String, u32)> = entries
        .iter()
        .map(|(name, raw)| (super::neoforge::qualified(name), *raw))
        .collect();
    sorted.sort_by_cached_key(|(name, _)| namespaced_key(name));
    out.write_var_int(&count(sorted.len())?)?;
    for (name, raw) in &sorted {
        let raw = i32::try_from(*raw)
            .map_err(|_| WritingError::Message(format!("raw id {raw} exceeds i32")))?;
        out.write_string(name)?;
        out.write_var_int(&VarInt(raw))?;
    }
    let mut aliases: Vec<(String, String)> = aliases
        .iter()
        .map(|(from, to)| {
            (
                super::neoforge::qualified(from),
                super::neoforge::qualified(to),
            )
        })
        .collect();
    aliases.sort_by_cached_key(|(from, _)| namespaced_key(from));
    out.write_var_int(&count(aliases.len())?)?;
    for (from, to) in &aliases {
        out.write_string(from)?;
        out.write_string(to)?;
    }
    out.write_var_int(&VarInt(0))?;
    out.write_var_int(&VarInt(0))?;
    Ok(out)
}

/// `ConfigData(name, bytes)`.
pub fn config_data_payload(name: &str, contents: &[u8]) -> Result<Vec<u8>, WritingError> {
    let mut out = message(CONFIG_DATA)?;
    out.write_string(name)?;
    out.write_var_int(&count(contents.len())?)?;
    out.extend_from_slice(contents);
    Ok(out)
}

/// `MismatchData(mismatched, missing)`: a `HashMap` and a `HashSet` of identifiers.
pub fn mismatch_payload(mismatch: &Mismatch) -> Result<Vec<u8>, WritingError> {
    let mut out = message(MISMATCH_DATA)?;
    let mismatched = java_hash_order(mismatch.mismatched.iter().collect(), |(id, _, _)| {
        identifier_hash(id)
    });
    out.write_var_int(&count(mismatched.len())?)?;
    for (id, received, had) in mismatched {
        out.write_string_bounded(id, 256)?;
        out.write_string_bounded(received, 256)?;
        out.write_string_bounded(had, 256)?;
    }
    let missing = java_hash_order(mismatch.missing.iter().collect(), |id| identifier_hash(id));
    out.write_var_int(&count(missing.len())?)?;
    for id in missing {
        out.write_string_bounded(id, 256)?;
    }
    Ok(out)
}

/// A message the client sends on `forge:handshake`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientMessage {
    Acknowledge(i32),
    ModVersions(Vec<ModEntry>),
    ChannelVersions(Vec<(String, i32)>),
    /// A message the server does not take (or a clientbound one).
    Other(i32),
}

/// Reads one `forge:handshake` message from the client.
pub fn read_client_message(mut data: &[u8]) -> Result<ClientMessage, ReadingError> {
    let index = data.get_var_int()?.0;
    Ok(match index {
        ACKNOWLEDGE => ClientMessage::Acknowledge(data.get_var_int()?.0),
        MOD_VERSIONS => {
            let n = data.get_var_int()?.0;
            let mut mods = Vec::new();
            for _ in 0..n {
                mods.push(ModEntry {
                    id: data.get_str()?.into_string(),
                    name: data.get_str()?.into_string(),
                    version: data.get_str()?.into_string(),
                });
            }
            ClientMessage::ModVersions(mods)
        }
        CHANNEL_VERSIONS => {
            let n = data.get_var_int()?.0;
            let mut channels = Vec::new();
            for _ in 0..n {
                let id = data.get_str()?.into_string();
                channels.push((id, data.get_var_int()?.0));
            }
            ClientMessage::ChannelVersions(channels)
        }
        other => ClientMessage::Other(other),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(channels: Vec<Channel>, mods: Vec<ModEntry>) -> Server {
        let mut all: Vec<Channel> = FORGE_CHANNELS
            .iter()
            .map(|id| Channel {
                id: (*id).to_owned(),
                version: 0,
                accepts_missing: true,
            })
            .collect();
        all.extend(channels);
        let mut every = vec![
            ModEntry {
                id: "minecraft".into(),
                name: "Minecraft".into(),
                version: "26.3".into(),
            },
            ModEntry {
                id: "forge".into(),
                name: "Forge".into(),
                version: "66.1.13".into(),
            },
        ];
        every.extend(mods);
        Server {
            version: "66.1.13".into(),
            mods: every,
            channels: all,
            payloads: vec![
                "balm:network".into(),
                "easy_mob_farm:network".into(),
                "storagedrawers:count_update".into(),
                "storagedrawers:player_bool_config".into(),
            ],
            config_files: Vec::new(),
            config_dir: PathBuf::new(),
            registry_entries: BTreeMap::new(),
            dumped: Vec::new(),
        }
    }

    fn reference() -> Server {
        let c = |id: &str, version, accepts_missing| Channel {
            id: id.into(),
            version,
            accepts_missing,
        };
        let m = |id: &str, name: &str, version: &str| ModEntry {
            id: id.into(),
            name: name.into(),
            version: version.into(),
        };
        server(
            vec![
                c("balm:network", 4, true),
                c("easy_mob_farm:network", 3, false),
                c("storagedrawers:main", 1, true),
            ],
            vec![
                m("balm", "Balm", "26.3.0.4"),
                m("kuma_api", "KumaAPI", "26.3.0.4"),
                m("easy_mob_farm", "Easy Mob Farm", "11.2.0"),
                m("storagedrawers", "Storage Drawers", "26.3.0.1"),
            ],
        )
    }

    /// The orders the Forge reference sent (milestone 113's recording).
    #[test]
    fn reference_orders() {
        let s = reference();
        let mods: Vec<&str> = s.mod_versions().iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            mods,
            [
                "minecraft",
                "easy_mob_farm",
                "kuma_api",
                "forge",
                "balm",
                "storagedrawers"
            ]
        );
        let channels: Vec<&str> = s.channel_versions().iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            channels,
            [
                "forge:login",
                "storagedrawers:main",
                "easy_mob_farm:network",
                "forge:handshake",
                "forge:channel_registration",
                "balm:network"
            ]
        );
        let registries: Vec<String> = s.snapshots(&[]).into_iter().map(|(id, _)| id).collect();
        assert_eq!(
            registries,
            [
                "minecraft:command_argument_type",
                "minecraft:recipe_serializer",
                "minecraft:sound_event",
                "minecraft:particle_type",
                "minecraft:villager_profession",
                "minecraft:item",
                "minecraft:potion",
                "minecraft:painting_variant",
                "forge:fluid_type",
                "minecraft:block_entity_type",
                "forge:display_contexts",
                "minecraft:block",
                "forge:entity_data_serializers",
                "minecraft:mob_effect",
                "minecraft:stat_type",
                "minecraft:menu",
                "minecraft:data_component_type",
                "minecraft:fluid",
                "minecraft:entity_type"
            ]
        );
        assert_eq!(
            s.register_list(),
            [
                "balm:network",
                "easy_mob_farm:network",
                "forge:handshake",
                "forge:login",
                "storagedrawers:count_update",
                "storagedrawers:player_bool_config"
            ]
        );
    }

    #[test]
    fn host_markers() {
        assert_eq!(host_marker("127.0.0.1"), None);
        assert_eq!(host_marker("127.0.0.1\0FORGE"), Some(0));
        assert_eq!(host_marker("127.0.0.1\0FORGE1"), Some(1));
        assert_eq!(host_marker("127.0.0.1\0FORGEx"), Some(-1));
        // BungeeCord's forwarded address: host, ip, uuid, properties.
        assert_eq!(host_marker("example.org\x00198.51.100.7\0abcdef\0[]"), None);
    }

    #[test]
    fn validation() {
        let s = reference();
        let same: Vec<(String, i32)> = s
            .channels
            .iter()
            .map(|c| (c.id.clone(), c.version))
            .collect();
        assert_eq!(s.validate(&same), None);
        let forge_only: Vec<(String, i32)> = same
            .iter()
            .filter(|(id, _)| id.starts_with("forge:"))
            .cloned()
            .collect();
        let found = s.validate(&forge_only).unwrap();
        assert_eq!(found.missing, ["easy_mob_farm:network"]);
        assert!(found.mismatched.is_empty());
        let other: Vec<(String, i32)> = same
            .iter()
            .map(|(id, v)| {
                (
                    id.clone(),
                    if id.starts_with("forge:") { *v } else { v + 1 },
                )
            })
            .collect();
        assert_eq!(s.validate(&other).unwrap().mismatched.len(), 3);
        assert!(!s.accepts_vanilla());
    }

    #[test]
    fn client_messages() {
        let mut ack = Vec::new();
        ack.write_var_int(&VarInt(ACKNOWLEDGE)).unwrap();
        ack.write_var_int(&VarInt(7)).unwrap();
        assert_eq!(
            read_client_message(&ack).unwrap(),
            ClientMessage::Acknowledge(7)
        );
        let s = reference();
        let body = channel_versions_payload(&s.channel_versions()).unwrap();
        let ClientMessage::ChannelVersions(read) = read_client_message(&body).unwrap() else {
            panic!("not ChannelVersions");
        };
        assert_eq!(read.len(), 6);
    }
}
