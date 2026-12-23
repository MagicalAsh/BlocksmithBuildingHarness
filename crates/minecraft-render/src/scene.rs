//! A renderable voxel scene: every block is a full 1×1×1 cube with one
//! static colour. Partial/custom block models (slabs, doors, stairs…)
//! are intentionally not supported yet — they render as their base
//! material's full cube.

use crate::camera::CameraSpec;
use crate::color::block_rgb;
use bevy::camera::{ClearColorConfig, RenderTarget};
use bevy::prelude::*;
use std::collections::HashMap;

/// One voxel to render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Voxel {
    pub pos: [i32; 3],
    /// Bare block id (namespace optional).
    pub block: String,
}

/// A snapshot of blocks ready to spawn into a Bevy world.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RenderScene {
    pub voxels: Vec<Voxel>,
}

impl RenderScene {
    /// Build from `(position, block_id)` pairs; sorted by position so
    /// spawning is deterministic.
    pub fn from_blocks<I, S>(blocks: I) -> Self
    where
        I: IntoIterator<Item = ([i32; 3], S)>,
        S: AsRef<str>,
    {
        let mut voxels: Vec<Voxel> = blocks
            .into_iter()
            .map(|(pos, block)| Voxel {
                pos,
                block: block.as_ref().to_string(),
            })
            .collect();
        voxels.sort_by_key(|v| v.pos);
        voxels.dedup_by_key(|v| v.pos);
        RenderScene { voxels }
    }

    /// Build from a `position -> canonical block id` map (e.g. the
    /// harness world's composite).
    pub fn from_map(blocks: &HashMap<[i32; 3], String>) -> Self {
        Self::from_blocks(blocks.iter().map(|(p, b)| (*p, b.clone())))
    }

    pub fn len(&self) -> usize {
        self.voxels.len()
    }

    pub fn is_empty(&self) -> bool {
        self.voxels.is_empty()
    }

    /// Occupied extent as `[min, max]` inclusive corners, if any.
    pub fn bounds(&self) -> Option<[[i32; 3]; 2]> {
        let first = self.voxels.first()?;
        let mut min = first.pos;
        let mut max = first.pos;
        for v in &self.voxels {
            for a in 0..3 {
                min[a] = min[a].min(v.pos[a]);
                max[a] = max[a].max(v.pos[a]);
            }
        }
        Some([min, max])
    }
}

/// Spawn lights, the camera, and one cube per voxel into `app`.
///
/// `render_target` is `None` for the default (window/canvas) target or
/// `Some(image)` for offscreen capture. Assets are created in the main
/// world; call after the render/pbr plugins are added.
pub fn add_scene_to_app(
    app: &mut App,
    scene: &RenderScene,
    camera: &CameraSpec,
    render_target: Option<Handle<Image>>,
) {
    // Shared cube mesh: every block fully fills its voxel.
    let cube = {
        let mut meshes = app.world_mut().resource_mut::<Assets<Mesh>>();
        meshes.add(Cuboid::new(1.0, 1.0, 1.0))
    };
    // One material per distinct colour.
    let mut material_by_rgb: HashMap<[u8; 3], Handle<StandardMaterial>> = HashMap::new();
    {
        let mut materials = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        for voxel in &scene.voxels {
            let rgb = block_rgb(&voxel.block);
            material_by_rgb.entry(rgb).or_insert_with(|| {
                materials.add(StandardMaterial {
                    base_color: Color::srgb(
                        rgb[0] as f32 / 255.0,
                        rgb[1] as f32 / 255.0,
                        rgb[2] as f32 / 255.0,
                    ),
                    perceptual_roughness: 1.0,
                    ..default()
                })
            });
        }
    }

    let cam_pos = camera.position_f64();
    let cam_target = camera.target();
    let up = if camera.pitch_degrees.abs() > 89.0 {
        Vec3::Z
    } else {
        Vec3::Y
    };
    let camera_transform = Transform::from_translation(Vec3::new(
        cam_pos[0] as f32,
        cam_pos[1] as f32,
        cam_pos[2] as f32,
    ))
    .looking_at(
        Vec3::new(cam_target[0] as f32, cam_target[1] as f32, cam_target[2] as f32),
        up,
    );

    let mut commands = app.world_mut().commands();
    // Sun-like directional light plus a little ambient fill.
    commands.spawn((
        DirectionalLight {
            shadow_maps_enabled: false,
            ..default()
        },
        Transform::from_rotation(Quat::from_euler(
            EulerRot::YXZ,
            (-0.6f32).to_radians(),
            (-0.9f32).to_radians(),
            0.0,
        )),
    ));
    let render_target_component = match render_target {
        Some(image) => RenderTarget::Image(image.into()),
        None => RenderTarget::default(),
    };
    commands.spawn((
        Camera3d::default(),
        Camera {
            clear_color: ClearColorConfig::Custom(Color::srgb(0.36, 0.55, 0.85)),
            ..default()
        },
        render_target_component,
        AmbientLight {
            // Physical units (cd/m²): comparable to the directional
            // light's illuminance so shadow-facing sides stay readable.
            brightness: 1500.0,
            ..default()
        },
        camera_transform,
    ));

    for voxel in &scene.voxels {
        let rgb = block_rgb(&voxel.block);
        let material = material_by_rgb[&rgb].clone();
        commands.spawn((
            Mesh3d(cube.clone()),
            MeshMaterial3d(material),
            Transform::from_translation(Vec3::new(
                voxel.pos[0] as f32,
                voxel.pos[1] as f32,
                voxel.pos[2] as f32,
            )),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_sorts_dedups_and_bounds() {
        let mut scene = RenderScene::from_blocks([
            ([2, 0, 0], "stone"),
            ([0, 0, 0], "glass"),
            ([2, 0, 0], "dirt"), // duplicate position dropped
            ([1, 3, -1], "oak_planks"),
        ]);
        scene.voxels.sort_by_key(|v| v.pos);
        assert_eq!(scene.len(), 3);
        assert_eq!(scene.bounds(), Some([[0, 0, -1], [2, 3, 0]]));
        assert!(RenderScene::default().is_empty());
        assert_eq!(RenderScene::default().bounds(), None);
    }
}
