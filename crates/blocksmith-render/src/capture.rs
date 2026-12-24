//! Native offscreen capture: render a scene headlessly with Bevy and
//! read the frame back as PNG bytes.
//!
//! The camera renders into an off-screen `Rgba8UnormSrgb` image; a Bevy
//! GPU readback copies it to CPU memory where it is encoded as PNG.
//! This path is native-only (the WASM/web renderer is interactive — see
//! [`crate::run_interactive`]).

use crate::camera::CameraSpec;
use crate::scene::{add_scene_with_pack, RenderScene};
use crate::ResourcePack;
use bevy::asset::RenderAssetUsages;
use bevy::prelude::*;
use bevy::render::gpu_readback::{Readback, ReadbackComplete};
use bevy::render::render_resource::{Extent3d, TextureDimension, TextureFormat, TextureUsages};
use std::io::Cursor;

#[derive(Resource, Default)]
struct Captured(Option<Vec<u8>>);

/// Render `scene` from `camera` at `width`×`height` and return PNG bytes.
///
/// An empty scene renders as a blank sky-coloured canvas. Requires a
/// GPU/WGPU adapter at runtime (headless rendering still uses wgpu).
pub fn render_to_png(
    scene: &RenderScene,
    camera: &CameraSpec,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, String> {
    render_to_png_with_pack(scene, camera, width, height, None)
}

/// Render using an optional resource pack shared with interactive rendering.
pub fn render_to_png_with_pack(
    scene: &RenderScene,
    camera: &CameraSpec,
    width: u32,
    height: u32,
    pack: Option<&ResourcePack>,
) -> Result<Vec<u8>, String> {
    camera.validate()?;
    if !(1..=2048).contains(&width) || !(1..=2048).contains(&height) {
        return Err(format!(
            "render size must be within 1..=2048 per side, got {width}x{height}"
        ));
    }

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(AssetPlugin::default())
        .add_plugins(WindowPlugin {
            primary_window: None,
            exit_condition: bevy::window::ExitCondition::DontExit,
            ..default()
        })
        .add_plugins(bevy::transform::TransformPlugin)
        .add_plugins(bevy::camera::CameraPlugin)
        .add_plugins(bevy::render::RenderPlugin::default())
        .add_plugins(bevy::image::ImagePlugin::default())
        .add_plugins(bevy::mesh::MeshPlugin)
        .add_plugins(bevy::core_pipeline::CorePipelinePlugin::default())
        .add_plugins(bevy::gizmos::GizmoPlugin)
        .add_plugins(bevy::light::LightPlugin)
        .add_plugins(bevy::pbr::PbrPlugin::default())
        // GpuReadbackPlugin is already added by the render plugin stack.
        .insert_resource(Captured::default());

    // Off-screen render target texture.
    let size = Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let mut image = Image::new_fill(
        size,
        TextureDimension::D2,
        &[0, 0, 0, 0],
        TextureFormat::Rgba8UnormSrgb,
        RenderAssetUsages::RENDER_WORLD | RenderAssetUsages::MAIN_WORLD,
    );
    image.texture_descriptor.usage |= TextureUsages::COPY_SRC | TextureUsages::RENDER_ATTACHMENT;
    let target_image = {
        let mut images = app.world_mut().resource_mut::<Assets<Image>>();
        images.add(image)
    };

    add_scene_with_pack(&mut app, scene, camera, Some(target_image.clone()), pack);

    app.world_mut()
        .commands()
        .spawn(Readback::texture(target_image))
        .observe(
            |event: On<ReadbackComplete>, mut captured: ResMut<Captured>| {
                captured.0 = Some(event.data.clone());
            },
        );

    app.finish();
    app.cleanup();

    // The readback also fires for the initial (still-clear) texture, so
    // only accept a capture after several frames have rendered.
    let mut data: Option<Vec<u8>> = None;
    for frame in 0..900 {
        app.update();
        if frame >= 30 {
            if let Some(bytes) = app
                .world()
                .get_resource::<Captured>()
                .and_then(|c| c.0.clone())
            {
                data = Some(bytes);
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let data = data.ok_or_else(|| {
        "timed out waiting for the GPU readback (no usable render adapter?)".to_string()
    })?;
    rgba_to_png(&data, width, height)
}

fn rgba_to_png(data: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let expected = (width * height * 4) as usize;
    if data.len() < expected {
        return Err(format!(
            "readback returned {} bytes, expected at least {expected} for {width}x{height} RGBA",
            data.len()
        ));
    }
    // Rows may be padded by the GPU copy; infer the stride.
    let stride = data.len() / height.max(1) as usize;
    let rgba = image::RgbaImage::from_fn(width, height, |x, y| {
        let row = &data[y as usize * stride..];
        let i = x as usize * 4;
        image::Rgba([row[i], row[i + 1], row[i + 2], row[i + 3]])
    });
    let mut out = Vec::new();
    image::DynamicImage::ImageRgba8(rgba)
        .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .map_err(|e| format!("PNG encode failed: {e}"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::rgba_to_png;
    use crate::camera::CameraSpec;
    use crate::scene::RenderScene;
    use std::io::{Cursor, Write};

    /// Requires a wgpu adapter (GPU or software rasteriser in CI):
    /// `cargo test -p blocksmith-render --features png-capture -- --ignored`
    #[test]
    #[ignore = "needs a GPU/wgpu adapter"]
    fn renders_a_cube_to_png() {
        let scene = RenderScene::from_blocks([([0, 0, 0], "stone")]);
        let camera = CameraSpec::new([0, 0, 6], 0.0, 0.0);
        let png = super::render_to_png(&scene, &camera, 64, 64).unwrap();
        assert_eq!(&png[0..4], b"\x89PNG");
        let img = image::load_from_memory(&png).unwrap().to_rgba8();
        let centre = img.get_pixel(32, 32).0;
        // Centre pixel is the stone cube (grey), not the sky clear colour.
        assert!(centre[0] > 20 && centre[2] < 200, "centre pixel {centre:?}");
        // Corner stays sky blue.
        let corner = img.get_pixel(2, 2).0;
        assert!(corner[2] > corner[0], "corner pixel {corner:?}");
    }

    #[test]
    #[ignore = "needs a GPU/wgpu adapter"]
    fn renders_a_resource_pack_model_to_png() {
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
            ("assets/minecraft/blockstates/stone.json", br#"{"variants":{"":{"model":"block/test"}}}"#.as_slice()),
            ("assets/minecraft/models/block/test.json", br##"{"textures":{"all":"block/test"},"elements":[{"from":[0,0,0],"to":[16,16,16],"faces":{"south":{"texture":"#all"}}}]}"##.as_slice()),
            ("assets/minecraft/textures/block/test.png", png.get_ref().as_slice()),
        ] {
            zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(data).unwrap();
        }
        let pack = crate::ResourcePack::from_zip(&zip.finish().unwrap().into_inner()).unwrap();
        let scene = RenderScene::from_blocks([([0, 0, 0], "stone")]);
        let camera = CameraSpec::new([0, 0, 6], 0.0, 0.0);
        let png = super::render_to_png_with_pack(&scene, &camera, 64, 64, Some(&pack)).unwrap();
        let image = image::load_from_memory(&png).unwrap().to_rgba8();
        let pixel = image.get_pixel(32, 32).0;
        assert!(
            pixel[0] > 40 && u16::from(pixel[0]) > u16::from(pixel[1]) * 2,
            "pack pixel {pixel:?}"
        );
    }

    #[test]
    fn png_encoding_handles_padded_rows() {
        // 2x2 image with stride 12 (4 padding bytes per row).
        let tight: Vec<u8> = (0..16).collect();
        let mut padded = Vec::new();
        for row in tight.chunks(8) {
            padded.extend_from_slice(row);
            padded.extend_from_slice(&[99, 99, 99, 99]);
        }
        let png = rgba_to_png(&padded, 2, 2).unwrap();
        assert_eq!(&png[0..4], b"\x89PNG");
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(decoded.get_pixel(1, 1).0, [12, 13, 14, 15]);
    }
}
