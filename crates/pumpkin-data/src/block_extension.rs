//! Runtime extension of the generated block registry.
//!
//! The vanilla block set is generated at build time into
//! `generated/block.rs` and cannot change. This module holds blocks contributed
//! at startup, whose raw ids continue the vanilla range, so lookups can resolve
//! ids the generated tables know nothing about.
//!
//! The extension is installed once, before the server accepts connections, and
//! is read-only afterwards. Reads are therefore lock-free, and the id lookups
//! (`Block::from_id`, `BlockId::from_state_id`, `BlockState::from_id`) stay
//! `const fn`: vanilla ids never leave the generated tables, and only ids past
//! them reach the cold fallbacks here.

use std::collections::BTreeMap;
use std::fmt;
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, Ordering};

use pumpkin_util::math::boundingbox::BoundingBox;

use crate::block_properties::{BlockProperties, COLLISION_SHAPES, Property, PropertyKey};
use crate::blocks::PropertySlot;
use crate::{Block, BlockId, BlockState, BlockStateId};

/// Why [`install`] rejected an extension.
#[derive(Debug)]
pub enum InstallError {
    /// An extension is already installed.
    AlreadyInstalled,
    /// Extension shapes are already installed.
    ShapesAlreadyInstalled,
    /// Raw block ids must continue the vanilla range without gaps.
    BlockIdNotContiguous { expected: u16, found: u16 },
    /// Block state ids must continue the vanilla range without gaps.
    StateIdNotContiguous { expected: u16, found: u16 },
    /// A block declares no states, so it has no default to serialize.
    NoStates { name: &'static str },
    /// The name is already taken, either by vanilla or earlier in this batch.
    DuplicateName { name: &'static str },
    /// Raw ids would exceed what `u16` can carry.
    TooMany,
    /// The product of the property value counts is not the number of states.
    PropertyLayout {
        name: &'static str,
        expected_states: usize,
        found_states: usize,
    },
    /// Properties must come in Minecraft's order, sorted by name, without repeats.
    PropertiesNotSorted { name: &'static str },
    /// `Block::property_slots` does not describe the block's properties; build
    /// them with [`property_slots`].
    PropertySlots { name: &'static str },
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyInstalled => write!(f, "a block extension is already installed"),
            Self::ShapesAlreadyInstalled => write!(f, "extension shapes are already installed"),
            Self::BlockIdNotContiguous { expected, found } => {
                write!(f, "expected block id {expected}, found {found}")
            }
            Self::StateIdNotContiguous { expected, found } => {
                write!(f, "expected block state id {expected}, found {found}")
            }
            Self::NoStates { name } => write!(f, "block {name} declares no states"),
            Self::DuplicateName { name } => write!(f, "block name {name} is already registered"),
            Self::TooMany => write!(f, "too many blocks to address with a u16 id"),
            Self::PropertyLayout {
                name,
                expected_states,
                found_states,
            } => write!(
                f,
                "block {name} has {found_states} states but its properties describe {expected_states}"
            ),
            Self::PropertiesNotSorted { name } => {
                write!(f, "properties of block {name} are not sorted by name")
            }
            Self::PropertySlots { name } => {
                write!(f, "property slots of block {name} do not match its properties")
            }
        }
    }
}

impl std::error::Error for InstallError {}

/// One block-state property: its name and its values, in Minecraft's order.
#[derive(Debug)]
pub struct PropertyDef {
    pub name: &'static str,
    pub values: &'static [&'static str],
}

/// The [`PropertySlot`]s of a block whose states span `properties`, for its
/// `Block::property_slots`. Leaked: build them once per block.
///
/// A vanilla name keeps its typed key, and each value vanilla knows under that
/// name its typed `Property`, so code written for vanilla properties (rotation,
/// mirroring, waterlogging, the debug stick) works on extension blocks; any
/// other name or value is a `Property::Extension`.
#[must_use]
pub fn property_slots(properties: &'static [PropertyDef]) -> &'static [PropertySlot] {
    let slots: Vec<PropertySlot> = properties
        .iter()
        .zip(strides(properties))
        .map(|(def, stride)| {
            let key = PropertyKey::from_str(def.name);
            let values: Vec<Property> = def
                .values
                .iter()
                .map(|&value| {
                    key.and_then(|key| Property::from_key_value_str(key, value))
                        .unwrap_or(Property::Extension {
                            key: def.name,
                            value,
                        })
                })
                .collect();
            PropertySlot {
                key: key.unwrap_or(PropertyKey::Extension(def.name)),
                stride,
                values: Box::leak(values.into_boxed_slice()),
            }
        })
        .collect();
    Box::leak(slots.into_boxed_slice())
}

/// The state stride of each property, the last one varying fastest.
fn strides(properties: &[PropertyDef]) -> Vec<u16> {
    let mut strides = vec![1u16; properties.len()];
    let mut stride = 1u16;
    for (slot, def) in strides.iter_mut().zip(properties).rev() {
        *slot = stride;
        stride = stride.saturating_mul(u16::try_from(def.values.len()).unwrap_or(u16::MAX));
    }
    strides
}

fn slots_match(slots: &[PropertySlot], properties: &[PropertyDef]) -> bool {
    slots.len() == properties.len()
        && slots
            .iter()
            .zip(properties)
            .zip(strides(properties))
            .all(|((slot, def), stride)| {
                slot.key.to_str() == def.name
                    && slot.stride == stride
                    && slot.values.len() == def.values.len()
                    && slot
                        .values
                        .iter()
                        .zip(def.values)
                        .all(|(value, name)| value.value_str() == *name)
            })
}

/// A block contributed to the extension, with the properties its states span.
pub struct ExtensionBlock {
    /// Its `property_slots` must be [`property_slots`] of `properties`.
    pub block: &'static Block,
    /// Sorted by name — the order Minecraft's `StateDefinition` uses — so that
    /// states are their cartesian product with the last property varying
    /// fastest. Empty for a block with a single state.
    pub properties: &'static [PropertyDef],
}

struct Extension {
    /// Indexed by `raw_id - BlockId::COUNT`.
    blocks: Vec<&'static Block>,
    /// Same indexing as `blocks`.
    properties: Vec<&'static [PropertyDef]>,
    /// Indexed by `state_id - BlockStateId::COUNT`.
    states: Vec<&'static BlockState>,
    /// Owning block for each extended state, same indexing as `states`.
    owners: Vec<BlockId>,
    by_name: BTreeMap<&'static str, &'static Block>,
    /// Blocks placed by an item, sorted by that item's raw id.
    by_item: Vec<(u16, &'static Block)>,
}

/// A write-once slot, like `OnceLock`, that `const fn` lookups can also read.
struct ExtensionCell(AtomicPtr<Extension>);

impl ExtensionCell {
    fn get(&self) -> Option<&'static Extension> {
        // SAFETY: the pointer is null or comes from a leaked `Box` set once by
        // `set`, never freed nor replaced.
        unsafe { self.0.load(Ordering::Acquire).as_ref() }
    }

    /// Reads the slot without synchronising, which `const fn` requires.
    ///
    /// Only the lookups of ids past the generated tables use this. Such an id
    /// is only resolvable after `install`, which runs once at startup before
    /// anything looks one up, and the pointer is never written again; reading
    /// it plainly then races with nothing.
    const fn get_unsynchronized(&'static self) -> Option<&'static Extension> {
        // SAFETY: see above; the pointer is null or a leaked `Box`.
        unsafe { (*self.0.as_ptr()).as_ref() }
    }

    fn set(&self, extension: Extension) -> Result<(), Extension> {
        let new = Box::into_raw(Box::new(extension));
        match self
            .0
            .compare_exchange(ptr::null_mut(), new, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => Ok(()),
            // SAFETY: `new` was not published, so this is its only owner.
            Err(_) => Err(*unsafe { Box::from_raw(new) }),
        }
    }
}

static EXTENSION: ExtensionCell = ExtensionCell(AtomicPtr::new(ptr::null_mut()));

/// Installs the runtime block extension.
///
/// Every block must already be leaked to `'static`, carry a raw id continuing
/// the vanilla range, and own states whose ids continue the vanilla state range.
/// Both sequences must be gapless and in ascending order, because lookups index
/// into them directly.
///
/// # Errors
///
/// Returns [`InstallError`] when an id is out of sequence, a name collides, a
/// block's properties do not describe its states, or an extension is already
/// installed. Nothing is installed on error.
pub fn install(entries: Vec<ExtensionBlock>) -> Result<(), InstallError> {
    if EXTENSION.get().is_some() {
        return Err(InstallError::AlreadyInstalled);
    }

    let mut blocks = Vec::with_capacity(entries.len());
    let mut properties = Vec::with_capacity(entries.len());
    let mut states = Vec::new();
    let mut owners = Vec::new();
    let mut by_name = BTreeMap::new();
    let mut by_item = BTreeMap::new();

    let mut next_block_id = BlockId::COUNT;
    let mut next_state_id = BlockStateId::COUNT;

    for entry in entries {
        let block = entry.block;
        let raw = block.id.as_u16();
        if raw != next_block_id {
            return Err(InstallError::BlockIdNotContiguous {
                expected: next_block_id,
                found: raw,
            });
        }

        if block.states.is_empty() {
            return Err(InstallError::NoStates { name: block.name });
        }

        if !entry
            .properties
            .windows(2)
            .all(|pair| pair[0].name < pair[1].name)
        {
            return Err(InstallError::PropertiesNotSorted { name: block.name });
        }
        let expected_states = entry
            .properties
            .iter()
            .map(|def| def.values.len())
            .product::<usize>();
        if expected_states != block.states.len() {
            return Err(InstallError::PropertyLayout {
                name: block.name,
                expected_states,
                found_states: block.states.len(),
            });
        }

        if !slots_match(block.property_slots, entry.properties) {
            return Err(InstallError::PropertySlots { name: block.name });
        }

        for state in block.states {
            let state_raw = state.id.as_u16();
            if state_raw != next_state_id {
                return Err(InstallError::StateIdNotContiguous {
                    expected: next_state_id,
                    found: state_raw,
                });
            }
            states.push(state);
            owners.push(block.id);
            next_state_id = next_state_id.checked_add(1).ok_or(InstallError::TooMany)?;
        }

        // `Block::from_name` can only see vanilla here, because the extension is
        // not installed yet. A collision would otherwise be silent: the
        // generated map is consulted first and the extension never reached.
        if Block::from_name(block.name).is_some() || by_name.insert(block.name, block).is_some() {
            return Err(InstallError::DuplicateName { name: block.name });
        }

        // Item 0 is air: the block has no item of its own.
        if block.item_id != 0 {
            by_item.insert(block.item_id, block);
        }

        blocks.push(block);
        properties.push(entry.properties);

        next_block_id = next_block_id.checked_add(1).ok_or(InstallError::TooMany)?;
    }

    let extension = Extension {
        blocks,
        properties,
        states,
        owners,
        by_name,
        by_item: by_item.into_iter().collect(),
    };

    EXTENSION
        .set(extension)
        .map_err(|_| InstallError::AlreadyInstalled)
}

/// Total number of blocks, vanilla plus extension.
#[must_use]
pub fn block_count() -> u16 {
    let extra = EXTENSION.get().map_or(0, |e| e.blocks.len());
    // `install` rejects anything that would not fit.
    BlockId::COUNT.saturating_add(extra.try_into().unwrap_or(u16::MAX))
}

/// Total number of block states, vanilla plus extension.
#[must_use]
pub fn state_count() -> u16 {
    let extra = EXTENSION.get().map_or(0, |e| e.states.len());
    BlockStateId::COUNT.saturating_add(extra.try_into().unwrap_or(u16::MAX))
}

// Off the vanilla hot path: only ids past the generated range get here.
#[cold]
#[inline(never)]
pub(crate) const fn block_by_raw_id(raw: u16) -> Option<&'static Block> {
    let (Some(index), Some(extension)) = (
        raw.checked_sub(BlockId::COUNT),
        EXTENSION.get_unsynchronized(),
    ) else {
        return None;
    };
    let blocks = extension.blocks.as_slice();
    if (index as usize) < blocks.len() {
        Some(blocks[index as usize])
    } else {
        None
    }
}

#[inline]
pub(crate) fn block_by_name(name: &str) -> Option<&'static Block> {
    EXTENSION
        .get()
        .and_then(|extension| extension.by_name.get(name).copied())
        .or_else(|| block_by_alias(name))
}

/// Block ids that name another block (vanilla's `MappedRegistry.addAlias`), by full id.
static ALIASES: std::sync::RwLock<BTreeMap<String, String>> =
    std::sync::RwLock::new(BTreeMap::new());

/// Makes the block id `from` (`namespace:path`) name the block `to`, as vanilla's
/// `Registry.addAlias` does for a renamed block: a lookup by name that finds no block `from`
/// finds `to`. A mod's old names keep working in data written before the rename (its
/// datapack files, structure templates, saved chunks).
pub fn add_alias(from: &str, to: &str) {
    if let Ok(mut aliases) = ALIASES.write() {
        aliases.insert(from.to_string(), to.to_string());
    }
}

/// Every block alias (`from`, `to`), sorted by `from`: what a registry sync that carries
/// aliases (`NeoForge`'s frozen snapshots) lists.
#[must_use]
pub fn aliases() -> Vec<(String, String)> {
    ALIASES.read().map_or_else(
        |_| Vec::new(),
        |aliases| aliases.iter().map(|(f, t)| (f.clone(), t.clone())).collect(),
    )
}

// Off the vanilla path: only names no block has get here.
#[cold]
#[inline(never)]
fn block_by_alias(name: &str) -> Option<&'static Block> {
    let full = if name.contains(':') {
        std::borrow::Cow::Borrowed(name)
    } else {
        std::borrow::Cow::Owned(format!("minecraft:{name}"))
    };
    let target = ALIASES.read().ok()?.get(full.as_ref())?.clone();
    if target == full.as_ref() {
        return None;
    }
    Block::from_name(&target)
}

