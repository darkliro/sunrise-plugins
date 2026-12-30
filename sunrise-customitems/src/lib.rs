#![forbid(unsafe_code)]
//! `sunrise-customitems`: namespaced custom item/block registry, recipes and deterministic pack manifest.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::config::ConfigStore;
use sunrise_plugin_sdk::error::SdkResult;
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::item::{ItemStack, MaterialId};
use sunrise_plugin_sdk::pdc::NamespacedKey;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext, ServerContext};

pub const PLUGIN_NAME: &str = "sunrise-customitems";
pub const CITEM_PREFIX: &str = "[CustomItems]";
pub const ADMIN_PERMISSION: &str = "sunrise.customitems.admin";
pub const PACK_FORMAT: u32 = 46;
pub const REGISTRY_FILE: &str = "sunrise-customitems/registry.json";
pub const MAX_ITEMS: usize = 4_096;
pub const MAX_BLOCKS: usize = 4_096;
pub const MAX_KEY_PART: usize = 64;
pub const MAX_DISPLAY_NAME: usize = 64;
pub const MAX_LORE_LINES: usize = 16;
pub const MAX_LORE_LINE: usize = 128;
pub const MAX_ENCHANTMENTS: usize = 16;
pub const MAX_ATTRIBUTES: usize = 16;
pub const MAX_RECIPE_INGREDIENTS: usize = 9;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CustomItemError {
    InvalidKey,
    InvalidMaterial,
    InvalidDisplayName,
    InvalidLore,
    InvalidCustomModelData,
    InvalidEnchantment,
    InvalidAttribute,
    InvalidDurability,
    InvalidRecipe,
    InvalidHardness,
    InvalidReference,
    DuplicateItem,
    DuplicateBlock,
    TooManyItems,
    TooManyBlocks,
    InvalidDocument,
}

impl fmt::Display for CustomItemError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKey => f.write_str("key must be namespace:path in lowercase"),
            Self::InvalidMaterial => f.write_str("material must be a valid namespaced key"),
            Self::InvalidDisplayName => {
                f.write_str("display name must be 1-64 printable characters")
            }
            Self::InvalidLore => {
                f.write_str("lore must be at most 16 lines of up to 128 printable characters")
            }
            Self::InvalidCustomModelData => {
                f.write_str("custom model data must be a non-negative integer")
            }
            Self::InvalidEnchantment => {
                f.write_str("enchantments must be valid keys with level 1-255")
            }
            Self::InvalidAttribute => {
                f.write_str("attributes must have finite values and valid keys")
            }
            Self::InvalidDurability => f.write_str("durability must be a positive integer"),
            Self::InvalidRecipe => f.write_str("recipe definition is invalid"),
            Self::InvalidHardness => {
                f.write_str("block hardness must be finite and between 0 and 100")
            }
            Self::InvalidReference => f.write_str("custom block drop references an unknown item"),
            Self::DuplicateItem => f.write_str("a custom item with that key already exists"),
            Self::DuplicateBlock => f.write_str("a custom block with that key already exists"),
            Self::TooManyItems => f.write_str("custom item limit reached"),
            Self::TooManyBlocks => f.write_str("custom block limit reached"),
            Self::InvalidDocument => f.write_str("registry document is invalid"),
        }
    }
}

impl std::error::Error for CustomItemError {}

fn valid_key_part(part: &str, allow_slash: bool) -> bool {
    !part.is_empty()
        && part.len() <= MAX_KEY_PART
        && part.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || byte == b'_'
                || byte == b'-'
                || byte == b'.'
                || (allow_slash && byte == b'/')
        })
}

fn valid_text(value: &str, max_len: usize) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && trimmed.chars().count() <= max_len
        && !trimmed.chars().any(char::is_control)
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CustomKey {
    pub namespace: String,
    pub path: String,
}

impl CustomKey {
    pub fn parse(raw: &str) -> Result<Self, CustomItemError> {
        let trimmed = raw.trim();
        let Some((namespace, path)) = trimmed.split_once(':') else {
            return Err(CustomItemError::InvalidKey);
        };
        if !valid_key_part(namespace, false) || !valid_key_part(path, true) {
            return Err(CustomItemError::InvalidKey);
        }
        Ok(Self {
            namespace: namespace.to_owned(),
            path: path.to_owned(),
        })
    }

