//! Datapack tags: block, item, biome, entity type, damage type and enchantment
//! tags, and those of registries vanilla has no tags of (a mod's `mob_effect`
//! tags, sent to the client only).
//!
//! Vanilla's tags are generated into `pumpkin_data::tag`. A datapack may
//! extend them — adding its blocks to `minecraft:mineable/pickaxe` — or
//! declare its own; both reach the generated lookups through
//! `pumpkin_data::tag_extension`, and the client through `UpdateTags`.
//!
//! Upstream's `tag_loader` (the `DynamicRegistryManager`) also reads every
//! tag file, into its own map, which nothing consumes yet; this loader stays
//! beside it until it can build on that one.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

use pumpkin_data::Block;
use pumpkin_data::biome::Biome;
use pumpkin_data::entity::EntityType;
use pumpkin_data::item::Item;
use pumpkin_data::tag::{RegistryKey, get_latest_map, get_tag_includes};
use pumpkin_data::tag_extension::{self, ExtensionTag, OtherRegistryTags};
use serde::Deserialize;

use crate::net::java::loader::client_loader::ClientLoader;
use tracing::{info, warn};

/// The registries whose tags are read, by their folder names under `tags/`.
const REGISTRIES: [(&str, RegistryKey); 11] = [
    ("block", RegistryKey::Block),
    ("blocks", RegistryKey::Block),
    ("item", RegistryKey::Item),
    ("items", RegistryKey::Item),
    ("worldgen/biome", RegistryKey::WorldgenBiome),
    ("entity_type", RegistryKey::EntityType),
    ("entity_types", RegistryKey::EntityType),
    // A mod's fluids take the dump's ids (`registries.json`), vanilla's their own.
    ("fluid", RegistryKey::Fluid),
    ("fluids", RegistryKey::Fluid),
    // Datapack registries: a pack's own entries take the ids Pumpkin sends them with.
    ("damage_type", RegistryKey::DamageType),
    ("enchantment", RegistryKey::Enchantment),
];

