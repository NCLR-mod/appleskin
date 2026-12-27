//! AppleSkin for Horizon: food values over the HUD and in item tooltips.
//!
//! AppleSkin shows what a vanilla client hides. Over the hunger bar it draws
//! the saturation (a gold-tinted row) and the exhaustion (a row that drains
//! toward the next lost point); over a held food it previews how much hunger
//! and saturation eating it would give. This port reads the same values
//! Horizon already keeps (`PlayerFood`) and draws them with a mod HUD layer,
//! and adds the nutrition lines to every food's tooltip.
//!
//! Where Java AppleSkin reaches `FoodStats` by reflection, Horizon hands a
//! `PlayerFood` of `level`, `saturation` and `exhaustion` through
//! `local_player().food(host)`, so this mod is client-only: level and
//! saturation arrive in vanilla's `SetHealth`, and the real saturation,
//! exhaustion plus the two world rules (`peaceful`, `natural_regeneration`)
//! from the engine's `horizon:food_sync` channel (0 / unknown on a server
//! that does not negotiate it). The food values come from the item's
//! `minecraft:food` component; the saturation a food adds is
//! `nutrition * saturation * 2`, exactly AppleSkin's
//! `FoodValues.getSaturationIncrement`.
//!
//! Three cross-mod events (`appleskin:food_values`, `appleskin:hud_overlay`,
//! `appleskin:tooltip_overlay`) follow AppleSkin's `FoodValuesEvent`,
//! `HUDOverlayEvent` and `TooltipOverlayEvent`: other mods can adjust food
//! values or cancel an overlay via `ClientHost::emit_mod_event`.
use mod_api::{
    ClientHost, ClientPacketBodyEvent, DrawContext, GuiRenderPostEvent, Hooks, ItemStack,
    ItemTooltipEvent, Registrar, RegistrationContext, RenderTooltipPreEvent, SettingSpec, Text,
    TooltipElement,
};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// The mod's id, used to read its own enabled state.
const ID: &str = "appleskin";

/// AppleSkin's own `icons.png`, decoded from squeek502/AppleSkin (Unlicense)
/// as 160x44 RGBA covering: row 0 = four 9x9 saturation fills (25/50/75/100%),
/// row 2 (y=18) = the 81x9 exhaustion bar, rows 3-4 (y=27/36) = the tooltip
/// hunger shanks, containers and saturation icons (positive/negative).
const SAT_OVERLAY: &[u8] = include_bytes!("icons.bin");
const SAT_OVERLAY_W: u32 = 160;
const SAT_OVERLAY_H: u32 = 44;

/// The sprite `mod_image` publishes and `DrawContext::sprite` draws.
const MOD_IMAGE_SPRITE: &str = "horizon/modimage";

/// Whether `SAT_OVERLAY` was uploaded to the HUD atlas this session.
static SAT_UPLOADED: AtomicBool = AtomicBool::new(false);

/// The settings a player changes in Options > Mods.
const SATURATION: &str = "show_saturation";
const EXHAUSTION: &str = "show_exhaustion";
const TOOLTIP: &str = "show_tooltip";
const PREVIEW: &str = "show_held_preview";
const HEALTH: &str = "show_health_restore";
const DEBUG: &str = "show_debug_info";
const TOOLTIP_ALWAYS: &str = "show_food_values_in_tooltip_always";
const OFFHAND: &str = "show_food_values_hud_overlay_when_offhand";
const VANILLA_ANIM: &str = "show_vanilla_animations_overlay";
const FLASH_ALPHA: &str = "max_hud_overlay_flash_alpha";
/// Fallback for servers that do not negotiate `horizon:food_sync`: assume a
/// non-peaceful world with natural regeneration enabled.
const ASSUME_SURVIVAL: &str = "assume_survival_rules";

/// Colour markers for the two tooltip icon rows. Empty text rows carry them
/// through `item_tooltip` so `render_tooltip_pre` can draw the real icons at
/// the right line without cancelling the engine's tooltip layout.
const HUNGER_ROW_COLOR: u32 = 0xFF00FF01;
const SATURATION_ROW_COLOR: u32 = 0xFF00FF02;

/// The food values of the stack whose tooltip is being laid out.
#[derive(Clone)]
struct TooltipIcon {
    id: String,
    nutrition: i32,
    saturation_increment: f32,
    rotten: bool,
}
static TOOLTIP_ICON: std::sync::Mutex<Option<TooltipIcon>> = std::sync::Mutex::new(None);

/// Food state decoded directly from server custom payloads, so an engine that
/// does not negotiate `horizon:food_sync` still gets live exhaustion and world
/// rules whenever the server sends AppleSkin's own sync channels.
#[derive(Clone, Copy, Default)]
struct SyncedFood {
    saturation: Option<f32>,
    exhaustion: Option<f32>,
    rules: Option<(bool, bool)>,
}
static SYNCED_FOOD: std::sync::Mutex<SyncedFood> = std::sync::Mutex::new(SyncedFood {
    saturation: None,
    exhaustion: None,
    rules: None,
});

/// Effects whose presence in a food's `on_consume_effects` marks it rotten, as
/// AppleSkin's `isRotten` checks against `EffectType.HARMFUL`.
const HARMFUL_EFFECTS: &[&str] = &[
    "minecraft:hunger",
    "minecraft:poison",
    "minecraft:wither",
    "minecraft:blindness",
    "minecraft:nausea",
    "minecraft:slowness",
    "minecraft:weakness",
    "minecraft:instant_damage",
    "minecraft:mining_fatigue",
];

/// What a food item restores, read from its components, and whether it is
/// rotten. `regen_health` is the health its regeneration effect restores.
#[derive(Clone, Copy)]
struct FoodValues {
    nutrition: i32,
    saturation_increment: f32,
    rotten: bool,
    regen_health: f32,
}