// Off the vanilla path: only item ids with no vanilla block get here.
#[cold]
#[inline(never)]
pub(crate) const fn block_by_item_id(item_id: u16) -> Option<&'static Block> {
    let Some(extension) = EXTENSION.get_unsynchronized() else {
        return None;
    };
    let by_item = extension.by_item.as_slice();
    let (mut low, mut high) = (0, by_item.len());
    while low < high {
        let mid = low + (high - low) / 2;
        let (id, block) = by_item[mid];
        if id == item_id {
            return Some(block);
        }
        if id < item_id {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    None
}

// Off the vanilla hot path: only ids past the generated range get here.
#[cold]
#[inline(never)]
pub(crate) const fn owner_of_state_id(raw: u16) -> Option<BlockId> {
    let (Some(index), Some(extension)) = (
        raw.checked_sub(BlockStateId::COUNT),
        EXTENSION.get_unsynchronized(),
    ) else {
        return None;
    };
    let owners = extension.owners.as_slice();
    if (index as usize) < owners.len() {
        Some(owners[index as usize])
    } else {
        None
    }
}

// Off the vanilla hot path: only ids past the generated range get here.
#[cold]
#[inline(never)]
pub(crate) const fn state_by_state_id(raw: u16) -> Option<&'static BlockState> {
    let (Some(index), Some(extension)) = (
        raw.checked_sub(BlockStateId::COUNT),
        EXTENSION.get_unsynchronized(),
    ) else {
        return None;
    };
    let states = extension.states.as_slice();
    if (index as usize) < states.len() {
        Some(states[index as usize])
    } else {
        None
    }
}