#[derive(Deserialize)]
struct TagFile {
    #[serde(default)]
    replace: bool,
    #[serde(default)]
    values: Vec<TagValue>,
    /// Fabric API's tag removal (`fabric-tag-api-v1`, `TagRemovalInternals`): entries
    /// taken out of the tag after this file's own values, each optional. A later
    /// pack's values add them back. `NeoForge`'s `remove` is not read: Fabric ignores it.
    #[serde(rename = "fabric:remove", default)]
    remove: Vec<TagValue>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TagValue {
    Id(String),
    Entry {
        id: String,
        #[serde(default = "required_by_default")]
        required: bool,
    },
}

const fn required_by_default() -> bool {
    true
}

/// One entry of a tag file: an id, or `#` and a tag.
struct Entry {
    id: String,
    required: bool,
    /// A `fabric:remove` entry: what it names leaves the members built so far.
    remove: bool,
}

/// Tag files read so far, per registry and tag, in pack order: a file that
/// replaces drops what earlier packs gave.
#[derive(Default)]
pub struct RawTags {
    tags: HashMap<RegistryKey, BTreeMap<String, Vec<Entry>>>,
    /// Tags whose last replacing file drops vanilla's entries too.
    replaced: HashSet<(RegistryKey, String)>,
    /// Tags of registries outside [`RegistryKey`] that Fabric's registry sync
    /// names (`synced_registry_extension`), by namespaced registry id.
    other: BTreeMap<String, BTreeMap<String, Vec<Entry>>>,
}

impl RawTags {
    fn is_empty(&self) -> bool {
        self.tags.values().all(BTreeMap::is_empty) && self.other.is_empty()
    }
}

/// The raw id an entry of a registry is sent with, for registries whose ids are
/// only known at run time (damage types, enchantments, a mod's mob effects).
pub type DynamicIds<'a> = &'a dyn Fn(&str, &str) -> Option<u16>;

/// The raw ids of one registry outside [`RegistryKey`], by entry name.
type OtherIds<'a> = &'a dyn Fn(&str) -> Option<u16>;

/// Reads one namespace's `tags/` folder; returns how many tag files it held.
fn load_tags_from_dir(namespace: &str, tags_dir: &Path, raw: &mut RawTags) -> usize {
    let mut count = 0;
    for (folder, key) in REGISTRIES {
        let dir = tags_dir.join(folder);
        if dir.is_dir() {
            count += load_recursive(namespace, &dir, &dir, key, raw);
        }
    }
    count + load_other_registries(namespace, tags_dir, raw)
}

/// The folders of registries outside [`RegistryKey`] that the registry sync lists:
/// their tags are read into [`RawTags::other`].
fn load_other_registries(namespace: &str, tags_dir: &Path, raw: &mut RawTags) -> usize {
    // The synced registries, then the dump's other built-in ones (milestone 105: a mod's own
    // registries, vanilla's unsynced ones), each once.
    let synced = crate::data::synced_registry_extension::registries().unwrap_or_default();
    let mut ids: Vec<&str> = synced.iter().map(|r| r.id).collect();
    for id in crate::data::synced_registry_extension::built_in_registries() {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    let mut count = 0;
    for registry_id in ids {
        // `tags/<path>`, a mod's registries too: 26.3's `Registries.tagsDirPath` drops the
        // registry's namespace (`create:contraption_type` → `tags/contraption_type`).
        let folder = registry_id
            .split_once(':')
            .map_or(registry_id, |(_, path)| path);
        let known = REGISTRIES.iter().any(|(f, _)| *f == folder)
            || RegistryKey::ALL
                .iter()
                .any(|key| key.identifier_string() == folder);
        let dir = tags_dir.join(folder);
        if known || !dir.is_dir() {
            continue;
        }
        let mut files = RawTags::default();
        // Read as any registry's (the key only files them), then moved apart.
        count += load_recursive(namespace, &dir, &dir, RegistryKey::Block, &mut files);
        let tags = raw.other.entry(registry_id.to_owned()).or_default();
        for (name, entries) in files.tags.remove(&RegistryKey::Block).unwrap_or_default() {
            let tag = tags.entry(name.clone()).or_default();
            if files.replaced.contains(&(RegistryKey::Block, name)) {
                tag.clear();
            }
            tag.extend(entries);
        }
    }
    count
}

fn load_recursive(
    namespace: &str,
    base: &Path,
    dir: &Path,
    key: RegistryKey,
    raw: &mut RawTags,
) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    let mut count = 0;
    for path in paths {
        if path.is_dir() {
            count += load_recursive(namespace, base, &path, key, raw);
            continue;
        }
        if !path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        let Ok(rel) = path.strip_prefix(base) else {
            continue;
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        let name = format!("{namespace}:{}", rel.trim_end_matches(".json"));
        let file: TagFile = match fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))
        {
            Ok(file) => file,
            Err(error) => {
                warn!("Tag {name}: {error}");
                continue;
            }
        };
        let tag = raw
            .tags
            .entry(key)
            .or_default()
            .entry(name.clone())
            .or_default();
        if file.replace {
            tag.clear();
            raw.replaced.insert((key, name));
        }
        tag.extend(file.values.into_iter().map(|value| match value {
            TagValue::Id(id) => Entry {
                id,
                required: true,
                remove: false,
            },
            TagValue::Entry { id, required } => Entry {
                id,
                required,
                remove: false,
            },
        }));
        // Fabric turns each removal into an optional entry placed after the file's own.
        tag.extend(file.remove.into_iter().map(|value| match value {
            TagValue::Id(id) | TagValue::Entry { id, .. } => Entry {
                id,
                required: false,
                remove: true,
            },
        }));
        count += 1;
    }
    count
}

