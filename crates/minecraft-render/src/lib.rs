//! Bevy-based voxel renderer for the Minecraft build harness.
//!
//! Every block renders as a full 1×1×1 cube with a single static colour
//! ([`color::block_rgb`]); partial/custom block models (slabs, doors,
//! stairs…) are not supported yet and render as full cubes.
//!
//! Targets:
//! - Native: [`render_to_png`] (feature `png-capture`) renders
//!   offscreen headlessly and returns PNG bytes — used by the harness
//!   `render` tool.
//! - WASM / web UI: [`run_interactive`] runs a live Bevy window/canvas
//!   (bevy_winit) with the same scene construction, ready to embed in
//!   the future web UI. The crate builds for `wasm32-unknown-unknown`
//!   (`cargo check -p minecraft-render --target wasm32-unknown-unknown`).

pub mod camera;
pub mod color;
pub mod scene;

#[cfg(all(feature = "png-capture", not(target_arch = "wasm32")))]
pub mod capture;

pub use camera::CameraSpec;
pub use color::block_rgb;
pub use scene::{RenderScene, Voxel};

#[cfg(all(feature = "png-capture", not(target_arch = "wasm32")))]
pub use capture::render_to_png;

use bevy::prelude::*;

/// Run an interactive Bevy window showing `scene` from `camera`.
/// On WASM this must be called from a `#[wasm_bindgen(start)]` entry in
/// the embedding page/app (e.g. via Trunk); it blocks like `App::run`.
pub fn run_interactive(
    scene: &RenderScene,
    camera: &CameraSpec,
    title: &str,
) -> Result<(), String> {
    camera.validate()?;
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(AssetPlugin::default())
        .add_plugins(WindowPlugin {
            primary_window: Some(Window {
                title: title.to_string(),
                ..default()
            }),
            ..default()
        })
        .add_plugins(bevy::winit::WinitPlugin::default())
        .add_plugins(bevy::transform::TransformPlugin)
        .add_plugins(bevy::camera::CameraPlugin)
        .add_plugins(bevy::render::RenderPlugin::default())
        .add_plugins(bevy::image::ImagePlugin::default())
        .add_plugins(bevy::mesh::MeshPlugin)
        .add_plugins(bevy::core_pipeline::CorePipelinePlugin::default())
        .add_plugins(bevy::gizmos::GizmoPlugin)
        .add_plugins(bevy::light::LightPlugin)
        .add_plugins(bevy::pbr::PbrPlugin::default());
    add_scene(&mut app, scene, camera);
    app.run();
    Ok(())
}

fn add_scene(app: &mut App, scene: &RenderScene, camera: &CameraSpec) {
    scene::add_scene_to_app(app, scene, camera, None);
}
