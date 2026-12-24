//! WebAssembly exports for the shared renderer.

#[cfg(target_arch = "wasm32")]
mod web {
    use blocksmith_render::browser;
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen]
    pub fn start_renderer() -> Result<(), JsValue> {
        browser::start_renderer()
    }

    #[wasm_bindgen]
    pub fn set_scene(json: &str) -> Result<(), JsValue> {
        browser::set_scene(json)
    }

    #[wasm_bindgen]
    pub fn validate_resource_pack(bytes: &[u8]) -> Result<(), JsValue> {
        browser::validate_resource_pack(bytes)
    }

    #[wasm_bindgen]
    pub fn set_resource_pack(bytes: &[u8]) -> Result<(), JsValue> {
        browser::set_resource_pack(bytes)
    }

    #[wasm_bindgen]
    pub fn clear_resource_pack() {
        browser::clear_resource_pack();
    }

    #[wasm_bindgen]
    pub fn set_highlights(json: &str) -> Result<(), JsValue> {
        browser::set_highlights(json)
    }

    #[wasm_bindgen]
    pub fn set_camera(x: f32, y: f32, z: f32, yaw: f32, pitch: f32, distance: f32) {
        browser::set_camera(x, y, z, yaw, pitch, distance);
    }
}