fn properties_of_block(block: &Block) -> Option<&'static [PropertyDef]> {
    let index = usize::from(block.id.as_u16().checked_sub(BlockId::COUNT)?);
    EXTENSION.get()?.properties.get(index).copied()
}

/// Properties of an extension block, computed at runtime.
///
/// Vanilla blocks get a generated type per property layout. Extension blocks
/// cannot, so this one carries the block's property slots with it and keeps the
/// state's index within its block, from which every value can be decoded.
pub struct ExtensionProperties {
    slots: &'static [PropertySlot],
    index: u16,
}

impl ExtensionProperties {
    const fn value_index(&self, slot: &PropertySlot) -> u16 {
        self.index / slot.stride % slot.count()
    }
}

impl BlockProperties for ExtensionProperties {
    fn to_index(&self) -> u16 {
        self.index
    }

    /// Without a block there is no layout to decode against, so the result
    /// only round-trips through [`Self::to_index`] and [`Self::to_state_id`].
    fn from_index(index: u16) -> Self {
        Self { slots: &[], index }
    }

    fn handles_block_id(id: BlockId) -> bool {
        block_by_raw_id(id.as_u16()).is_some()
    }

    fn to_state_id(&self, block: &Block) -> BlockStateId {
        block
            .states
            .get(usize::from(self.index))
            .map_or(block.default_state.id, |state| state.id)
    }

