//! End-to-end tests for the harness world/tools against the spec's
//! deliverables checklist.

use minecraft_build_harness::litematic_io::RegionSelector;
use minecraft_build_harness::world::{Axis, Pos, World, MAX_FILL};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

fn temp_path(name: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!("mbh-test-{}-{n}-{name}", std::process::id()))
}

fn palette(pairs: &[(&str, i64)]) -> BTreeMap<String, i64> {
    pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
}

#[test]
fn fill_rejects_bounds_volume_and_bad_ids_without_mutating() {
    let mut w = World::new();
    // Volume over MAX_FILL.
    let e = w.fill("stone", [0, 0, 0], [20, 20, 20]).unwrap_err();
    assert!(e.0.contains("split"), "got: {e}");
    // Out of world bounds (y max 32).
    assert!(w.fill("stone", [0, 0, 0], [4, 40, 4]).is_err());
    // Grammar range.
    assert!(w.place("stone", [0, 400, 0]).is_err());
    // Unknown block.
    assert!(w.place("definitely_not_a_block", [0, 0, 0]).is_err());
    assert!(w.composite().is_empty(), "rejected calls must not mutate");
    // Valid fill, reversed corners normalise.
    let v = w.fill("stone", [3, 0, 3], [0, 0, 0]).unwrap();
    assert_eq!(v["blocks_added"], 16);
    assert_eq!(w.composite().len(), 16);
}

#[test]
fn shell_is_hollow_and_hollow_shell_has_no_floor_or_ceiling() {
    let mut w = World::new();
    w.shell("oak_planks", 1, [0, 0, 0], [4, 4, 4]).unwrap();
    assert_eq!(w.composite_at([2, 2, 2]), None, "interior must be hollow");
    assert_eq!(w.composite_at([0, 0, 0]), Some("minecraft:oak_planks"));
    assert_eq!(
        w.composite_at([2, 0, 2]),
        Some("minecraft:oak_planks"),
        "floor"
    );
    assert_eq!(
        w.composite_at([2, 4, 2]),
        Some("minecraft:oak_planks"),
        "ceiling"
    );

    let mut w = World::new();
    w.hollow_shell("stone", 1, [0, 0, 0], [4, 4, 4]).unwrap();
    assert_eq!(w.composite_at([2, 0, 2]), None, "no floor");
    assert_eq!(w.composite_at([2, 4, 2]), None, "no ceiling");
    assert_eq!(w.composite_at([0, 2, 2]), Some("minecraft:stone"), "wall");
    assert_eq!(w.composite_at([2, 2, 2]), None);
}

#[test]
fn outline_only_edges() {
    let mut w = World::new();
    let v = w.outline("glass", [0, 0, 0], [2, 2, 2]).unwrap();
    // 12 edges x 3 cells, minus 8 doubly-counted corners = 20 cells.
    assert_eq!(v["blocks_added"], 20);
    assert_eq!(w.composite().len(), 20);
    assert_eq!(
        w.composite_at([1, 1, 0]),
        None,
        "face centre is not an edge"
    );
}

#[test]
fn mirror_produces_symmetric_active_layer() {
    let mut w = World::new();
    w.place("stone", [1, 0, 0]).unwrap();
    w.place("dirt", [3, 0, 0]).unwrap();
    w.mirror(Axis::X, 0).unwrap();
    let comp = w.composite();
    assert_eq!(
        comp.get(&[-1, 0, 0]).map(String::as_str),
        Some("minecraft:stone")
    );
    assert_eq!(
        comp.get(&[-3, 0, 0]).map(String::as_str),
        Some("minecraft:dirt")
    );
    // Originals kept.
    assert_eq!(
        comp.get(&[1, 0, 0]).map(String::as_str),
        Some("minecraft:stone")
    );
}