/// Reads the enabled packs' tags and installs them.
///
/// Packs apply in the order they are enabled. Called once at startup, after the
/// datapack registries (`ids` gives their entries' raw ids) and before the
/// worldgen loader: datapack features name block tags, a pack's own among them.
/// Tags do not change on `/reload`, which also sends the client none.
pub fn install_from_packs(world_path: &Path, enabled_packs: &[String], ids: DynamicIds<'_>) {
    use crate::net::java::loader::client_loader;
    let datapacks = world_path.join("datapacks");
    // Fork (milestone 111): the tags of the packs every client is told about (the server's
    // own on a server serving Fabric), and per loader with packs of its own (NeoForge's,
    // Forge's: milestone 115) the shared packs' and its own.
    let mut shared = RawTags::default();
    let mut neoforge = RawTags::default();
    let mut forge = RawTags::default();
    let serves_neoforge = client_loader::serves_neoforge();
    let serves_forge = client_loader::serves_forge();
    for pack in enabled_packs {
        let name = pack
            .strip_prefix("file/")
            .or_else(|| pack.strip_prefix("minecraft:"))
            .unwrap_or(pack);
        let path = datapacks.join(name);
        let Some(path) = path
            .is_dir()
            .then_some(path)
            .or_else(|| super::find_bundled_datapack_dir(name))
        else {
            continue;
        };
        let Ok(namespaces) = fs::read_dir(path.join("data")) else {
            continue;
        };
        let mut namespaces: Vec<_> = namespaces.flatten().map(|e| e.path()).collect();
        namespaces.sort();
        let owner = client_loader::pack_loader(name);
        for namespace in namespaces {
            let tags = namespace.join("tags");
            if let Some(name) = namespace.file_name().and_then(|n| n.to_str())
                && tags.is_dir()
            {
                if owner.is_none() {
                    load_tags_from_dir(name, &tags, &mut shared);
                }
                if serves_neoforge && owner.is_none_or(|l| l == ClientLoader::NeoForge) {
                    load_tags_from_dir(name, &tags, &mut neoforge);
                }
                if serves_forge && owner.is_none_or(|l| l == ClientLoader::Forge) {
                    load_tags_from_dir(name, &tags, &mut forge);
                }
            }
        }
    }
    // Fork, NeoForge (milestone 103) and Forge (115): Pumpkin's compiled `c:` tags are
    // Fabric's convention tags; a NeoForge or Forge server's come from the packs alone (the
    // loader's own).
    replace_convention_tags(&mut neoforge);
    replace_convention_tags(&mut forge);
    if client_loader::detects() {
        // Several loaders (milestone 111): the server and Fabric's clients keep the shared
        // packs' tags over the compiled ones; NeoForge's and Forge's clients are sent their
        // own view.
        if client_loader::serves_neoforge() {
            store_view(ClientLoader::NeoForge, &neoforge, ids);
        }
        if client_loader::serves_forge() {
            store_view(ClientLoader::Forge, &forge, ids);
        }
        if client_loader::serves_fabric() {
            install(&shared, ids);
        } else if client_loader::serves_neoforge() {
            install(&neoforge, ids);
        } else {
            install(&forge, ids);
        }
    } else if client_loader::only_neoforge() {
        install(&neoforge, ids);
    } else if client_loader::only_forge() {
        // Forge's clients are always sent their view: it leaves out the compiled `c:` tags
        // Forge's packs do not define (Forge 66 has none of Fabric's `c:dyeable` & co.).
        store_view(ClientLoader::Forge, &forge, ids);
        install(&forge, ids);
    } else {
        install(&shared, ids);
    }
}

/// `NeoForge`'s convention tags: every `c:` tag the packs define replaces Pumpkin's compiled
/// one (Fabric's).
fn replace_convention_tags(raw: &mut RawTags) {
    let convention: Vec<(RegistryKey, String)> = raw
        .tags
        .iter()
        .flat_map(|(key, files)| {
            files
                .keys()
                .filter(|name| name.starts_with("c:"))
                .map(move |name| (*key, name.clone()))
        })
        .collect();
    raw.replaced.extend(convention);
}