    fn from_state_id(id: BlockStateId, block: &Block) -> Self {
        let index = block
            .states
            .first()
            .and_then(|first| id.as_u16().checked_sub(first.id.as_u16()))
            .filter(|index| usize::from(*index) < block.states.len())
            .unwrap_or(0);
        // Extension blocks are leaked, and only they get here.
        let slots = block_by_raw_id(block.id.as_u16()).map_or(&[][..], |b| b.property_slots);
        Self { slots, index }
    }

    fn default(block: &Block) -> Self {
        Self::from_state_id(block.default_state.id, block)
    }

    /// The values `Block::property_values` gives for the same state.
    fn to_props(&self) -> Vec<Property> {
        self.slots
            .iter()
            .map(|slot| slot.values[usize::from(self.value_index(slot))])
            .collect()
    }

    /// Starts from the default state and applies each recognised property,
    /// matched by name and value string whichever variant carries it. Unknown
    /// ones are ignored, as the generated types do; validating them is the
    /// caller's job.
    fn from_props(props: &[Property], block: &Block) -> Self {
        let mut properties = Self::default(block);
        for prop in props {
            let (name, value) = (prop.key_str(), prop.value_str());
            let Some(slot) = properties.slots.iter().find(|slot| slot.key.to_str() == name) else {
                continue;
            };
            let Some(new) = slot.values.iter().position(|v| v.value_str() == value) else {
                continue;
            };
            let current = properties.value_index(slot);
            // `new < count`, so the index stays inside the block's states.
            properties.index =
                properties.index - current * slot.stride + new as u16 * slot.stride;
        }
        properties
    }
}

