//! Loads blocks that are not in the generated vanilla set, and starts the
//! loading of items from the same dump (see [`super::item_extension`]).
//!
//! This is the link between a mod's content and `pumpkin_data::block_extension`.
//! The client already knows the block from its own jar; the server needs a
//! definition for it before it can place it, send it inside a chunk, or dictate
//! its id during configuration.
//!
//! Two sources, never mixed:
//!
//! - **An Extractor dump** (`extractor_dump`): the directory Pumpkin's Extractor
//!   writes when run with the mod loaded. Every non-vanilla block in it is
//!   installed with the ids, states and properties a real server assigned. This
//!   is the faithful path, and the only one that handles properties.
//! - **Hand-written entries** (`blocks`): a name plus a vanilla block whose
//!   physical state is copied. A stopgap for single-state, full-cube blocks.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use pumpkin_data::block_extension::{self, ExtensionBlock, PropertyDef};
use pumpkin_data::block_properties::BLOCK_ENTITY_TYPES;
use pumpkin_data::block_properties::{
    COLLISION_SHAPES, EnumVariants, NoteblockInstrument, SOUND_TYPES,
};
use pumpkin_data::block_state::PistonBehavior;
use pumpkin_data::{Block, BlockId, BlockState, BlockStateId};
use pumpkin_util::math::{boundingbox::BoundingBox, vector3::Vector3};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use super::LoadJSONConfiguration;
use crate::block::entities::extension as block_entity_extension;

#[derive(Deserialize, Serialize, Default)]
#[serde(default)]
pub struct BlockExtensionConfig {
    /// Directory written by the Extractor with the mod loaded, holding
    /// `blocks.json` and `properties.json`. Relative paths resolve against the
    /// server's working directory.
    pub extractor_dump: Option<PathBuf>,
    /// Hand-written blocks copying a vanilla block. Ignored when a dump is set.
    pub blocks: Vec<HandWrittenBlock>,
    /// The mod loader whose handshake this server speaks (fork, milestone 103): `fabric`
    /// (the default), `neoforge` or `forge`. One loader per server; `loaders` takes
    /// precedence.
    pub loader: Option<String>,
    /// The loaders this server serves (fork, milestone 111): `["fabric", "neoforge"]`
    /// detects each connection's loader and answers it in its own handshake (115: `forge`
    /// too).
    pub loaders: Vec<String>,
    /// For `neoforge`: the set's `NeoForge` file (`scripts/lock.py neoforge-server <set>`),
    /// relative to the server's working directory.
    pub neoforge: Option<PathBuf>,
    /// For `forge` (milestone 115): the set's Forge file (`scripts/lock.py forge-server
    /// <set>`), relative to the server's working directory.
    pub forge: Option<PathBuf>,
    /// World packs only one loader's clients are told about, by folder name (milestone
    /// 111: `{"neoforge": ["neoforge"]}`, `NeoForge`'s own pack on a server serving both).
    pub loader_packs: BTreeMap<String, Vec<String>>,
}

#[derive(Deserialize, Serialize)]
pub struct HandWrittenBlock {
    /// Namespaced id, which has to match what the mod registered on the client,
    /// for example `pumpkinverse_test:marker`.
    pub name: String,
    /// Vanilla block whose physical state this one copies.
    pub like: String,
}

impl LoadJSONConfiguration for BlockExtensionConfig {
    fn get_path() -> &'static Path {
        Path::new("block_extension.json")
    }

    fn validate(&self) {
        if self.extractor_dump.is_some() && !self.blocks.is_empty() {
            warn!(
                "block_extension.json sets both extractor_dump and blocks; the hand-written \
                 blocks are ignored, because ids come from the dump"
            );
        }
        for entry in &self.blocks {
            if !entry.name.contains(':') {
                warn!(
                    "Block extension entry {} has no namespace. Unprefixed names resolve against \
                     the vanilla table, so this block will never be reached.",
                    entry.name
                );
            }
        }
    }
}

/// The Extractor dump `block_extension.json` names (`extractor_dump`), once loaded.
static EXTRACTOR_DUMP: OnceLock<PathBuf> = OnceLock::new();

