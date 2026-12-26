//! Generic hooks at the points mod loaders post entity events.
//!
//! Vanilla has no event at these points; mod loaders do, and a mod mapped onto Pumpkin
//! registers a hook for each (`NeoForge`'s `LivingDamageEvent.Pre` / `Post`,
//! `PlayerInteractEvent.EntityInteract`, `EntityJoinLevelEvent`). Every hook runs, in the order
//! they were added, as event listeners do. With none added, each point costs one relaxed load.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use pumpkin_data::damage::DamageType;
use pumpkin_util::Hand;
use pumpkin_util::math::vector3::Vector3;

use super::EntityBase;
use super::player::Player;

/// A list of hooks of one kind, with a flag read on the hot path.
struct Hooks<H> {
    any: AtomicBool,
    list: RwLock<Vec<H>>,
}

impl<H: Copy> Hooks<H> {
    const fn new() -> Self {
        Self {
            any: AtomicBool::new(false),
            list: RwLock::new(Vec::new()),
        }
    }

    fn add(&self, hook: H) {
        self.list
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(hook);
        self.any.store(true, Ordering::Release);
    }

    /// The hooks, when there are any (a copy: a hook may add another).
    fn get(&self) -> Option<Vec<H>> {
        if !self.any.load(Ordering::Acquire) {
            return None;
        }
        Some(
            self.list
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
    }
}

// ------------------------------------------------------------------------------- damage

/// The damage a living entity is taking, as `LivingEntity.actuallyHurt` sees it.
pub struct DamageContext<'a> {
    /// The entity taking the damage.
    pub victim: &'a dyn EntityBase,
    pub damage_type: DamageType,
    /// The entity that dealt it (an arrow), if any.
    pub source: Option<&'a dyn EntityBase>,
    /// The entity responsible (the arrow's shooter), if any.
    pub cause: Option<&'a dyn EntityBase>,
    /// The damage `actuallyHurt` was called with, before armour and effects.
    pub original: f32,
}

