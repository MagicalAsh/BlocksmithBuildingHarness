//! One static RGB colour per block id.
//!
//! Every block renders as a full 1×1×1 cube in a single flat colour —
//! no textures, and (for now) no partial/custom block models: slabs,
//! stairs, doors, fences, etc. all render as full cubes in their base
//! material's colour. Common blocks get a curated colour; anything else
//! falls back to a deterministic hash-derived colour so every id in
//! `blocks.json` renders distinctly and stably.

/// Bare id of a possibly namespaced block id (`minecraft:stone` → `stone`).
fn bare(id: &str) -> &str {
    let lower = id;
    lower
        .strip_prefix("minecraft:")
        .unwrap_or(lower)
        .trim()
}

/// The sixteen dye colours, by prefix.
fn dye_rgb(prefix: &str) -> Option<[u8; 3]> {
    Some(match prefix {
        "white" => [240, 240, 240],
        "orange" => [232, 126, 32],
        "magenta" => [189, 68, 179],
        "light_blue" => [120, 171, 224],
        "yellow" => [243, 212, 67],
        "lime" => [128, 201, 39],
        "pink" => [238, 154, 178],
        "gray" => [128, 128, 128],
        "light_gray" => [178, 178, 178],
        "cyan" => [71, 171, 187],
        "purple" => [128, 19, 172],
        "blue" => [58, 82, 201],
        "brown" => [110, 71, 38],
        "green" => [70, 145, 35],
        "red" => [168, 24, 24],
        "black" => [35, 32, 32],
        _ => return None,
    })
}

/// Wood tones by species prefix.
fn wood_rgb(prefix: &str) -> Option<[u8; 3]> {
    Some(match prefix {
        "oak" => [168, 136, 82],
        "spruce" => [106, 80, 50],
        "birch" => [192, 175, 133],
        "jungle" => [150, 108, 74],
        "acacia" => [176, 118, 72],
        "dark_oak" => [94, 68, 42],
        "mangrove" => [117, 74, 57],
        "cherry" => [221, 172, 159],
        "pale_oak" => [178, 173, 151],
        "crimson" => [140, 60, 80],
        "warped" => [72, 143, 146],
        "bamboo" => [196, 183, 106],
        _ => return None,
    })
}

