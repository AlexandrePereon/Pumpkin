//! Forge's play data (milestone 116), for the players that ran Forge's handshake.
//!
//! Reference: `MinecraftForge` 66.1.13 (26.3).
//!
//! - **Play messages**: `NetworkInitialization.CONFIG`'s `.play()` part adds `SpawnEntity` and
//!   `OpenContainer` to `forge:handshake`, numbered after the configuration's messages by
//!   `SimpleChannel.nextIndex()` (7 and 8). `OpenContainer` is Forge's extended menu opening
//!   (`IForgeServerPlayer.openMenu(provider, extraDataWriter)`): [`open_container_payload`].
//!   `SpawnEntity` is sent only for entities implementing `IEntityAdditionalSpawnData`
//!   (`ForgeHooks.getEntitySpawnPacket`): no mod served today has one.
//! - **`ForgeCaps`**: Forge patches `BlockEntity` into a `CapabilityProvider`. Its
//!   `saveAdditional` writes `"ForgeCaps"` (the serialisable capabilities, `{}` when none is)
//!   whenever the block entity has a `CapabilityDispatcher`, which `gatherCapabilities` builds
//!   when an `AttachCapabilitiesEvent.BlockEntities` listener attached a capability to it. A
//!   client sees it in every update tag built through `saveAdditional` (`saveCustomOnly`,
//!   `saveWithoutMetadata`…), in block entity data packets and in chunk data alike. Which block
//!   entities have one depends on the mods: Balm on Forge attaches its fallback providers to
//!   every block entity (`ForgeBalmCapabilities`), so with Balm every such tag carries it
//!   ([`attach_to_every_block_entity`], called by the Balm port). Measured on the Forge
//!   reference (`verse-probe chunk-block-entities`): the drawer, signs, banners, skulls,
//!   beacons… carry it; a campfire's or a test block's tag (not built through
//!   `BlockEntity.saveAdditional`) and a chest's (no update tag) do not.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{PoisonError, RwLock};

use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::ser::NetworkWriteExt;

/// Forge's handshake channel, which also carries its play messages.
pub const CHANNEL: &str = "forge:handshake";

/// `SpawnEntity`'s index on [`CHANNEL`].
pub const SPAWN_ENTITY: i32 = 7;

/// `OpenContainer`'s index on [`CHANNEL`].
pub const OPEN_CONTAINER: i32 = 8;

/// `IForgeServerPlayer.openMenu`'s limit on the opening data (with its length prefix).
pub const MAX_OPEN_DATA: usize = 32600;

/// The key Forge's `BlockEntity.saveAdditional` writes the capabilities under.
pub const CAPABILITIES_KEY: &str = "ForgeCaps";

/// Vanilla 26.3's block entity types whose update tag is built through `saveAdditional` (their
/// `getUpdateTag` calls `saveCustomOnly` or `saveWithoutMetadata`, and their `saveAdditional`
/// reaches `BlockEntity.saveAdditional`): read from the 26.3 jar's bytecode, each checked on the
/// Forge reference. `TestBlockEntity` and `TestInstanceBlockEntity` save without calling
/// `super.saveAdditional`; campfires and shelves build their tag by hand.
const VANILLA_SAVED_UPDATE_TAGS: &[&str] = &[
    "minecraft:banner",
    "minecraft:beacon",
    "minecraft:conduit",
    "minecraft:creaking_heart",
    "minecraft:decorated_pot",
    "minecraft:end_gateway",
    "minecraft:hanging_sign",
    "minecraft:jigsaw",
    "minecraft:mob_spawner",
    "minecraft:sign",
    "minecraft:skull",
    "minecraft:structure_block",
];

static EVERY_BLOCK_ENTITY: AtomicBool = AtomicBool::new(false);
static SAVED_UPDATE_TAGS: RwLock<BTreeSet<String>> = RwLock::new(BTreeSet::new());

/// Whether `player` ran Forge's handshake (per connection: a server can serve several loaders).
#[must_use]
pub fn is_forge_player(player: &crate::entity::player::Player) -> bool {
    matches!(player.client.as_ref(), crate::net::ClientPlatform::Java(client) if client.forge)
}

