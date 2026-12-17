//! Runtime extension of the data component type registry.
//!
//! Vanilla component types are the generated, closed [`DataComponent`] enum. A
//! mod declares its own types, with raw ids continuing the vanilla range; the
//! server cannot know their value format, which the mod defines. So this module
//! only holds their identities — names and ids — for registry sync and for
//! recognising them on the wire. Their values travel as opaque bytes in
//! [`crate::item_stack::ItemStack::opaque_patch`].
//!
//! Installed once, before the server accepts connections, and read-only
//! afterwards. Reads are therefore lock-free.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::OnceLock;

use crate::data_component::DataComponent;

/// Number of vanilla component types. Their raw ids are `0..VANILLA_COUNT`.
pub const VANILLA_COUNT: u16 = vanilla_count();

const fn vanilla_count() -> u16 {
    let mut count = 0u16;
    while count <= u8::MAX as u16 && DataComponent::try_from_id(count as u8).is_some() {
        count += 1;
    }
    count
}

/// Why [`install`] rejected an extension.
#[derive(Debug)]
pub enum InstallError {
    /// An extension is already installed.
    AlreadyInstalled,
    /// Raw ids must continue the vanilla range without gaps.
    IdNotContiguous { expected: u16, found: u16 },
    /// The name is already taken, by vanilla or earlier in this batch.
    DuplicateName { name: &'static str },
    /// Raw ids would exceed what `u16` can carry.
    TooMany,
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyInstalled => {
                write!(f, "a data component extension is already installed")
            }
            Self::IdNotContiguous { expected, found } => {
                write!(f, "expected component type id {expected}, found {found}")
            }
            Self::DuplicateName { name } => {
                write!(f, "component type {name} is already registered")
            }
            Self::TooMany => write!(f, "too many component types to address with a u16 id"),
        }
    }
}

impl std::error::Error for InstallError {}

struct Extension {
    /// Indexed by `raw_id - VANILLA_COUNT`.
    names: Vec<&'static str>,
    by_name: BTreeMap<&'static str, u16>,
}

static EXTENSION: OnceLock<Extension> = OnceLock::new();

/// Installs the extension: `(raw id, full namespaced name)` pairs, ids ascending
/// and continuing the vanilla range without gaps.
///
/// # Errors
///
/// Returns [`InstallError`] when an id is out of sequence, a name collides, or
/// an extension is already installed. Nothing is installed on error.
pub fn install(entries: Vec<(u16, &'static str)>) -> Result<(), InstallError> {
    if EXTENSION.get().is_some() {
        return Err(InstallError::AlreadyInstalled);
    }

    let mut names = Vec::with_capacity(entries.len());
    let mut by_name = BTreeMap::new();
    let mut next_id = VANILLA_COUNT;

    for (id, name) in entries {
        if id != next_id {
            return Err(InstallError::IdNotContiguous {
                expected: next_id,
                found: id,
            });
        }
        if DataComponent::try_from_name(name).is_some() || by_name.insert(name, id).is_some() {
            return Err(InstallError::DuplicateName { name });
        }
        names.push(name);
        next_id = next_id.checked_add(1).ok_or(InstallError::TooMany)?;
    }

    EXTENSION
        .set(Extension { names, by_name })
        .map_err(|_| InstallError::AlreadyInstalled)
}

/// Total number of component types, vanilla plus extension.
#[must_use]
pub fn count() -> u16 {
    let extra = EXTENSION.get().map_or(0, |e| e.names.len());
    // `install` rejects anything that would not fit.
    VANILLA_COUNT.saturating_add(extra.try_into().unwrap_or(u16::MAX))
}

/// The name of an extension component type, or `None` for a vanilla or unknown id.
#[must_use]
pub fn name_of(id: u16) -> Option<&'static str> {
    let index = usize::from(id.checked_sub(VANILLA_COUNT)?);
    EXTENSION.get()?.names.get(index).copied()
}

/// The raw id of an extension component type, by its full namespaced name.
#[must_use]
pub fn id_of(name: &str) -> Option<u16> {
    EXTENSION.get()?.by_name.get(name).copied()
}

/// Whether a raw id off the wire names an installed extension component type.
#[must_use]
pub fn is_extension(id: i32) -> bool {
    u16::try_from(id).is_ok_and(|id| name_of(id).is_some())
}

