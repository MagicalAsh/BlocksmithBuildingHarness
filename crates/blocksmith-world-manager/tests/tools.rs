use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use blocksmith_world_manager::litematic_io::{
    read_blocks_from_bytes, write_litematic_bytes, RegionSelector, SnapshotLayout,
};
use blocksmith_world_manager::tools::{world_tool_names, world_tools};
use blocksmith_world_manager::world::World;
use serde_json::json;
use std::collections::HashMap;

fn tool(name: &str) -> blocksmith_world_manager::tools::WorldTool {
    world_tools()
        .into_iter()
        .find(|tool| tool.name() == name)
        .unwrap()
}

fn schematic_bytes() -> Vec<u8> {
    let blocks = HashMap::from([([0, 0, 0], "minecraft:stone".to_string())]);
    let (layout, _) = SnapshotLayout::from_blocks(blocks).unwrap();
    write_litematic_bytes("tiny", &layout).unwrap()
}

#[test]
fn shared_registry_has_ordered_protocol_independent_tools_only() {
    let tools = world_tools();
    let names = tools.iter().map(|tool| tool.name()).collect::<Vec<_>>();

    assert_eq!(names, world_tool_names());
    assert!(names.contains(&"save"));
    assert!(names.contains(&"load"));
    assert!(!names.contains(&"render"));
    assert!(!names.contains(&"request_feedback"));
    let paste_schema = tool("paste").schema().clone();
    assert!(paste_schema["properties"].get("schematic_base64").is_some());
    assert!(paste_schema["properties"].get("schematic_ref").is_none());
    let export_schema = tool("export_litematic").schema().clone();
    assert!(export_schema["properties"].get("name").is_some());
    assert!(export_schema["properties"].get("path").is_none());
}

#[test]
fn paste_bytes_round_trips_into_world_and_reports_bounded_capture() {
    let mut world = World::new();
    let encoded = STANDARD.encode(schematic_bytes());
    let result = tool("paste").execute(
        &mut world,
        &json!({"schematic_base64": encoded, "dest_pos": [2, 3, 4]}),
        Some(1),
    );

    assert!(result.result.is_ok());
    assert_eq!(world.count("stone").unwrap()["count"], 1);
    let captured = result.affected_positions.unwrap();
    assert_eq!(captured.total, 1);
    assert_eq!(captured.positions.len(), 1);
    assert_eq!(captured.positions[0].pos, [2, 3, 4]);
}

#[test]
fn malformed_paste_data_does_not_mutate_world() {
    let mut world = World::new();
    let before = world.bounds_tool();
    let result = tool("paste").execute(
        &mut world,
        &json!({"schematic_base64": "not base64", "dest_pos": [0, 0, 0]}),
        Some(8),
    );

    assert!(result.result.is_err());
    assert_eq!(world.bounds_tool(), before);
    world.place("stone", [1, 1, 1]).unwrap();
    assert_eq!(world.count("stone").unwrap()["count"], 1);
}

#[test]
fn place_tool_returns_missing_property_warning() {
    let mut world = World::new();
    let result = tool("place").execute(
        &mut world,
        &json!({"block": "oak_stairs[facing=north,half=bottom]", "pos": [0, 0, 0]}),
        None,
    );

    let value = result.result.unwrap();
    assert_eq!(value["warnings"].as_array().unwrap().len(), 1);
    assert!(value["warnings"][0].as_str().unwrap().contains("shape"));
}

#[test]
fn failed_transformed_paste_does_not_partially_write_blocks() {
    let mut world = World::new();
    let mut blocks = HashMap::new();
    blocks.insert([0, 0, 0], "minecraft:stone".to_string());
    blocks.insert([1, 0, 0], "minecraft:dirt".to_string());
    let (layout, _) = SnapshotLayout::from_blocks(blocks).unwrap();
    let encoded = STANDARD.encode(write_litematic_bytes("edge", &layout).unwrap());
    let result = tool("paste").execute(
        &mut world,
        &json!({"schematic_base64": encoded, "dest_pos": [64, 0, 0]}),
        Some(1),
    );

    assert!(result.result.is_err());
    assert_eq!(world.count("stone").unwrap()["count"], 0);
    assert_eq!(world.count("dirt").unwrap()["count"], 0);
}

#[test]
fn position_capture_truncates_stored_positions_but_keeps_total() {
    let mut world = World::new();
    let mut blocks = HashMap::new();
    blocks.insert([0, 0, 0], "minecraft:stone".to_string());
    blocks.insert([1, 0, 0], "minecraft:dirt".to_string());
    let (layout, _) = SnapshotLayout::from_blocks(blocks).unwrap();
    let encoded = STANDARD.encode(write_litematic_bytes("capture", &layout).unwrap());
    let result = tool("paste").execute(
        &mut world,
        &json!({"schematic_base64": encoded, "dest_pos": [0, 0, 0]}),
        Some(1),
    );

    assert!(result.result.is_ok());
    let captured = result.affected_positions.unwrap();
    assert_eq!(captured.total, 2);
    assert_eq!(captured.positions.len(), 1);
}