/// The Extractor dump the server loaded its extension from, if any.
///
/// The directory of `blocks.json`, `registries.json`, `game_rules.json` and the rest: mods read
/// their own data from it (the mods' game rules' defaults).
#[must_use]
pub fn extractor_dump() -> Option<&'static Path> {
    EXTRACTOR_DUMP.get().map(PathBuf::as_path)
}

/// Loads `data/block_extension.json` and installs what it declares.
///
/// Call once at startup, before any connection is accepted: the extension is
/// read-only afterwards, and ids have to be settled before a client can be told
/// about them.
pub fn load_and_install() {
    let config = BlockExtensionConfig::load();
    if let Some(dir) = &config.extractor_dump {
        let _ = EXTRACTOR_DUMP.set(dir.clone());
    }

    // Items come from the same dump; they do not depend on the blocks.
    if let Some(dir) = &config.extractor_dump {
        super::item_extension::install_component_types_from_dump(dir);
        super::item_extension::install_from_dump(dir);
        super::menu_extension::install_from_dump(dir);
        super::name_list_extension::SOUND_EVENTS.install_from_dump(dir);
        super::name_list_extension::PARTICLE_TYPES.install_from_dump(dir);
        super::name_list_extension::CUSTOM_STATS.install_from_dump(dir);
        super::name_list_extension::POI_TYPES.install_from_dump(dir);
        // Before entity types: their default attributes may name a mod's own.
        super::attribute_extension::install_from_dump(dir);
        super::entity_extension::install_from_dump(dir);
        super::synced_registry_extension::install_from_dump(dir);
        super::synced_registry_extension::install_built_in_from_dump(dir);
        super::synced_registry_extension::install_dynamic_from_dump(dir);
        crate::net::java::extension_packets::install_from_dump(dir);
    }
    install_loaders(&config);

    let (entries, block_entity_types) = match &config.extractor_dump {
        Some(dir) => match from_dump(dir) {
            Ok(dumped) => dumped,
            Err(error) => {
                warn!(
                    "Could not load the Extractor dump at {}: {error}",
                    dir.display()
                );
                return;
            }
        },
        None => (from_hand_written(&config.blocks), Vec::new()),
    };

    if !block_entity_types.is_empty() {
        let count = block_entity_types.len();
        match block_entity_extension::install_types(block_entity_types) {
            Ok(()) => info!("Installed {count} extension block entity type(s)"),
            Err(error) => warn!("Could not install extension block entity types: {error}"),
        }
    }

    if entries.is_empty() {
        return;
    }

    let count = entries.len();
    match block_extension::install(entries) {
        Ok(()) => info!("Installed {count} extension block(s)"),
        Err(error) => warn!("Could not install the block extension: {error}"),
    }
}

/// The loaders `block_extension.json` names (`loaders`, else `loader`, else Fabric), with
/// `NeoForge`'s and Forge's server data when they are among them (fork, milestones 103, 111
/// and 115).
fn install_loaders(config: &BlockExtensionConfig) {
    use crate::net::java::loader::client_loader::{self, ClientLoader};
    let names: Vec<&str> = if config.loaders.is_empty() {
        vec![config.loader.as_deref().unwrap_or("fabric")]
    } else {
        config.loaders.iter().map(String::as_str).collect()
    };
    let mut fabric = false;
    let mut neoforge = false;
    let mut forge = false;
    for name in names {
        match name {
            "fabric" => fabric = true,
            "neoforge" => {
                if let Some(file) = &config.neoforge {
                    crate::net::java::loader::neoforge::install(
                        file,
                        config.extractor_dump.as_deref(),
                    );
                    neoforge = crate::net::java::loader::neoforge::active().is_some();
                } else {
                    warn!(
                        "block_extension.json: loader neoforge needs a `neoforge` file; not served"
                    );
                }
            }
            "forge" => {
                if let Some(file) = &config.forge {
                    crate::net::java::loader::forge::install(
                        file,
                        config.extractor_dump.as_deref(),
                    );
                    forge = crate::net::java::loader::forge::active().is_some();
                } else {
                    warn!("block_extension.json: loader forge needs a `forge` file; not served");
                }
            }
            other => warn!("block_extension.json: unknown loader {other}"),
        }
    }
    let mut packs = Vec::new();
    for (loader, names) in &config.loader_packs {
        let loader = match loader.as_str() {
            "fabric" => ClientLoader::Fabric,
            "neoforge" => ClientLoader::NeoForge,
            "forge" => ClientLoader::Forge,
            other => {
                warn!("block_extension.json: loader_packs names an unknown loader {other}");
                continue;
            }
        };
        packs.extend(names.iter().map(|pack| (pack.clone(), loader)));
    }
    client_loader::set_served(fabric, neoforge, forge, packs);
    if client_loader::detects() {
        let served: Vec<&str> = [
            (client_loader::serves_fabric(), "Fabric"),
            (client_loader::serves_neoforge(), "NeoForge"),
            (client_loader::serves_forge(), "Forge"),
        ]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect();
        info!(
            "Serving {} clients: each connection's loader is detected",
            served.join(" and ")
        );
    }
}

