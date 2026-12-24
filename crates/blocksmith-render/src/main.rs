//! Demo binary: render a sample house either to a PNG (`--png PATH`,
//! headless native) or in an interactive Bevy window.
//!
//! ```text
//! blocksmith-render --png house.png [--width 512] [--height 512]
//!                       [--yaw DEG] [--pitch DEG] [--pos x,y,z]
//! blocksmith-render                 # interactive window
//! ```

#[cfg(not(target_arch = "wasm32"))]
use blocksmith_render::{CameraSpec, RenderScene};

#[cfg(not(target_arch = "wasm32"))]
fn demo_scene() -> RenderScene {
    let mut blocks: Vec<([i32; 3], &str)> = Vec::new();
    for x in -3..=3 {
        for z in -3..=3 {
            blocks.push(([x, 0, z], "stone"));
        }
    }
    for y in 1..=3 {
        for x in -3..=3 {
            blocks.push(([x, y, -3], "oak_planks"));
            blocks.push(([x, y, 3], "oak_planks"));
        }
        for z in -3..=3 {
            blocks.push(([-3, y, z], "oak_planks"));
            blocks.push(([3, y, z], "oak_planks"));
        }
    }
    for (x, z) in [(-3, -3), (3, -3), (-3, 3), (3, 3)] {
        for y in 1..=3 {
            blocks.push(([x, y, z], "oak_log"));
        }
    }
    for x in -3..=3 {
        for z in -3..=3 {
            blocks.push(([x, 4, z], "oak_planks"));
        }
    }
    RenderScene::from_blocks(blocks)
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut png: Option<String> = None;
    let mut width = 512u32;
    let mut height = 512u32;
    let mut yaw = 45.0f64;
    let mut pitch = -20.0f64;
    let mut pos = [12i32, 8, 12];
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].clone();
        let next = |name: &str, i: &mut usize| -> String {
            *i += 1;
            args.get(*i).cloned().unwrap_or_else(|| {
                eprintln!("{name} requires a value");
                std::process::exit(2);
            })
        };
        match arg.as_str() {
            "--png" => png = Some(next("--png", &mut i)),
            "--width" => width = next("--width", &mut i).parse().unwrap_or(512),
            "--height" => height = next("--height", &mut i).parse().unwrap_or(512),
            "--yaw" => yaw = next("--yaw", &mut i).parse().unwrap_or(45.0),
            "--pitch" => pitch = next("--pitch", &mut i).parse().unwrap_or(-20.0),
            "--pos" => {
                let v = next("--pos", &mut i);
                let parts: Vec<i32> = v.split(',').filter_map(|s| s.parse().ok()).collect();
                if parts.len() == 3 {
                    pos = [parts[0], parts[1], parts[2]];
                }
            }
            "-h" | "--help" => {
                eprintln!("Usage: blocksmith-render [--png PATH] [--width N] [--height N] [--yaw DEG] [--pitch DEG] [--pos x,y,z]");
                return;
            }
            other => {
                eprintln!("unknown argument '{other}'");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let scene = demo_scene();
    let camera = CameraSpec::new(pos, yaw, pitch);
    match png {
        Some(path) => {
            #[cfg(feature = "png-capture")]
            match blocksmith_render::render_to_png(&scene, &camera, width, height) {
                Ok(bytes) => {
                    if let Err(e) = std::fs::write(&path, &bytes) {
                        eprintln!("cannot write {path}: {e}");
                        std::process::exit(1);
                    }
                    println!("Wrote {path} ({} bytes)", bytes.len());
                }
                Err(e) => {
                    eprintln!("render failed: {e}");
                    std::process::exit(1);
                }
            }
            #[cfg(not(feature = "png-capture"))]
            {
                let _ = (path, width, height);
                eprintln!("PNG capture needs the png-capture feature: cargo build -p blocksmith-render --features png-capture");
                std::process::exit(1);
            }
        }
        None => {
            if let Err(e) =
                blocksmith_render::run_interactive(&scene, &camera, "Minecraft Render Demo")
            {
                eprintln!("render failed: {e}");
                std::process::exit(1);
            }
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn main() {}