/// Each loader's clients' tags on a server serving several loaders, as `UpdateTags`' body.
type LoaderViews = std::sync::Mutex<HashMap<ClientLoader, &'static [u8]>>;
static LOADER_TAGS: std::sync::OnceLock<LoaderViews> = std::sync::OnceLock::new();

/// The body of `UpdateTags` for `loader`'s clients, when they have their own view.
///
/// Fork, milestones 111 and 115: `NeoForge`'s and Forge's on a server serving several
/// loaders, and Forge's on a server serving Forge alone; `None` otherwise, and for Fabric's
/// clients, who are sent the installed tags.
#[must_use]
pub fn loader_tags_body(loader: ClientLoader) -> Option<&'static [u8]> {
    LOADER_TAGS
        .get()?
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&loader)
        .copied()
}

/// Keeps `loader`'s clients' tag view (see [`loader_tags_body`]).
fn store_view(loader: ClientLoader, raw: &RawTags, ids: DynamicIds<'_>) {
    match view_body(raw, ids, loader == ClientLoader::Forge) {
        Ok(body) => {
            let views = LOADER_TAGS.get_or_init(Default::default);
            views
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(loader, body.leak());
        }
        Err(error) => warn!("Could not write {}'s tag view: {error}", loader.name()),
    }
}

/// The tags `raw` resolves to, written as `UpdateTags`' body as
/// `pumpkin_protocol::java::client::config::write_registry_tags` writes the installed
/// ones: each registry with compiled tags, vanilla's tags each replaced by the packs'
/// version, then the packs' own by name; then the registries outside [`RegistryKey`].
/// With `own_conventions`, a compiled `c:` tag the packs do not define is left out.
fn view_body(
    raw: &RawTags,
    ids: DynamicIds<'_>,
    own_conventions: bool,
) -> Result<Vec<u8>, pumpkin_protocol::ser::WritingError> {
    use pumpkin_protocol::codec::var_int::VarInt;
    use pumpkin_protocol::ser::NetworkWriteExt;
    let (tags, other) = resolve(raw, ids);
    let version = pumpkin_data::packet::CURRENT_MC_VERSION;
    let keys: Vec<RegistryKey> = RegistryKey::NETWORK_KEYS
        .iter()
        .copied()
        .filter(|&key| {
            pumpkin_data::tag::get_registry_key_tags(version, key)
                .is_some_and(|map| !map.is_empty())
                && key.is_valid_for_version(version)
        })
        .collect();
    let len = |n: usize| -> Result<VarInt, pumpkin_protocol::ser::WritingError> {
        i32::try_from(n).map(VarInt).map_err(|_| {
            pumpkin_protocol::ser::WritingError::Message(format!("{n} is not a VarInt"))
        })
    };
    let mut out = Vec::new();
    out.write_var_int(&len(keys.len() + other.len())?)?;
    let write_registry = |out: &mut Vec<u8>,
                          registry: &str,
                          entries: &[(&str, &[u16])]|
     -> Result<(), pumpkin_protocol::ser::WritingError> {
        out.write_string(registry)?;
        out.write_var_int(&len(entries.len())?)?;
        for (name, values) in entries {
            out.write_string_bounded(name, u16::MAX as usize)?;
            out.write_list(values, |p, &id| p.write_var_int(&VarInt::from(id)))?;
        }
        Ok(())
    };
    for key in keys {
        let vanilla = get_latest_map(key);
        let own: HashMap<&str, &[u16]> = tags
            .iter()
            .filter(|t| t.registry == key)
            .map(|t| (t.name.as_str(), t.ids.as_slice()))
            .collect();
        let mut entries: Vec<(&str, &[u16])> = vanilla
            .entries()
            .filter(|(name, _)| {
                !(own_conventions && name.starts_with("c:") && !own.contains_key(**name))
            })
            .map(|(name, tag)| (*name, own.get(name).copied().unwrap_or(tag.1)))
            .collect();
        let mut added: Vec<(&str, &[u16])> = own
            .iter()
            .filter(|(name, _)| !vanilla.contains_key(**name))
            .map(|(name, ids)| (*name, *ids))
            .collect();
        added.sort_unstable_by_key(|(name, _)| *name);
        entries.extend(added);
        write_registry(
            &mut out,
            &format!("minecraft:{}", key.identifier_string()),
            &entries,
        )?;
    }
    for registry in &other {
        let mut entries: Vec<(&str, &[u16])> = registry
            .tags
            .iter()
            .map(|(name, ids)| (name.as_str(), ids.as_slice()))
            .collect();
        entries.sort_unstable_by_key(|(name, _)| *name);
        write_registry(&mut out, &registry.registry, &entries)?;
    }
    Ok(out)
}

