//! A world's record of the block extension's raw ids.
//!
//! The pump chunk format stores raw block state ids (and raw block ids in its
//! scheduled ticks). Vanilla's ids are fixed by the build; an extension's come
//! from whatever was installed at start-up, so a world saved with one set of
//! extension blocks and opened with another would show other blocks, silently.
//!
//! The ids the extension had are therefore written beside the world
//! ([`FILE_NAME`]) and compared at every start: when a block the world was
//! saved with has moved or is gone, and the world holds raw ids, the server
//! refuses to start. Formats that save block names (Anvil, Linear) are not
//! concerned: the record is just brought up to date.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use pumpkin_data::block_extension;
use pumpkin_data::{Block, BlockId};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

/// The record's name, in the world's folder.
pub const FILE_NAME: &str = "block_extension_ids.json";

/// Where one extension block sits in the raw id space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockIds {
    /// Its raw block id.
    pub block: u16,
    /// The raw id of its first state.
    pub first_state: u16,
    /// How many states it has.
    pub states: u16,
}

#[derive(Default, Serialize, Deserialize)]
struct Record {
    /// By full block name.
    blocks: BTreeMap<String, BlockIds>,
}

/// The installed extension's blocks, by name.
#[must_use]
pub fn installed() -> BTreeMap<String, BlockIds> {
    (BlockId::COUNT..block_extension::block_count())
        .filter_map(BlockId::registered)
        .map(Block::from_id)
        .filter_map(|block| {
            let ids = BlockIds {
                block: block.id.as_u16(),
                first_state: block.states.first()?.id.as_u16(),
                states: u16::try_from(block.states.len()).ok()?,
            };
            Some((block.name.to_owned(), ids))
        })
        .collect()
}

/// The blocks of `saved` that `current` lacks or has at other ids.
#[must_use]
pub fn moved<'a>(
    saved: &'a BTreeMap<String, BlockIds>,
    current: &BTreeMap<String, BlockIds>,
) -> Vec<&'a str> {
    saved
        .iter()
        .filter(|(name, ids)| current.get(*name) != Some(ids))
        .map(|(name, _)| name.as_str())
        .collect()
}

fn holds_pump_regions(dir: &Path, depth: u8) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let path = entry.path();
        if path.is_dir() {
            depth > 0 && holds_pump_regions(&path, depth - 1)
        } else {
            path.extension()
                .is_some_and(|extension| extension == "pump")
        }
    })
}

/// Compares the installed block extension with the one `world` was last opened
/// with, and records the installed one. Call once at start-up, after the
/// extension is installed and before any chunk is read.
///
/// `pump_configured` is whether chunks are saved in the pump format; a world
/// that still holds pump region files counts too (they are read, and converted
/// when another format is configured).
///
/// # Errors
///
/// When the world holds raw ids and a block it was saved with has other ids
/// now, or none: the message says which, and what to do. Nothing is written.
pub fn check(world: &Path, pump_configured: bool) -> Result<(), String> {
    check_against(world, pump_configured, &installed())
}

