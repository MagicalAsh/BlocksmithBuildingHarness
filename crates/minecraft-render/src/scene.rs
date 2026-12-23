//! Shared Bevy voxel scene with resource-pack models and flat-colour fallback.

use crate::camera::CameraSpec;
use crate::color::block_rgb;
use crate::resource_pack::{BlockModel, ResourcePack};
use bevy::asset::RenderAssetUsages;
use bevy::camera::{ClearColorConfig, RenderTarget};
use bevy::image::ImageSampler;
use bevy::mesh::{Indices, PrimitiveTopology};
use bevy::prelude::*;
use bevy::render::render_resource::{Extent3d, TextureDimension, TextureFormat};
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
    add_scene_with_pack(app, scene, camera, render_target, None);
}

/// Spawn a scene using the same pack model pipeline on all targets.
pub fn add_scene_with_pack(
    app: &mut App,
    scene: &RenderScene,
    camera: &CameraSpec,
    render_target: Option<Handle<Image>>,
    pack: Option<&ResourcePack>,
) {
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
        Vec3::new(
            cam_target[0] as f32,
            cam_target[1] as f32,
            cam_target[2] as f32,
        ),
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

    drop(commands);
    replace_voxels(app.world_mut(), scene, pack);
}

#[derive(Component)]
struct SceneVoxel;