#[test]
fn copy_translates_and_move_clears_source_including_overlap() {
    let mut w = World::new();
    w.fill("stone", [0, 0, 0], [1, 0, 1]).unwrap();
    w.copy(([0, 0, 0], [1, 0, 1]), [10, 0, 10]).unwrap();
    assert_eq!(w.composite_at([10, 0, 10]), Some("minecraft:stone"));
    assert_eq!(w.composite_at([11, 0, 11]), Some("minecraft:stone"));
    assert_eq!(
        w.composite_at([0, 0, 0]),
        Some("minecraft:stone"),
        "copy keeps source"
    );

    // Plain move.
    w.move_region(([0, 0, 0], [1, 0, 1]), [20, 0, 20]).unwrap();
    assert_eq!(w.composite_at([0, 0, 0]), None);
    assert_eq!(w.composite_at([20, 0, 20]), Some("minecraft:stone"));

    // Overlapping move: shifting by one must not lose blocks.
    let mut w = World::new();
    w.fill("stone", [0, 0, 0], [2, 0, 0]).unwrap();
    w.move_region(([0, 0, 0], [2, 0, 0]), [1, 0, 0]).unwrap();
    let comp = w.composite();
    assert_eq!(comp.get(&[0, 0, 0]), None);
    assert_eq!(comp.len(), 3);
    for x in 1..=3 {
        assert_eq!(
            comp.get(&[x, 0, 0]).map(String::as_str),
            Some("minecraft:stone")
        );
    }
}

#[test]
fn line_and_slope_geometry() {
    let mut w = World::new();
    w.line("oak_log", [0, 0, 0], [4, 0, 0]).unwrap();
    assert_eq!(w.composite().len(), 5);
    let mut w = World::new();
    w.line("oak_log", [0, 0, 0], [2, 2, 0]).unwrap();
    assert_eq!(w.composite_at([0, 0, 0]), Some("minecraft:oak_log"));
    assert_eq!(w.composite_at([1, 1, 0]), Some("minecraft:oak_log"));
    assert_eq!(w.composite_at([2, 2, 0]), Some("minecraft:oak_log"));

    // Slope along z: top rises linearly from y=0 at z=0 to y=2 at z=4.
    let mut w = World::new();
    w.slope("stone", [0, 0, 0], [0, 2, 4], Axis::Z).unwrap();
    let height_at = |z: i32| {
        (0..=2)
            .filter(|y| w.composite_at([0, *y, z]).is_some())
            .count()
    };
    assert_eq!(height_at(0), 1);
    assert_eq!(height_at(2), 2);
    assert_eq!(height_at(4), 3);
    // Wedge heights are non-decreasing along the direction.
    let heights: Vec<usize> = (0..=4).map(height_at).collect();
    assert!(heights.windows(2).all(|a| a[0] <= a[1]), "{heights:?}");
}

#[test]
fn find_matches_brute_force_and_truncates() {
    let mut w = World::new();
    w.fill("stone", [0, 0, 0], [15, 19, 0]).unwrap(); // 320 blocks
    w.place("glass", [5, 5, 1]).unwrap();
    let zone = ([0, 0, 0], [15, 19, 1]);
    let found = w.find("stone", Some(zone)).unwrap();
    let brute = w
        .composite()
        .iter()
        .filter(|(p, b)| **b == *"minecraft:stone" && p[0] <= 15 && p[1] <= 19 && p[2] <= 1)
        .count();
    assert_eq!(found["total"], brute);
    assert_eq!(found["truncated"], true);
    assert_eq!(found["positions"].as_array().unwrap().len(), 256);

    let none = w.find("oak_log", None).unwrap();
    assert_eq!(none["total"], 0);
    assert_eq!(none["truncated"], false);
}

#[test]
fn layers_composite_disable_and_write_rules() {
    let mut w = World::new();
    w.place("dirt", [0, 0, 0]).unwrap();
    w.layer_create("l1").unwrap();
    w.layer_select("l1").unwrap();
    w.place("stone", [0, 0, 0]).unwrap(); // higher layer wins
    assert_eq!(w.composite_at([0, 0, 0]), Some("minecraft:stone"));
    w.layer_set_enabled("l1", false).unwrap();
    assert_eq!(
        w.composite_at([0, 0, 0]),
        Some("minecraft:dirt"),
        "disabled layer hidden"
    );
    // Writing to a disabled active layer errors.
    assert!(w.place("glass", [1, 0, 0]).is_err());
    // default cannot be deleted or disabled.
    assert!(w.layer_delete("default").is_err());
    assert!(w.layer_set_enabled("default", false).is_err());
    w.layer_select("default").unwrap();
    w.place("glass", [1, 0, 0]).unwrap();
}