fn hash_colour(id: &str) -> [u8; 3] {
    // FNV-1a over the id, mapped into HSV (s=0.55, v=0.70) so fallback
    // colours stay mid-bright and distinguishable.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in id.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let hue = (h % 360) as f32 / 360.0;
    let (s, v) = (0.55f32, 0.70f32);
    let c = v * s;
    let x = c * (1.0 - ((hue * 6.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r, g, b) = if hue < 1.0 / 6.0 {
        (c, x, 0.0)
    } else if hue < 2.0 / 6.0 {
        (x, c, 0.0)
    } else if hue < 3.0 / 6.0 {
        (0.0, c, x)
    } else if hue < 4.0 / 6.0 {
        (0.0, x, c)
    } else if hue < 5.0 / 6.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    [
        ((r + m) * 255.0) as u8,
        ((g + m) * 255.0) as u8,
        ((b + m) * 255.0) as u8,
    ]
}

/// Static sRGB colour for a block id (namespaced or bare, any case).
pub fn block_rgb(id: &str) -> [u8; 3] {
    let id = bare(id).to_ascii_lowercase();
    let exact: Option<[u8; 3]> = Some(match id.as_str() {
        "stone" | "smooth_stone" | "chiseled_stone_bricks" => [125, 125, 125],
        "cobblestone" => [110, 110, 110],
        "mossy_cobblestone" => [98, 112, 88],
        "granite" | "polished_granite" => [160, 110, 96],
        "diorite" | "polished_diorite" => [185, 185, 180],
        "andesite" | "polished_andesite" => [135, 135, 135],
        "deepslate" | "cobbled_deepslate" | "polished_deepslate" => [82, 82, 86],
        "dirt" => [134, 96, 67],
        "grass_block" => [106, 170, 64],
        "podzol" => [120, 92, 60],
        "mycelium" => [122, 98, 120],
        "sand" | "red_sandstone" => [219, 207, 163],
        "red_sand" => [190, 116, 64],
        "gravel" => [132, 126, 124],
        "clay" => [159, 162, 177],
        "mud" | "packed_mud" => [120, 92, 72],
        "snow_block" => [241, 251, 251],
        "ice" => [165, 200, 240],
        "packed_ice" | "blue_ice" => [130, 180, 240],
        "obsidian" => [22, 16, 36],
        "bedrock" => [85, 85, 85],
        "netherrack" => [110, 44, 42],
        "soul_sand" => [84, 66, 54],
        "soul_soil" => [96, 74, 58],
        "basalt" | "polished_basalt" | "smooth_basalt" => [105, 100, 110],
        "blackstone" => [62, 52, 62],
        "end_stone" => [221, 226, 170],
        "calcite" => [226, 225, 219],
        "tuff" => [110, 112, 96],
        "quartz_block" | "smooth_quartz" | "quartz_pillar" => [235, 229, 220],
        "glass" => [200, 230, 235],
        "tinted_glass" => [70, 80, 90],
        "glowstone" => [245, 200, 110],
        "sea_lantern" => [190, 215, 210],
        "lantern" | "soul_lantern" => [240, 190, 90],
        "torch" | "soul_torch" => [250, 200, 80],
        "beacon" => [180, 230, 230],
        "barrier" => [255, 0, 255], // deliberately garish: unresolved filler
        "tnt" => [220, 80, 40],
        "iron_block" => [215, 215, 215],
        "gold_block" => [245, 200, 60],
        "diamond_block" => [110, 220, 245],
        "emerald_block" => [60, 200, 100],
        "lapis_block" => [40, 70, 180],
        "redstone_block" => [200, 30, 20],
        "coal_block" => [35, 35, 35],
        "copper_block" => [180, 110, 80],
        "netherite_block" => [70, 60, 70],
        "slime_block" => [130, 210, 130],
        "honey_block" => [235, 165, 40],
        "magma_block" => [205, 95, 30],
        "sponge" => [205, 205, 110],
        "bookshelf" => [150, 115, 75],
        "crafting_table" => [160, 125, 80],
        "furnace" | "blast_furnace" | "smoker" => [110, 110, 110],
        "chest" | "trapped_chest" => [165, 125, 65],
        "pumpkin" | "carved_pumpkin" => [215, 140, 30],
        "melon" => [175, 185, 60],
        "hay_block" => [215, 185, 80],
        "bone_block" => [230, 228, 210],
        "moss_block" => [110, 140, 80],
        "water" => [45, 85, 220],
        "lava" => [240, 110, 20],
        "powder_snow" => [245, 248, 250],
        _ => {
            // Family patterns, most specific first.
            if let Some(rgb) = family_colour(&id) {
                return rgb;
            }
            return hash_colour(&id);
        }
    });
    exact.unwrap()
}

fn family_colour(id: &str) -> Option<[u8; 3]> {
    // Dye families: "<dye>_wool", carpet, concrete, terracotta, glass…
    for suffix in [
        "_wool",
        "_carpet",
        "_concrete_powder",
        "_concrete",
        "_terracotta",
        "_glazed_terracotta",
        "_candle",
        "_banner",
        "_bed",
        "_stained_glass_pane",
        "_stained_glass",
        "_shulker_box",
    ] {
        if let Some(prefix) = id.strip_suffix(suffix) {
            if let Some(rgb) = dye_rgb(prefix) {
                return Some(rgb);
            }
        }
    }
    // Wood families: planks/log/wood/leaves/slab/stairs/… share a tone,
    // with leaves distinctly greener.
    for suffix in [
        "_planks",
        "_log",
        "_wood",
        "_leaves",
        "_slab",
        "_stairs",
        "_fence_gate",
        "_fence",
        "_door",
        "_trapdoor",
        "_pressure_plate",
        "_button",
        "_sign",
        "_hanging_sign",
        "_sapling",
        "_boat",
        "_raft",
    ] {
        if let Some(prefix) = id.strip_suffix(suffix) {
            for cand in [prefix, prefix.trim_start_matches("stripped_")] {
                if let Some(mut rgb) = wood_rgb(cand) {
                    if suffix == "_leaves" {
                        rgb = [70, 150, 60];
                    }
                    return Some(rgb);
                }
            }
        }
    }
    // Stone-family derivatives inherit their stem's rough tone.
    for suffix in ["_slab", "_stairs", "_wall", "_bricks", "_brick"] {
        if let Some(stem) = id.strip_suffix(suffix) {
            return Some(block_rgb(stem));
        }
    }
    if id.ends_with("_ore") {
        return Some([140, 125, 115]);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curated_colours_are_stable_and_namespaced_ids_match() {
        assert_eq!(block_rgb("stone"), block_rgb("minecraft:stone"));
        assert_eq!(block_rgb("STONE"), block_rgb("stone"));
        assert_eq!(block_rgb("oak_planks"), [168, 136, 82]);
        assert_eq!(block_rgb("oak_leaves"), [70, 150, 60]);
        assert_eq!(block_rgb("white_wool"), [240, 240, 240]);
        assert_eq!(block_rgb("red_concrete"), [168, 24, 24]);
    }

    #[test]
    fn unknown_ids_get_a_deterministic_fallback() {
        let a = block_rgb("some_future_block");
        assert_eq!(a, block_rgb("some_future_block"));
        assert_ne!(a, block_rgb("some_other_block"));
    }

    #[test]
    fn slab_and_stairs_inherit_stem_colour() {
        assert_eq!(block_rgb("oak_slab"), block_rgb("oak_planks"));
        assert_eq!(block_rgb("stone_brick_stairs"), block_rgb("stone"));
    }
}