/// Replace the voxel entities while leaving the camera and lights intact.
/// Reusing meshes and materials for each block model lets Bevy batch instances.
pub fn replace_voxels(world: &mut World, scene: &RenderScene, pack: Option<&ResourcePack>) {
    let entities: Vec<Entity> = world
        .query_filtered::<Entity, With<SceneVoxel>>()
        .iter(world)
        .collect();
    for entity in entities {
        world.despawn(entity);
    }

    let cube = world
        .resource_mut::<Assets<Mesh>>()
        .add(Cuboid::new(1.0, 1.0, 1.0));
    let mut materials: HashMap<String, Handle<StandardMaterial>> = HashMap::new();
    let mut models: HashMap<String, Vec<(Handle<Mesh>, Handle<StandardMaterial>)>> = HashMap::new();
    for voxel in &scene.voxels {
        if !models.contains_key(&voxel.block) {
            let parts = pack
                .and_then(|pack| pack.model(&voxel.block).map(|model| (pack, model)))
                .map(|(pack, model)| model_parts(world, pack, &model, &mut materials))
                .filter(|parts| !parts.is_empty())
                .unwrap_or_else(|| {
                    let rgb = block_rgb(&voxel.block);
                    let key = format!("color:{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2]);
                    let material = materials
                        .entry(key)
                        .or_insert_with(|| {
                            world
                                .resource_mut::<Assets<StandardMaterial>>()
                                .add(StandardMaterial {
                                    base_color: Color::srgb(
                                        rgb[0] as f32 / 255.0,
                                        rgb[1] as f32 / 255.0,
                                        rgb[2] as f32 / 255.0,
                                    ),
                                    perceptual_roughness: 1.0,
                                    ..default()
                                })
                        })
                        .clone();
                    vec![(cube.clone(), material)]
                });
            models.insert(voxel.block.clone(), parts);
        }
        for (mesh, material) in &models[&voxel.block] {
            world.spawn((
                SceneVoxel,
                Mesh3d(mesh.clone()),
                MeshMaterial3d(material.clone()),
                Transform::from_xyz(
                    voxel.pos[0] as f32,
                    voxel.pos[1] as f32,
                    voxel.pos[2] as f32,
                ),
            ));
        }
    }
}

fn model_parts(
    world: &mut World,
    pack: &ResourcePack,
    model: &BlockModel,
    materials: &mut HashMap<String, Handle<StandardMaterial>>,
) -> Vec<(Handle<Mesh>, Handle<StandardMaterial>)> {
    let mut grouped: HashMap<(&str, bool), Vec<&crate::resource_pack::Face>> = HashMap::new();
    for face in &model.faces {
        grouped
            .entry((&face.texture, face.force_translucent))
            .or_default()
            .push(face);
    }
    let mut parts = Vec::new();
    for ((texture, force_translucent), faces) in grouped {
        let Some(pixels) = pack.texture(texture) else {
            return Vec::new();
        };
        let material = materials
            .entry(format!("texture:{texture}:translucent={force_translucent}"))
            .or_insert_with(|| {
                let mut image = Image::new(
                    Extent3d {
                        width: pixels.width(),
                        height: pixels.height(),
                        depth_or_array_layers: 1,
                    },
                    TextureDimension::D2,
                    pixels.as_raw().clone(),
                    TextureFormat::Rgba8UnormSrgb,
                    RenderAssetUsages::default(),
                );
                image.sampler = ImageSampler::nearest();
                let image = world.resource_mut::<Assets<Image>>().add(image);
                world
                    .resource_mut::<Assets<StandardMaterial>>()
                    .add(StandardMaterial {
                        base_color_texture: Some(image),
                        alpha_mode: if force_translucent {
                            AlphaMode::Blend
                        } else {
                            AlphaMode::Mask(0.1)
                        },
                        perceptual_roughness: 1.0,
                        ..default()
                    })
            })
            .clone();
        let mut positions = Vec::new();
        let mut normals = Vec::new();
        let mut uvs = Vec::new();
        let mut indices = Vec::new();
        for face in faces {
            let base = positions.len() as u32;
            let a = Vec3::from_array(face.positions[1]) - Vec3::from_array(face.positions[0]);
            let b = Vec3::from_array(face.positions[2]) - Vec3::from_array(face.positions[0]);
            let normal = a.cross(b).normalize_or_zero().to_array();
            positions.extend_from_slice(&face.positions);
            normals.extend_from_slice(&[normal; 4]);
            uvs.extend_from_slice(&face.uvs);
            indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        }
        let mesh = Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::default(),
        )
        .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, positions)
        .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, normals)
        .with_inserted_attribute(Mesh::ATTRIBUTE_UV_0, uvs)
        .with_inserted_indices(Indices::U32(indices));
        parts.push((world.resource_mut::<Assets<Mesh>>().add(mesh), material));
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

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

    #[test]
    fn pack_meshes_are_shared_and_replaced_with_fallback() {
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            1,
            1,
            image::Rgba([255, 0, 0, 255]),
        ))
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data) in [
            ("assets/minecraft/blockstates/test.json", br#"{"variants":{"":{"model":"block/test"}}}"#.as_slice()),
            ("assets/minecraft/models/block/test.json", br##"{"textures":{"all":"block/test"},"elements":[{"from":[0,0,0],"to":[16,8,16],"faces":{"up":{"texture":"#all"}}}]}"##.as_slice()),
            ("assets/minecraft/textures/block/test.png", png.get_ref().as_slice()),
        ] {
            zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(data).unwrap();
        }
        let pack = ResourcePack::from_zip(&zip.finish().unwrap().into_inner()).unwrap();
        let scene = RenderScene::from_blocks([([0, 0, 0], "test"), ([1, 0, 0], "test")]);
        let mut world = World::new();
        world.init_resource::<Assets<Mesh>>();
        world.init_resource::<Assets<Image>>();
        world.init_resource::<Assets<StandardMaterial>>();
        replace_voxels(&mut world, &scene, Some(&pack));
        let meshes: Vec<_> = world
            .query_filtered::<&Mesh3d, With<SceneVoxel>>()
            .iter(&world)
            .map(|mesh| mesh.0.clone())
            .collect();
        assert_eq!(meshes.len(), 2);
        assert_eq!(meshes[0], meshes[1]);
        let mesh = world.resource::<Assets<Mesh>>().get(&meshes[0]).unwrap();
        assert_eq!(mesh.count_vertices(), 4);
        let packed_mesh = meshes[0].clone();
        replace_voxels(&mut world, &scene, None);
        let meshes: Vec<_> = world
            .query_filtered::<&Mesh3d, With<SceneVoxel>>()
            .iter(&world)
            .map(|mesh| mesh.0.clone())
            .collect();
        assert_eq!(meshes.len(), 2);
        assert_eq!(meshes[0], meshes[1]);
        assert_ne!(meshes[0], packed_mesh);
        assert!(
            world
                .resource::<Assets<Mesh>>()
                .get(&meshes[0])
                .unwrap()
                .count_vertices()
                > 4
        );
    }

    #[test]
    fn force_translucent_pack_textures_use_blended_materials() {
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            1,
            1,
            image::Rgba([255, 255, 255, 255]),
        ))
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data) in [
            ("assets/minecraft/blockstates/glass.json", br#"{"variants":{"":{"model":"block/glass"}}}"#.as_slice()),
            ("assets/minecraft/models/block/glass.json", br##"{"textures":{"all":{"force_translucent":true,"sprite":"block/glass"}},"elements":[{"from":[0,0,0],"to":[16,16,16],"faces":{"north":{"texture":"#all"}}}]}"##.as_slice()),
            ("assets/minecraft/textures/block/glass.png", png.get_ref().as_slice()),
        ] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(data).unwrap();
        }
        let pack = ResourcePack::from_zip(&zip.finish().unwrap().into_inner()).unwrap();
        let scene = RenderScene::from_blocks([([0, 0, 0], "glass")]);
        let mut world = World::new();
        world.init_resource::<Assets<Mesh>>();
        world.init_resource::<Assets<Image>>();
        world.init_resource::<Assets<StandardMaterial>>();

        replace_voxels(&mut world, &scene, Some(&pack));

        let material = world
            .query_filtered::<&MeshMaterial3d<StandardMaterial>, With<SceneVoxel>>()
            .iter(&world)
            .next()
            .unwrap()
            .0
            .clone();
        let material = world
            .resource::<Assets<StandardMaterial>>()
            .get(&material)
            .unwrap();
        assert_eq!(material.alpha_mode, AlphaMode::Blend);
    }
}
