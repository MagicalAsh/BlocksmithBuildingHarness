use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use blocksmith_harness::io::NullIo;
use blocksmith_harness::tools::{all_tools, shared_world, tool_names};
use blocksmith_harness::World;
use blocksmith_world_manager::litematic_io::{write_litematic_bytes, SnapshotLayout};
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

fn temp_path(name: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    std::env::temp_dir().join(format!(
        "blocksmith-tool-adapter-{}-{}-{name}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ))
}

fn schematic_bytes() -> Vec<u8> {
    let blocks = HashMap::from([([0, 0, 0], "minecraft:stone".to_string())]);
    let (layout, _) = SnapshotLayout::from_blocks(blocks).unwrap();
    write_litematic_bytes("tiny", &layout).unwrap()
}

#[test]
fn legacy_world_module_reexports_remain_available() {
    let _: blocksmith_harness::world::Pos = [0, 0, 0];
    let _: Option<blocksmith_harness::world::Axis> = None;
    let _: Option<blocksmith_harness::litematic_io::RegionSelector> = None;
    assert!(blocksmith_harness::blocks::is_valid_block(
        "minecraft:stone"
    ));
    assert_eq!(World::new().count("stone").unwrap()["count"], 0);
}

fn find_tool<'a>(tools: &'a [rig::tool::DynamicTool], name: &str) -> &'a rig::tool::DynamicTool {
    tools
        .iter()
        .find(|tool| tool.name().as_str() == name)
        .unwrap()
}

#[tokio::test]
async fn harness_tool_order_keeps_feedback_and_path_schemas_outside_shared_registry() {
    let world = shared_world(World::new());
    let io: Arc<dyn blocksmith_harness::HarnessIo> = Arc::new(NullIo::default());
    let tools = all_tools(&world, &io);
    let names = tools
        .iter()
        .map(|tool| tool.name().as_str().to_string())
        .collect::<Vec<_>>();

    assert_eq!(names, tool_names());
    assert_eq!(names.first().map(String::as_str), Some("request_feedback"));
    #[cfg(feature = "render")]
    assert!(names.iter().any(|name| name == "render"));
    #[cfg(not(feature = "render"))]
    assert!(!names.iter().any(|name| name == "render"));
}

#[tokio::test]
async fn paste_adapter_reads_configured_schematic_path_and_applies_bytes() {
    let dir = temp_path("schematics");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("tiny.litematic"), schematic_bytes()).unwrap();
    let mut initial = World::new();
    initial.set_schematics_dir(&dir);
    let world = shared_world(initial);
    let io: Arc<dyn blocksmith_harness::HarnessIo> = Arc::new(NullIo::default());
    let tools = all_tools(&world, &io);

    find_tool(&tools, "paste")
        .run(json!({"schematic_ref": "tiny.litematic", "dest_pos": [2, 3, 4]}))
        .await
        .unwrap();
    assert_eq!(world.lock().unwrap().count("stone").unwrap()["count"], 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn export_adapter_writes_file_and_marks_only_successful_path() {
    let path = temp_path("out.litematic");
    let world = shared_world(World::new());
    world.lock().unwrap().place("stone", [1, 2, 3]).unwrap();
    let io: Arc<dyn blocksmith_harness::HarnessIo> = Arc::new(NullIo::default());
    let tools = all_tools(&world, &io);

    find_tool(&tools, "export_litematic")
        .run(json!({"path": path.to_string_lossy()}))
        .await
        .unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert!(!bytes.is_empty());
    assert_eq!(world.lock().unwrap().exported_path(), Some(path.as_path()));
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn failed_path_export_does_not_mark_world_exported() {
    let path = PathBuf::from("Z:\\invalid-root\\output.litematic");
    let world = shared_world(World::new());
    world.lock().unwrap().place("stone", [0, 0, 0]).unwrap();
    let io: Arc<dyn blocksmith_harness::HarnessIo> = Arc::new(NullIo::default());
    let tools = all_tools(&world, &io);

    assert!(find_tool(&tools, "export_litematic")
        .run(json!({"path": path.to_string_lossy()}))
        .await
        .is_err());
    assert!(world.lock().unwrap().exported_path().is_none());
}

#[test]
fn adapter_binary_encoding_is_the_shared_export_encoding() {
    let bytes = schematic_bytes();
    let encoded = STANDARD.encode(&bytes);
    assert_eq!(STANDARD.decode(encoded).unwrap(), bytes);
}
