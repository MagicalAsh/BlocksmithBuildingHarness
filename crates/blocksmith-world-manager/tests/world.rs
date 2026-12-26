//! End-to-end tests for the harness world/tools against the spec's
//! deliverables checklist.

use blocksmith_world_manager::litematic_io::RegionSelector;
use blocksmith_world_manager::world::{Axis, Pos, World, WorldPolicy, MAX_FILL};
use std::collections::{BTreeMap, HashSet};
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
fn large_horizontal_worlds_enforce_the_configured_region_and_vertical_range() {
    let policy = WorldPolicy {
        bounds_min: [-1_000_000, 0, -1_000_000],
        bounds_max: [1_000_000, 32, 1_000_000],
        ..WorldPolicy::default()
    };
    let mut world = World::with_policy(policy).unwrap();

    world.place("stone", [900_000, 10, -900_000]).unwrap();
    assert!(world.place("stone", [1_000_001, 10, 0]).is_err());
    assert!(world.place("stone", [0, 33, 0]).is_err());
    assert_eq!(world.composite().len(), 1);
}

#[test]
fn i32_horizontal_extremes_are_checked_without_partial_mutation() {
    let policy = WorldPolicy {
        bounds_min: [i32::MIN, 0, i32::MIN],
        bounds_max: [i32::MAX, 32, i32::MAX],
        ..WorldPolicy::default()
    };
    let mut world = World::with_policy(policy).unwrap();
    world.place("stone", [i32::MIN, 5, 0]).unwrap();
    world.place("stone", [i32::MAX, 5, 0]).unwrap();

    let fill_error = world
        .fill("dirt", [i32::MIN, 5, 0], [i32::MAX, 5, 0])
        .unwrap_err();
    assert!(fill_error.0.contains("fill block limit"), "{fill_error}");
    let line_error = world
        .line("dirt", [i32::MIN, 5, 0], [i32::MAX, 5, 0])
        .unwrap_err();
    assert!(line_error.0.contains("fill block limit"), "{line_error}");
    let replace_error = world
        .replace("dirt", [i32::MIN, 5, 0], [i32::MAX, 5, 0], false, None)
        .unwrap_err();
    assert!(
        replace_error.0.contains("fill block limit"),
        "{replace_error}"
    );
    assert!(world.ball("dirt", [i32::MAX - 1, 5, 0], 0, 2).is_err());
    assert_eq!(world.composite().len(), 2);
}

#[test]
fn mutation_summaries_warn_once_for_missing_catalog_properties() {
    let mut w = World::new();
    let partial_stairs = w
        .place("oak_stairs[facing=north,half=bottom]", [0, 0, 0])
        .unwrap();
    assert_eq!(partial_stairs["warnings"].as_array().unwrap().len(), 1);
    assert!(partial_stairs["warnings"][0]
        .as_str()
        .unwrap()
        .contains("shape"));

    let repeated = w
        .fill("oak_stairs[facing=north,half=bottom]", [1, 0, 0], [2, 0, 0])
        .unwrap();
    assert_eq!(repeated["warnings"].as_array().unwrap().len(), 1);

    let complete_stairs = w
        .place(
            "oak_stairs[facing=north,half=bottom,shape=straight,waterlogged=false]",
            [3, 0, 0],
        )
        .unwrap();
    assert!(complete_stairs["warnings"].as_array().unwrap().is_empty());

    let partial_door = w
        .place("oak_door[facing=east,half=lower]", [4, 0, 0])
        .unwrap();
    let door_warning = partial_door["warnings"][0].as_str().unwrap();
    assert!(door_warning.contains("hinge"));
    assert!(door_warning.contains("open"));
    assert!(door_warning.contains("powered"));

    let complete_door = w
        .place(
            "oak_door[facing=east,half=lower,hinge=left,open=false,powered=false]",
            [5, 0, 0],
        )
        .unwrap();
    assert!(complete_door["warnings"].as_array().unwrap().is_empty());

    let stone = w.place("stone", [6, 0, 0]).unwrap();
    assert!(stone["warnings"].as_array().unwrap().is_empty());

    let weighted = w
        .fill_weighted(
            &palette(&[("oak_stairs[facing=south,half=top]", 100)]),
            [7, 0, 0],
            [8, 0, 0],
            Some(1),
        )
        .unwrap();
    assert_eq!(weighted["warnings"].as_array().unwrap().len(), 1);

    let no_matches = w
        .replace_weighted(
            &palette(&[("oak_door", 100)]),
            [20, 0, 0],
            [21, 0, 0],
            "barrier",
            Some(1),
        )
        .unwrap();
    assert!(no_matches["warnings"].as_array().unwrap().is_empty());
    assert!(w
        .place(
            "oak_stairs[facing=north,half=bottom,shape=straight,shape=inner_left]",
            [0, 1, 0]
        )
        .is_err());
}