    #[must_use]
    pub fn as_string(&self) -> String {
        format!("{}:{}", self.namespace, self.path)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributeOperation {
    #[default]
    AddNumber,
    AddScalar,
    MultiplyScalar1,
    MultiplyScalar2,
}

impl AttributeOperation {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AddNumber => "add_number",
            Self::AddScalar => "add_scalar",
            Self::MultiplyScalar1 => "multiply_scalar_1",
            Self::MultiplyScalar2 => "multiply_scalar_2",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "add_number" | "add" => Some(Self::AddNumber),
            "add_scalar" => Some(Self::AddScalar),
            "multiply_scalar_1" | "multiply_1" => Some(Self::MultiplyScalar1),
            "multiply_scalar_2" | "multiply_2" => Some(Self::MultiplyScalar2),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EnchantmentSpec {
    pub key: CustomKey,
    pub level: u16,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AttributeSpec {
    pub key: CustomKey,
    pub amount: f64,
    pub operation: AttributeOperation,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RecipeSpec {
    Shaped {
        pattern: Vec<String>,
        ingredients: BTreeMap<char, String>,
        result_amount: u8,
    },
    Shapeless {
        ingredients: Vec<String>,
        result_amount: u8,
    },
}

impl RecipeSpec {
    #[must_use]
    pub fn validate(&self) -> bool {
        match self {
            Self::Shaped {
                pattern,
                ingredients,
                result_amount,
            } => {
                if *result_amount == 0 || *result_amount > 64 {
                    return false;
                }
                if pattern.is_empty() || pattern.len() > 3 || ingredients.len() > 9 {
                    return false;
                }
                let Some(first) = pattern.first() else {
                    return false;
                };
                let width = first.chars().count();
                if width == 0 || width > 3 {
                    return false;
                }
                for row in pattern {
                    if row.chars().count() != width
                        || row
                            .chars()
                            .any(|ch| !(ch.is_ascii_alphanumeric() || ch == ' '))
                    {
                        return false;
                    }
                }
                for (slot, ingredient) in ingredients {
                    if !slot.is_ascii_alphanumeric()
                        || !pattern.iter().any(|row| row.contains(*slot))
                        || CustomKey::parse(ingredient).is_err()
                    {
                        return false;
                    }
                }
                pattern.iter().all(|row| {
                    row.chars()
                        .all(|ch| ch == ' ' || ingredients.contains_key(&ch))
                })
            }
            Self::Shapeless {
                ingredients,
                result_amount,
            } => {
                *result_amount > 0
                    && *result_amount <= 64
                    && !ingredients.is_empty()
                    && ingredients.len() <= MAX_RECIPE_INGREDIENTS
                    && ingredients
                        .iter()
                        .all(|ingredient| CustomKey::parse(ingredient).is_ok())
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CustomItemDefinition {
    pub key: CustomKey,
    pub material: String,
    pub display_name: String,
    pub lore: Vec<String>,
    pub custom_model_data: i32,
    pub enchantments: Vec<EnchantmentSpec>,
    pub attributes: Vec<AttributeSpec>,
    pub durability: Option<u32>,
    pub recipe: Option<RecipeSpec>,
}

impl CustomItemDefinition {
    pub fn validate(&self) -> Result<(), CustomItemError> {
        CustomKey::parse(&self.key.as_string())?;
        CustomKey::parse(&self.material).map_err(|_| CustomItemError::InvalidMaterial)?;
        if !valid_text(&self.display_name, MAX_DISPLAY_NAME) {
            return Err(CustomItemError::InvalidDisplayName);
        }
        if self.lore.len() > MAX_LORE_LINES
            || self.lore.iter().any(|line| {
                line.chars().count() > MAX_LORE_LINE || line.chars().any(char::is_control)
            })
        {
            return Err(CustomItemError::InvalidLore);
        }
        if self.custom_model_data < 0 {
            return Err(CustomItemError::InvalidCustomModelData);
        }
        if self.enchantments.len() > MAX_ENCHANTMENTS
            || self.enchantments.iter().any(|enchantment| {
                enchantment.level == 0
                    || enchantment.level > 255
                    || CustomKey::parse(&enchantment.key.as_string()).is_err()
            })
        {
            return Err(CustomItemError::InvalidEnchantment);
        }
        if self.attributes.len() > MAX_ATTRIBUTES
            || self.attributes.iter().any(|attribute| {
                !attribute.amount.is_finite()
                    || attribute.amount.abs() > 1_000_000.0
                    || CustomKey::parse(&attribute.key.as_string()).is_err()
            })
        {
            return Err(CustomItemError::InvalidAttribute);
        }
        if let Some(durability) = self.durability
            && durability == 0
        {
            return Err(CustomItemError::InvalidDurability);
        }
        if let Some(recipe) = &self.recipe
            && !recipe.validate()
        {
            return Err(CustomItemError::InvalidRecipe);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CustomBlockDefinition {
    pub key: CustomKey,
    pub base_material: String,
    pub display_name: String,
    pub custom_model_data: i32,
    pub hardness: f64,
    pub drop_item: Option<CustomKey>,
}

impl CustomBlockDefinition {
    pub fn validate(&self) -> Result<(), CustomItemError> {
        CustomKey::parse(&self.key.as_string())?;
        CustomKey::parse(&self.base_material).map_err(|_| CustomItemError::InvalidMaterial)?;
        if !valid_text(&self.display_name, MAX_DISPLAY_NAME) {
            return Err(CustomItemError::InvalidDisplayName);
        }
        if self.custom_model_data < 0 {
            return Err(CustomItemError::InvalidCustomModelData);
        }
        if !self.hardness.is_finite() || !(0.0..=100.0).contains(&self.hardness) {
            return Err(CustomItemError::InvalidHardness);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct RegistryDocument {
    items: Vec<CustomItemDefinition>,
    blocks: Vec<CustomBlockDefinition>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RegistrySummary {
    pub items: usize,
    pub blocks: usize,
    pub recipes: usize,
    pub revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PackFile {
    pub path: String,
    pub content: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PackManifest {
    pub pack_format: u32,
    pub files: Vec<PackFile>,
    pub digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CustomItemsPanelSnapshot {
    pub plugin: String,
    pub items: usize,
    pub blocks: usize,
    pub recipes: usize,
    pub pack_files: usize,
    pub pack_digest: String,
    pub total_reloads: u64,
    pub revision: u64,
}

#[derive(Default)]
struct CustomItemsState {
    items: BTreeMap<String, CustomItemDefinition>,
    blocks: BTreeMap<String, CustomBlockDefinition>,
    total_reloads: u64,
    revision: u64,
}

pub struct CustomItemsService {
    state: Mutex<CustomItemsState>,
}

impl Default for CustomItemsService {
    fn default() -> Self {
        Self::new()
    }
}

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

#[allow(clippy::needless_range_loop, clippy::chunks_exact_to_as_chunks)]
fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hash: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let mut message = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in message.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut a = hash[0];
        let mut b = hash[1];
        let mut c = hash[2];
        let mut d = hash[3];
        let mut e = hash[4];
        let mut f = hash[5];
        let mut g = hash[6];
        let mut h = hash[7];
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        hash[0] = hash[0].wrapping_add(a);
        hash[1] = hash[1].wrapping_add(b);
        hash[2] = hash[2].wrapping_add(c);
        hash[3] = hash[3].wrapping_add(d);
        hash[4] = hash[4].wrapping_add(e);
        hash[5] = hash[5].wrapping_add(f);
        hash[6] = hash[6].wrapping_add(g);
        hash[7] = hash[7].wrapping_add(h);
    }
    let mut out = [0u8; 32];
    for (index, word) in hash.iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = sha256(data);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

fn texture_ref(material: &str, kind: &str) -> String {
    match material.split_once(':') {
        Some((namespace, path)) => format!("{namespace}:{kind}/{path}"),
        None => format!("minecraft:{kind}/{material}"),
    }
}

fn item_model_json(item: &CustomItemDefinition) -> String {
    let model = serde_json::json!({
        "parent": "minecraft:item/generated",
        "textures": { "layer0": texture_ref(&item.material, "item") },
        "overrides": [{
            "predicate": { "custom_model_data": item.custom_model_data },
            "model": format!("{}:item/{}", item.key.namespace, item.key.path)
        }]
    });
    serde_json::to_string(&model).unwrap_or_else(|_| "{}".to_owned())
}

fn block_model_json(block: &CustomBlockDefinition) -> String {
    let model = serde_json::json!({
        "parent": "minecraft:block/cube_all",
        "textures": { "all": texture_ref(&block.base_material, "block") },
        "overrides": [{
            "predicate": { "custom_model_data": block.custom_model_data },
            "model": format!("{}:block/{}", block.key.namespace, block.key.path)
        }]
    });
    serde_json::to_string(&model).unwrap_or_else(|_| "{}".to_owned())
}

fn recipe_json(item: &CustomItemDefinition, recipe: &RecipeSpec) -> String {
    let value = match recipe {
        RecipeSpec::Shaped {
            pattern,
            ingredients,
            result_amount,
        } => {
            let mut key_value = serde_json::Map::new();
            for (slot, ingredient) in ingredients {
                let mut entry = serde_json::Map::new();
                entry.insert(
                    "item".to_owned(),
                    serde_json::Value::String(ingredient.clone()),
                );
                key_value.insert(slot.to_string(), serde_json::Value::Object(entry));
            }
            serde_json::json!({
                "type": "minecraft:crafting_shaped",
                "pattern": pattern,
                "key": serde_json::Value::Object(key_value),
                "result": {
                    "id": item.key.as_string(),
                    "count": result_amount
                }
            })
        }
        RecipeSpec::Shapeless {
            ingredients,
            result_amount,
        } => {
            let entries: Vec<serde_json::Value> = ingredients
                .iter()
                .map(|ingredient| {
                    let mut entry = serde_json::Map::new();
                    entry.insert(
                        "item".to_owned(),
                        serde_json::Value::String(ingredient.clone()),
                    );
                    serde_json::Value::Object(entry)
                })
                .collect();
            serde_json::json!({
                "type": "minecraft:crafting_shapeless",
                "ingredients": entries,
                "result": {
                    "id": item.key.as_string(),
                    "count": result_amount
                }
            })
        }
    };
    serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_owned())
}

fn build_manifest(state: &CustomItemsState) -> PackManifest {
    let mut files = BTreeMap::new();
    let mcmeta = serde_json::json!({
        "pack": {
            "pack_format": PACK_FORMAT,
            "description": "Sunrise custom items"
        }
    });
    files.insert(
        "pack.mcmeta".to_owned(),
        serde_json::to_string(&mcmeta).unwrap_or_else(|_| "{}".to_owned()),
    );
    for item in state.items.values() {
        let ns = &item.key.namespace;
        let path = &item.key.path;
        files.insert(
            format!("assets/{ns}/customitems/{path}.json"),
            serde_json::to_string(item).unwrap_or_else(|_| "{}".to_owned()),
        );
        files.insert(
            format!("assets/{ns}/models/item/{path}.json"),
            item_model_json(item),
        );
        if let Some(recipe) = &item.recipe {
            files.insert(
                format!("data/{ns}/recipe/{path}.json"),
                recipe_json(item, recipe),
            );
        }
    }
    for block in state.blocks.values() {
        let ns = &block.key.namespace;
        let path = &block.key.path;
        files.insert(
            format!("assets/{ns}/customitems/blocks/{path}.json"),
            serde_json::to_string(block).unwrap_or_else(|_| "{}".to_owned()),
        );
        files.insert(
            format!("assets/{ns}/models/block/{path}.json"),
            block_model_json(block),
        );
    }
    let entries: Vec<PackFile> = files
        .into_iter()
        .map(|(path, content)| PackFile { path, content })
        .collect();
    let mut hasher_input = Vec::new();
    for file in &entries {
        hasher_input.extend_from_slice(file.path.as_bytes());
        hasher_input.push(0);
        hasher_input.extend_from_slice(file.content.as_bytes());
        hasher_input.push(0);
    }
    let digest = sha256_hex(&hasher_input);
    PackManifest {
        pack_format: PACK_FORMAT,
        files: entries,
        digest,
    }
}

impl CustomItemsService {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(CustomItemsState::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, CustomItemsState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn register_item(&self, item: CustomItemDefinition) -> Result<(), CustomItemError> {
        item.validate()?;
        let key = item.key.as_string();
        let mut state = self.lock();
        if state.items.contains_key(&key) {
            return Err(CustomItemError::DuplicateItem);
        }
        if state.items.len() >= MAX_ITEMS {
            return Err(CustomItemError::TooManyItems);
        }
        state.items.insert(key, item);
        state.revision = state.revision.saturating_add(1);
        Ok(())
    }

    pub fn register_block(&self, block: CustomBlockDefinition) -> Result<(), CustomItemError> {
        block.validate()?;
        let key = block.key.as_string();
        let mut state = self.lock();
        if state.blocks.contains_key(&key) {
            return Err(CustomItemError::DuplicateBlock);
        }
        if state.blocks.len() >= MAX_BLOCKS {
            return Err(CustomItemError::TooManyBlocks);
        }
        if let Some(drop_item) = &block.drop_item
            && !state.items.contains_key(&drop_item.as_string())
        {
            return Err(CustomItemError::InvalidReference);
        }
        state.blocks.insert(key, block);
        state.revision = state.revision.saturating_add(1);
        Ok(())
    }

    #[must_use]
    pub fn item(&self, key: &str) -> Option<CustomItemDefinition> {
        let canonical = CustomKey::parse(key).ok()?.as_string();
        self.lock().items.get(&canonical).cloned()
    }

    #[must_use]
    pub fn block(&self, key: &str) -> Option<CustomBlockDefinition> {
        let canonical = CustomKey::parse(key).ok()?.as_string();
        self.lock().blocks.get(&canonical).cloned()
    }

    #[must_use]
    pub fn items(&self) -> Vec<CustomItemDefinition> {
        self.lock().items.values().cloned().collect()
    }

    #[must_use]
    pub fn blocks(&self) -> Vec<CustomBlockDefinition> {
        self.lock().blocks.values().cloned().collect()
    }

    fn validate_registry(
        items: &BTreeMap<String, CustomItemDefinition>,
        blocks: &BTreeMap<String, CustomBlockDefinition>,
    ) -> Result<(), CustomItemError> {
        if items.len() > MAX_ITEMS {
            return Err(CustomItemError::TooManyItems);
        }
        if blocks.len() > MAX_BLOCKS {
            return Err(CustomItemError::TooManyBlocks);
        }
        for item in items.values() {
            item.validate()?;
        }
        for block in blocks.values() {
            block.validate()?;
            if let Some(drop_item) = &block.drop_item
                && !items.contains_key(&drop_item.as_string())
            {
                return Err(CustomItemError::InvalidReference);
            }
        }
        Ok(())
    }

    pub fn load_registry(
        &self,
        items: Vec<CustomItemDefinition>,
        blocks: Vec<CustomBlockDefinition>,
    ) -> Result<RegistrySummary, CustomItemError> {
        let mut item_map = BTreeMap::new();
        for item in items {
            item.validate()?;
            let key = item.key.as_string();
            if item_map.contains_key(&key) {
                return Err(CustomItemError::DuplicateItem);
            }
            item_map.insert(key, item);
        }
        let mut block_map = BTreeMap::new();
        for block in blocks {
            block.validate()?;
            let key = block.key.as_string();
            if block_map.contains_key(&key) {
                return Err(CustomItemError::DuplicateBlock);
            }
            block_map.insert(key, block);
        }
        Self::validate_registry(&item_map, &block_map)?;
        let recipes = item_map
            .values()
            .filter(|item| item.recipe.is_some())
            .count();
        let mut state = self.lock();
        state.items = item_map;
        state.blocks = block_map;
        state.revision = state.revision.saturating_add(1);
        Ok(RegistrySummary {
            items: state.items.len(),
            blocks: state.blocks.len(),
            recipes,
            revision: state.revision,
        })
    }

    pub fn load_json(&self, raw: &str) -> Result<RegistrySummary, CustomItemError> {
        let document: RegistryDocument =
            serde_json::from_str(raw).map_err(|_| CustomItemError::InvalidDocument)?;
        self.load_registry(document.items, document.blocks)
    }

    pub fn export_json(&self) -> String {
        let state = self.lock();
        let document = RegistryDocument {
            items: state.items.values().cloned().collect(),
            blocks: state.blocks.values().cloned().collect(),
        };
        serde_json::to_string(&document).unwrap_or_else(|_| "{}".to_owned())
    }

    pub fn reload(&self) -> Result<RegistrySummary, CustomItemError> {
        let mut state = self.lock();
        Self::validate_registry(&state.items, &state.blocks)?;
        state.total_reloads = state.total_reloads.saturating_add(1);
        state.revision = state.revision.saturating_add(1);
        let recipes = state
            .items
            .values()
            .filter(|item| item.recipe.is_some())
            .count();
        Ok(RegistrySummary {
            items: state.items.len(),
            blocks: state.blocks.len(),
            recipes,
            revision: state.revision,
        })
    }

    #[must_use]
    pub fn pack_manifest(&self) -> PackManifest {
        build_manifest(&self.lock())
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> CustomItemsPanelSnapshot {
        let state = self.lock();
        let manifest = build_manifest(&state);
        let recipes = state
            .items
            .values()
            .filter(|item| item.recipe.is_some())
            .count();
        CustomItemsPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            items: state.items.len(),
            blocks: state.blocks.len(),
            recipes,
            pack_files: manifest.files.len(),
            pack_digest: manifest.digest,
            total_reloads: state.total_reloads,
            revision: state.revision,
        }
    }

    #[must_use]
    pub fn panel_snapshot_json(&self) -> String {
        serde_json::to_string(&self.panel_snapshot()).unwrap_or_else(|_| "{}".to_owned())
    }

    #[must_use]
    pub fn panel_descriptor(&self) -> PanelDescriptor {
        let snapshot = self.panel_snapshot();
        let lines = vec![
            format!(
                "registry: items={} blocks={} recipes={}",
                snapshot.items, snapshot.blocks, snapshot.recipes
            ),
            format!(
                "pack: files={} digest={}",
                snapshot.pack_files,
                &snapshot.pack_digest[..16.min(snapshot.pack_digest.len())]
            ),
        ];
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise CustomItems"))
            .with_revision(snapshot.revision)
            .with_widgets(vec![
                PanelWidget::metric("items", snapshot.items as f64),
                PanelWidget::metric("blocks", snapshot.blocks as f64),
                PanelWidget::metric("recipes", snapshot.recipes as f64),
                PanelWidget::metric("pack_files", snapshot.pack_files as f64),
                PanelWidget::metric("total_reloads", snapshot.total_reloads as f64),
                PanelWidget::log(lines),
            ])
    }
}

pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub struct SunriseCustomItemsPlugin {
    meta: PluginMeta,
    service: Arc<CustomItemsService>,
}

impl SunriseCustomItemsPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(CustomItemsService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<CustomItemsService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<CustomItemsService> {
        Arc::clone(&self.service)
    }

    #[must_use]
    pub fn panel_descriptor(&self) -> PanelDescriptor {
        self.service.panel_descriptor()
    }

    #[must_use]
    pub fn panel_snapshot_json(&self) -> String {
        self.service.panel_snapshot_json()
    }
}

impl Default for SunriseCustomItemsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn resolve_player(server: &dyn ServerContext, raw: &str) -> Option<PlayerId> {
    if let Ok(id) = raw.trim().parse::<u128>() {
        return Some(PlayerId::new(id));
    }
    server.player_by_name(raw.trim())
}

fn build_stack(item: &CustomItemDefinition, amount: u8) -> Result<ItemStack, CustomItemError> {
    let material =
        MaterialId::parse(&item.material).map_err(|_| CustomItemError::InvalidMaterial)?;
    let mut stack =
        ItemStack::new(material, amount).map_err(|_| CustomItemError::InvalidDocument)?;
    stack = stack.with_display_name(Component::text(item.display_name.clone()));
    if !item.lore.is_empty() {
        stack = stack.with_lore(
            item.lore
                .iter()
                .map(|line| Component::text(line.clone()))
                .collect(),
        );
    }
    stack = stack.with_custom_model_data(item.custom_model_data);
    if let Some(durability) = item.durability {
        stack = stack.with_max_damage(durability);
    }
    for enchantment in &item.enchantments {
        let key = NamespacedKey::parse(&enchantment.key.as_string())
            .map_err(|_| CustomItemError::InvalidEnchantment)?;
        stack = stack.with_enchantment(key, enchantment.level);
    }
    Ok(stack)
}

fn handle_citem_command(
    service: &CustomItemsService,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    match ctx.args.first().map(String::as_str) {
        None => {
            let usage = format!("{CITEM_PREFIX} Usage: /citem <give|list|reload>");
            sink.send_message(&usage);
            CommandResult::Usage(usage)
        }
        Some("list") => {
            let items = service.items();
            let blocks = service.blocks();
            let item_keys: Vec<String> = items.iter().map(|item| item.key.as_string()).collect();
            let block_keys: Vec<String> =
                blocks.iter().map(|block| block.key.as_string()).collect();
            let message = format!(
                "{CITEM_PREFIX} Items ({}): {} | Blocks ({}): {}",
                item_keys.len(),
                if item_keys.is_empty() {
                    "none".to_owned()
                } else {
                    item_keys.join(", ")
                },
                block_keys.len(),
                if block_keys.is_empty() {
                    "none".to_owned()
                } else {
                    block_keys.join(", ")
                }
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("give") => {
            let (Some(player_raw), Some(key_raw)) = (ctx.args.get(1), ctx.args.get(2)) else {
                let usage = format!("{CITEM_PREFIX} Usage: /citem give <player> <item> [amount]");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let amount = match ctx.args.get(3) {
                Some(raw) => match raw.parse::<u8>() {
                    Ok(value) if (1..=64).contains(&value) => value,
                    _ => {
                        let message = format!("{CITEM_PREFIX} Amount must be between 1 and 64.");
                        sink.send_message(&message);
                        return CommandResult::Error(message);
                    }
                },
                None => 1,
            };
            let Some(target) = resolve_player(server, player_raw) else {
                let message = format!("{CITEM_PREFIX} Player '{player_raw}' was not found.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let Some(item) = service.item(key_raw) else {
                let message = format!("{CITEM_PREFIX} Custom item '{key_raw}' was not found.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let stack = match build_stack(&item, amount) {
                Ok(stack) => stack,
                Err(err) => {
                    let message = format!("{CITEM_PREFIX} {err}");
                    sink.send_message(&message);
                    return CommandResult::Error(message);
                }
            };
            let mut outcome: Option<String> = None;
            let found = server.with_player(target, &mut |player| {
                if player.inventory_mut().add_item(stack.clone(), 64).is_some() {
                    outcome = Some("inventory is full".to_owned());
                }
            });
            if !found {
                let message = format!("{CITEM_PREFIX} Player '{player_raw}' is not online.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
            if let Some(reason) = outcome {
                let message = format!("{CITEM_PREFIX} Could not give item: {reason}.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
            let message = format!(
                "{CITEM_PREFIX} Gave {} x{} to {}.",
                item.key.as_string(),
                amount,
                player_raw
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("reload") => {
            let result = match server.config().load_raw(REGISTRY_FILE) {
                Ok(Some(raw)) => service.load_json(&raw),
                Ok(None) => service.reload(),
                Err(_) => Err(CustomItemError::InvalidDocument),
            };
            match result {
                Ok(summary) => {
                    let message = format!(
                        "{CITEM_PREFIX} Reloaded registry: {} item(s), {} block(s), {} recipe(s).",
                        summary.items, summary.blocks, summary.recipes
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{CITEM_PREFIX} Reload failed: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        Some(other) => {
            let message = format!("{CITEM_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

impl Plugin for SunriseCustomItemsPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        if let Ok(Some(raw)) = ctx.config().load_raw("registry.json")
            && let Err(err) = self.service.load_json(&raw)
        {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to load registry: {err}"));
        }
        let service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("citem")
                .alias("customitems")
                .permission(ADMIN_PERMISSION)
                .description("Give and manage custom items and blocks")
                .usage("/citem <give|list|reload>")
                .subcommand(
                    CommandSpec::new("give")
                        .arg(ArgSpec::required("player"))
                        .arg(ArgSpec::required("item"))
                        .arg(ArgSpec::optional("amount")),
                )
                .subcommand(CommandSpec::new("list"))
                .subcommand(CommandSpec::new("reload")),
            Box::new(move |command_ctx, server, sink| {
                handle_citem_command(&service, command_ctx, server, sink)
            }),
        )?;
        ctx.register_service(Arc::clone(&self.service))?;
        ctx.logger().info(PLUGIN_NAME, "enabled");
        Ok(())
    }

    fn on_disable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        ctx.logger().info(PLUGIN_NAME, "disabled");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use sunrise_plugin_sdk::live_host::LiveServerHost;
    use sunrise_plugin_sdk::manager::{PluginManager, PluginState};
    use sunrise_plugin_sdk::player::MockPlayer;
    use sunrise_plugin_sdk::prelude::{MockServer, Server};
    use sunrise_plugin_sdk::spatial::Location;

    fn ok<T, E: fmt::Display>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("unexpected error: {err}"),
        }
    }

    fn key(raw: &str) -> CustomKey {
        ok(CustomKey::parse(raw))
    }

    fn sample_item() -> CustomItemDefinition {
        CustomItemDefinition {
            key: key("sunrise:ruby_sword"),
            material: "minecraft:diamond_sword".to_owned(),
            display_name: "Ruby Sword".to_owned(),
            lore: vec!["Forged in fire".to_owned()],
            custom_model_data: 1001,
            enchantments: vec![EnchantmentSpec {
                key: key("minecraft:sharpness"),
                level: 5,
            }],
            attributes: vec![AttributeSpec {
                key: key("minecraft:generic.attack_damage"),
                amount: 3.5,
                operation: AttributeOperation::AddNumber,
            }],
            durability: Some(1561),
            recipe: Some(RecipeSpec::Shaped {
                pattern: vec![" R ".to_owned(), " R ".to_owned(), " S ".to_owned()],
                ingredients: BTreeMap::from([
                    ('R', "minecraft:redstone".to_owned()),
                    ('S', "minecraft:stick".to_owned()),
                ]),
                result_amount: 1,
            }),
        }
    }

    fn sample_block() -> CustomBlockDefinition {
        CustomBlockDefinition {
            key: key("sunrise:ruby_block"),
            base_material: "minecraft:diamond_block".to_owned(),
            display_name: "Ruby Block".to_owned(),
            custom_model_data: 2001,
            hardness: 5.0,
            drop_item: Some(key("sunrise:ruby_sword")),
        }
    }

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn key_and_definition_validation() {
        assert!(CustomKey::parse("Sunrise:Bad").is_err());
        assert!(CustomKey::parse("missing_colon").is_err());
        assert_eq!(key("sunrise:ruby_sword").as_string(), "sunrise:ruby_sword");
        assert!(CustomKey::parse("sunrise:sub/ruby").is_ok());
        let mut item = sample_item();
        ok(item.validate());
        item.display_name = " ".to_owned();
        assert_eq!(item.validate(), Err(CustomItemError::InvalidDisplayName));
        let mut item = sample_item();
        item.custom_model_data = -1;
        assert_eq!(
            item.validate(),
            Err(CustomItemError::InvalidCustomModelData)
        );
        let mut item = sample_item();
        item.durability = Some(0);
        assert_eq!(item.validate(), Err(CustomItemError::InvalidDurability));
        let mut item = sample_item();
        item.attributes[0].amount = f64::NAN;
        assert_eq!(item.validate(), Err(CustomItemError::InvalidAttribute));
        let mut item = sample_item();
        item.recipe = Some(RecipeSpec::Shaped {
            pattern: vec!["AB".to_owned()],
            ingredients: BTreeMap::from([('A', "minecraft:stick".to_owned())]),
            result_amount: 1,
        });
        assert_eq!(item.validate(), Err(CustomItemError::InvalidRecipe));
        let mut block = sample_block();
        ok(block.validate());
        block.hardness = f64::INFINITY;
        assert_eq!(block.validate(), Err(CustomItemError::InvalidHardness));
        assert_eq!(
            AttributeOperation::from_name("multiply_2"),
            Some(AttributeOperation::MultiplyScalar2)
        );
        assert_eq!(AttributeOperation::from_name("bogus"), None);
    }

    #[test]
    fn registry_registration_and_reload() {
        let service = CustomItemsService::new();
        ok(service.register_item(sample_item()));
        assert_eq!(
            service.register_item(sample_item()),
            Err(CustomItemError::DuplicateItem)
        );
        ok(service.register_block(sample_block()));
        assert_eq!(
            service.register_block(sample_block()),
            Err(CustomItemError::DuplicateBlock)
        );
        let mut missing_drop = sample_block();
        missing_drop.key = key("sunrise:other_block");
        missing_drop.drop_item = Some(key("sunrise:missing"));
        assert_eq!(
            service.register_block(missing_drop),
            Err(CustomItemError::InvalidReference)
        );
        assert!(service.item("sunrise:ruby_sword").is_some());
        assert!(service.block("sunrise:ruby_block").is_some());
        assert!(service.item("sunrise:missing").is_none());

        let summary = ok(service.reload());
        assert_eq!(summary.items, 1);
        assert_eq!(summary.blocks, 1);
        assert_eq!(summary.recipes, 1);
        let exported = service.export_json();
        let restored = CustomItemsService::new();
        let summary = ok(restored.load_json(&exported));
        assert_eq!(summary.items, 1);
        assert_eq!(restored.item("sunrise:ruby_sword"), Some(sample_item()));
        assert_eq!(restored.block("sunrise:ruby_block"), Some(sample_block()));
        assert_eq!(
            restored.load_json("not-json"),
            Err(CustomItemError::InvalidDocument)
        );
        let mut duplicate_doc = registry_document();
        duplicate_doc.items.push(sample_item());
        assert_eq!(
            restored.load_json(&ok(serde_json::to_string(&duplicate_doc))),
            Err(CustomItemError::DuplicateItem)
        );
    }

    fn registry_document() -> RegistryDocument {
        RegistryDocument {
            items: vec![sample_item()],
            blocks: vec![sample_block()],
        }
    }

    #[test]
    fn pack_manifest_is_deterministic() {
        let first = CustomItemsService::new();
        ok(first.register_item(sample_item()));
        ok(first.register_block(sample_block()));

        let second = CustomItemsService::new();
        ok(second.register_item(sample_item()));
        ok(second.register_block(sample_block()));

        let manifest = first.pack_manifest();
        assert_eq!(manifest.pack_format, PACK_FORMAT);
        assert_eq!(manifest.digest.len(), 64);
        assert_eq!(manifest.digest, second.pack_manifest().digest);
        assert_eq!(manifest.files, second.pack_manifest().files);
        let paths: Vec<&str> = manifest
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert!(paths.contains(&"pack.mcmeta"));
        assert!(paths.contains(&"assets/sunrise/customitems/ruby_sword.json"));
        assert!(paths.contains(&"assets/sunrise/models/item/ruby_sword.json"));
        assert!(paths.contains(&"data/sunrise/recipe/ruby_sword.json"));
        assert!(paths.contains(&"assets/sunrise/customitems/blocks/ruby_block.json"));
        assert!(paths.contains(&"assets/sunrise/models/block/ruby_block.json"));
        assert_eq!(paths.len(), 6);
        let recipe = manifest
            .files
            .iter()
            .find(|file| file.path == "data/sunrise/recipe/ruby_sword.json");
        assert!(recipe.is_some_and(|file| file.content.contains("crafting_shaped")));
        let model = manifest
            .files
            .iter()
            .find(|file| file.path == "assets/sunrise/models/item/ruby_sword.json");
        assert!(model.is_some_and(|file| file.content.contains("custom_model_data")));

        let empty = CustomItemsService::new().pack_manifest();
        assert_eq!(empty.files.len(), 1);
        assert_ne!(empty.digest, manifest.digest);
    }

    #[test]
    fn shapeless_recipe_and_give_stack() {
        let mut item = sample_item();
        item.recipe = Some(RecipeSpec::Shapeless {
            ingredients: vec![
                "minecraft:stick".to_owned(),
                "minecraft:redstone".to_owned(),
            ],
            result_amount: 2,
        });
        let stack = ok(build_stack(&item, 2));
        assert_eq!(stack.amount, 2);
        assert_eq!(
            stack.material,
            ok(MaterialId::parse("minecraft:diamond_sword"))
        );
        let service = CustomItemsService::new();
        ok(service.register_item(item));
        let manifest = service.pack_manifest();
        let recipe = manifest
            .files
            .iter()
            .find(|file| file.path == "data/sunrise/recipe/ruby_sword.json");
        assert!(recipe.is_some_and(|file| file.content.contains("crafting_shapeless")));

        let mut server = MockServer::new();
        let world = ok(sunrise_plugin_sdk::identity::WorldId::new("world"));
        server.add_player(MockPlayer::new(
            PlayerId::new(5),
            "Steve",
            Location::at(world, 0.0, 64.0, 0.0),
        ));
        let item = ok(service.item("sunrise:ruby_sword").ok_or("missing item"));
        let stack = ok(build_stack(&item, 1));
        let mut delivered = false;
        let _ = server.with_player(PlayerId::new(5), &mut |player| {
            if player.inventory_mut().add_item(stack.clone(), 64).is_none() {
                delivered = true;
            }
        });
        assert!(delivered);
    }

    #[test]
    fn snapshot_json_and_lifecycle() {
        let service = CustomItemsService::new();
        let mut item = sample_item();
        item.display_name = "SecretDisplayName".to_owned();
        item.lore = vec!["SecretLoreLine".to_owned()];
        ok(service.register_item(item));
        ok(service.register_block(sample_block()));
        let snapshot = service.panel_snapshot();
        assert_eq!(snapshot.plugin, PLUGIN_NAME);
        assert_eq!(snapshot.items, 1);
        assert_eq!(snapshot.blocks, 1);
        assert_eq!(snapshot.recipes, 1);
        assert_eq!(snapshot.pack_files, 6);
        assert_eq!(snapshot.pack_digest.len(), 64);
        let json = service.panel_snapshot_json();
        let value: serde_json::Value = ok(serde_json::from_str(&json));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        assert_eq!(value["items"], 1);
        for secret in [
            "SecretDisplayName",
            "SecretLoreLine",
            "ruby_sword",
            "ruby_block",
        ] {
            assert!(!json.contains(secret));
        }
        let descriptor = format!("{:?}", service.panel_descriptor());
        for secret in ["SecretDisplayName", "SecretLoreLine", "ruby_sword"] {
            assert!(!descriptor.contains(secret));
        }

        let mut host = LiveServerHost::new();
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseCustomItemsPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
    }
}
