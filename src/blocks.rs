//! The curated Minecraft block-id list and id validation.
//!
//! [`blocks.json`](../blocks.json) at the crate root is the machine-readable
//! source of truth (bare ids, no namespace, sorted). It is embedded at
//! compile time so the harness binary is self-contained, and it can later be
//! lifted directly into a decoding grammar for fine-tuning. At runtime the
//! list is parsed once into a set of canonical `minecraft:<id>` strings.

use std::collections::HashSet;
use std::sync::OnceLock;

/// Every bare block id shipped with the harness (embedded `blocks.json`).
pub static BLOCKS_JSON: &str = include_str!("../blocks.json");

fn canonical_set() -> &'static HashSet<String> {
    static SET: OnceLock<HashSet<String>> = OnceLock::new();
    SET.get_or_init(|| {
        let parsed: Vec<String> =
            serde_json::from_str(BLOCKS_JSON).expect("blocks.json must be a JSON array of ids");
        parsed
            .into_iter()
            .map(|id| format!("minecraft:{id}"))
            .collect()
    })
}

/// The full set of canonical (`minecraft:<id>`) block ids.
pub fn block_ids() -> &'static HashSet<String> {
    canonical_set()
}

/// Number of valid block ids.
pub fn block_count() -> usize {
    block_ids().len()
}

/// Normalise a user/model-supplied block id to canonical `minecraft:<id>` form
/// and validate it against the curated list.
///
/// Accepts `stone` and `minecraft:stone` (any case); rejects other namespaces
/// and unknown ids.
pub fn normalize_block(input: &str) -> Result<String, String> {
    let trimmed = input.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err("block id must not be empty".to_string());
    }
    let bare = match trimmed.split_once(':') {
        Some(("minecraft", bare)) => bare,
        Some((ns, _)) => {
            return Err(format!(
                "unsupported namespace '{ns}:' in block id '{input}'; use a plain id like 'stone'"
            ));
        }
        None => trimmed.as_str(),
    };
    if bare.is_empty()
        || !bare
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(format!("invalid block id '{input}'"));
    }
    let canonical = format!("minecraft:{bare}");
    if block_ids().contains(&canonical) {
        Ok(canonical)
    } else {
        Err(format!(
            "unknown block id '{input}'; use a common Minecraft block id (e.g. stone, oak_planks, glass)"
        ))
    }
}

/// Whether a canonical id is in the curated list.
pub fn is_valid_block(canonical: &str) -> bool {
    block_ids().contains(canonical)
}

/// Display form of a canonical id: strip the `minecraft:` namespace.
pub fn display_block(canonical: &str) -> &str {
    canonical.strip_prefix("minecraft:").unwrap_or(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_list_covers_example_blocks() {
        for id in [
            "stone",
            "oak_planks",
            "oak_log",
            "cobblestone",
            "mossy_cobblestone",
            "glass",
            "barrier",
            "white_wool",
            "oak_slab",
            "oak_stairs",
            "oak_door",
        ] {
            assert!(normalize_block(id).is_ok(), "{id} should be valid");
            assert!(normalize_block(&format!("minecraft:{id}")).is_ok());
        }
        assert!(block_count() >= 100);
    }

    #[test]
    fn rejects_unknown_and_namespaced_foreign_ids() {
        assert!(normalize_block("not_a_block_xyz").is_err());
        assert!(normalize_block("mod:stone").is_err());
        assert!(normalize_block("").is_err());
        assert_eq!(display_block("minecraft:oak_planks"), "oak_planks");
    }
}