#[test]
fn clear_and_copy_layer_snapshot_semantics_and_errors() {
    let mut w = World::new();
    w.fill("stone", [0, 0, 0], [2, 0, 0]).unwrap();
    w.copy_layer("default", "l1").unwrap();
    // Mutating the source afterwards does not affect the snapshot.
    w.clear([0, 0, 0], [2, 0, 0]).unwrap();
    assert_eq!(
        w.count("stone").unwrap()["count"],
        3,
        "l1 copy still visible"
    );
    // clear_layer empties but keeps the layer; naming errors surface.
    w.clear_layer("l1").unwrap();
    assert_eq!(w.count("stone").unwrap()["count"], 0);
    assert!(w.clear_layer("l9").is_err());
    assert!(w.copy_layer("default", "l1").is_err(), "name collision");
    assert!(w.layer_create("default").is_err());
    // Fill remaining names to the cap; further creation errors.
    for name in ["l2", "l3", "l4", "l5", "l6", "l7", "l8"] {
        w.layer_create(name).unwrap();
    }
    assert!(w.layer_create("l2").is_err());
    assert!(w.copy_layer("default", "l8").is_err());
}

#[test]
fn undo_reverts_one_mutation_and_errors_when_empty() {
    let mut w = World::new();
    assert!(w.undo().is_err());
    w.place("stone", [0, 0, 0]).unwrap();
    w.place("glass", [1, 0, 0]).unwrap();
    w.undo().unwrap();
    assert_eq!(w.composite_at([1, 0, 0]), None);
    assert_eq!(w.composite_at([0, 0, 0]), Some("minecraft:stone"));
    w.undo().unwrap();
    assert!(w.composite().is_empty());
    assert!(w.undo().is_err());
}

#[test]
fn weighted_fill_is_deterministic_seed_sensitive_and_split_independent() {
    let make = |seed: i64| {
        let mut w = World::new();
        w.fill_weighted(
            &palette(&[("stone", 60), ("cobblestone", 40)]),
            [0, 0, 0],
            [9, 0, 9],
            Some(seed),
        )
        .unwrap();
        w.composite()
    };
    assert_eq!(make(7), make(7), "same seed -> identical");
    assert_ne!(make(7), make(8), "different seed -> different pattern");

    // Region-split independence: whole box vs two halves, same seed.
    let mut whole = World::new();
    whole
        .fill_weighted(
            &palette(&[("stone", 50), ("glass", 50)]),
            [0, 0, 0],
            [9, 0, 9],
            Some(3),
        )
        .unwrap();
    let mut split = World::new();
    split
        .fill_weighted(
            &palette(&[("stone", 50), ("glass", 50)]),
            [0, 0, 0],
            [4, 0, 9],
            Some(3),
        )
        .unwrap();
    split
        .fill_weighted(
            &palette(&[("stone", 50), ("glass", 50)]),
            [5, 0, 0],
            [9, 0, 9],
            Some(3),
        )
        .unwrap();
    assert_eq!(whole.composite(), split.composite());

    // replace_weighted zero-match is a zero summary, not an error.
    let mut w = World::new();
    let v = w
        .replace_weighted(
            &palette(&[("stone", 100)]),
            [0, 0, 0],
            [2, 0, 2],
            "glass",
            Some(1),
        )
        .unwrap();
    assert_eq!(v["blocks_replaced"], 0);
    // Palette grammar errors.
    assert!(w
        .fill_weighted(&palette(&[("stone", 0)]), [0, 0, 0], [1, 0, 1], Some(1))
        .is_err());
    assert!(w
        .fill_weighted(&palette(&[("nope", 10)]), [0, 0, 0], [1, 0, 1], Some(1))
        .is_err());
}

#[test]
fn rotate_active_layer_about_y() {
    let mut w = World::new();
    w.place("stone", [1, 0, 0]).unwrap();
    w.place("glass", [0, 0, 0]).unwrap();
    w.rotate(90, Axis::Y, [0, 0, 0]).unwrap();
    let comp = w.composite();
    // RH rule about +y: (x,z) -> (z, -x); (1,0)->(0,-1), origin stays.
    assert_eq!(
        comp.get(&[0, 0, -1]).map(String::as_str),
        Some("minecraft:stone")
    );
    assert_eq!(
        comp.get(&[0, 0, 0]).map(String::as_str),
        Some("minecraft:glass")
    );
    assert!(w.rotate(45, Axis::Y, [0, 0, 0]).is_err());
}