impl FoodValues {
    fn from_stack(host: &dyn ClientHost, stack: &ItemStack) -> Option<Self> {
        let tag = host.item_default_component(stack.item(), "minecraft:food")?;
        let compound = match tag {
            mod_api::Tag::Compound(compound) => compound,
            _ => return None,
        };
        let nutrition = tag_number(compound.get(&"nutrition".into())?)? as i32;
        let saturation = tag_number(compound.get(&"saturation".into())?)?;
        // Effects live in `minecraft:consumable.on_consume_effects`, not in
        // `minecraft:food`. A stack's own component patch wins over the item's
        // default, where vanilla foods carry their effects.
        let default_consumable = host.item_default_component(stack.item(), "minecraft:consumable");
        let on_consume = stack
            .components()
            .and_then(|components| components.as_nbt().get(&"minecraft:consumable".into()))
            .or(default_consumable.as_ref())
            .and_then(|tag| tag.get("on_consume_effects"));
        let (rotten, regen_health) = consumable_effects(on_consume);
        let mut values = Self {
            nutrition,
            // `nutrition * saturation * 2`, AppleSkin's `FoodValues.getSaturationIncrement`.
            saturation_increment: nutrition as f32 * saturation * 2.0,
            rotten,
            regen_health,
        };
        // AppleSkin's `FoodValuesEvent`: other mods may amend the food values or cancel.
        let payload = format!(
            r#"{{"nutrition":{},"saturation_increment":{},"rotten":{},"regen_health":{}}}"#,
            values.nutrition, values.saturation_increment, values.rotten, values.regen_health
        );
        let response = host.emit_mod_event("appleskin:food_values", &payload);
        if event_canceled(&response) {
            return None;
        }
        values.nutrition = event_number(&response, "nutrition", values.nutrition as f32)
            .round()
            .max(0.0) as i32;
        values.saturation_increment = event_number(
            &response,
            "saturation_increment",
            values.saturation_increment,
        )
        .max(0.0);
        values.regen_health = event_number(&response, "regen_health", values.regen_health).max(0.0);
        values.rotten = event_bool(&response, "rotten", values.rotten);
        Some(values)
    }

    /// The saturation this food adds, AppleSkin's `FoodValues.getSaturationIncrement`.
    fn saturation_increment(&self) -> f32 {
        self.saturation_increment
    }
}

/// Reads a boolean field from a merged `mod_event` JSON response, or `default`.
fn event_bool(response: &str, key: &str, default: bool) -> bool {
    let needle = format!("\"{key}\"");
    let Some(pos) = response.find(&needle) else {
        return default;
    };
    let tail = response[pos + needle.len()..].trim_start();
    let Some(rest) = tail.strip_prefix(':') else {
        return default;
    };
    let rest = rest.trim_start();
    if rest.starts_with("true") {
        true
    } else if rest.starts_with("false") {
        false
    } else {
        default
    }
}