/// Every tag `raw` holds, resolved: those of [`RegistryKey`]s, then the other registries'.
fn resolve(raw: &RawTags, ids: DynamicIds<'_>) -> (Vec<ExtensionTag>, Vec<OtherRegistryTags>) {
    let mut tags = Vec::new();
    for (&key, files) in &raw.tags {
        tags.extend(
            Resolver::new(key, files, &raw.replaced)
                .with_ids(ids)
                .resolve_all(),
        );
    }
    let no_replaced = HashSet::new();
    let other: Vec<OtherRegistryTags> = raw
        .other
        .iter()
        .map(|(registry, files)| {
            let of_registry = |name: &str| ids(registry, name);
            let mut resolver = Resolver::new(RegistryKey::Block, files, &no_replaced);
            resolver.other = Some(&of_registry);
            OtherRegistryTags {
                registry: registry.clone(),
                tags: resolver
                    .resolve_all()
                    .into_iter()
                    .map(|tag| (tag.name, tag.ids))
                    .collect(),
            }
        })
        .collect();
    (tags, other)
}

/// Resolves the tags read and installs them, once.
fn install(raw: &RawTags, ids: DynamicIds<'_>) {
    if raw.is_empty() {
        return;
    }
    let (tags, other) = resolve(raw, ids);
    if !other.is_empty()
        && let Err(error) = tag_extension::install_other(other)
    {
        warn!("Could not install datapack tags of other registries: {error}");
    }
    let count = tags.len();
    match tag_extension::install(tags) {
        Ok(()) => info!("Installed {count} datapack tag(s)"),
        Err(tag_extension::InstallError::AlreadyInstalled) => {
            info!("Datapack tags are only read at startup; /reload leaves them as they were");
        }
        Err(error) => warn!("Could not install datapack tags: {error}"),
    }
}

fn namespaced(id: &str) -> String {
    if id.contains(':') {
        id.to_owned()
    } else {
        format!("minecraft:{id}")
    }
}

/// Members of each tag, by raw id, with the names they go by.
type Members = Vec<(String, u16)>;

struct Resolver<'a> {
    key: RegistryKey,
    files: &'a BTreeMap<String, Vec<Entry>>,
    replaced: &'a HashSet<(RegistryKey, String)>,
    done: HashMap<String, Option<Members>>,
    /// Raw ids of datapack registries' entries (by registry id, entry name).
    ids: Option<DynamicIds<'a>>,
    /// A registry outside [`RegistryKey`]: no vanilla tags, ids from this.
    other: Option<OtherIds<'a>>,
}

impl<'a> Resolver<'a> {
    fn new(
        key: RegistryKey,
        files: &'a BTreeMap<String, Vec<Entry>>,
        replaced: &'a HashSet<(RegistryKey, String)>,
    ) -> Self {
        Self {
            key,
            files,
            replaced,
            done: HashMap::new(),
            ids: None,
            other: None,
        }
    }

    fn with_ids(mut self, ids: DynamicIds<'a>) -> Self {
        self.ids = Some(ids);
        self
    }