// ------------------------------------------------------------- Extractor dump

#[derive(Deserialize)]
struct DumpBlocks {
    shapes: Vec<DumpShape>,
    blocks: Vec<DumpBlock>,
    /// In raw-id order; vanilla names bare, any other namespace kept.
    #[serde(default)]
    block_entity_types: Vec<String>,
}

#[derive(Deserialize)]
struct DumpShape {
    min: [f64; 3],
    max: [f64; 3],
}

#[derive(Deserialize)]
struct DumpBlock {
    id: u16,
    name: String,
    slipperiness: f32,
    velocity_multiplier: f32,
    jump_velocity_multiplier: f32,
    #[serde(default)]
    bounce_restitution: f32,
    #[serde(default)]
    fall_distance_reduction: f32,
    hardness: f32,
    blast_resistance: f32,
    map_color: u8,
    item_id: u16,
    properties: Vec<i64>,
    /// Read wider than a state id (see [`past_state_ids`]).
    default_state_id: u32,
    states: Vec<DumpState>,
    #[serde(default)]
    loot_table: Option<String>,
}

#[derive(Deserialize)]
struct DumpState {
    /// Read wider than a state id: a set's states may run past 65,535 (see [`past_state_ids`]).
    id: u32,
    state_flags: u16,
    side_flags: u8,
    instrument: String,
    luminance: u8,
    piston_behavior: String,
    hardness: f32,
    opacity: u8,
    /// Index into the dump's `sound_types`; absent from dumps older than it.
    sound_type: Option<u8>,
    collision_shapes: Vec<u16>,
    outline_shapes: Vec<u16>,
    block_entity_type: Option<u16>,
}

#[derive(Deserialize)]
struct DumpProperty {
    hash_key: i64,
    serialized_name: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    values: Vec<String>,
    min: Option<i32>,
    max: Option<i32>,
}

/// Reads every non-vanilla block from an Extractor dump.
///
/// Ids are taken from the dump rather than assigned here: they are what a real
/// server with the same mods assigned, so they are what the client expects.
/// The dump's extension blocks, and its extension block entity types in
/// raw-id order.
fn from_dump(dir: &Path) -> Result<(Vec<ExtensionBlock>, Vec<&'static str>), String> {
    let read =
        |file: &str| fs::read_to_string(dir.join(file)).map_err(|error| format!("{file}: {error}"));
    let blocks: DumpBlocks = serde_json::from_str(&read("blocks.json")?)
        .map_err(|error| format!("blocks.json: {error}"))?;
    let properties: Vec<DumpProperty> = serde_json::from_str(&read("properties.json")?)
        .map_err(|error| format!("properties.json: {error}"))?;

    // `hash_key`s are only meaningful inside one dump: they link the two files
    // and differ between Extractor runs.
    let properties: BTreeMap<i64, &DumpProperty> =
        properties.iter().map(|p| (p.hash_key, p)).collect();

    install_shapes(&blocks.shapes)?;

    let mut entries = Vec::new();
    let mut past = Vec::new();
    for block in &blocks.blocks {
        // The Extractor writes vanilla names bare and keeps every other namespace.
        if !block.name.contains(':') {
            continue;
        }
        // States are numbered block after block: once one block's run past a 16-bit state
        // id, every later block is past it too.
        if !past.is_empty() || block.states.iter().any(|s| s.id > u32::from(u16::MAX)) {
            past.push((leak(&block.name), block.id));
            continue;
        }
        match extension_from_dump(block, &properties) {
            Ok(entry) => entries.push(entry),
            Err(error) => warn!("Block extension skipped {}: {error}", block.name),
        }
    }
    if let (Some(first), Some(last)) = (past.first(), past.last()) {
        warn!(
            "{} block(s) of the dump, {} to {}, have state ids past 65,535, which Pumpkin's \
             16-bit block states cannot hold: not installed (they stay in the registry sync \
             and the tags, so the client's ids are a real server's)",
            past.len(),
            first.0,
            last.0
        );
    }
    let _ = PAST_STATE_IDS.set(past);
    Ok((
        entries,
        block_entity_types_from_dump(&blocks.block_entity_types)?,
    ))
}

