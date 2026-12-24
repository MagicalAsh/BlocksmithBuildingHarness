//! Bevy-based voxel renderer for the Minecraft build harness.
//!
//! Resource-pack block models and textures are shared across targets;
//! blocks without supported assets fall back to flat-colour cubes.
//!
//! Targets:
//! - Native: [`render_to_png`] (feature `png-capture`) renders
//!   offscreen headlessly and returns PNG bytes — used by the harness
//!   `render` tool.
//! - WASM / web UI: [`browser`] embeds the same scene in a live canvas.

pub mod camera;
pub mod color;
pub mod resource_pack;
pub mod scene;

#[cfg(target_arch = "wasm32")]
pub mod browser;

#[cfg(all(feature = "png-capture", not(target_arch = "wasm32")))]
pub mod capture;

pub use camera::CameraSpec;
pub use color::block_rgb;
pub use scene::{RenderScene, Voxel};

#[cfg(all(feature = "png-capture", not(target_arch = "wasm32")))]
pub use capture::{render_to_png, render_to_png_with_pack};
pub use resource_pack::ResourcePack;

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