/// The generated `Block::properties` falls back here for blocks it does not know.
pub(crate) fn properties_of(
    block: &Block,
    state: BlockStateId,
) -> Option<Box<dyn BlockProperties>> {
    properties_of_block(block)?;
    Some(Box::new(ExtensionProperties::from_state_id(state, block)))
}

/// The generated `Block::from_properties` falls back here for blocks it does not know.
pub(crate) fn properties_from(
    block: &Block,
    props: &[Property],
) -> Option<Box<dyn BlockProperties>> {
    properties_of_block(block)?;
    Some(Box::new(ExtensionProperties::from_props(props, block)))
}

/// The generated `Property::from_str_pair` falls back here for a pair no
/// vanilla block has: a `Property::Extension` if an installed extension block
/// declares that name with that value. Off the vanilla path — only reached once
/// vanilla parsing failed.
pub(crate) fn extension_property(key: &str, value: &str) -> Option<Property> {
    EXTENSION
        .get()?
        .properties
        .iter()
        .flat_map(|defs| defs.iter())
        .filter(|def| def.name == key)
        .find_map(|def| {
            let value = def.values.iter().find(|v| **v == value)?;
            Some(Property::Extension {
                key: def.name,
                value,
            })
        })
}

/// Boxes appended to the generated shape table, indexed by
/// `shape_index - COLLISION_SHAPES.len()`.
static SHAPES: OnceLock<Vec<BoundingBox>> = OnceLock::new();

/// Installs the boxes extension blocks use and vanilla has nowhere.
///
/// Their indices continue the generated table, as the Extractor numbers them:
/// boxes in registry order, deduplicated, so vanilla's come first and keep
/// their indices. A block state's shape indices may then point past the
/// vanilla table. Install before any such state is read.
///
/// # Errors
///
/// Returns [`InstallError::ShapesAlreadyInstalled`] if called twice.
pub fn install_shapes(shapes: Vec<BoundingBox>) -> Result<(), InstallError> {
    SHAPES
        .set(shapes)
        .map_err(|_| InstallError::ShapesAlreadyInstalled)
}

/// Total number of shapes, vanilla plus extension.
#[must_use]
pub fn shape_count() -> usize {
    COLLISION_SHAPES.len() + SHAPES.get().map_or(0, Vec::len)
}

/// The box at a shape index, vanilla or extension.
#[inline]
pub(crate) fn shape(index: u16) -> Option<BoundingBox> {
    match COLLISION_SHAPES.get(usize::from(index)) {
        Some(shape) => Some(*shape),
        None => extension_shape(index),
    }
}