static PAST_STATE_IDS: OnceLock<Vec<(&'static str, u16)>> = OnceLock::new();

/// The dump's blocks whose states run past 65,535, with their raw ids, in raw-id order.
///
/// They are the last blocks of the registry (states are numbered block after block). Pumpkin's block
/// states are 16-bit, so these are not installed; Fabric's registry sync and the tags still
/// name them, at the ids a real server gives them (Create Fly's set: its last 33 blocks and
/// testmod's).
#[must_use]
pub fn past_state_ids() -> &'static [(&'static str, u16)] {
    PAST_STATE_IDS.get().map_or(&[], Vec::as_slice)
}

/// The types after the vanilla ones. The vanilla prefix must match the
/// generated list exactly, or every extension id would be off.
fn block_entity_types_from_dump(names: &[String]) -> Result<Vec<&'static str>, String> {
    let vanilla = BLOCK_ENTITY_TYPES.len();
    if names.is_empty() {
        return Ok(Vec::new());
    }
    if names.len() < vanilla || names[..vanilla] != BLOCK_ENTITY_TYPES[..] {
        return Err("blocks.json: block_entity_types does not start with the vanilla types".into());
    }
    Ok(names[vanilla..].iter().map(|name| leak(name)).collect())
}

fn extension_from_dump(
    block: &DumpBlock,
    properties: &BTreeMap<i64, &DumpProperty>,
) -> Result<ExtensionBlock, String> {
    let mut defs = Vec::with_capacity(block.properties.len());
    for hash in &block.properties {
        let property = properties
            .get(hash)
            .ok_or_else(|| format!("unknown property hash {hash}"))?;
        defs.push(PropertyDef {
            name: leak(&property.serialized_name),
            values: leak_values(property_values(property)?),
        });
    }

    let mut states = Vec::with_capacity(block.states.len());
    for state in &block.states {
        states.push(BlockState {
            id: u16::try_from(state.id)
                .ok()
                .and_then(BlockStateId::extended)
                .ok_or_else(|| format!("state id {} is inside the vanilla range", state.id))?,
            state_flags: state.state_flags,
            side_flags: state.side_flags,
            instrument: instrument(&state.instrument)
                .ok_or_else(|| format!("unknown instrument {}", state.instrument))?,
            luminance: state.luminance,
            piston_behavior: piston_behavior(&state.piston_behavior)
                .ok_or_else(|| format!("unknown piston behaviour {}", state.piston_behavior))?,
            hardness: state.hardness,
            collision_shapes: shape_indices(&state.collision_shapes)?,
            outline_shapes: shape_indices(&state.outline_shapes)?,
            opacity: state.opacity,
            sound_type: sound_type(state.sound_type),
            block_entity_type: state.block_entity_type.unwrap_or(u16::MAX),
        });
    }

    let default_index = block
        .states
        .iter()
        .position(|state| state.id == block.default_state_id)
        .ok_or("the default state is not among its states")?;
    let states: &'static [BlockState] = Box::leak(states.into_boxed_slice());
    let defs: &'static [PropertyDef] = Box::leak(defs.into_boxed_slice());

    let block = Box::leak(Box::new(Block {
        id: BlockId::extended(block.id)
            .ok_or_else(|| format!("block id {} is inside the vanilla range", block.id))?,
        name: leak(&block.name),
        hardness: block.hardness,
        blast_resistance: block.blast_resistance,
        map_color: block.map_color,
        slipperiness: block.slipperiness,
        velocity_multiplier: block.velocity_multiplier,
        jump_velocity_multiplier: block.jump_velocity_multiplier,
        bounce_restitution: block.bounce_restitution,
        fall_distance_reduction: block.fall_distance_reduction,
        item_id: block.item_id,
        default_state: &states[default_index],
        states,
        property_slots: block_extension::property_slots(defs),
        // Not in the dump; Pumpkin's codegen takes them from elsewhere.
        flammable: None,
        experience: None,
        loot_table: block.loot_table.as_deref().map(leak),
    }));

    Ok(ExtensionBlock {
        block,
        properties: defs,
    })
}

