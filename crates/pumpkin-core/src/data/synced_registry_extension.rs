//! The registries Fabric's registry sync sends, as the Extractor saw them.
//!
//! `synced_registries.json` lists every registry that is both `SYNCED` and `MODDED`
//! once the mods are loaded, in the order Fabric walks them
//! (`BuiltInRegistries.REGISTRY`'s key set), each with its entries in raw-id order. Pumpkin
//! builds the registries it models itself (blocks, items, sounds…) from its own tables;
//! a registry it does not model (a mod's mob effect, consume effect type or recipe book
//! category) is sent as the dump lists it, so that the client's map is the one a Fabric
//! server sends. Pumpkin never sends those entries' ids itself, so dictating them is all
//! that is needed.

use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use serde::Deserialize;
use tracing::{info, warn};

/// One registry of the dump.
#[derive(Deserialize)]
struct Dumped {
    #[serde(default)]
    optional: bool,
    entries: Vec<String>,
}

/// A synced registry: its id, whether it is optional, and its entries with their raw
/// ids.
pub struct Registry {
    pub id: &'static str,
    pub optional: bool,
    pub entries: Vec<(&'static str, u16)>,
}

static REGISTRIES: OnceLock<Vec<Registry>> = OnceLock::new();

/// The file's registries in the file's order (a JSON object read pair by pair: its
/// order is Fabric's, which a map type would not keep).
struct InOrder(Vec<(String, Dumped)>);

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
                while let Some(pair) = map.next_entry::<String, Dumped>()? {
                    out.push(pair);
                }
                Ok(InOrder(out))
            }
        }
        deserializer.deserialize_map(Pairs)
    }
}

/// Reads `synced_registries.json` from an Extractor dump. A dump without it (an older
/// Extractor) leaves the order and the registries to the defaults of the registry sync.
pub fn install_from_dump(dir: &Path) {
    let path = dir.join("synced_registries.json");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) => {
            info!("No synced registry list ({}): {error}", path.display());
            return;
        }
    };
    let parsed = serde_json::from_str::<InOrder>(&text)
        .map(|o| o.0)
        .map_err(|e| e.to_string());
    let dumped = match parsed {
        Ok(dumped) => dumped,
        Err(error) => {
            warn!("Could not load {}: {error}", path.display());
            return;
        }
    };
    let mut registries = Vec::with_capacity(dumped.len());
    for (id, registry) in dumped {
        if registry.entries.len() > usize::from(u16::MAX) {
            warn!("Synced registry {id} has too many entries, skipped");
            continue;
        }
        let entries = registry
            .entries
            .into_iter()
            .zip(0u16..)
            .map(|(name, raw)| (&*Box::leak(name.into_boxed_str()), raw))
            .collect();
        registries.push(Registry {
            id: Box::leak(id.into_boxed_str()),
            optional: registry.optional,
            entries,
        });
    }
    let count = registries.len();
    if REGISTRIES.set(registries).is_ok() {
        info!("Installed the synced registry list ({count} registries)");
    }
}

/// The synced registries in Fabric's order, if the dump listed them.
#[must_use]
pub fn registries() -> Option<&'static [Registry]> {
    REGISTRIES.get().map(Vec::as_slice)
}

/// Every built-in registry of the dump (`registries.json`: registry → entries in raw-id
/// order), the synced ones and the others: a mod's own registries (Create's
/// `create:contraption_type`) and vanilla's that Fabric does not sync
/// (`minecraft:recipe_serializer`). Vanilla's `UpdateTags` sends the tags of every one of
/// them, so a pack's tags of these registries need their raw ids.
static BUILT_IN: OnceLock<Vec<(String, Vec<String>)>> = OnceLock::new();

/// Reads `registries.json` from an Extractor dump, if it has one (dumps since milestone 102).
pub fn install_built_in_from_dump(dir: &Path) {
    let path = dir.join("registries.json");
    let Ok(text) = fs::read_to_string(&path) else {
        return;
    };
    match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&text) {
        Ok(map) => {
            let registries = map
                .into_iter()
                .map(|(id, entries)| {
                    let entries = entries
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|e| e.as_str().map(str::to_owned))
                        .collect();
                    (id, entries)
                })
                .collect();
            let _ = BUILT_IN.set(registries);
        }
        Err(error) => warn!("Could not load {}: {error}", path.display()),
    }
}

/// The dump's built-in registry ids, in the file's order.
pub fn built_in_registries() -> impl Iterator<Item = &'static str> {
    BUILT_IN.get().into_iter().flatten().map(|(id, _)| id.as_str())
}

/// Whether some built-in registry of the dump has an entry of `namespace`: a mod whose content
/// the dump holds, whatever its kind (a game rule only, as Ageing Spawners').
#[must_use]
pub fn built_in_has_namespace(namespace: &str) -> bool {
    let prefix = format!("{namespace}:");
    BUILT_IN
        .get()
        .into_iter()
        .flatten()
        .any(|(_, entries)| entries.iter().any(|e| e.starts_with(&prefix)))
}

/// An entry's raw id in one of the dump's built-in registries.
#[must_use]
pub fn built_in_id(registry: &str, entry: &str) -> Option<u16> {
    let (_, entries) = BUILT_IN.get()?.iter().find(|(id, _)| id == registry)?;
    entries
        .iter()
        .position(|name| name == entry)
        .and_then(|index| u16::try_from(index).ok())
}

/// The datapack registries the server loads (`dynamic_registries.json`, dumps since 106).
///
/// Vanilla's `RegistryDataLoader.SYNCHRONIZED_REGISTRIES`, `WORLD_REGISTRIES` and
/// `DIMENSION_REGISTRIES` with the mods' additions (Create's `create:potato_projectile/type`).
pub struct DynamicRegistryList {
    /// Sent to the client as `RegistryData` in configuration.
    pub synchronized: Vec<String>,
    /// Kept on the server (worldgen, dimensions).
    pub server_only: Vec<String>,
}

static DYNAMIC: OnceLock<DynamicRegistryList> = OnceLock::new();

/// Reads `dynamic_registries.json` from an Extractor dump, if it has one. Without it, the
/// datapack loader keeps guessing a pack's registries from its folder names.
pub fn install_dynamic_from_dump(dir: &Path) {
    #[derive(Deserialize)]
    struct File {
        synchronized: Vec<String>,
        #[serde(default)]
        world: Vec<String>,
        #[serde(default)]
        dimension: Vec<String>,
    }
    let path = dir.join("dynamic_registries.json");
    let Ok(text) = fs::read_to_string(&path) else {
        return;
    };
    match serde_json::from_str::<File>(&text) {
        Ok(file) => {
            let mut server_only = file.world;
            server_only.extend(file.dimension);
            let count = file.synchronized.len();
            if DYNAMIC
                .set(DynamicRegistryList {
                    synchronized: file.synchronized,
                    server_only,
                })
                .is_ok()
            {
                info!("Installed the dump's dynamic registry list ({count} synchronized)");
            }
        }
        Err(error) => warn!("Could not load {}: {error}", path.display()),
    }
}

/// The dump's datapack registries, if it listed them.
#[must_use]
pub fn dynamic_registries() -> Option<&'static DynamicRegistryList> {
    DYNAMIC.get()
}