#[test]
fn example_house_session_and_litematic_round_trip() {
    let mut w = World::new();
    w.fill("stone", [-6, 0, -6], [6, 0, 6]).unwrap();
    w.shell("oak_planks", 1, [-6, 1, -6], [6, 4, 6]).unwrap();
    for pos in [[-6, 1, -6], [6, 1, -6], [-6, 1, 6], [6, 1, 6]] {
        w.place("oak_log", pos).unwrap();
    }
    w.fill("oak_planks", [-6, 5, -6], [6, 5, 6]).unwrap();
    let v = w
        .replace_weighted(
            &palette(&[("cobblestone", 60), ("mossy_cobblestone", 40)]),
            [-6, 0, -6],
            [6, 0, 6],
            "stone",
            Some(7),
        )
        .unwrap();
    let replaced: u64 = v["counts"]
        .as_object()
        .unwrap()
        .values()
        .filter_map(|c| c.as_u64())
        .sum();
    assert_eq!(replaced, 169);
    let v = w.validate();
    assert_eq!(v["ok"], true, "validate: {v}");

    let path = temp_path("house.litematic");
    w.export_litematic(path.to_str().unwrap()).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(&bytes[0..2], &[0x1f, 0x8b], "export must be gzip NBT");

    // Paste back into a fresh world at the original origin: identical state.
    let mut fresh = World::new();
    fresh
        .paste(path.to_str().unwrap(), [-6, 0, -6], None, 0, None)
        .unwrap();
    assert_eq!(fresh.composite(), w.composite());
}

#[test]
fn paste_transforms_and_region_selection() {
    // Source: an asymmetric 3x1x2 slab exported to a file.
    let mut src = World::new();
    src.place("stone", [0, 0, 0]).unwrap();
    src.place("glass", [2, 0, 0]).unwrap();
    src.place("oak_log", [0, 0, 1]).unwrap();
    let path = temp_path("sample.litematic");
    src.export_litematic(path.to_str().unwrap()).unwrap();

    // Plain paste at dest.
    let mut w = World::new();
    w.paste(path.to_str().unwrap(), [10, 0, 10], None, 0, None)
        .unwrap();
    assert_eq!(w.composite_at([12, 0, 10]), Some("minecraft:glass"));

    // Mirror x within the schematic box (width 3).
    let mut w = World::new();
    w.paste(path.to_str().unwrap(), [10, 0, 10], Some(Axis::X), 0, None)
        .unwrap();
    assert_eq!(w.composite_at([10, 0, 10]), Some("minecraft:glass"));
    assert_eq!(w.composite_at([12, 0, 11]), Some("minecraft:oak_log"));

    // Rotate 90 about vertical.
    let mut w = World::new();
    w.paste(path.to_str().unwrap(), [10, 0, 10], None, 90, None)
        .unwrap();
    assert_eq!(w.composite_at([11, 0, 12]), Some("minecraft:glass"));
    assert_eq!(w.composite_at([10, 0, 10]), Some("minecraft:oak_log"));

    // Region selection by name (file stem) and index; bad selectors error.
    let region_name = path.file_stem().unwrap().to_str().unwrap().to_string();
    let mut w = World::new();
    w.paste(
        path.to_str().unwrap(),
        [0, 0, 0],
        None,
        0,
        Some(RegionSelector::Name(region_name)),
    )
    .unwrap();
    assert_eq!(w.composite().len(), 3);
    let mut w = World::new();
    w.paste(
        path.to_str().unwrap(),
        [0, 0, 0],
        None,
        0,
        Some(RegionSelector::Index(0)),
    )
    .unwrap();
    assert_eq!(w.composite().len(), 3);
    assert!(World::new()
        .paste(
            path.to_str().unwrap(),
            [0, 0, 0],
            None,
            0,
            Some(RegionSelector::Name("nope".into())),
        )
        .is_err());
    assert!(World::new()
        .paste("missing_file_xyz.litematic", [0, 0, 0], None, 0, None)
        .is_err());
}

#[test]
fn inspect_counts_samples_and_bounds_queries() {
    let mut w = World::new();
    assert_eq!(w.bounds_tool()["bounds"], serde_json::Value::Null);
    w.fill("stone", [0, 0, 0], [2, 0, 0]).unwrap();
    w.place("glass", [5, 0, 5]).unwrap();
    let b = w.bounds_tool();
    assert_eq!(b["bounds"], serde_json::json!([0, 0, 0, 5, 0, 5]));
    assert_eq!(w.count("stone").unwrap()["count"], 3);
    assert_eq!(w.count("minecraft:stone").unwrap()["count"], 3);
    let ins = w.inspect(Some(([0, 0, 0], [2, 0, 0]))).unwrap();
    assert_eq!(ins["total_blocks"], 4 - 1); // region excludes the glass
    assert_eq!(ins["counts"]["stone"], 3);
    let _pos: Pos = [0, 0, 0];
    assert!(MAX_FILL > 0);
}