    /// Vanilla's tags of the registry (none for a registry outside [`RegistryKey`]).
    fn vanilla(&self, name: &str) -> Option<&'static pumpkin_data::tag::Tag> {
        if self.other.is_some() {
            return None;
        }
        get_latest_map(self.key).get(name).copied()
    }

    fn includes(&self, name: &str) -> &'static [&'static str] {
        if self.other.is_some() {
            &[]
        } else {
            get_tag_includes(self.key, name)
        }
    }

    fn id_of(&self, name: &str) -> Option<u16> {
        if let Some(other) = self.other {
            return other(name);
        }
        match self.key {
            RegistryKey::Block => Block::from_name(name)
                .map(|block| block.id.as_u16())
                .or_else(|| past_state_id(name)),
            RegistryKey::Item => Item::from_registry_key(name).map(|item| item.id),
            RegistryKey::EntityType => EntityType::from_name(name).map(|entity| entity.id),
            RegistryKey::Fluid => pumpkin_data::fluid::Fluid::from_registry_key(
                name.strip_prefix("minecraft:").unwrap_or(name),
            )
            .map(|fluid| fluid.id)
            .or_else(|| {
                crate::data::synced_registry_extension::built_in_id("minecraft:fluid", name)
            }),
            // Vanilla's, or a pack's own once installed (before the tags are read).
            RegistryKey::WorldgenBiome => {
                Biome::from_name(name.strip_prefix("minecraft:").unwrap_or(name))
                    .map(|biome| u16::from(biome.id))
            }
            RegistryKey::DamageType => self.ids.and_then(|ids| ids("minecraft:damage_type", name)),
            RegistryKey::Enchantment => self.ids.and_then(|ids| ids("minecraft:enchantment", name)),
            _ => None,
        }
    }

    /// The tags the files define, and every vanilla tag that includes one of
    /// them, directly or not: its members change with them.
    fn affected(&self) -> BTreeSet<String> {
        let mut affected: BTreeSet<String> = self.files.keys().cloned().collect();
        if self.other.is_some() {
            return affected;
        }
        let vanilla = get_latest_map(self.key);
        loop {
            let before = affected.len();
            for name in vanilla.keys() {
                if !affected.contains(*name)
                    && get_tag_includes(self.key, name)
                        .iter()
                        .any(|inc| affected.contains(*inc))
                {
                    affected.insert((*name).to_owned());
                }
            }
            if affected.len() == before {
                return affected;
            }
        }
    }

    fn resolve_all(mut self) -> Vec<ExtensionTag> {
        let mut tags = Vec::new();
        for name in self.affected() {
            let Some(members) = self.resolve(&name, &mut Vec::new()) else {
                continue;
            };
            let (values, ids) = members
                .into_iter()
                .map(|(member, id)| {
                    let bare = member.strip_prefix("minecraft:").unwrap_or(&member);
                    (bare.to_owned(), id)
                })
                .unzip();
            tags.push(ExtensionTag {
                registry: self.key,
                name,
                values,
                ids,
            });
        }
        tags
    }

    /// A tag's members, or `None` when a required entry is missing — vanilla
    /// then drops the tag, and Pumpkin keeps its generated one.
    fn resolve(&mut self, name: &str, stack: &mut Vec<String>) -> Option<Members> {
        if let Some(done) = self.done.get(name) {
            return done.clone();
        }
        if stack.iter().any(|s| s == name) {
            warn!("Tag {name} includes itself");
            return None;
        }
        stack.push(name.to_owned());
        let members = self.members(name, stack);
        stack.pop();
        self.done.insert(name.to_owned(), members.clone());
        members
    }

    fn members(&mut self, name: &str, stack: &mut Vec<String>) -> Option<Members> {
        let mut members: Members = Vec::new();
        let push = |members: &mut Members, entry: (String, u16)| {
            if !members.iter().any(|(_, id)| *id == entry.1) {
                members.push(entry);
            }
        };

        // Vanilla's entries, unless a datapack replaced the tag; and what the
        // tags it includes have gained since.
        if !self.replaced.contains(&(self.key, name.to_owned()))
            && let Some(vanilla) = self.vanilla(name)
        {
            for (value, id) in vanilla.0.iter().zip(vanilla.1) {
                push(&mut members, (namespaced(value), *id));
            }
            for include in self.includes(name) {
                for entry in self.resolve(include, stack)? {
                    push(&mut members, entry);
                }
            }
        }

        let files = self.files;
        for entry in files.get(name).into_iter().flatten() {
            if entry.remove {
                let removed: Vec<u16> = if let Some(tag) = entry.id.strip_prefix('#') {
                    let tag = namespaced(tag);
                    let known = files.contains_key(&tag) || self.vanilla(&tag).is_some();
                    known
                        .then(|| self.resolve(&tag, stack))
                        .flatten()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|(_, id)| id)
                        .collect()
                } else {
                    self.id_of(&namespaced(&entry.id)).into_iter().collect()
                };
                // A vanilla tag including this one keeps a removed vanilla member: the
                // generated tags are flattened, so its own entries cannot be told apart.
                members.retain(|(_, id)| !removed.contains(id));
                continue;
            }
            if let Some(tag) = entry.id.strip_prefix('#') {
                let tag = namespaced(tag);
                let known = files.contains_key(&tag) || self.vanilla(&tag).is_some();
                match known.then(|| self.resolve(&tag, stack)).flatten() {
                    Some(entries) => entries.into_iter().for_each(|e| push(&mut members, e)),
                    None if entry.required => {
                        warn!("Tag {name}: tag #{tag} is missing; tag skipped");
                        return None;
                    }
                    None => {}
                }
            } else {
                let id = namespaced(&entry.id);
                match self.id_of(&id) {
                    Some(raw) => push(&mut members, (id, raw)),
                    None if entry.required => {
                        warn!("Tag {name}: {id} is not registered; tag skipped");
                        return None;
                    }
                    None => {}
                }
            }
        }
        Some(members)
    }
}

