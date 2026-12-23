//! Browser-facing live renderer.

use std::cell::{Cell, RefCell};

use bevy::prelude::*;
use bevy::window::{Window, WindowPlugin};
use wasm_bindgen::prelude::*;

use crate::{scene, CameraSpec, RenderScene, ResourcePack, Voxel};

thread_local! {
    static STARTED: Cell<bool> = const { Cell::new(false) };
    static SCENE: RefCell<RenderScene> = RefCell::new(RenderScene::default());
    static PACK: RefCell<Option<ResourcePack>> = const { RefCell::new(None) };
    static DIRTY: Cell<bool> = const { Cell::new(false) };
    static CAMERA: Cell<OrbitCamera> = const { Cell::new(OrbitCamera {
        target: [0.0, 5.0, 0.0], yaw: 44.0, pitch: -32.0, distance: 34.0,
    }) };
}

#[derive(Clone, Copy)]
struct OrbitCamera {
    target: [f32; 3],
    yaw: f32,
    pitch: f32,
    distance: f32,
}

pub fn start_renderer() -> Result<(), JsValue> {
    if STARTED.with(|started| started.replace(true)) {
        return Err(JsValue::from_str("renderer has already started"));
    }
    let mut app = App::new();
    app.add_plugins(DefaultPlugins.set(WindowPlugin {
        primary_window: Some(Window {
            canvas: Some("#render".into()),
            fit_canvas_to_parent: true,
            prevent_default_event_handling: false,
            ..default()
        }),
        ..default()
    }));
    scene::add_scene_to_app(
        &mut app,
        &RenderScene::default(),
        &CameraSpec::new([0, 5, 34], 0.0, 0.0),
        None,
    );
    app.add_systems(Update, (update_scene, update_camera));
    app.run();
    Ok(())
}

pub fn set_scene(json: &str) -> Result<(), JsValue> {
    let value: serde_json::Value = serde_json::from_str(json)
        .map_err(|error| JsValue::from_str(&format!("invalid scene JSON: {error}")))?;
    let voxels = value
        .get("voxels")
        .and_then(|v| v.as_array())
        .ok_or_else(|| JsValue::from_str("scene must contain a voxel array"))?;
    let mut result = Vec::with_capacity(voxels.len());
    for voxel in voxels {
        let pos = voxel
            .get("pos")
            .and_then(|v| v.as_array())
            .filter(|pos| pos.len() == 3)
            .ok_or_else(|| JsValue::from_str("voxel position must contain three integers"))?;
        let mut coordinates = [0; 3];
        for (index, coordinate) in pos.iter().enumerate() {
            coordinates[index] = coordinate
                .as_i64()
                .and_then(|value| i32::try_from(value).ok())
                .ok_or_else(|| JsValue::from_str("voxel coordinates must be 32-bit integers"))?;
        }
        let block = voxel
            .get("block")
            .and_then(|v| v.as_str())
            .ok_or_else(|| JsValue::from_str("voxel must contain a block ID"))?;
        result.push(Voxel {
            pos: coordinates,
            block: block.to_owned(),
        });
    }
    SCENE.with(|scene| *scene.borrow_mut() = RenderScene { voxels: result });
    DIRTY.with(|dirty| dirty.set(true));
    Ok(())
}

pub fn validate_resource_pack(bytes: &[u8]) -> Result<(), JsValue> {
    ResourcePack::from_zip(bytes)
        .map(|_| ())
        .map_err(|error| JsValue::from_str(&error))
}

pub fn set_resource_pack(bytes: &[u8]) -> Result<(), JsValue> {
    let pack = ResourcePack::from_zip(bytes).map_err(|error| JsValue::from_str(&error))?;
    PACK.with(|current| *current.borrow_mut() = Some(pack));
    DIRTY.with(|dirty| dirty.set(true));
    Ok(())
}

pub fn clear_resource_pack() {
    PACK.with(|pack| *pack.borrow_mut() = None);
    DIRTY.with(|dirty| dirty.set(true));
}

pub fn set_camera(
    target_x: f32,
    target_y: f32,
    target_z: f32,
    yaw: f32,
    pitch: f32,
    distance: f32,
) {
    if [target_x, target_y, target_z, yaw, pitch, distance]
        .iter()
        .all(|value| value.is_finite())
        && distance > 0.0
        && (-90.0..=90.0).contains(&pitch)
    {
        CAMERA.with(|camera| {
            camera.set(OrbitCamera {
                target: [target_x, target_y, target_z],
                yaw,
                pitch,
                distance,
            })
        });
    }
}

fn update_scene(world: &mut World) {
    if DIRTY.with(|dirty| dirty.replace(false)) {
        SCENE.with(|scene| {
            PACK.with(|pack| {
                scene::replace_voxels(world, &scene.borrow(), pack.borrow().as_ref());
            })
        });
    }
}

fn update_camera(mut cameras: Query<&mut Transform, With<Camera3d>>) {
    let camera = CAMERA.with(Cell::get);
    let yaw = camera.yaw.to_radians();
    let pitch = camera.pitch.to_radians();
    let forward = Vec3::new(
        -yaw.sin() * pitch.cos(),
        pitch.sin(),
        -yaw.cos() * pitch.cos(),
    );
    let target = Vec3::from_array(camera.target);
    let up = if camera.pitch.abs() > 89.0 {
        Vec3::Z
    } else {
        Vec3::Y
    };
    for mut transform in &mut cameras {
        *transform =
            Transform::from_translation(target - forward * camera.distance).looking_at(target, up);
    }
}
