//! Blocks of an installed block extension in the pump chunk format.
//!
//! An integration test, so it has a process of its own: `block_extension::install`
//! writes a process-wide slot, and the unit tests must keep running without one.
//! For the same reason there is one test here.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use pumpkin_data::block_extension::{ExtensionBlock, PropertyDef, install, property_slots};
use pumpkin_data::block_properties::NoteblockInstrument;
use pumpkin_data::block_state::PistonBehavior;
use pumpkin_data::{Block, BlockId, BlockState, BlockStateId};
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector2::Vector2;
use pumpkin_world::chunk::ChunkData;
use pumpkin_world::tick::{ScheduledTick, TickPriority};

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
    id: u16,
    first_state: u16,
    states: u16,
    properties: &'static [PropertyDef],
) -> &'static Block {
    let states: &'static [BlockState] = Box::leak(
        (0..states)
            .map(|offset| BlockState {
                id: BlockStateId::extended(first_state + offset).unwrap(),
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
        id: BlockId::extended(id).unwrap(),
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
        default_state: &states[0],
        states,
        property_slots: property_slots(properties),
        flammable: None,
        experience: None,
        loot_table: None,
    }))
}

fn round_trip(chunk: &ChunkData) -> ChunkData {
    let bytes = chunk.internal_to_pump_bytes();
    ChunkData::internal_from_pump_bytes(&bytes, Vector2::new(chunk.x, chunk.z))
        .expect("the pump chunk reads back")
}

fn block_at(chunk: &ChunkData, x: usize, y: i32, z: usize) -> BlockStateId {
    chunk
        .section
        .get_block_absolute_y(x, y, z)
        .expect("inside the chunk")
}

#[test]
fn extension_blocks_survive_the_pump_round_trip() {
    let marker_state = BlockStateId::COUNT;
    let lamp_first = marker_state + 1;
    let past_the_extension = lamp_first + 8;

    // Before the extension is installed its ids are unknown: they read as air.
    let stale = ChunkData::empty(0, 0);
    stale.set_block_absolute_y(1, 0, 1, BlockStateId::extended(lamp_first + 5).unwrap());
    assert_eq!(block_at(&round_trip(&stale), 1, 0, 1), BlockStateId::AIR);

    let marker = leak_block("pump_test:marker", BlockId::COUNT, marker_state, 1, &[]);
    let lamp = leak_block(
        "pump_test:lamp",
        BlockId::COUNT + 1,
        lamp_first,
        8,
        &LAMP_PROPERTIES,
    );
    install(vec![
        ExtensionBlock {
            block: marker,
            properties: &[],
        },
        ExtensionBlock {
            block: lamp,
            properties: &LAMP_PROPERTIES,
        },
    ])
    .expect("the extension installs");

    let marker_id = marker.default_state.id;
    let lamp_lit_west = lamp.states[4].id;
    let lamp_unlit_east = lamp.states[7].id;

    let chunk = ChunkData::empty(0, 0);
    // Section at y 0..16: a few blocks, the indexed palette (mode 1).
    chunk.set_block_absolute_y(1, 0, 1, lamp_lit_west);
    chunk.set_block_absolute_y(2, 0, 1, lamp_unlit_east);
    chunk.set_block_absolute_y(3, 0, 1, marker_id);
    chunk.set_block_absolute_y(4, 0, 1, Block::STONE.default_state.id);
    // Section at y 16..32: one mod block throughout, the homogeneous palette (mode 0).
    for y in 16..32 {
        for z in 0..16 {
            for x in 0..16 {
                chunk.set_block_absolute_y(x, y, z, marker_id);
            }
        }
    }
    // Section at y 32..48: more than 256 distinct states, the dense cube (mode 2).
    let mut dense = Vec::new();
    for index in 0..300u16 {
        let (x, y, z) = (
            usize::from(index % 16),
            32 + i32::from(index / 256),
            usize::from(index / 16 % 16),
        );
        let id = BlockStateId::new(index + 1).unwrap();
        chunk.set_block_absolute_y(x, y, z, id);
        dense.push((x, y, z, id));
    }
    chunk.set_block_absolute_y(0, 40, 0, lamp_lit_west);
    chunk.set_block_absolute_y(1, 40, 0, marker_id);

    // A scheduled tick of a mod block, and one of a vanilla block.
    for (x, value) in [(1, lamp), (4, &Block::STONE)] {
        chunk.block_ticks.schedule_tick(
            &ScheduledTick {
                delay: 4,
                priority: TickPriority::Normal,
                position: BlockPos::new(x, 0, 1),
                value,
            },
            0,
        );
    }

    let reloaded = round_trip(&chunk);

    assert_eq!(block_at(&reloaded, 1, 0, 1), lamp_lit_west);
    assert_eq!(block_at(&reloaded, 2, 0, 1), lamp_unlit_east);
    assert_eq!(block_at(&reloaded, 3, 0, 1), marker_id);
    assert_eq!(block_at(&reloaded, 4, 0, 1), Block::STONE.default_state.id);
    assert_eq!(block_at(&reloaded, 5, 0, 1), BlockStateId::AIR);
    assert_eq!(block_at(&reloaded, 7, 20, 9), marker_id);
    for (x, y, z, id) in dense {
        assert_eq!(block_at(&reloaded, x, y, z), id);
    }
    assert_eq!(block_at(&reloaded, 0, 40, 0), lamp_lit_west);
    assert_eq!(block_at(&reloaded, 1, 40, 0), marker_id);

    let mut ticks: Vec<_> = reloaded
        .block_ticks
        .to_vec()
        .into_iter()
        .map(|tick| (tick.position.0.x, tick.value.name))
        .collect();
    ticks.sort_unstable();
    assert_eq!(ticks, [(1, "pump_test:lamp"), (4, "stone")]);

    // An id past the installed extension is still air, not an out-of-range state.
    let chunk = ChunkData::empty(0, 0);
    chunk.set_block_absolute_y(0, 0, 0, lamp_lit_west);
    let mut pump = chunk.internal_to_pump_bytes().to_vec();
    let raw = lamp_lit_west.as_u16().to_be_bytes();
    let at = pump
        .windows(2)
        .position(|pair| pair == raw)
        .expect("the lamp's id is in the palette");
    pump[at..at + 2].copy_from_slice(&past_the_extension.to_be_bytes());
    let reloaded =
        ChunkData::internal_from_pump_bytes(&pump, Vector2::new(0, 0)).expect("still reads");
    assert_eq!(block_at(&reloaded, 0, 0, 0), BlockStateId::AIR);
}