#[test]
fn export_returns_a_valid_litematic_binary_without_disk_io() {
    let mut world = World::new();
    world.place("stone", [3, 4, 5]).unwrap();
    let result = tool("export_litematic").execute(&mut world, &json!({"name": "memory"}), None);
    let value = result.result.unwrap();
    let bytes = STANDARD
        .decode(value["schematic_base64"].as_str().unwrap())
        .unwrap();
    let blocks = read_blocks_from_bytes(&bytes, &RegionSelector::All).unwrap();

    assert_eq!(blocks, vec![([0, 0, 0], "minecraft:stone".to_string())]);
    assert_eq!(value["bounds"], json!([3, 4, 5, 3, 4, 5]));
    assert!(world.exported_path().is_none());
}

#[test]
fn invalid_export_name_does_not_create_export_result() {
    let mut world = World::new();
    world.place("stone", [0, 0, 0]).unwrap();
    let result = tool("export_litematic").execute(&mut world, &json!({"name": " "}), None);

    assert!(result.result.is_err());
    assert!(world.exported_path().is_none());
}

#[test]
fn named_schematics_snapshot_regions_can_be_loaded_repeatedly_and_are_world_scoped() {
    let mut world = World::new();
    world.place("stone", [10, 0, 10]).unwrap();
    world.place("glass", [11, 1, 11]).unwrap();
    world.place("dirt", [12, 0, 10]).unwrap();

    let saved = tool("save").execute(
        &mut world,
        &json!({"name": "small_build", "from_pos": [10, 0, 10], "to_pos": [11, 1, 11]}),
        None,
    );
    assert_eq!(saved.result.unwrap()["blocks"], 2);

    world.place("dirt", [10, 0, 10]).unwrap();
    for (name, dest) in [("small_build", [20, 2, 20]), ("small_build", [30, 4, 30])] {
        assert!(tool("load")
            .execute(&mut world, &json!({"name": name, "dest_pos": dest}), None,)
            .result
            .is_ok());
    }

    assert_eq!(world.composite_at([20, 2, 20]), Some("minecraft:stone"));
    assert_eq!(world.composite_at([21, 3, 21]), Some("minecraft:glass"));
    assert_eq!(world.composite_at([30, 4, 30]), Some("minecraft:stone"));
    assert_eq!(world.composite_at([31, 5, 31]), Some("minecraft:glass"));

    let before = world.count("stone").unwrap()["count"].as_u64().unwrap();
    let out_of_bounds = tool("load").execute(
        &mut world,
        &json!({"name": "small_build", "dest_pos": [64, 31, 64]}),
        None,
    );
    assert!(out_of_bounds.result.is_err());
    assert_eq!(
        world.count("stone").unwrap()["count"].as_u64().unwrap(),
        before
    );
    assert_eq!(world.composite_at([64, 31, 64]), None);

    let mut another_world = World::new();
    let empty_save = tool("save").execute(
        &mut another_world,
        &json!({"name": "empty", "from_pos": [0, 0, 0], "to_pos": [0, 0, 0]}),
        None,
    );
    assert!(empty_save.result.is_err());
    let missing = tool("load").execute(
        &mut another_world,
        &json!({"name": "small_build", "dest_pos": [0, 0, 0]}),
        None,
    );
    assert!(missing.result.is_err());
    assert_eq!(another_world.count("stone").unwrap()["count"], 0);
}

#[test]
fn saved_schematic_summaries_are_sorted_and_replacements_advance_revision() {
    let mut world = World::new();
    world.place("stone", [0, 0, 0]).unwrap();
    world.place("glass", [1, 0, 0]).unwrap();
    world.save_region("zeta", [1, 0, 0], [1, 0, 0]).unwrap();
    world.save_region("alpha", [0, 0, 0], [0, 0, 0]).unwrap();

    let summaries = world.saved_schematic_summaries();
    assert_eq!(
        summaries
            .iter()
            .map(|summary| summary.name.as_str())
            .collect::<Vec<_>>(),
        ["alpha", "zeta"]
    );
    assert_eq!(summaries[0].revision, 1);
    assert_eq!(summaries[0].size, [1, 1, 1]);
    assert_eq!(summaries[0].block_count, 1);

    world.place("dirt", [0, 0, 0]).unwrap();
    world.save_region("alpha", [0, 0, 0], [0, 0, 0]).unwrap();

    let summaries = world.saved_schematic_summaries();
    assert_eq!(summaries[0].revision, 2);
    let (size, revision, blocks) = world.saved_schematic_snapshot(" alpha ").unwrap();
    assert_eq!(size, [1, 1, 1]);
    assert_eq!(revision, 2);
    assert_eq!(
        blocks.get(&[0, 0, 0]).map(String::as_str),
        Some("minecraft:dirt")
    );
}
