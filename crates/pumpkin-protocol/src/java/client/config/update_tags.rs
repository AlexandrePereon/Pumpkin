use std::io::Write;

use crate::{ClientPacket, WritingError, ser::NetworkWriteExt};

use crate::codec::var_int::VarInt;
use pumpkin_data::{
    packet::clientbound::config::UPDATE_TAGS,
    tag::RegistryKey,
    tag_extension::{network_tags, other_network_tags},
};
use pumpkin_macros::java_packet;
use pumpkin_util::version::JavaMinecraftVersion;

#[java_packet(UPDATE_TAGS)]
pub struct CUpdateTags<'a> {
    pub tags: &'a [pumpkin_data::tag::RegistryKey],
}

impl<'a> CUpdateTags<'a> {
    #[must_use]
    pub const fn new(tags: &'a [RegistryKey]) -> Self {
        Self { tags }
    }
}

impl ClientPacket for CUpdateTags<'_> {
    fn write_packet_data(
        &self,
        mut write: impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let valid_keys: Vec<_> = self
            .tags
            .iter()
            .copied()
            .filter(|key| key.is_valid_for_version(*version))
            .collect();

        write_registry_tags(&mut write, &valid_keys)
    }
}

/// Writes every registry's tags, `UpdateTags`' body from 1.17 on.
///
/// The generated registries' first (vanilla's tags as the datapacks left them, and
/// theirs), then the tags of registries vanilla has none of (a mod's `mob_effect`
/// tags).
///
/// # Errors
///
/// When a count does not fit a `VarInt`, or the writer fails.
pub fn write_registry_tags(
    write: &mut impl Write,
    keys: &[RegistryKey],
) -> Result<(), WritingError> {
    let other = other_network_tags();
    let count = keys.len() + other.len();
    write.write_var_int(&VarInt(count.try_into().map_err(|_| {
        WritingError::Message(format!("{count} isn't representable as a VarInt"))
    })?))?;
    for &registry_key in keys {
        let name = format!("minecraft:{}", registry_key.identifier_string());
        write_tags(write, &name, &network_tags(registry_key))?;
    }
    for (registry, tags) in other {
        write_tags(write, registry, tags)?;
    }
    Ok(())
}

fn write_tags(
    write: &mut impl Write,
    registry: &str,
    tags: &[(&str, &[u16])],
) -> Result<(), WritingError> {
    write.write_string(registry)?;
    write.write_var_int(&VarInt(tags.len().try_into().map_err(|_| {
        WritingError::Message(format!("{} isn't representable as a VarInt", tags.len()))
    })?))?;
    for (key, ids) in tags {
        // This is technically a `ResourceLocation` but same thing
        write.write_string_bounded(key, u16::MAX as usize)?;
        write.write_list(ids, |p, &id| p.write_var_int(&VarInt::from(id)))?;
    }
    Ok(())
}