// Off the vanilla hot path: only indices past the generated table get here.
#[cold]
#[inline(never)]
fn extension_shape(index: u16) -> Option<BoundingBox> {
    let index = usize::from(index).checked_sub(COLLISION_SHAPES.len())?;
    SHAPES.get()?.get(index).copied()
}

#[cfg(test)]
mod tests {
    use super::{ExtensionBlock, PropertyDef, block_count, install, state_count};
    use crate::block_properties::{Property, PropertyKey};
    use crate::block_properties::NoteblockInstrument;
    use crate::block_state::PistonBehavior;
    use crate::{Block, BlockId, BlockState, BlockStateId};

    const MARKER: &str = "pumpkinverse_test:marker";
    const LAMP: &str = "pumpkinverse_test:lamp";
    const DIAL: &str = "pumpkinverse_test:dial";

    /// A property no vanilla block has, name and values alike.
    static DIAL_PROPERTIES: [PropertyDef; 1] = [PropertyDef {
        name: "colour",
        values: &["red", "blue"],
    }];

    /// The lamp from `testmod`, laid out as Minecraft's `StateDefinition` does:
    /// properties sorted by name, booleans as `[true, false]`.
    static LAMP_PROPERTIES: [PropertyDef; 2] = [
        PropertyDef {
            name: "facing",
            values: &["north", "south", "west", "east"],
        },
        PropertyDef {
            name: "lit",
            values: &["true", "false"],
        },
    ];