/// Values in the order Minecraft enumerates them, which is the order states
/// are built in. Booleans are `true` first.
fn property_values(property: &DumpProperty) -> Result<Vec<String>, String> {
    match property.kind.as_str() {
        "boolean" => Ok(vec!["true".to_owned(), "false".to_owned()]),
        "enum" => Ok(property.values.clone()),
        "int" => match (property.min, property.max) {
            (Some(min), Some(max)) => Ok((min..=max).map(|v| v.to_string()).collect()),
            _ => Err(format!(
                "int property {} has no range",
                property.serialized_name
            )),
        },
        other => Err(format!(
            "property {} has unknown type {other}",
            property.serialized_name
        )),
    }
}

/// Where each of the dump's shapes sits in Pumpkin's table, set by
/// [`install_shapes`].
static SHAPE_INDICES: OnceLock<Vec<u16>> = OnceLock::new();

/// Installs the dump's shapes that Pumpkin's generated table lacks.
///
/// Both tables list boxes without repeats, but the Extractor may have grown
/// its vanilla list since Pumpkin's table was generated, so boxes are matched
/// by value: one Pumpkin has keeps its index, any other is appended after the
/// generated table. Shapes are server-side only; no client sees the indices.
fn install_shapes(shapes: &[DumpShape]) -> Result<(), String> {
    let key = |min: [f64; 3], max: [f64; 3]| {
        min.into_iter()
            .chain(max)
            .map(f64::to_bits)
            .collect::<Vec<_>>()
    };
    let ours: HashMap<Vec<u64>, usize> = COLLISION_SHAPES
        .iter()
        .enumerate()
        .map(|(index, b)| {
            (
                key([b.min.x, b.min.y, b.min.z], [b.max.x, b.max.y, b.max.z]),
                index,
            )
        })
        .collect();
    let mut extra = Vec::new();
    let mut indices = Vec::with_capacity(shapes.len());
    for dump in shapes {
        let index = ours
            .get(&key(dump.min, dump.max))
            .copied()
            .unwrap_or_else(|| {
                let [x, y, z] = dump.min;
                let [x2, y2, z2] = dump.max;
                extra.push(BoundingBox::new(
                    Vector3::new(x, y, z),
                    Vector3::new(x2, y2, z2),
                ));
                COLLISION_SHAPES.len() + extra.len() - 1
            });
        indices.push(u16::try_from(index).map_err(|_| "blocks.json: too many shapes")?);
    }
    SHAPE_INDICES
        .set(indices)
        .map_err(|_| "extension shapes are already installed")?;
    if extra.is_empty() {
        return Ok(());
    }
    let count = extra.len();
    block_extension::install_shapes(extra).map_err(|error| error.to_string())?;
    info!("Installed {count} extension shape(s)");
    Ok(())
}

/// Maps dump shape indices to the installed shape table, vanilla plus the
/// dump's own boxes (see [`install_shapes`]).
fn shape_indices(indices: &[u16]) -> Result<&'static [u16], String> {
    let table = SHAPE_INDICES.get().map_or(&[][..], Vec::as_slice);
    let mapped = indices
        .iter()
        .map(|&index| {
            table
                .get(usize::from(index))
                .copied()
                .ok_or_else(|| format!("shape {index} is not in the dump's shape table"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Box::leak(mapped.into_boxed_slice()))
}

fn instrument(name: &str) -> Option<NoteblockInstrument> {
    (0..NoteblockInstrument::variant_count())
        .map(NoteblockInstrument::from_index)
        .find(|instrument| instrument.to_value() == name)
}

/// Same aliases as the codegen accepts.
fn piston_behavior(name: &str) -> Option<PistonBehavior> {
    Some(match name {
        "NORMAL" | "PUSH_PULL" => PistonBehavior::Normal,
        "DESTROY" | "POPPED" => PistonBehavior::Destroy,
        "BLOCK" => PistonBehavior::Block,
        "IGNORE" | "IMMOVEABLE" => PistonBehavior::Ignore,
        "PUSH_ONLY" | "PUSH" => PistonBehavior::PushOnly,
        _ => return None,
    })
}

fn leak(text: &str) -> &'static str {
    Box::leak(text.to_owned().into_boxed_str())
}

fn leak_values(values: Vec<String>) -> &'static [&'static str] {
    let values: Vec<&'static str> = values
        .into_iter()
        .map(|v| &*Box::leak(v.into_boxed_str()))
        .collect();
    Box::leak(values.into_boxed_slice())
}