/// A block of the dump past Pumpkin's 16-bit state ids (not installed): its raw id, so that
/// the tags a client is sent name it as a real server's do.
fn past_state_id(name: &str) -> Option<u16> {
    let name = if name.contains(':') {
        name.to_owned()
    } else {
        format!("minecraft:{name}")
    };
    crate::data::block_extension::past_state_ids()
        .iter()
        .find(|(n, _)| *n == name)
        .map(|&(_, id)| id)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};

    use pumpkin_data::Block;
    use pumpkin_data::tag::{RegistryKey, get_latest_map};
    use pumpkin_data::tag_extension::ExtensionTag;

    use super::{Entry, Resolver};

    fn entry(id: &str, required: bool) -> Entry {
        Entry {
            id: id.to_owned(),
            required,
            remove: false,
        }
    }

    fn removal(id: &str) -> Entry {
        Entry {
            id: id.to_owned(),
            required: false,
            remove: true,
        }
    }

    #[test]
    fn fabric_removals_take_entries_out_after_the_files_own() {
        let stone = Block::STONE.id.as_u16();
        let oak = Block::OAK_LOG.id.as_u16();
        let files = BTreeMap::from([(
            "minecraft:oak_logs".to_owned(),
            vec![
                entry("stone", true),
                removal("minecraft:oak_log"),
                removal("othermod:missing"),
            ],
        )]);
        let tags = resolve(&files, &HashSet::new());
        let tag = ids(&tags, "minecraft:oak_logs").unwrap();
        assert!(tag.contains(&stone));
        assert!(!tag.contains(&oak));

        // A later pack's value adds it back.
        let files = BTreeMap::from([(
            "minecraft:oak_logs".to_owned(),
            vec![
                removal("minecraft:oak_log"),
                entry("minecraft:oak_log", true),
            ],
        )]);
        let tags = resolve(&files, &HashSet::new());
        assert!(ids(&tags, "minecraft:oak_logs").unwrap().contains(&oak));
    }

    fn resolve(
        files: &BTreeMap<String, Vec<Entry>>,
        replaced: &HashSet<(RegistryKey, String)>,
    ) -> Vec<ExtensionTag> {
        Resolver::new(RegistryKey::Block, files, replaced).resolve_all()
    }

    fn ids<'a>(tags: &'a [ExtensionTag], name: &str) -> Option<&'a [u16]> {
        tags.iter().find(|t| t.name == name).map(|t| &t.ids[..])
    }

    #[test]
    fn additions_reach_the_vanilla_tags_that_include_them() {
        let stone = Block::STONE.id.as_u16();
        let files = BTreeMap::from([(
            "minecraft:oak_logs".to_owned(),
            vec![entry("stone", true), entry("othermod:missing", false)],
        )]);
        let tags = resolve(&files, &HashSet::new());

        // oak_logs <- logs_that_burn <- logs <- mineable/axe, each by `#`.
        for name in [
            "minecraft:oak_logs",
            "minecraft:logs_that_burn",
            "minecraft:logs",
            "minecraft:mineable/axe",
        ] {
            let tag = ids(&tags, name).unwrap_or_else(|| panic!("{name} not resolved"));
            assert!(tag.contains(&stone), "{name} lacks stone");
            let vanilla = get_latest_map(RegistryKey::Block).get(name).unwrap().1;
            assert_eq!(tag.len(), vanilla.len() + 1, "{name}");
        }
        assert!(ids(&tags, "minecraft:mineable/pickaxe").is_none());
        let oak = tags
            .iter()
            .find(|t| t.name == "minecraft:oak_logs")
            .unwrap();
        assert_eq!(oak.values.last().map(String::as_str), Some("stone"));
    }

    #[test]
    fn biome_tags_resolve_to_the_synced_ids() {
        // The generated biome tags use the ids `Biome` has.
        let (values, vanilla_ids) = get_latest_map(RegistryKey::WorldgenBiome)
            .get("minecraft:is_ocean")
            .unwrap();
        for (value, id) in values.iter().zip(*vanilla_ids) {
            let biome = pumpkin_data::biome::Biome::from_name(value).unwrap();
            assert_eq!(u16::from(biome.id), *id, "{value}");
        }
        let plains = u16::from(pumpkin_data::biome::Biome::PLAINS.id);
        let files = BTreeMap::from([(
            "waystones:has_structure/test".to_owned(),
            vec![
                entry("minecraft:plains", true),
                entry("#minecraft:is_ocean", true),
            ],
        )]);
        let tags = Resolver::new(RegistryKey::WorldgenBiome, &files, &HashSet::new()).resolve_all();
        let tag = ids(&tags, "waystones:has_structure/test").unwrap();
        assert_eq!(tag[0], plains);
        assert_eq!(tag.len(), 1 + vanilla_ids.len());
    }

    #[test]
    fn replace_and_missing_entries() {
        let stone = Block::STONE.id.as_u16();
        let files = BTreeMap::from([
            ("minecraft:oak_logs".to_owned(), vec![entry("stone", true)]),
            (
                "verse:broken".to_owned(),
                vec![entry("stone", true), entry("othermod:missing", true)],
            ),
            (
                "verse:nested".to_owned(),
                vec![
                    entry("#minecraft:oak_logs", true),
                    entry("#verse:absent", false),
                ],
            ),
        ]);
        let replaced = HashSet::from([(RegistryKey::Block, "minecraft:oak_logs".to_owned())]);
        let tags = resolve(&files, &replaced);

        assert_eq!(ids(&tags, "minecraft:oak_logs"), Some(&[stone][..]));
        assert_eq!(ids(&tags, "verse:nested"), Some(&[stone][..]));
        assert!(ids(&tags, "verse:broken").is_none());
    }
}