fn check_against(
    world: &Path,
    pump_configured: bool,
    current: &BTreeMap<String, BlockIds>,
) -> Result<(), String> {
    let path = world.join(FILE_NAME);
    let saved = fs::read_to_string(&path).ok().and_then(|text| {
        serde_json::from_str::<Record>(&text)
            .inspect_err(|error| warn!("Could not read {}: {error}; written anew", path.display()))
            .ok()
            .map(|record| record.blocks)
    });

    if let Some(saved) = &saved {
        if saved == current {
            return Ok(());
        }
        let moved = moved(saved, current);
        if !moved.is_empty() {
            if pump_configured || holds_pump_regions(world, 6) {
                let examples = moved.iter().take(5).copied().collect::<Vec<_>>().join(", ");
                return Err(format!(
                    "The world at {} was saved with other raw ids for {} extension block(s) \
                     ({examples}{}). Its pump region files hold raw block state ids, so those \
                     blocks would load as other blocks. Start the server with the set of mods \
                     the world was saved with; to keep the world under another set, first \
                     convert it with that earlier set to a format that saves block names \
                     (`type = \"anvil\"` under `[world.chunk]`). Delete {} only if the world \
                     holds none of these blocks.",
                    world.display(),
                    moved.len(),
                    if moved.len() > 5 { ", ..." } else { "" },
                    path.display(),
                ));
            }
            info!(
                "{} extension block(s) changed raw ids since {} was last opened; its chunks \
                 save block names, so nothing is lost",
                moved.len(),
                world.display()
            );
        }
    } else if current.is_empty() {
        // No extension and no record: a vanilla world, left alone.
        return Ok(());
    }

    let record = Record {
        blocks: current.clone(),
    };
    let written = fs::create_dir_all(world)
        .map_err(|error| error.to_string())
        .and_then(|()| serde_json::to_string(&record).map_err(|error| error.to_string()))
        .and_then(|text| fs::write(&path, text).map_err(|error| error.to_string()));
    if let Err(error) = written {
        warn!("Could not write {}: {error}", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use super::{BlockIds, FILE_NAME, check_against, moved};

    fn ids(block: u16, first_state: u16, states: u16) -> BlockIds {
        BlockIds {
            block,
            first_state,
            states,
        }
    }

    fn table(entries: &[(&str, BlockIds)]) -> BTreeMap<String, BlockIds> {
        entries
            .iter()
            .map(|(name, ids)| ((*name).to_owned(), *ids))
            .collect()
    }

    #[test]
    fn a_block_added_after_the_others_moves_nothing() {
        let saved = table(&[("a:lamp", ids(1200, 40000, 8))]);
        let current = table(&[
            ("a:lamp", ids(1200, 40000, 8)),
            ("b:crate", ids(1201, 40008, 1)),
        ]);
        assert!(moved(&saved, &current).is_empty());
    }

    #[test]
    fn a_renumbered_resized_or_missing_block_is_reported() {
        let saved = table(&[
            ("a:lamp", ids(1200, 40000, 8)),
            ("a:dial", ids(1201, 40008, 2)),
            ("a:gone", ids(1202, 40010, 1)),
            ("a:kept", ids(1203, 40011, 1)),
        ]);
        let current = table(&[
            ("a:lamp", ids(1201, 40002, 8)),
            ("a:dial", ids(1201, 40008, 4)),
            ("a:kept", ids(1203, 40011, 1)),
        ]);
        assert_eq!(moved(&saved, &current), ["a:dial", "a:gone", "a:lamp"]);
    }

    #[test]
    fn a_pump_world_refuses_moved_blocks_and_a_named_one_follows() {
        let first = table(&[("a:lamp", ids(1200, 40000, 8))]);
        let second = table(&[("a:lamp", ids(1201, 40002, 8))]);

        // Pump configured: recorded at the first start, refused once the block moved,
        // and the record is left as it was.
        let dir = tempfile::tempdir().expect("a temporary directory");
        let world = dir.path().join("world");
        assert_eq!(check_against(&world, true, &first), Ok(()));
        let recorded = fs::read_to_string(world.join(FILE_NAME)).expect("the record");
        assert_eq!(check_against(&world, true, &first), Ok(()));
        let refusal = check_against(&world, true, &second).expect_err("moved ids");
        assert!(refusal.contains("a:lamp"), "{refusal}");
        assert_eq!(
            fs::read_to_string(world.join(FILE_NAME)).expect("the record"),
            recorded
        );

        // Names on disk: the record follows the extension.
        assert_eq!(check_against(&world, false, &second), Ok(()));
        assert_eq!(check_against(&world, true, &second), Ok(()));

        // Another format configured, but pump region files still there to convert.
        let region = world.join("region");
        fs::create_dir_all(&region).expect("the region folder");
        fs::write(region.join("r.0.0.pump"), b"").expect("a region file");
        assert!(check_against(&world, false, &first).is_err());

        // A world without an extension or a record gets none.
        let vanilla = dir.path().join("vanilla");
        assert_eq!(check_against(&vanilla, true, &BTreeMap::new()), Ok(()));
        assert!(!vanilla.exists());
    }
}