    fn leak_block(
        name: &'static str,
        id: BlockId,
        first_state: u16,
        states: u16,
        default: usize,
        properties: &'static [PropertyDef],
    ) -> &'static Block {
        let states: &'static [BlockState] = Box::leak(
            (0..states)
                .map(|offset| BlockState {
                    id: BlockStateId::extended(first_state + offset).unwrap_or(BlockStateId::AIR),
                    state_flags: 0,
                    side_flags: 0,
                    instrument: NoteblockInstrument::Harp,
                    luminance: 0,
                    piston_behavior: PistonBehavior::Normal,
                    hardness: 1.0,
                    collision_shapes: &[],
                    outline_shapes: &[],
                    opacity: 0,
                    sound_type: 0,
                    block_entity_type: u16::MAX,
                })
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        Box::leak(Box::new(Block {
            id,
            name,
            hardness: 1.0,
            blast_resistance: 1.0,
            map_color: 0,
            slipperiness: 0.6,
            velocity_multiplier: 1.0,
            jump_velocity_multiplier: 1.0,
            bounce_restitution: 0.0,
            fall_distance_reduction: 0.0,
            item_id: 0,
            default_state: &states[default],
            states,
            property_slots: super::property_slots(properties),
            flammable: None,
            experience: None,
            loot_table: None,
        }))
    }

    /// There is deliberately one test here. `install` writes a process-wide
    /// slot, so a second installing test would pass or fail depending on
    /// thread order.
    #[test]
    fn resolves_ids_and_properties_beyond_the_vanilla_range() {
        let vanilla_blocks = BlockId::COUNT;
        let vanilla_states = BlockStateId::COUNT;

        let marker_id = BlockId::extended(vanilla_blocks).unwrap_or(BlockId::AIR);
        let lamp_id = BlockId::extended(vanilla_blocks + 1).unwrap_or(BlockId::AIR);
        let marker_state = BlockStateId::extended(vanilla_states).unwrap_or(BlockStateId::AIR);
        let lamp_first = vanilla_states + 1;

        let marker = leak_block(MARKER, marker_id, vanilla_states, 1, 0, &[]);
        // The Extractor reports the lamp's default as its second state:
        // facing=north, lit=false.
        let lamp = leak_block(LAMP, lamp_id, lamp_first, 8, 1, &LAMP_PROPERTIES);
        let dial_id = BlockId::extended(vanilla_blocks + 2).unwrap_or(BlockId::AIR);
        let dial_first = lamp_first + 8;
        let dial = leak_block(DIAL, dial_id, dial_first, 2, 0, &DIAL_PROPERTIES);

        let installed = install(vec![
            ExtensionBlock {
                block: marker,
                properties: &[],
            },
            ExtensionBlock {
                block: lamp,
                properties: &LAMP_PROPERTIES,
            },
            ExtensionBlock {
                block: dial,
                properties: &DIAL_PROPERTIES,
            },
        ]);
        assert!(installed.is_ok(), "install rejected the blocks");

        assert_eq!(block_count(), vanilla_blocks + 3);
        assert_eq!(state_count(), vanilla_states + 11);

        // Every lookup path reaches the extension.
        assert_eq!(Block::from_name(MARKER).map(|b| b.name), Some(MARKER));
        assert_eq!(
            Block::from_registry_key(MARKER).map(|b| b.name),
            Some(MARKER)
        );
        assert_eq!(Block::from_id(marker_id).name, MARKER);
        assert_eq!(Block::from_state_id(marker_state).name, MARKER);
        assert_eq!(BlockState::from_id(marker_state).id, marker_state);
        assert_eq!(BlockId::from_state_id(marker_state), marker_id);

        // Vanilla still resolves through the generated tables.
        assert_eq!(Block::from_name("stone").map(|b| b.name), Some("stone"));
        assert_eq!(Block::from_id(BlockId::AIR).name, Block::AIR.name);
        assert_eq!(BlockId::from_state_id(BlockStateId::AIR), BlockId::AIR);

        // An id the extension does not declare falls back instead of indexing
        // out of bounds, which is what the removed `assert_unchecked` risked.
        let unknown = BlockId::extended(vanilla_blocks + 3).unwrap_or(BlockId::AIR);
        assert_eq!(Block::from_id(unknown).name, Block::AIR.name);

        // Properties go through the generated dispatch and fall back to the
        // extension. Expected ids are the Extractor's, from a real server:
        // the lamp spans 35724..=35731, last property varying fastest.
        let pairs_of = |props: Vec<Property>| -> Vec<(&str, &str)> {
            props.iter().map(|p| (p.key_str(), p.value_str())).collect()
        };
        let props = |offset: u16| {
            let id = BlockStateId::extended(lamp_first + offset).unwrap_or(BlockStateId::AIR);
            lamp.properties(id).map(|p| pairs_of(p.to_props()))
        };
        assert_eq!(props(0), Some(vec![("facing", "north"), ("lit", "true")]));
        assert_eq!(props(1), Some(vec![("facing", "north"), ("lit", "false")]));
        assert_eq!(props(6), Some(vec![("facing", "east"), ("lit", "true")]));
        assert_eq!(props(7), Some(vec![("facing", "east"), ("lit", "false")]));

        // Vanilla names and values come out typed, so vanilla tools apply.
        let typed = lamp.properties(lamp.default_state.id).map(|p| p.to_props());
        assert_eq!(
            typed.and_then(|props| props.first().map(|p| p.key())),
            Some(PropertyKey::Facing)
        );

        // Strings reach the lamp the way callers parse them, through
        // `Property::from_str_pair`; a pair no block declares parses to nothing.
        assert_eq!(Property::from_str_pair("colour", "green"), None);
        let state_of = |pairs: &[(&str, &str)]| {
            let props: Vec<Property> = pairs
                .iter()
                .filter_map(|(key, value)| Property::from_str_pair(key, value))
                .collect();
            lamp.from_properties(&props).to_state_id(lamp).as_u16()
        };
        assert_eq!(
            state_of(&[("facing", "east"), ("lit", "true")]),
            lamp_first + 6
        );
        assert_eq!(state_of(&[("facing", "south")]), lamp_first + 3);
        assert_eq!(state_of(&[]), lamp_first + 1);
        // Unknown names and values are ignored, leaving the default in place.
        assert_eq!(
            state_of(&[("facing", "up"), ("colour", "red")]),
            lamp_first + 1
        );

        // Every state round-trips through its properties.
        for offset in 0..8 {
            let id = BlockStateId::extended(lamp_first + offset).unwrap_or(BlockStateId::AIR);
            let props = lamp
                .properties(id)
                .map(|p| p.to_props())
                .unwrap_or_default();
            assert_eq!(
                lamp.from_properties(&props).to_state_id(lamp).as_u16(),
                lamp_first + offset
            );
        }

        // A property only an extension block has parses, through the vanilla
        // entry point, to `Property::Extension`, and round-trips.
        let blue = Property::from_str_pair("colour", "blue");
        assert_eq!(
            blue,
            Some(Property::Extension {
                key: "colour",
                value: "blue"
            })
        );
        let blue: Vec<Property> = blue.into_iter().collect();
        assert_eq!(
            dial.from_properties(&blue).to_state_id(dial).as_u16(),
            dial_first + 1
        );
        let dial_props = dial
            .properties(dial.default_state.id)
            .map(|p| p.to_props());
        assert_eq!(
            dial_props,
            Some(vec![Property::Extension {
                key: "colour",
                value: "red"
            }])
        );

        // Property slots: upstream's arithmetic accessors, which rotation,
        // mirroring and waterlogging use, work on the extension block.
        let lamp_state = |offset: u16| {
            BlockStateId::extended(lamp_first + offset).unwrap_or(BlockStateId::AIR)
        };
        for offset in 0..8 {
            let id = lamp_state(offset);
            assert_eq!(
                lamp.property_values(id).collect::<Vec<_>>(),
                lamp.properties(id).map(|p| p.to_props()).unwrap_or_default()
            );
        }
        let east = Property::from_str_pair("facing", "east").unwrap();
        assert_eq!(
            lamp.with_property(lamp.default_state.id, east),
            Some(lamp_state(7))
        );
        assert_eq!(
            lamp.get_property(lamp_state(6), PropertyKey::Facing),
            Some(east)
        );
        assert_eq!(
            lamp.rotate(lamp_state(1), crate::block_rotation::Rotation::Clockwise90).id,
            lamp_state(7)
        );
        assert_eq!(
            lamp.mirror(lamp_state(7), crate::block_rotation::Mirror::FrontBack).id,
            lamp_state(5)
        );
        assert!(!lamp.is_waterloggable());
        assert_eq!(
            lamp.state_from_properties(&[east, Property::from_str_pair("lit", "true").unwrap()])
                .map(|s| s.id),
            Some(lamp_state(6))
        );
        assert_eq!(
            dial.with_property(
                dial.default_state.id,
                Property::Extension {
                    key: "colour",
                    value: "blue"
                }
            )
            .map(BlockStateId::as_u16),
            Some(dial_first + 1)
        );
        assert!(marker.property_slots.is_empty());

        // A block with a single state has no properties to report.
        assert_eq!(
            marker.properties(marker_state).map(|p| p.to_props()),
            Some(vec![])
        );

        assert!(
            install(vec![ExtensionBlock {
                block: marker,
                properties: &[],
            }])
            .is_err(),
            "installed twice"
        );
    }

    #[test]
    fn an_alias_names_another_block() {
        super::add_alias("verse_alias_test:old_stone", "minecraft:stone");
        assert_eq!(
            Block::from_name("verse_alias_test:old_stone").map(|b| b.id),
            Some(Block::STONE.id)
        );
        assert!(Block::from_name("verse_alias_test:missing").is_none());
        // A name with a block of its own keeps it.
        super::add_alias("minecraft:dirt", "minecraft:stone");
        assert_eq!(Block::from_name("minecraft:dirt").map(|b| b.id), Some(Block::DIRT.id));
    }

    #[test]
    fn extension_shapes_continue_the_vanilla_table() {
        use super::{InstallError, install_shapes, shape, shape_count};
        use crate::block_properties::COLLISION_SHAPES;
        use pumpkin_util::math::{boundingbox::BoundingBox, vector3::Vector3};

        let vanilla = COLLISION_SHAPES.len();
        let first = u16::try_from(vanilla).unwrap();
        // The pedestal from `testmod`, a box vanilla has nowhere.
        let pedestal = BoundingBox::new(
            Vector3::new(0.25, 0.0, 0.25),
            Vector3::new(0.75, 0.8125, 0.75),
        );

        // `BoundingBox` has no `PartialEq`.
        let corners = |b: Option<BoundingBox>| b.map(|b| (b.min, b.max));

        assert!(shape(first).is_none());
        install_shapes(vec![pedestal]).unwrap();
        assert!(matches!(
            install_shapes(Vec::new()),
            Err(InstallError::ShapesAlreadyInstalled)
        ));

        assert_eq!(shape_count(), vanilla + 1);
        assert_eq!(corners(shape(first)), corners(Some(pedestal)));
        assert!(shape(first + 1).is_none());
        assert_eq!(corners(shape(0)), corners(Some(COLLISION_SHAPES[0])));
    }
}