/// Reads a numeric field from a merged `mod_event` JSON response, or `default`.
fn event_number(response: &str, key: &str, default: f32) -> f32 {
    let needle = format!("\"{key}\"");
    let Some(pos) = response.find(&needle) else {
        return default;
    };
    let tail = response[pos + needle.len()..].trim_start();
    let Some(rest) = tail.strip_prefix(':') else {
        return default;
    };
    let rest = rest.trim_start();
    let end = rest
        .find(|c: char| {
            !(c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E'))
        })
        .unwrap_or(rest.len());
    rest[..end].parse::<f32>().unwrap_or(default)
}

/// True when a merged `mod_event` response asks the emitter to skip its draw or value.
fn event_canceled(response: &str) -> bool {
    event_bool(response, "cancel", false)
}

/// NBT numbers come as Byte/Short/Int/Long, or as IEEE bits in Float/Double.
fn tag_number(tag: &mod_api::Tag) -> Option<f32> {
    Some(match tag {
        mod_api::Tag::Byte(v) => *v as f32,
        mod_api::Tag::Short(v) => *v as f32,
        mod_api::Tag::Int(v) => *v as f32,
        mod_api::Tag::Long(v) => *v as f32,
        mod_api::Tag::Double(v) => f64::from_bits(*v) as f32,
        mod_api::Tag::Float(v) => f32::from_bits(*v),
        _ => return None,
    })
}

/// Reads `minecraft:consumable.on_consume_effects`: whether any harmful effect
/// makes the food rotten, and how much health its regeneration effect restores
/// (`duration / max(50 >> amplifier, 1)`, from AppleSkin's
/// `FoodHelper.getEstimatedHealthIncrement`).
fn consumable_effects(on_consume: Option<&mod_api::Tag>) -> (bool, f32) {
    let Some(mod_api::Tag::List(entries)) = on_consume else {
        return (false, 0.0);
    };
    let mut rotten = false;
    let mut regen_seen = false;
    let mut regen_health = 0.0;
    for entry in entries {
        let mod_api::Tag::Compound(entry) = entry else {
            continue;
        };
        // Only `apply_effects` entries carry status effects; other consume
        // effects (sounds, teleporting, ...) do not.
        let Some(mod_api::Tag::String(kind)) = entry.get(&"type".into()) else {
            continue;
        };
        let kind = kind.to_string_lossy();
        if kind != "apply_effects" && !kind.ends_with(":apply_effects") {
            continue;
        }
        let Some(mod_api::Tag::List(effects)) = entry.get(&"effects".into()) else {
            continue;
        };
        for effect in effects {
            let mod_api::Tag::Compound(effect) = effect else {
                continue;
            };
            let Some(mod_api::Tag::String(id)) = effect.get(&"id".into()) else {
                continue;
            };
            let id = id.to_string_lossy();
            if HARMFUL_EFFECTS.iter().any(|harmful| id == *harmful) {
                rotten = true;
            }
            // AppleSkin counts only the first regeneration effect.
            if !regen_seen && id == "minecraft:regeneration" {
                regen_seen = true;
                let duration = effect
                    .get(&"duration".into())
                    .and_then(tag_number)
                    .unwrap_or(0.0) as i32;
                let amplifier = effect
                    .get(&"amplifier".into())
                    .and_then(tag_number)
                    .unwrap_or(0.0) as i32;
                // 50 >> amplifier saturates at 1 from amplifier 5 on; the
                // clamp also keeps the shift in range for malformed levels.
                let period = (50 >> (amplifier.max(0) as u32).min(5)).max(1);
                regen_health = (duration.max(0) / period) as f32;
            }
        }
    }
    (rotten, regen_health)
}

/// One AppleSkin-style icon row: two food points per icon, `xN` past ten.
fn bar(amount: f32, full: &str, half: &str) -> String {
    let icons = (amount / 2.0).ceil().max(0.0) as i32;
    if icons > 10 {
        return format!("{full}x{icons}");
    }
    (0..icons)
        .map(|i| if amount >= (i as f32 + 1.0) * 2.0 { full } else { half })
        .collect()
}

/// A player's current food state, read each frame.
#[derive(Clone, Copy)]
struct Hunger {
    level: i32,
    saturation: f32,
    exhaustion: f32,
}

/// Natural-regeneration constants, from AppleSkin's `FoodHelper`.
const REGEN_EXHAUSTION_INCREMENT: f32 = 6.0;
const MAX_EXHAUSTION: f32 = 4.0;

/// How much health eating `values` would restore, given the player's current
/// food, as AppleSkin's `FoodHelper.getEstimatedHealthIncrement` walks the
/// natural-regen loop. It runs the fast-regen batch in one step, as the
/// original does, so a full bar costs about eighteen iterations, not millions.
fn estimated_health_increment(values: FoodValues, hunger: &Hunger) -> f32 {
    let food_level = (hunger.level + values.nutrition).min(20);
    // The food's regeneration effect heals even below food level 18, where
    // natural regeneration would not run at all.
    let mut health = values.regen_health;
    if food_level < 18 {
        return health;
    }
    let saturation = (hunger.saturation + values.saturation_increment()).min(food_level as f32);
    let mut exhaustion = hunger.exhaustion;
    if !exhaustion.is_finite() || !saturation.is_finite() {
        return health;
    }

    let mut food = food_level;
    let mut sat = saturation;
    while food >= 18 {
        while exhaustion > MAX_EXHAUSTION {
            exhaustion -= MAX_EXHAUSTION;
            if sat > 0.0 {
                sat = (sat - 1.0).max(0.0);
            } else {
                food -= 1;
            }
        }
        if food >= 20 && sat > f32::MIN_POSITIVE {
            let limited = sat.min(REGEN_EXHAUSTION_INCREMENT);
            let until_above = (MAX_EXHAUSTION + f32::EPSILON) - exhaustion;
            let iterations = (until_above / limited).ceil().max(1.0) as i32;
            health += (limited / REGEN_EXHAUSTION_INCREMENT) * iterations as f32;
            exhaustion += limited * iterations as f32;
        } else if food >= 18 {
            health += 1.0;
            exhaustion += REGEN_EXHAUSTION_INCREMENT;
        } else {
            break;
        }
    }
    health
}

#[derive(Default)]
pub struct AppleSkin {
    /// The food the held item would restore, for the preview.
    preview: Mutex<Option<FoodValues>>,
    /// The held-food preview's flash, AppleSkin's `unclampedFlashAlpha`.
    flash: Mutex<Flash>,
    /// Client HUD tick counter, matching `InGameHUD.getTicks()`.
    ticks: Mutex<u64>,
}

/// AppleSkin's held-food flash (`HUDOverlayHandler.onClientTick`): the
/// preview's alpha walks by 0.125 a client tick between -0.5 and 1.5, the
/// drawn alpha being its clamp to 0..1 times the 0.65 peak
/// (`maxHudOverlayFlashAlpha`). No held food resets it to zero.
struct Flash {
    unclamped: f32,
    dir: f32,
    alpha: f32,
}

impl Default for Flash {
    fn default() -> Self {
        Self {
            unclamped: 0.0,
            dir: 1.0,
            alpha: 0.0,
        }
    }
}

impl Flash {
    fn tick(&mut self, max_alpha: f32) {
        self.unclamped += self.dir * 0.125;
        if self.unclamped >= 1.5 {
            self.dir = -1.0;
        } else if self.unclamped <= -0.5 {
            self.dir = 1.0;
        }
        self.alpha = self.unclamped.clamp(0.0, 1.0) * max_alpha;
    }
}

impl AppleSkin {
    fn on(host: &dyn ClientHost, key: &str, default: bool) -> bool {
        host.setting_bool(key).unwrap_or(default)
    }

    /// The local player's food as this client holds it: level and saturation from vanilla's
    /// `SetHealth`, exhaustion from the engine's `horizon:player_food` channel.
    fn food(host: &dyn ClientHost) -> Option<Hunger> {
        let food = host.local_player()?.food(host)?;
        let sync = *SYNCED_FOOD.lock().unwrap();
        Some(Hunger {
            level: food.level,
            saturation: sync.saturation.unwrap_or(food.saturation),
            exhaustion: sync.exhaustion.unwrap_or(food.exhaustion),
        })
    }

    /// AppleSkin's `shouldShowEstimatedHealth`: hide the estimated health preview in
    /// Peaceful and when natural health regeneration is off. Both are server-only;
    /// `horizon:food_sync` delivers them to the client. On a server that does not
    /// negotiate the channel the rules are unknown, so the preview stays on.
    fn health_preview_allowed(host: &dyn ClientHost) -> bool {
        match SYNCED_FOOD.lock().unwrap().rules.or_else(|| host.local_food_env()) {
            Some((peaceful, natural_regen)) => !peaceful && natural_regen,
            // Off-engine fallback: disabled unless the player opts in, so a
            // Peaceful server without food_sync does not show a false preview.
            None => Self::on(host, ASSUME_SURVIVAL, false),
        }
    }
}

/// Java's `java.util.Random`, reproduced so the preview icons jitter on the
/// same ticks as the vanilla HUD (`InGameHUD.random.setSeed(ticks * 312871L)`).
struct JavaRandom(u64);
impl JavaRandom {
    fn new(seed: u64) -> Self {
        Self((seed ^ 0x5DEECE66D) & ((1u64 << 48) - 1))
    }
    fn next(&mut self, bits: u32) -> i32 {
        self.0 = (self.0.wrapping_mul(0x5DEECE66D).wrapping_add(0xB)) & ((1u64 << 48) - 1);
        (self.0 >> (48 - bits)) as i32
    }
    fn next_int(&mut self, bound: i32) -> i32 {
        if bound <= 0 {
            return 0;
        }
        if (bound & -bound) == bound {
            return ((self.next(31) as i64 * bound as i64) >> 31) as i32;
        }
        loop {
            let bits = self.next(31);
            let val = bits % bound;
            if bits - val + (bound - 1) >= 0 {
                return val;
            }
        }
    }
}

/// Per-icon vertical offsets for the health and hunger rows, as AppleSkin's
/// `generateHealthBarOffsets` / `generateHungerBarOffsets`. Both share one
/// seeded random in the same order, so the phase matches vanilla's HUD.
fn bar_offsets(
    ticks: u64,
    hunger: &Hunger,
    current_health: f32,
    max_health: f32,
    absorption: f32,
    vanilla_anim: bool,
) -> (Vec<f32>, Vec<f32>) {
    let mut rng = JavaRandom::new(ticks.wrapping_mul(312871));
    let extra = if absorption.is_finite() { absorption.max(0.0) } else { 0.0 };
    let cap = if max_health.is_finite() { max_health + extra } else { 0.0 };
    let health_bars = ((cap / 2.0).ceil() as i32).clamp(0, 1000);
    let rows = (health_bars + 9) / 10;
    let row_height = (10 - (rows - 2)).max(3) as f32;
    let beat = vanilla_anim && current_health.ceil() <= 4.0;
    let mut health = vec![0.0; health_bars as usize];
    for i in (0..health_bars).rev() {
        let row = (i + 1 + 9) / 10 - 1;
        health[i as usize] = -(row as f32) * row_height
            + if beat { rng.next_int(2) as f32 } else { 0.0 };
    }
    let jitter = vanilla_anim
        && hunger.saturation <= 0.0
        && hunger.level >= 0
        && ticks % ((hunger.level as u64).saturating_mul(3) + 1) == 0;
    let mut food = vec![0.0; 10];
    for i in 0..10 {
        food[i] = if jitter {
            (rng.next_int(3) - 1) as f32
        } else {
            0.0
        };
    }
    (health, food)
}

/// The hunger bar's fixed geometry, from the engine's `hud_layout`
/// (`x_right = w/2 + 91`, icons 9 wide stepping 8 leftwards, `y_base = h - 39`).
fn bar_geometry(draw: &dyn DrawContext) -> (f32, f32) {
    let [w, h] = draw.size();
    (w / 2.0 + 91.0, h - 39.0)
}

/// The left edge of hunger icon `n` (0 is the rightmost).
fn icon_left(right: f32, n: i32) -> f32 {
    right - n as f32 * 8.0 - 9.0
}

/// The gold tint AppleSkin uses for saturation.
const GOLD: u32 = 0x60FFD700;
/// The brown-green tint for a rotten food's preview.
const ROTTEN: u32 = 0x60806020;

/// The grey AppleSkin draws around saturation a held food would add, so the
/// extra reads as a preview rather than as saturation already there.
const GAIN: u32 = 0xC0B0B0B0;

/// `argb` with its alpha multiplied by `factor` (0..=1), keeping its colour.
fn faded(argb: u32, factor: f32) -> u32 {
    let a = ((argb >> 24) & 0xFF) as f32 * factor.clamp(0.0, 1.0);
    ((a.round() as u32) << 24) | (argb & 0x00FF_FFFF)
}

/// White with `alpha` (0..=1) as a `draw.sprite` tint (`0xAARRGGBB`).
fn white(alpha: f32) -> u32 {
    ((alpha.clamp(0.0, 1.0) * 255.0).round() as u32) << 24 | 0x00FF_FFFF
}

/// Draws the saturation overlay in two parts, as AppleSkin does: the saturation
/// the player already has, in its own 9x9 fills from `icons.png`, then what a
/// held food would add in the same golden fills from the current tail to the
/// new value, at the held-food flash alpha.
fn draw_saturation(
    draw: &mut dyn DrawContext,
    hunger: &Hunger,
    gained: f32,
    flash: f32,
    max_alpha: f32,
    offsets: &[f32],
) {
    let (right, top) = bar_geometry(draw);
    // What is already there, cut into AppleSkin's four steps by `u`.
    let current = (hunger.saturation / 2.0).ceil().clamp(0.0, 10.0) as i32;
    for i in 0..current {
        let x = icon_left(right, i);
        let y = top + offsets.get(i as usize).copied().unwrap_or(0.0);
        let fill = (hunger.saturation / 2.0 - i as f32).clamp(0.0, 1.0);
        let u = if fill >= 1.0 {
            3.0 * 9.0
        } else if fill > 0.5 {
            2.0 * 9.0
        } else if fill > 0.25 {
            9.0
        } else {
            0.0
        };
        let _ = draw.sprite(
            MOD_IMAGE_SPRITE,
            [u, 0.0, 9.0, 9.0],
            [x, y, 9.0, 9.0],
            None,
        );
    }
    // What the held food would add: the same golden fills from the current
    // saturation tail, at the flash alpha.
    if gained > 0.0 {
        let modified = (hunger.saturation + gained).clamp(0.0, 20.0);
        let start = (hunger.saturation / 2.0) as i32;
        let end = (modified / 2.0).ceil() as i32;
        let tint = Some(white(flash / max_alpha.max(0.001)));
        for i in start..end.min(10) {
            let x = icon_left(right, i);
            let y = top + offsets.get(i as usize).copied().unwrap_or(0.0);
            let fill = (modified / 2.0 - i as f32).clamp(0.0, 1.0);
            let u = if fill >= 1.0 {
                3.0 * 9.0
            } else if fill > 0.5 {
                2.0 * 9.0
            } else if fill > 0.25 {
                9.0
            } else {
                0.0
            };
            let _ = draw.sprite(
                MOD_IMAGE_SPRITE,
                [u, 0.0, 9.0, 9.0],
                [x, y, 9.0, 9.0],
                tint,
            );
        }
    }
}

/// Draws the exhaustion overlay: a row that drains toward the next point, so
/// the player sees how close the next hunger point is.
fn draw_exhaustion(draw: &mut dyn DrawContext, hunger: &Hunger) {
    // Upstream `drawExhaustionOverlay`: 81x9 from icons.png row 2, drawn from
    // the right edge of the hunger bar leftwards behind the icons at 75% alpha.
    let remaining = hunger.exhaustion.clamp(0.0, 4.0);
    if remaining <= 0.0 {
        return;
    }
    let (right, top) = bar_geometry(draw);
    let width = (81.0 * (remaining / 4.0)).round();
    if width <= 0.0 {
        return;
    }
    let _ = draw.sprite(
        MOD_IMAGE_SPRITE,
        [81.0 - width, 18.0, width, 9.0],
        [right - width, top, width, 9.0],
        Some(0xC0FFFFFF),
    );
}

/// The preview of what the held food would restore: outlined hunger icons, and
/// a rotten food drawn in AppleSkin's rotten tint, at the held-food flash.
fn draw_preview(
    draw: &mut dyn DrawContext,
    values: FoodValues,
    hunger: &Hunger,
    flash: f32,
    max_alpha: f32,
    offsets: &[f32],
) {
    let (right, top) = bar_geometry(draw);
    // AppleSkin's `startFoodBars = foodLevel / 2`: the icons already filled
    // are left alone, and the preview continues from where the bar ends.
    let start = (hunger.level / 2).clamp(0, 10);
    let modified = (hunger.level + values.nutrition).clamp(0, 20);
    let end = ((modified + 1) / 2).min(10);
    let k = flash / max_alpha.max(0.001);
    let tint = faded(if values.rotten { ROTTEN } else { GOLD }, k);
    let border = faded(0x90FFFFFF, k);
    for i in start..end {
        let x = icon_left(right, i);
        let y = top + offsets.get(i as usize).copied().unwrap_or(0.0);
        draw.fill([x, y, 9.0, 9.0], tint);
        draw.fill([x, y, 9.0, 1.0], border);
        draw.fill([x, y + 8.0, 9.0, 1.0], border);
        draw.fill([x, y, 1.0, 9.0], border);
        draw.fill([x + 8.0, y, 1.0, 9.0], border);
    }
}

/// The health the held food would restore, outlined over the health bar. The
/// health bar sits left of the hunger bar, mirrored; each half-heart is 8 wide.
/// Only drawn while food is below 18 (AppleSkin's
/// `shouldShowEstimatedHealth`), the world is neither peaceful nor has natural
/// regeneration disabled, and no poison, wither or already-running regeneration
/// effect is in play; the estimate itself also covers a regeneration effect
/// carried by the food.
fn draw_health_preview(
    draw: &mut dyn DrawContext,
    values: FoodValues,
    hunger: &Hunger,
    current: f32,
    max: f32,
    absorption: f32,
    flash: f32,
    max_alpha: f32,
    offsets: &[f32],
) {
    let increment = estimated_health_increment(values, hunger);
    if increment <= 0.0 {
        return;
    }
    // Absorption hearts extend the bar past max health, as AppleSkin's
    // `healthBarOffsets` does.
    let extra = if absorption.is_finite() {
        absorption.max(0.0)
    } else {
        0.0
    };
    let cap = max + extra;
    if !cap.is_finite() || !current.is_finite() {
        return;
    }
    let restored = (current + increment).min(cap);
    if restored <= current {
        return;
    }
    // The health bar starts 91 left of the centre and its hearts step 8 to
    // the right. Start at the heart holding the current health so the ones
    // already restored are skipped.
    let [w, h] = draw.size();
    let left = w / 2.0 - 91.0;
    let top = h - 39.0;
    let start = ((current.ceil() / 2.0) as i32).max(0);
    let end = ((restored.ceil() / 2.0) as i32).min((cap / 2.0).ceil() as i32);
    let k = flash / max_alpha.max(0.001);
    let fill = faded(GAIN, k);
    let border = faded(0x90FFFFFF, k);
    for i in start..end {
        let x = left + (i % 10) as f32 * 8.0;
        let y = top + offsets.get(i as usize).copied().unwrap_or(0.0);
        draw.fill([x, y, 9.0, 9.0], fill);
        draw.fill([x, y, 9.0, 1.0], border);
        draw.fill([x, y + 8.0, 9.0, 1.0], border);
        draw.fill([x, y, 1.0, 9.0], border);
        draw.fill([x + 8.0, y, 1.0, 9.0], border);
    }
}

#[mod_api::horizon_mod]
impl Hooks for AppleSkin {
    fn register(&self, registrar: &mut dyn Registrar, _: &RegistrationContext) {
        let _ = registrar.register_setting(SettingSpec::toggle(
            SATURATION,
            "appleskin.setting.saturation",
            true,
        ));
        let _ = registrar.register_setting(SettingSpec::toggle(
            EXHAUSTION,
            "appleskin.setting.exhaustion",
            true,
        ));
        let _ = registrar.register_setting(SettingSpec::toggle(
            TOOLTIP,
            "appleskin.setting.tooltip",
            true,
        ));
        let _ = registrar.register_setting(SettingSpec::toggle(
            PREVIEW,
            "appleskin.setting.preview",
            true,
        ));
        let _ = registrar.register_setting(SettingSpec::toggle(
            HEALTH,
            "appleskin.setting.health",
            true,
        ));
        let _ = registrar.register_setting(SettingSpec::toggle(
            DEBUG,
            "appleskin.setting.debug",
            true,
        ));
        let _ = registrar.register_setting(SettingSpec::toggle(
            TOOLTIP_ALWAYS,
            "appleskin.setting.tooltip_always",
            true,
        ));
        let _ = registrar.register_setting(SettingSpec::toggle(
            OFFHAND,
            "appleskin.setting.offhand",
            true,
        ));
        let _ = registrar.register_setting(SettingSpec::toggle(
            VANILLA_ANIM,
            "appleskin.setting.vanilla_animation",
            true,
        ));
        let _ = registrar.register_setting(SettingSpec::range(
            FLASH_ALPHA,
            "appleskin.setting.flash_alpha",
            0.0,
            1.0,
            0.05,
            0.65,
        ));
        let _ = registrar.register_setting(SettingSpec::toggle(
            ASSUME_SURVIVAL,
            "appleskin.setting.assume_survival",
            false,
        ));
    }

    /// Registers the F3 debug entry that shows hunger, saturation and
    /// exhaustion, as AppleSkin's `DebugInfoHandler` adds to the left text.
    fn register_debug_entries(
        &self,
        _: &RegistrationContext,
        event: &mut mod_api::RegisterDebugEntriesEvent<'_>,
    ) {
        event.entries.push(mod_api::DebugEntry {
            id: "appleskin:food".into(),
            group: mod_api::DebugGroup::Position,
        });
    }

    /// Fills the debug entry: `hunger: n, sat: x, exh: y/4`, from the synced
    /// food (the client's own carries no exhaustion).
    fn debug_entry_lines(&self, host: &dyn ClientHost, event: &mut mod_api::DebugEntryLinesEvent<'_>) {
        if event.id != "appleskin:food" {
            return;
        }
        if !Self::on(host, DEBUG, true) {
            return;
        }
        let Some(hunger) = Self::food(host) else {
            return;
        };
        event.lines.push(format!(
            "hunger: {}, sat: {:.2}, exh: {:.2}/{}",
            hunger.level, hunger.saturation, hunger.exhaustion, MAX_EXHAUSTION
        ));
    }

    /// Pushes each player's real food to their client when it changes, so the
    /// HUD can show saturation the vanilla packets never carry.
    fn gui_render_post(&self, host: &dyn ClientHost, event: &mut GuiRenderPostEvent<'_>) {
        if !host.on(ID) {
            return;
        }
        if !host.playing() {
            return;
        }
        if event.gui_hidden {
            return;
        }
        let Some(player) = host.local_player() else {
            return;
        };
        // Creative and spectator draw no hunger bar, so the overlays that sit on
        // it must not appear there either.
        if player.is_creative(host).unwrap_or(false) || player.is_spectator(host).unwrap_or(false) {
            return;
        }
        // Upstream v3.0.9: hide the HUD overlays while riding a mount.
        if player.entity().is_passenger(host).unwrap_or(false) {
            return;
        }
        let Some(hunger) = Self::food(host) else {
            return;
        };
        let preview = self.preview.lock().unwrap();
        let flash = self.flash.lock().unwrap().alpha;
        let max_alpha = host.setting_f64(FLASH_ALPHA).unwrap_or(0.65) as f32;
        let vanilla_anim = Self::on(host, VANILLA_ANIM, true);
        let (mut current_health, mut max_health, mut absorption) = (0.0, 0.0, 0.0);
        if let Some(living) = host.living(player.into()) {
            current_health = living.health(host).unwrap_or(0.0);
            max_health = living.max_health(host).unwrap_or(0.0);
            absorption = living.absorption(host).unwrap_or(0.0);
        }
        let (health_offsets, food_offsets) = bar_offsets(
            *self.ticks.lock().unwrap(),
            &hunger,
            current_health,
            max_health,
            absorption,
            vanilla_anim,
        );
        if Self::on(host, SATURATION, true) {
            let gained = preview.as_ref().map_or(0.0, |values| {
                // AppleSkin caps the preview at the food value after eating:
                // `newSaturation > newFood ? newFood - currentSat : increment`.
                let new_food = hunger.level + values.nutrition;
                let increment = values.saturation_increment();
                let new_sat = hunger.saturation + increment;
                if new_sat > new_food as f32 {
                    (new_food as f32 - hunger.saturation).max(0.0)
                } else {
                    increment
                }
            });
            // AppleSkin's `HUDOverlayEvent.Saturation`.
            let payload = format!(
                r#"{{"kind":"saturation","value":{},"gained":{}}}"#,
                hunger.saturation, gained
            );
            if !event_canceled(&host.emit_mod_event("appleskin:hud_overlay", &payload)) {
                draw_saturation(event.batch, &hunger, gained, flash, max_alpha, &food_offsets);
            }
        }
        if Self::on(host, EXHAUSTION, true) {
            // AppleSkin's `HUDOverlayEvent.Exhaustion`.
            let payload = format!(r#"{{"kind":"exhaustion","value":{}}}"#, hunger.exhaustion);
            if !event_canceled(&host.emit_mod_event("appleskin:hud_overlay", &payload)) {
                draw_exhaustion(event.batch, &hunger);
            }
        }
        if Self::on(host, PREVIEW, true)
            && let Some(values) = *preview
        {
            // AppleSkin's `HUDOverlayEvent.HungerRestored`.
            let payload = format!(
                r#"{{"kind":"hunger_restored","value":{},"saturation_increment":{}}}"#,
                values.nutrition,
                values.saturation_increment()
            );
            if !event_canceled(&host.emit_mod_event("appleskin:hud_overlay", &payload)) {
                draw_preview(event.batch, values, &hunger, flash, max_alpha, &food_offsets);
            }
        }
        // The health the held food would restore, over the health bar, only
        // while it would actually start natural regeneration and no harmful or
        // regeneration effect muddies the estimate.
        if Self::on(host, HEALTH, true)
            && let Some(values) = *preview
            && hunger.level < 18
            && Self::health_preview_allowed(host)
        {
            let living = host.living(player.into());
            let Some(living) = living else {
                return;
            };
            let poisoned = host
                .effect_key("minecraft:poison")
                .map_or(false, |key| living.potion_affected(host, key));
            let withered = host
                .effect_key("minecraft:wither")
                .map_or(false, |key| living.potion_affected(host, key));
            let regening = host
                .effect_key("minecraft:regeneration")
                .map_or(false, |key| living.potion_affected(host, key));
            if !poisoned && !withered && !regening
                && let (Some(current), Some(max)) = (living.health(host), living.max_health(host))
            {
                let absorption = living.absorption(host).unwrap_or(0.0);
                // AppleSkin's `HUDOverlayEvent.HealthRestored`.
                let payload = format!(
                    r#"{{"kind":"health_restored","value":{}}}"#,
                    estimated_health_increment(values, &hunger)
                );
                if !event_canceled(&host.emit_mod_event("appleskin:hud_overlay", &payload)) {
                    draw_health_preview(
                        event.batch, values, &hunger, current, max, absorption, flash, max_alpha,
                        &health_offsets,
                    );
                }
            }
        }
    }

    /// Add AppleSkin's hunger and saturation bar rows to the tooltip. The two
    /// icon rows are empty text lines marked with a colour; `render_tooltip_pre`
    /// paints the real `icons.png` tiles over them at the exact line position.
    fn item_tooltip(&self, host: &dyn ClientHost, event: &mut ItemTooltipEvent<'_>) {
        if !Self::on(host, TOOLTIP, true) {
            return;
        }
        // Upstream 1.20.5+: `minecraft:tooltip_display.hide_tooltip` hides the
        // whole tooltip, including AppleSkin's rows.
        if !event.display.name_visible(event.creative) {
            return;
        }
        // Upstream `showFoodValuesInTooltip` (SHIFT) and
        // `showFoodValuesInTooltipAlways` are independent toggles.
        if !Self::on(host, TOOLTIP_ALWAYS, true)
            && !event.advanced
            && !host.modifiers().shift()
        {
            return;
        }
        let Some(values) = FoodValues::from_stack(host, event.stack) else {
            return;
        };
        // AppleSkin's `TooltipOverlayEvent.Pre`: a listener can cancel the whole overlay.
        let pre_payload = format!(
            r#"{{"phase":"pre","nutrition":{},"saturation_increment":{}}}"#,
            values.nutrition,
            values.saturation_increment()
        );
        if event_canceled(&host.emit_mod_event("appleskin:tooltip_overlay", &pre_payload)) {
            return;
        }
        let icon = TooltipIcon {
            id: event.stack.item().id(host).to_owned(),
            nutrition: values.nutrition,
            saturation_increment: values.saturation_increment(),
            rotten: values.rotten,
        };
        *TOOLTIP_ICON.lock().unwrap() = Some(icon);
        // AppleSkin's `TooltipOverlayEvent.Render`: cancel the icon rows, keep the numbers.
        let render_payload = format!(
            r#"{{"phase":"render","nutrition":{},"saturation_increment":{}}}"#,
            values.nutrition,
            values.saturation_increment()
        );
        if !event_canceled(&host.emit_mod_event("appleskin:tooltip_overlay", &render_payload)) {
            event.lines.push((Text::literal(""), HUNGER_ROW_COLOR));
            event.lines.push((Text::literal(""), SATURATION_ROW_COLOR));
            if values.rotten {
                event.lines.push((Text::literal("腐坏食物"), 0xFF806020));
            }
        }
        event.lines.push((
            Text::literal(format!(
                "恢复 {} 点饥饿，{:.1} 点饱和",
                values.nutrition,
                values.saturation_increment()
            )),
            0xFF9A9A9A,
        ));
        // Upstream 1.20.5+: list the food's on-consume effects with their
        // localized names, duration and amplifier.
        for line in consumable_effect_lines(host, event.stack) {
            event.lines.push((Text::literal(line), 0xFFAAAAAA));
        }
    }

    /// Paints AppleSkin's `icons.png` tooltip rows over the two marker lines
    /// left by `item_tooltip`, without cancelling the engine's tooltip layout.
    fn render_tooltip_pre(
        &self,
        _host: &dyn ClientHost,
        event: &mut RenderTooltipPreEvent<'_>,
    ) -> mod_api::Flow {
        let Some(stack) = event.stack else { return mod_api::Flow::Continue };
        let Some(icon) = TOOLTIP_ICON.lock().unwrap().clone() else {
            return mod_api::Flow::Continue;
        };
        if icon.id != stack.item().id(_host) {
            return mod_api::Flow::Continue;
        }
        let mut height = 6.0f32;
        let mut offset = 0.0f32;
        let mut hunger_row = None;
        let mut saturation_row = None;
        for element in event.elements {
            let line_h = match element {
                TooltipElement::Text(_, color) => {
                    if *color == HUNGER_ROW_COLOR {
                        hunger_row = Some(offset);
                    } else if *color == SATURATION_ROW_COLOR {
                        saturation_row = Some(offset);
                    }
                    10.0
                }
                TooltipElement::Image(image) => image.size[1],
            };
            offset += line_h;
            height += line_h;
        }
        // Reproduce the engine's tooltip positioner so the icons land on their
        // marker lines for every screen layout.
        let mut x = (event.place.x as f32 + 12.0).round();
        let mut y = (event.place.y as f32 - 12.0).round();
        let sw = event.screen_width as f32;
        let sh = event.screen_height as f32;
        if x + 96.0 > sw - 4.0 {
            x = (x - 28.0 - 96.0).max(4.0);
        }
        if x + 96.0 > sw - 4.0 {
            x = (sw - 96.0 - 4.0).max(4.0);
        }
        if y + height + 3.0 > sh {
            y = sh - height - 3.0;
        }
        y = y.max(4.0);
        if let Some(at) = hunger_row {
            draw_tooltip_hunger_row(event.draw, &icon, x, y + at);
        }
        if let Some(at) = saturation_row {
            draw_tooltip_saturation_row(event.draw, &icon, x, y + at);
        }
        mod_api::Flow::Continue
    }

    /// Decodes server custom payloads directly. This covers both Horizon's
    /// `horizon:food_sync` (even when the engine did not negotiate it) and
    /// upstream AppleSkin's Forge/Fabric sync channels, so exhaustion and the
    /// Peaceful / natural-regeneration rules work on non-NCLR engines too.
    fn client_packet_body(&self, _host: &mut dyn ClientHost, event: &mut ClientPacketBodyEvent<'_>) {
        if event.packet.id.to_string() != "minecraft:custom_payload" {
            return;
        }
        let mut r = PayloadReader::new(event.body);
        let Some(channel) = r.string() else { return };
        let data = r.rest();
        if channel == "horizon:food_sync" && data.len() == 10 {
            let (Ok(sat_bytes), Ok(exh_bytes)) = (
                <[u8; 4]>::try_from(&data[0..4]),
                <[u8; 4]>::try_from(&data[4..8]),
            ) else { return };
            let sat = f32::from_le_bytes(sat_bytes);
            let exh = f32::from_le_bytes(exh_bytes);
            if !sat.is_finite() || !(0.0..=20.0).contains(&sat)
                || !exh.is_finite() || !(0.0..=40.0).contains(&exh)
                || data[8] > 1 || data[9] > 1
            {
                return;
            }
            let mut sync = SYNCED_FOOD.lock().unwrap();
            sync.saturation = Some(sat);
            sync.exhaustion = Some(exh);
            sync.rules = Some((data[8] == 1, data[9] == 1));
            return;
        }
        let float = |data: &[u8]| -> Option<f32> {
            if data.len() == 4 {
                let Ok(bytes) = <[u8; 4]>::try_from(data) else { return None };
                let v = f32::from_le_bytes(bytes);
                v.is_finite().then_some(v)
            } else {
                None
            }
        };
        let mut sync = SYNCED_FOOD.lock().unwrap();
        match channel.as_str() {
            // Forge 1.16's SimpleChannel: VarInt message id (1 = exhaustion,
            // 2 = saturation) followed by one little-endian float.
            "appleskin:sync" => {
                let Some((id, rest)) = r_varint(data) else { return };
                if let Some(value) = float(rest) {
                    match id {
                        1 => sync.exhaustion = Some(value),
                        2 => sync.saturation = Some(value),
                        _ => {}
                    }
                }
            }
            "appleskin:exhaustion" | "appleskin:exhaustion_sync" => {
                if let Some(value) = float(data) { sync.exhaustion = Some(value); }
            }
            "appleskin:saturation" | "appleskin:saturation_sync" => {
                if let Some(value) = float(data) { sync.saturation = Some(value); }
            }
            _ => {}
        }
    }

    /// Update the preview while the player holds food in hand.
    fn client_tick_pre(&self, host: &mut dyn ClientHost, _: &mut mod_api::ClientTickPreEvent) {
        let Some(player) = host.local_player() else {
            *self.preview.lock().unwrap() = None;
            *self.ticks.lock().unwrap() = 0;
            // A new world rebuilds the HUD atlas, so the image must go again.
            SAT_UPLOADED.store(false, Ordering::Relaxed);
            return;
        };
        *self.ticks.lock().unwrap() += 1;
        // Publish AppleSkin's saturation fills to the HUD atlas once a session.
        if !SAT_UPLOADED.load(Ordering::Relaxed)
            && host.mod_image(SAT_OVERLAY_W, SAT_OVERLAY_H, SAT_OVERLAY)
        {
            SAT_UPLOADED.store(true, Ordering::Relaxed);
        }
        let main = player.selected_slot(host).and_then(|slot| {
            player
                .inventory(host)
                .and_then(|stacks| stacks.get(slot).cloned())
                .and_then(|stack| FoodValues::from_stack(host, &stack))
        });
        // AppleSkin's `showFoodValuesHudOverlayWhenOffhand`: the offhand food
        // previews when the main hand holds no food.
        let offhand = if main.is_none() && Self::on(host, OFFHAND, true) {
            host.local_offhand()
                .and_then(|stack| FoodValues::from_stack(host, &stack))
        } else {
            None
        };
        let held = main.or(offhand);
        let max_alpha = host.setting_f64(FLASH_ALPHA).unwrap_or(0.65) as f32;
        // AppleSkin's `onClientTick` / `resetFlash`: the preview flashes while
        // food is held and goes dark when the hand is empty.
        {
            let mut flash = self.flash.lock().unwrap();
            if held.is_some() {
                flash.tick(max_alpha);
            } else {
                *flash = Flash::default();
            }
        }
        *self.preview.lock().unwrap() = held;
    }
}

/// The tooltip hunger icon offsets from AppleSkin's `TooltipOverlayHandler`.
struct HungerOffsets {
    negative: f32,
    extra: f32,
    normal: f32,
    partial: f32,
    missing: f32,
    shank_missing_full: f32,
    shank_missing_partial: f32,
    shank_full: f32,
    shank_partial: f32,
}
const NORMAL_HUNGER: HungerOffsets = HungerOffsets {
    negative: 43.0, extra: 133.0, normal: 16.0, partial: 124.0, missing: 34.0,
    shank_missing_full: 70.0, shank_missing_partial: 79.0,
    shank_full: 52.0, shank_partial: 61.0,
};
const ROTTEN_HUNGER: HungerOffsets = HungerOffsets {
    negative: 43.0, extra: 133.0, normal: 16.0, partial: 124.0, missing: 34.0,
    shank_missing_full: 106.0, shank_missing_partial: 115.0,
    shank_full: 88.0, shank_partial: 97.0,
};

fn draw_tooltip_hunger_row(draw: &mut dyn DrawContext, icon: &TooltipIcon, left: f32, y: f32) {
    let bars = ((icon.nutrition.max(0) + 1) / 2).clamp(1, 10);
    let off = if icon.rotten { &ROTTEN_HUNGER } else { &NORMAL_HUNGER };
    let mut x = left + (bars - 1) as f32 * 9.0;
    for i in (0..bars * 2).step_by(2) {
        // The default hunger outline behind the food's own icons.
        let shank_missing = if icon.nutrition - 1 == i {
            off.shank_missing_partial
        } else {
            off.shank_missing_full
        };
        let _ = draw.sprite(
            MOD_IMAGE_SPRITE,
            [shank_missing, 27.0, 9.0, 9.0],
            [x, y, 9.0, 9.0],
            Some(0x40FFFFFF),
        );
        let u = if icon.nutrition < 0 {
            off.negative
        } else if icon.nutrition > i && icon.nutrition <= i + 2 {
            off.extra
        } else if icon.nutrition > i + 1 || icon.nutrition == 0 {
            off.normal
        } else if icon.nutrition == i + 1 {
            off.partial
        } else {
            off.missing
        };
        let alpha = if u == off.missing && icon.nutrition > 0 { 0x80FFFFFF } else { 0xFFFFFFFF };
        let _ = draw.sprite(
            MOD_IMAGE_SPRITE,
            [u, 27.0, 9.0, 9.0],
            [x, y, 9.0, 9.0],
            Some(alpha),
        );
        if icon.nutrition > i {
            let full = if icon.nutrition - 1 == i { off.shank_partial } else { off.shank_full };
            let _ = draw.sprite(
                MOD_IMAGE_SPRITE,
                [full, 27.0, 9.0, 9.0],
                [x, y, 9.0, 9.0],
                None,
            );
        }
        x -= 9.0;
    }
    if icon.nutrition > 20 {
        let label = format!("x{}", (icon.nutrition + 1) / 2);
        draw.text(&label, [left + 96.0, y + 2.0], 0xFFAAAAAA, false);
    }
}

fn draw_tooltip_saturation_row(draw: &mut dyn DrawContext, icon: &TooltipIcon, left: f32, y: f32) {
    let abs = icon.saturation_increment.abs();
    let bars = ((abs / 2.0).ceil() as i32).clamp(1, 10);
    let v = if icon.saturation_increment >= 0.0 { 27.0 } else { 34.0 };
    let mut x = left + (bars - 1) as f32 * 7.0;
    for i in (0..bars * 2).step_by(2) {
        let eff = (abs - i as f32) / 2.0;
        let u = if eff >= 1.0 {
            21.0
        } else if eff > 0.5 {
            14.0
        } else if eff > 0.25 {
            7.0
        } else if eff > 0.0 {
            0.0
        } else {
            28.0
        };
        let tint = if abs <= i as f32 { 0x80FFFFFF } else { 0xFFFFFFFF };
        let _ = draw.sprite(
            MOD_IMAGE_SPRITE,
            [u, v, 7.0, 7.0],
            [x, y + 1.0, 7.0, 7.0],
            Some(tint),
        );
        x -= 7.0;
    }
    if abs > 20.0 {
        let label = format!("x{}", (abs / 2.0).ceil() as i32);
        draw.text(&label, [left + 76.0, y + 2.0], 0xFFAAAAAA, false);
    }
}

/// Localized lines for the food's `on_consume_effects`, as upstream 1.20.5+
/// lists them in the tooltip.
fn consumable_effect_lines(host: &dyn ClientHost, stack: &ItemStack) -> Vec<String> {
    let default = host.item_default_component(stack.item(), "minecraft:consumable");
    let on_consume = stack
        .components()
        .and_then(|c| c.as_nbt().get(&"minecraft:consumable".into()))
        .or(default.as_ref())
        .and_then(|tag| tag.get("on_consume_effects"));
    let Some(mod_api::Tag::List(entries)) = on_consume else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries {
        let mod_api::Tag::Compound(entry) = entry else { continue };
        let Some(mod_api::Tag::String(kind)) = entry.get(&"type".into()) else { continue };
        let kind = kind.to_string_lossy();
        if kind != "apply_effects" && !kind.ends_with(":apply_effects") { continue; }
        let Some(mod_api::Tag::List(effects)) = entry.get(&"effects".into()) else { continue };
        for effect in effects {
            let mod_api::Tag::Compound(effect) = effect else { continue };
            let Some(mod_api::Tag::String(id)) = effect.get(&"id".into()) else { continue };
            let id = id.to_string_lossy();
            let key = id.strip_prefix("minecraft:").unwrap_or(&id);
            let name = host
                .translate(&format!("effect.minecraft.{key}"))
                .unwrap_or_else(|| key.replace('_', " "));
            let duration = effect.get(&"duration".into()).and_then(tag_number).unwrap_or(0.0) as i32;
            let amplifier = effect.get(&"amplifier".into()).and_then(tag_number).unwrap_or(0.0) as i32;
            let probability = effect.get(&"probability".into()).and_then(tag_number).unwrap_or(1.0);
            let seconds = duration as f32 / 20.0;
            let level = if amplifier > 0 {
                format!(" {}", roman(amplifier + 1))
            } else {
                String::new()
            };
            let chance = if probability < 1.0 {
                format!(", {:.0}%", probability * 100.0)
            } else {
                String::new()
            };
            out.push(format!("  {name}{level} ({seconds:.0}s{chance})"));
        }
    }
    out
}

fn roman(n: i32) -> String {
    match n.clamp(1, 10) {
        1 => "I".into(), 2 => "II".into(), 3 => "III".into(), 4 => "IV".into(),
        5 => "V".into(), 6 => "VI".into(), 7 => "VII".into(), 8 => "VIII".into(),
        9 => "IX".into(), _ => "X".into(),
    }
}

/// Minimal bounded reader for `minecraft:custom_payload` bodies (Ident + data).
struct PayloadReader<'a> {
    bytes: &'a [u8],
    at: usize,
}
impl<'a> PayloadReader<'a> {
    fn new(bytes: &'a [u8]) -> Self { Self { bytes, at: 0 } }
    fn varint(&mut self) -> Option<u32> {
        let mut value = 0u32;
        for shift in (0..35).step_by(7) {
            let byte = *self.bytes.get(self.at)?;
            self.at += 1;
            value |= u32::from(byte & 0x7F) << shift;
            if byte & 0x80 == 0 { return Some(value); }
        }
        None
    }
    fn string(&mut self) -> Option<String> {
        let len = self.varint()? as usize;
        if len > 256 { return None; }
        let raw = self.bytes.get(self.at..self.at + len)?;
        self.at += len;
        String::from_utf8(raw.to_vec()).ok()
    }
    fn rest(&self) -> &'a [u8] { &self.bytes[self.at..] }
}
fn r_varint(data: &[u8]) -> Option<(u32, &[u8])> {
    let mut value = 0u32;
    for (index, byte) in data.iter().enumerate().take(5) {
        value |= u32::from(*byte & 0x7F) << (index * 7);
        if *byte & 0x80 == 0 { return Some((value, &data[index + 1..])); }
    }
    None
}
