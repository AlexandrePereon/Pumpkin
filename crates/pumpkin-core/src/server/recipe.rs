use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use pumpkin_data::item_stack::ItemStack;
use pumpkin_inventory::crafting::recipe_provider::RecipeProvider;
use pumpkin_inventory::crafting::recipes::RecipeInputInventory;
pub use pumpkin_protocol::codec::recipe::DynamicRecipe;

/// A crafting recipe matched by code: the result for a grid, if it matches.
pub type SpecialCraftingRecipe =
    Box<dyn Fn(&dyn RecipeInputInventory) -> Option<ItemStack> + Send + Sync>;

/// A datapack recipe of a type the server does not model (a mod's own recipe serializer),
/// as its file holds it: whoever handles that type reads it.
#[derive(Clone, Debug)]
pub struct RawRecipe {
    /// The recipe's id (`namespace:path` of its file).
    pub id: String,
    /// Its `type` field, namespaced.
    pub recipe_type: String,
    /// The whole file.
    pub json: serde_json::Value,
}

pub struct RecipeManager {
    dynamic_recipes: RwLock<Vec<DynamicRecipe>>,
    /// The enabled packs' recipes of types not parsed above, by id.
    raw_recipes: RwLock<Option<Arc<[RawRecipe]>>>,
    /// Bumped each time `raw_recipes` is replaced, so readers can cache what they built.
    raw_revision: AtomicU64,
    /// Kept across datapack reloads, which replace only the data recipes.
    special_crafting: RwLock<Vec<SpecialCraftingRecipe>>,
}

impl Default for RecipeManager {
    fn default() -> Self {
        Self::new()
    }
}

impl RecipeManager {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            dynamic_recipes: RwLock::new(Vec::new()),
            raw_recipes: RwLock::new(None),
            raw_revision: AtomicU64::new(0),
            special_crafting: RwLock::new(Vec::new()),
        }
    }

    /// Adds a crafting recipe matched by code, consulted after the data recipes.
    pub fn add_special_crafting(&self, recipe: SpecialCraftingRecipe) {
        self.special_crafting
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(recipe);
    }

    pub fn add_recipe(&self, recipe: DynamicRecipe) {
        let mut recipes = self
            .dynamic_recipes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        recipes.push(recipe);
    }

    pub fn add_recipes(&self, new_recipes: impl IntoIterator<Item = DynamicRecipe>) {
        let mut recipes = self
            .dynamic_recipes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        recipes.extend(new_recipes);
    }

    pub fn set_recipes(&self, new_recipes: Vec<DynamicRecipe>) {
        let mut recipes = self
            .dynamic_recipes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *recipes = new_recipes;
    }

    pub fn clear(&self) {
        let mut recipes = self
            .dynamic_recipes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        recipes.clear();
    }

    pub fn get_dynamic_recipes_internal(&self) -> Vec<DynamicRecipe> {
        self.dynamic_recipes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Replaces the recipes of types the server does not model. They are kept sorted by id
    /// (vanilla's recipe map is sorted the same way); a later pack's file of the same id
    /// replaces an earlier one's.
    pub fn set_raw_recipes(&self, new_recipes: Vec<RawRecipe>) {
        let mut by_id = std::collections::BTreeMap::new();
        for recipe in new_recipes {
            by_id.insert(recipe.id.clone(), recipe);
        }
        *self
            .raw_recipes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(by_id.into_values().collect());
        self.raw_revision.fetch_add(1, Ordering::Release);
    }

    /// The recipes of types the server does not model, sorted by id, with the revision of
    /// the load they come from.
    pub fn raw_recipes(&self) -> (u64, Arc<[RawRecipe]>) {
        let recipes = self
            .raw_recipes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_default();
        (self.raw_revision.load(Ordering::Acquire), recipes)
    }
}

impl RecipeProvider for RecipeManager {
    fn get_dynamic_recipes(&self) -> Vec<DynamicRecipe> {
        self.dynamic_recipes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn match_special_crafting(&self, inventory: &dyn RecipeInputInventory) -> Option<ItemStack> {
        self.special_crafting
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find_map(|recipe| recipe(inventory))
    }
}