/// A hook run on the damage left before absorption.
///
/// It runs once armour, enchantments and effects reduced the damage: it gets that damage and
/// returns the damage to go on with (`NeoForge`'s `LivingDamageEvent.Pre`, whose
/// `setNewDamage` replaces it).
pub type DamagePreHook = fn(&DamageContext<'_>, f32) -> f32;

/// What a hit did, for a [`DamagePostHook`].
#[derive(Clone, Copy, Default)]
pub struct DamageOutcome {
    /// The damage after every reduction but absorption (after the pre hooks).
    pub inflicted: f32,
    /// The part that reached the entity's health (after absorption).
    pub health: f32,
}

/// A hook run at the end of a hit that reached `actuallyHurt`, after the knockback, the death
/// and the hurt triggers (`NeoForge`'s `LivingDamageEvent.Post`, posted at the end of
/// `hurtServer`).
pub type DamagePostHook = fn(&DamageContext<'_>, &DamageOutcome);

static DAMAGE_PRE: Hooks<DamagePreHook> = Hooks::new();
static DAMAGE_POST: Hooks<DamagePostHook> = Hooks::new();

thread_local! {
    /// The outcome of the last `actually_hurt` on this thread, read by `damage_with_context`
    /// for the post hooks (a mob replacing `actually_hurt` without calling it leaves none).
    static LAST_OUTCOME: Cell<Option<DamageOutcome>> = const { Cell::new(None) };
}

/// Adds a [`DamagePreHook`].
pub fn add_damage_pre_hook(hook: DamagePreHook) {
    DAMAGE_PRE.add(hook);
}

/// Adds a [`DamagePostHook`].
pub fn add_damage_post_hook(hook: DamagePostHook) {
    DAMAGE_POST.add(hook);
}

/// Whether any post hook is there (the caller builds the context only then).
pub(crate) fn has_damage_post_hooks() -> bool {
    DAMAGE_POST.any.load(Ordering::Acquire)
}

/// Runs the pre hooks: the damage to go on with.
pub(crate) fn run_damage_pre(context: &DamageContext<'_>, damage: f32) -> f32 {
    let Some(hooks) = DAMAGE_PRE.get() else {
        return damage;
    };
    hooks
        .into_iter()
        .fold(damage, |damage, hook| hook(context, damage))
}

/// Records what `actually_hurt` did, for the post hooks.
pub(crate) fn record_damage_outcome(outcome: DamageOutcome) {
    if has_damage_post_hooks() {
        LAST_OUTCOME.with(|last| last.set(Some(outcome)));
    }
}

/// Forgets the last outcome, before an `actually_hurt` call.
pub(crate) fn clear_damage_outcome() {
    if has_damage_post_hooks() {
        LAST_OUTCOME.with(|last| last.set(None));
    }
}

/// Runs the post hooks with the outcome `actually_hurt` recorded, if it did.
pub(crate) fn run_damage_post(context: &DamageContext<'_>) {
    let Some(hooks) = DAMAGE_POST.get() else {
        return;
    };
    let Some(outcome) = LAST_OUTCOME.with(Cell::take) else {
        return;
    };
    for hook in hooks {
        hook(context, &outcome);
    }
}

// ----------------------------------------------------------------------------- interact

/// A hook run when a player interacts with an entity (a right click).
///
/// It runs before the entity's and the held item's own interactions: `NeoForge`'s
/// `PlayerInteractEvent.EntityInteract`, posted at the top of `Player.interactOn`. It gets the player, the target, the hand and the hit
/// location, and returns `Some(consumed)` to cancel the interaction with that result (nothing
/// else runs), `None` to let it go on.
pub type EntityInteractHook =
    fn(&Arc<Player>, &Arc<dyn EntityBase>, Hand, Option<Vector3<f64>>) -> Option<bool>;

static ENTITY_INTERACT: Hooks<EntityInteractHook> = Hooks::new();

/// Adds an [`EntityInteractHook`].
pub fn add_entity_interact_hook(hook: EntityInteractHook) {
    ENTITY_INTERACT.add(hook);
}

/// Runs the interact hooks (every one): the result of the last that cancelled, if any did.
pub(crate) fn run_entity_interact(
    player: &Arc<Player>,
    target: &Arc<dyn EntityBase>,
    hand: Hand,
    location: Option<Vector3<f64>>,
) -> Option<bool> {
    let hooks = ENTITY_INTERACT.get()?;
    let mut result = None;
    for hook in hooks {
        if let Some(consumed) = hook(player, target, hand, location) {
            result = Some(consumed);
        }
    }
    result
}

// --------------------------------------------------------------------------------- join

/// A hook run when an entity is about to join a world, before it is added.
///
/// Spawned, or loaded with its chunk (`loaded_from_disk`): `NeoForge`'s `EntityJoinLevelEvent`, posted by its
/// entity section manager's `addEntity`. Returns whether the entity is added. Players join
/// through their own path and run no hook.
pub type EntityJoinHook = fn(&Arc<dyn EntityBase>, bool) -> bool;

static ENTITY_JOIN: Hooks<EntityJoinHook> = Hooks::new();

thread_local! {
    /// Set while a chunk's saved entities are added.
    static LOADING_FROM_DISK: Cell<bool> = const { Cell::new(false) };
}

/// Adds an [`EntityJoinHook`].
pub fn add_entity_join_hook(hook: EntityJoinHook) {
    ENTITY_JOIN.add(hook);
}

/// While held, the entities added on this thread count as loaded from disk.
pub(crate) struct LoadingFromDisk(bool);

impl LoadingFromDisk {
    pub(crate) fn enter() -> Self {
        Self(LOADING_FROM_DISK.with(|l| l.replace(true)))
    }
}

impl Drop for LoadingFromDisk {
    fn drop(&mut self) {
        LOADING_FROM_DISK.with(|l| l.set(self.0));
    }
}

/// Runs the join hooks (every one): whether the entity is added.
pub(crate) fn run_entity_join(entity: &Arc<dyn EntityBase>) -> bool {
    let Some(hooks) = ENTITY_JOIN.get() else {
        return true;
    };
    let from_disk = LOADING_FROM_DISK.with(Cell::get);
    let mut added = true;
    for hook in hooks {
        added &= hook(entity, from_disk);
    }
    added
}