#[test]
fn validate_warns_for_incomplete_states_in_all_layers() {
    let mut w = World::new();
    w.place("oak_stairs[facing=north]", [0, 0, 0]).unwrap();
    w.place("oak_stairs[facing=north]", [1, 0, 0]).unwrap();
    w.layer_create("l1").unwrap();
    w.layer_select("l1").unwrap();
    w.place("oak_door", [2, 0, 0]).unwrap();
    w.layer_set_enabled("l1", false).unwrap();

    let result = w.validate();
    assert_eq!(result["ok"], true);
    let warnings = result["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 2);
    assert!(warnings.iter().any(|warning| {
        warning.as_str().unwrap().contains("layer 'default'")
            && warning.as_str().unwrap().contains("oak_stairs")
    }));
    assert!(warnings.iter().any(|warning| {
        warning.as_str().unwrap().contains("layer 'l1'")
            && warning.as_str().unwrap().contains("oak_door")
    }));
}

#[test]
fn validate_bounds_and_deterministically_orders_state_warnings() {
    let mut w = World::new();
    for index in 0..34 {
        w.place(&format!("oak_stairs[custom=value{index}]"), [index, 0, 0])
            .unwrap();
    }
    w.place("barrier", [34, 0, 0]).unwrap();

    let first = w.validate();
    let warnings = first["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 33);
    assert!(warnings.iter().any(|warning| warning
        .as_str()
        .unwrap()
        .contains("barrier block(s) remain")));
    assert_eq!(warnings.last().unwrap(), "4 additional warning(s) omitted");
    assert_eq!(first, w.validate());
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
fn hidden_layers_are_view_only_while_disabled_layers_leave_the_composite() {
    let mut w = World::new();
    w.place("dirt", [0, 0, 0]).unwrap();
    w.layer_create("l1").unwrap();
    w.layer_select("l1").unwrap();
    w.place("stone", [0, 0, 0]).unwrap();
    w.place("glass", [1, 0, 0]).unwrap();

    let hidden = HashSet::from(["l1".to_string()]);
    let hidden_composite = w.composite_excluding_layers(&hidden);
    assert_eq!(hidden_composite.len(), 1);
    assert_eq!(
        hidden_composite.get(&[0, 0, 0]),
        Some(&"minecraft:dirt".to_string())
    );
    assert_eq!(w.composite().len(), 2, "hiding must not change the build");
    assert_eq!(w.layer_list()["layers"][1]["enabled"], true);

    w.layer_set_enabled("l1", false).unwrap();
    assert_eq!(
        w.composite().len(),
        1,
        "disabling removes the layer from the build"
    );
    assert_eq!(
        w.composite().get(&[0, 0, 0]),
        Some(&"minecraft:dirt".to_string())
    );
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

#[test]
fn ball_solid_and_hollow_counts() {
    let mut w = World::new();
    let v = w.ball("stone", [0, 5, 0], 0, 2).unwrap();
    assert_eq!(v["blocks_added"], 33); // integer points with d2 <= 4
    assert_eq!(w.composite_at([0, 5, 0]), Some("minecraft:stone"));
    assert_eq!(w.composite_at([2, 5, 0]), Some("minecraft:stone"));
    assert_eq!(w.composite_at([3, 5, 0]), None);
    assert_eq!(w.composite_at([2, 7, 0]), None); // d2 = 8 > 4

    let mut w = World::new();
    w.ball("glass", [0, 5, 0], 1, 2).unwrap();
    assert_eq!(w.composite().len(), 32, "hollow ball drops only the centre");
    assert_eq!(w.composite_at([0, 5, 0]), None);
    assert_eq!(w.composite_at([0, 6, 0]), Some("minecraft:glass"));
}

#[test]
fn cylinder_axes_heights_and_axis_normalisation() {
    // Vertical: radius-1 disk (5 points) x 3 layers.
    let mut w = World::new();
    w.cylinder("stone", [0, 0, 0], [0, 1, 0], 1, 3).unwrap();
    assert_eq!(w.composite().len(), 15);
    assert_eq!(w.composite_at([1, 2, 0]), Some("minecraft:stone"));
    assert_eq!(
        w.composite_at([0, 3, 0]),
        None,
        "height is exactly 3 layers"
    );

    // Along +x from the base disk (center raised so the disk's y=-1
    // extent stays inside the world).
    let mut w = World::new();
    w.cylinder("stone", [0, 5, 0], [1, 0, 0], 1, 3).unwrap();
    assert_eq!(w.composite().len(), 15);
    assert_eq!(w.composite_at([2, 6, 0]), Some("minecraft:stone"));
    assert_eq!(w.composite_at([3, 5, 0]), None);
    assert_eq!(w.composite_at([-1, 5, 0]), None);

    // Negative axis extends the other way.
    let mut w = World::new();
    w.cylinder("stone", [0, 5, 0], [0, -1, 0], 1, 3).unwrap();
    assert_eq!(w.composite_at([0, 3, 0]), Some("minecraft:stone"));
    assert_eq!(w.composite_at([0, 6, 0]), None);

    // Axis magnitude is irrelevant: [0,2,0] == [0,1,0].
    let mut a = World::new();
    a.cylinder("stone", [0, 0, 0], [0, 1, 0], 2, 4).unwrap();
    let mut b = World::new();
    b.cylinder("stone", [0, 0, 0], [0, 2, 0], 2, 4).unwrap();
    assert_eq!(a.composite(), b.composite());

    // Diagonal axis: lattice points along (1,1,0) within axial distance < 3.
    let mut w = World::new();
    w.cylinder("stone", [0, 5, 0], [1, 1, 0], 1, 3).unwrap();
    assert_eq!(w.composite_at([0, 5, 0]), Some("minecraft:stone"));
    assert_eq!(w.composite_at([1, 6, 0]), Some("minecraft:stone"));
    assert_eq!(w.composite_at([2, 7, 0]), Some("minecraft:stone")); // axial 2.83 < 3
    assert_eq!(w.composite_at([3, 8, 0]), None); // axial 4.24 >= 3
    assert_eq!(w.composite_at([-1, 4, 0]), None); // behind the base disk
}

#[test]
fn cone_layers_grow_from_apex_to_base_radius() {
    let mut w = World::new();
    w.cone("stone", [0, 0, 0], [0, 1, 0], 2, 3).unwrap();
    let layer = |y: i32, w: &World| w.composite().keys().filter(|p| p[1] == y).count();
    assert_eq!(layer(0, &w), 1, "apex");
    assert_eq!(layer(1, &w), 5, "radius 1");
    assert_eq!(layer(2, &w), 13, "radius 2");
    assert_eq!(w.composite().len(), 19);
    assert_eq!(w.composite_at([0, 3, 0]), None);

    // Height 1 degenerates to a single base-radius disk.
    let mut w = World::new();
    w.cone("glass", [0, 0, 0], [0, 1, 0], 1, 1).unwrap();
    assert_eq!(w.composite().len(), 5);
}

#[test]
fn torus_ring_geometry_and_axis_scaling() {
    let mut w = World::new();
    w.torus("stone", [0, 5, 0], [0, 1, 0], 3, 1).unwrap();
    let at = |p: Pos| w.composite_at(p).map(str::to_string);
    assert_eq!(at([3, 5, 0]), Some("minecraft:stone".into())); // on the ring
    assert_eq!(at([4, 5, 0]), Some("minecraft:stone".into())); // outer cross-section edge
    assert_eq!(at([5, 5, 0]), None);
    assert_eq!(at([3, 6, 0]), Some("minecraft:stone".into())); // top of the tube
    assert_eq!(at([3, 7, 0]), None);
    assert_eq!(at([0, 5, 3]), Some("minecraft:stone".into()));
    assert_eq!(at([0, 5, 0]), None, "donut hole stays empty");

    // Axis magnitude is irrelevant.
    let mut scaled = World::new();
    scaled.torus("stone", [0, 5, 0], [0, 3, 0], 3, 1).unwrap();
    assert_eq!(scaled.composite(), w.composite());

    // Diagonal axis (hole along (1,1,0)): perpendicular lattice points.
    let mut w = World::new();
    w.torus("stone", [0, 5, 0], [1, 1, 0], 3, 1).unwrap();
    assert_eq!(w.composite_at([2, 3, 0]), Some("minecraft:stone")); // offset (2,-2,0): perp dist 2.83, axial 0
    assert_eq!(w.composite_at([0, 5, 3]), Some("minecraft:stone")); // perp dist 3
    assert_eq!(w.composite_at([1, 4, 0]), None); // offset (1,-1,0): perp dist 1.41, inside the hole
}

#[test]
fn shape_caps_validation_and_no_partial_mutation() {
    let mut w = World::new();
    let e = w.ball("stone", [0, 5, 0], 0, 16).unwrap_err();
    assert!(e.0.contains("MAX_SHAPE") && e.0.contains("reduce"), "{e}");
    assert!(w.cylinder("stone", [0, 0, 0], [0, 1, 0], 16, 32).is_err());
    assert!(w.ball("stone", [0, 0, 0], 3, 2).is_err(), "inner > outer");
    assert!(w.ball("stone", [0, 0, 0], 0, 17).is_err(), "radius bound");
    assert!(
        w.cylinder("stone", [0, 0, 0], [0, 0, 0], 1, 3).is_err(),
        "zero axis"
    );
    assert!(
        w.cylinder("stone", [0, 0, 0], [0, 1, 0], 0, 3).is_err(),
        "radius >= 1"
    );
    assert!(
        w.cone("stone", [0, 0, 0], [0, 1, 0], 1, 33).is_err(),
        "height <= 32"
    );
    assert!(
        w.torus("stone", [0, 0, 0], [0, 1, 0], 3, 0).is_err(),
        "minor >= 1"
    );
    assert!(
        w.ball("stone", [63, 0, 0], 0, 2).is_err(),
        "extends out of bounds"
    );
    assert!(w.composite().is_empty(), "rejected shapes must not mutate");
}

#[test]
fn shape_overwrite_counts_and_undo() {
    let mut w = World::new();
    w.place("dirt", [0, 5, 0]).unwrap();
    let v = w.ball("stone", [0, 5, 0], 0, 1).unwrap();
    assert_eq!(v["blocks_replaced"], 1);
    assert_eq!(v["blocks_added"], 6); // centre +- x/y/z neighbours
    w.undo().unwrap();
    assert_eq!(w.composite_at([0, 5, 0]), Some("minecraft:dirt"));
    assert_eq!(w.composite().len(), 1);

    // Shapes respect the disabled-active-layer rule like other build tools.
    let mut w = World::new();
    w.layer_create("l1").unwrap();
    w.layer_set_enabled("l1", false).unwrap();
    w.layer_select("l1").unwrap();
    assert!(w.ball("stone", [0, 0, 0], 0, 1).is_err());
}