/// `OpenContainer`'s payload on [`CHANNEL`]; `None` past Forge's limit.
///
/// Its index, the menu type's raw id and the container id as var ints, the title (`ComponentSerialization.TRUSTED_CONTEXT_FREE_STREAM_CODEC`: network
/// NBT, written by the caller as `title`), then the opening data as a byte array. `openMenu`
/// prefixes the data with its length into a buffer that `OpenContainer.encode` reads back out with
/// `readByteArray`, so the wire carries one length.
#[must_use]
pub fn open_container_payload(
    menu: i32,
    container: i32,
    title: &[u8],
    data: &[u8],
) -> Option<Vec<u8>> {
    let mut length = Vec::new();
    length
        .write_var_int(&VarInt(i32::try_from(data.len()).ok()?))
        .ok()?;
    if length.len() + data.len() > MAX_OPEN_DATA {
        return None;
    }
    let mut payload = Vec::with_capacity(16 + title.len() + data.len());
    for value in [OPEN_CONTAINER, menu, container] {
        payload.write_var_int(&VarInt(value)).ok()?;
    }
    payload.extend_from_slice(title);
    payload.extend_from_slice(&length);
    payload.extend_from_slice(data);
    Some(payload)
}

/// Every block entity has a `CapabilityDispatcher` (Balm's fallback providers on Forge).
pub fn attach_to_every_block_entity() {
    EVERY_BLOCK_ENTITY.store(true, Ordering::Relaxed);
}

/// A mod block entity type whose update tag was built through its save (`saveCustomOnly`…), as
/// the port's bridge observes it.
pub fn mark_update_tag_saved(kind: &str) {
    if SAVED_UPDATE_TAGS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(kind)
    {
        return;
    }
    SAVED_UPDATE_TAGS
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(kind.to_owned());
}

/// Whether a Forge client sees `ForgeCaps` in the update tag of a block entity of type `kind`.
#[must_use]
pub fn carries_capabilities(kind: &str) -> bool {
    EVERY_BLOCK_ENTITY.load(Ordering::Relaxed)
        && (VANILLA_SAVED_UPDATE_TAGS.contains(&kind)
            || SAVED_UPDATE_TAGS
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(kind))
}

/// `nbt` as a Forge client gets it from a block entity of type `kind`: with an empty `ForgeCaps`
/// when [`carries_capabilities`], else `None` (the tag as every client gets it).
#[must_use]
pub fn with_capabilities(kind: &str, nbt: &NbtCompound) -> Option<NbtCompound> {
    if !carries_capabilities(kind) || nbt.child_tags.contains_key(CAPABILITIES_KEY) {
        return None;
    }
    let mut forge = nbt.clone();
    forge.put_compound(CAPABILITIES_KEY, NbtCompound::new());
    Some(forge)
}

/// A block entity's update tag as `client` gets it: [`with_capabilities`] for a Forge client.
#[must_use]
pub fn tag_for(client: &crate::net::java::JavaClient, kind: &str, nbt: NbtCompound) -> NbtCompound {
    if client.forge
        && let Some(forge) = with_capabilities(kind, &nbt)
    {
        return forge;
    }
    nbt
}

/// Whether some Forge client may need a block entity's tag of its own.
#[must_use]
pub fn capabilities_attached() -> bool {
    EVERY_BLOCK_ENTITY.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_container_has_one_length() {
        // The drawer's position as Chameleon's `PositionContent`: a long.
        let data = 0x0000_00FF_FFFF_E0C9i64.to_be_bytes();
        let payload = open_container_payload(5, 3, &[0x08, 0, 1, b'a'], &data).unwrap();
        assert_eq!(&payload[..3], &[8, 5, 3]);
        assert_eq!(&payload[3..7], &[0x08, 0, 1, b'a']);
        assert_eq!(payload[7], 8);
        assert_eq!(&payload[8..], &data);
    }

    #[test]
    fn open_container_refuses_past_the_limit() {
        assert!(open_container_payload(0, 1, &[], &vec![0; MAX_OPEN_DATA]).is_none());
        assert!(open_container_payload(0, 1, &[], &vec![0; MAX_OPEN_DATA - 3]).is_some());
    }

    #[test]
    fn capabilities_follow_the_rule() {
        let mut nbt = NbtCompound::new();
        nbt.put_int("Validate", 1);
        assert!(with_capabilities("minecraft:sign", &nbt).is_none() || capabilities_attached());
        attach_to_every_block_entity();
        mark_update_tag_saved("storagedrawers:standard_drawers_1");
        assert!(with_capabilities("minecraft:sign", &nbt).is_some());
        assert!(with_capabilities("storagedrawers:standard_drawers_1", &nbt).is_some());
        assert!(with_capabilities("minecraft:campfire", &nbt).is_none());
        assert!(with_capabilities("minecraft:test_block", &nbt).is_none());
        let forge = with_capabilities("minecraft:sign", &nbt).unwrap();
        assert!(forge.child_tags.contains_key(CAPABILITIES_KEY));
        assert!(with_capabilities("minecraft:sign", &forge).is_none());
    }
}