/// An extension value's wire bytes as the NBT vanilla saves (the mod's codec), or `None`.
pub type ToNbt = Box<dyn Fn(&[u8]) -> Option<pumpkin_nbt::tag::NbtTag> + Send + Sync>;
/// A saved NBT value back to its wire bytes, or `None` when the codec refuses it.
pub type FromNbt = Box<dyn Fn(&pumpkin_nbt::tag::NbtTag) -> Option<Box<[u8]>> + Send + Sync>;

type NbtForms = std::sync::RwLock<BTreeMap<String, (ToNbt, FromNbt)>>;

fn nbt_forms() -> &'static NbtForms {
    static FORMS: OnceLock<NbtForms> = OnceLock::new();
    FORMS.get_or_init(NbtForms::default)
}

/// Declares how an extension component type's values are saved, by its name: whoever knows
/// the mod's codec (a port) converts between the wire bytes the server carries and the NBT
/// vanilla writes in a save or a block entity's update tag. Without one, the bytes are saved
/// as a byte array, which only this server reads back.
pub fn set_nbt_form(name: &str, to_nbt: ToNbt, from_nbt: FromNbt) {
    nbt_forms().write().unwrap_or_else(std::sync::PoisonError::into_inner).insert(name.to_owned(), (to_nbt, from_nbt));
}

/// An extension value as saved NBT, when its type has an NBT form ([`set_nbt_form`]).
#[must_use]
pub fn to_nbt(id: u16, bytes: &[u8]) -> Option<pumpkin_nbt::tag::NbtTag> {
    let name = name_of(id)?;
    let forms = nbt_forms().read().unwrap_or_else(std::sync::PoisonError::into_inner);
    forms.get(name).and_then(|(to, _)| to(bytes))
}

/// Saved NBT back to an extension value's wire bytes, through its type's NBT form.
#[must_use]
pub fn from_nbt(id: u16, tag: &pumpkin_nbt::tag::NbtTag) -> Option<Box<[u8]>> {
    let name = name_of(id)?;
    let forms = nbt_forms().read().unwrap_or_else(std::sync::PoisonError::into_inner);
    forms.get(name).and_then(|(_, from)| from(tag))
}

#[cfg(test)]
mod tests {
    use super::{VANILLA_COUNT, count, from_nbt, id_of, install, is_extension, name_of, set_nbt_form, to_nbt};
    use pumpkin_nbt::tag::NbtTag;
    use crate::data_component::DataComponent;

    #[test]
    fn vanilla_count_covers_the_generated_enum() {
        assert!(DataComponent::try_from_id((VANILLA_COUNT - 1) as u8).is_some());
        assert!(DataComponent::try_from_id(VANILLA_COUNT as u8).is_none());
    }

    /// One test for the module: the extension is a process-wide `OnceLock`.
    #[test]
    fn resolves_component_types_beyond_the_vanilla_range() {
        let id = VANILLA_COUNT;
        assert!(!is_extension(i32::from(id)));

        assert!(install(vec![(id + 1, "pumpkinverse_test:charge")]).is_err());
        assert!(install(vec![(id, "minecraft:max_stack_size")]).is_err());
        install(vec![(id, "pumpkinverse_test:charge")]).expect("contiguous ids install");

        assert_eq!(count(), id + 1);
        assert_eq!(name_of(id), Some("pumpkinverse_test:charge"));
        assert_eq!(id_of("pumpkinverse_test:charge"), Some(id));
        assert!(is_extension(i32::from(id)));
        assert!(!is_extension(i32::from(id) + 1));
        assert!(!is_extension(1));
        assert!(!is_extension(-1));
        assert!(install(vec![]).is_err());

        // Saved values: the bytes as they are until the type has an NBT form, then its NBT.
        assert_eq!(to_nbt(id, &[7]), None);
        set_nbt_form(
            "pumpkinverse_test:charge",
            Box::new(|bytes| bytes.first().map(|b| NbtTag::Int(i32::from(*b)))),
            Box::new(|tag| match tag {
                NbtTag::Int(v) => u8::try_from(*v).ok().map(|b| vec![b].into_boxed_slice()),
                _ => None,
            }),
        );
        assert_eq!(to_nbt(id, &[7]), Some(NbtTag::Int(7)));
        assert_eq!(from_nbt(id, &NbtTag::Int(7)).as_deref(), Some(&[7u8][..]));
        assert_eq!(from_nbt(id, &NbtTag::Byte(7)), None);
        assert_eq!(to_nbt(id + 1, &[7]), None);
    }
}