// --------------------------------------------------------- hand-written path

fn from_hand_written(entries: &[HandWrittenBlock]) -> Vec<ExtensionBlock> {
    let mut blocks = Vec::with_capacity(entries.len());
    let mut next_block_id = BlockId::COUNT;
    let mut next_state_id = BlockStateId::COUNT;

    for entry in entries {
        let Some(template) = Block::from_name(&entry.like) else {
            warn!(
                "Block extension skipped {}: no block is named {}",
                entry.name, entry.like
            );
            continue;
        };

        let Some(block_id) = BlockId::extended(next_block_id) else {
            warn!("Block extension skipped {}: raw ids exhausted", entry.name);
            continue;
        };

        let Some(block) = copy_of(&entry.name, template, block_id, next_state_id) else {
            warn!("Block extension skipped {}: could not be built", entry.name);
            continue;
        };

        let Some(states) = u16::try_from(block.states.len())
            .ok()
            .and_then(|len| next_state_id.checked_add(len))
        else {
            warn!(
                "Block extension skipped {}: state ids exhausted",
                entry.name
            );
            continue;
        };

        next_state_id = states;
        next_block_id = next_block_id.saturating_add(1);
        // A copied block has no properties of its own: `like` only makes sense
        // for single-state templates.
        blocks.push(ExtensionBlock {
            block,
            properties: &[],
        });
    }

    blocks
}

/// Builds a `'static` block copying `template`'s physical state under a new name
/// and a new id range.
/// A dumped sound type index. Sound types are numbered in block order, so a
/// mod block's vanilla sound type has vanilla's index; a mod's own sound type
/// lies past the generated table and falls back to `STONE` (index 0), vanilla's
/// default, as does a dump without sound types.
fn sound_type(index: Option<u8>) -> u8 {
    index
        .filter(|&index| usize::from(index) < SOUND_TYPES.len())
        .unwrap_or(0)
}

fn copy_of(
    name: &str,
    template: &'static Block,
    block_id: BlockId,
    first_state_id: u16,
) -> Option<&'static Block> {
    // Without the template's properties the copy could not address several
    // states, so only single-state templates are accepted.
    if template.states.len() != 1 {
        warn!(
            "Block extension {name}: `like` needs a single-state block, and {} has {}",
            template.name,
            template.states.len()
        );
        return None;
    }

    let state = template.default_state;
    let states: &'static [BlockState] = Box::leak(Box::new([BlockState {
        id: BlockStateId::extended(first_state_id)?,
        state_flags: state.state_flags,
        side_flags: state.side_flags,
        instrument: state.instrument,
        luminance: state.luminance,
        piston_behavior: state.piston_behavior.clone(),
        hardness: state.hardness,
        collision_shapes: state.collision_shapes,
        outline_shapes: state.outline_shapes,
        opacity: state.opacity,
        sound_type: state.sound_type,
        // Never copied: claiming the template's block entity type would make
        // the server expect NBT this block does not carry.
        block_entity_type: u16::MAX,
    }]));

    Some(Box::leak(Box::new(Block {
        id: block_id,
        name: leak(name),
        hardness: template.hardness,
        blast_resistance: template.blast_resistance,
        map_color: template.map_color,
        slipperiness: template.slipperiness,
        velocity_multiplier: template.velocity_multiplier,
        jump_velocity_multiplier: template.jump_velocity_multiplier,
        bounce_restitution: template.bounce_restitution,
        fall_distance_reduction: template.fall_distance_reduction,
        // No item form: the item registry is not synchronised, so an item id here
        // would mean nothing to the client.
        item_id: 0,
        default_state: &states[0],
        states,
        // A single state: no properties.
        property_slots: &[],
        // Left off rather than copied: a fixture block has no business burning,
        // dropping experience or loot.
        flammable: None,
        experience: None,
        loot_table: None,
    })))
}
