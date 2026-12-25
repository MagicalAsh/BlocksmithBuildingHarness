//! Java resource-pack loading and block-model geometry, independent of Bevy.
//!
//! Block IDs may include properties, for example `minecraft:oak_log[axis=x]`.
//! Without properties, variants use the empty key or the lexicographically
//! first key; multipart conditions with unspecified properties do not match.
//! Weighted alternatives always select their first entry. Animated textures,
//! tinting, and renderer-specific model features are not supported. ZIP64
//! directories and multi-disk ZIPs are not supported. Packs must include the
//! blockstate, all parent models, and all referenced textures themselves.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Cursor, Read};

use image::{ImageFormat, ImageReader, RgbaImage};
use serde_json::Value;
use zip::ZipArchive;

const MAX_ARCHIVE: usize = 64 * 1024 * 1024;
const MAX_TOTAL: u64 = 128 * 1024 * 1024;
const MAX_ENTRY: u64 = 16 * 1024 * 1024;
const MAX_ENTRIES: usize = 20_000;
const MAX_TEXTURE_DIMENSION: u32 = 1024;
const MAX_TEXTURE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_DEPTH: usize = 64;
const MAX_FACES: usize = 20_000;

/// A preloaded Java resource pack.
pub struct ResourcePack {
    files: HashMap<String, Vec<u8>>,
    textures: HashMap<String, RgbaImage>,
    root: String,
}

/// A block model in block-centered coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct BlockModel {
    pub faces: Vec<Face>,
}

/// An outward-facing, counter-clockwise quad with normalized texture UVs.
#[derive(Debug, Clone, PartialEq)]
pub struct Face {
    pub positions: [[f32; 3]; 4],
    pub uvs: [[f32; 2]; 4],
    /// Namespaced texture resource location, suitable for [`ResourcePack::texture`].
    pub texture: String,
    /// The model texture definition explicitly requests alpha blending.
    pub force_translucent: bool,
}

#[derive(Clone)]
struct TextureReference {
    location: String,
    force_translucent: bool,
}

struct ResolvedModel {
    textures: HashMap<String, TextureReference>,
    elements: Option<Value>,
    elements_namespace: String,
}

impl ResourcePack {
    /// Load and validate a ZIP archive, including all entries and PNG textures.
    pub fn from_zip(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_ARCHIVE {
            return Err("ZIP exceeds 64 MiB".into());
        }
        let entry_count = zip_entry_count(bytes)?;
        let mut archive =
            ZipArchive::new(Cursor::new(bytes)).map_err(|e| format!("invalid ZIP: {e}"))?;
        if archive.len() != entry_count {
            return Err("ZIP directory has duplicate or invalid entries".into());
        }
        let mut files = HashMap::new();
        let mut names = HashSet::new();
        let mut total = 0u64;
        for index in 0..archive.len() {
            let mut entry = archive
                .by_index(index)
                .map_err(|e| format!("invalid ZIP entry: {e}"))?;
            let name = entry.name().to_owned();
            if !safe_path(&name) || entry.enclosed_name().is_none() {
                return Err(format!("unsafe ZIP path: {name}"));
            }
            if !names.insert(name.clone()) {
                return Err(format!("duplicate ZIP path: {name}"));
            }
            if entry
                .unix_mode()
                .is_some_and(|mode| mode & 0o170000 == 0o120000)
            {
                return Err(format!("ZIP symlink is not supported: {name}"));
            }
            let size = entry.size();
            if size > MAX_ENTRY {
                return Err(format!("ZIP entry exceeds 16 MiB: {name}"));
            }
            total = total.checked_add(size).ok_or("ZIP size overflow")?;
            if total > MAX_TOTAL {
                return Err("ZIP expands beyond 128 MiB".into());
            }
            let mut data = Vec::new();
            (&mut entry)
                .take(MAX_ENTRY + 1)
                .read_to_end(&mut data)
                .map_err(|e| format!("invalid ZIP entry {name}: {e}"))?;
            if data.len() as u64 != size {
                return Err(format!("invalid ZIP entry size: {name}"));
            }
            if !entry.is_dir() {
                files.insert(name, data);
            }
        }

        let root = if files.keys().any(|name| name.starts_with("assets/")) {
            String::new()
        } else {
            let roots: HashSet<_> = files
                .keys()
                .filter_map(|name| name.find("/assets/").map(|index| &name[..index + 1]))
                .collect();
            if roots.len() == 1 {
                roots.into_iter().next().unwrap().to_owned()
            } else {
                String::new()
            }
        };
        let prefix = format!("{root}assets/");
        let mut textures = HashMap::new();
        let mut decoded_bytes = 0u64;
        let texture_paths: Vec<_> = files
            .keys()
            .filter(|path| {
                path.starts_with(&prefix) && path.contains("/textures/") && path.ends_with(".png")
            })
            .cloned()
            .collect();
        for path in texture_paths {
            let data = files.remove(&path).unwrap();
            let rest = &path[prefix.len()..];
            let Some((namespace, texture_path)) = rest.split_once("/textures/") else {
                continue;
            };
            let Some(id) = location(
                &format!("{namespace}:{}", &texture_path[..texture_path.len() - 4]),
                "minecraft",
            ) else {
                continue;
            };
            let mut reader = ImageReader::with_format(Cursor::new(&data), ImageFormat::Png);
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(MAX_TEXTURE_DIMENSION);
            limits.max_image_height = Some(MAX_TEXTURE_DIMENSION);
            limits.max_alloc = Some(32 * 1024 * 1024);
            reader.limits(limits.clone());
            let (width, height) = match reader.into_dimensions() {
                Ok(dimensions) => dimensions,
                Err(image::ImageError::Limits(_)) => {
                    return Err(format!("texture exceeds decoding limits: {path}"));
                }
                Err(_) => continue,
            };
            if width == 0
                || height == 0
                || width > MAX_TEXTURE_DIMENSION
                || height > MAX_TEXTURE_DIMENSION
            {
                return Err(format!("texture dimensions exceed 1024: {path}"));
            }
            let size = u64::from(width) * u64::from(height) * 4;
            if decoded_bytes + size > MAX_TEXTURE_BYTES {
                return Err("decoded textures exceed 128 MiB".into());
            }
            let mut reader = ImageReader::with_format(Cursor::new(&data), ImageFormat::Png);
            reader.limits(limits);
            match reader.decode() {
                Ok(image) => {
                    textures.insert(id, image.to_rgba8());
                    decoded_bytes += size;
                }
                Err(image::ImageError::Limits(_)) => {
                    return Err(format!("texture exceeds decoding limits: {path}"));
                }
                Err(_) => {}
            }
        }
        Ok(Self {
            files,
            textures,
            root,
        })
    }

    /// Return a complete model, or `None` if an asset or supported feature is missing.
    pub fn model(&self, block: &str) -> Option<BlockModel> {
        let (block, properties) = parse_block(block)?;
        let (namespace, path) = block.split_once(':')?;
        let state_path = format!("{}assets/{namespace}/blockstates/{path}.json", self.root);
        let state = self.json(&state_path)?;
        let actions = select_actions(&state, &properties)?;
        let mut faces = Vec::new();
        let mut models = HashMap::new();
        for action in actions {
            let model_id = location(action.get("model")?.as_str()?, namespace)?;
            let x = quarter_turn(action.get("x"))?;
            let y = quarter_turn(action.get("y"))?;
            let uvlock = action
                .get("uvlock")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !models.contains_key(&model_id) {
                models.insert(
                    model_id.clone(),
                    self.resolve_model(&model_id, &mut HashSet::new(), 0)?,
                );
            }
            let resolved = models.get(&model_id)?;
            let elements = resolved.elements.as_ref()?.as_array()?;
            if elements.len() > MAX_FACES {
                return None;
            }
            for element in elements {
                let from = number_array::<3>(element.get("from")?)?;
                let to = number_array::<3>(element.get("to")?)?;
                if (0..3).any(|i| from[i] > to[i] || from[i] < -16.0 || to[i] > 32.0) {
                    return None;
                }
                let rotation = element_rotation(element.get("rotation"))?;
                let face_map = element.get("faces")?.as_object()?;
                for direction in ["down", "up", "north", "south", "west", "east"] {
                    let Some(face) = face_map.get(direction) else {
                        continue;
                    };
                    let (texture, force_translucent) = resolve_texture(
                        face.get("texture")?.as_str()?,
                        &resolved.textures,
                        &resolved.elements_namespace,
                    )?;
                    self.texture(&texture)?;
                    let custom_uv = match face.get("uv") {
                        Some(value) => Some(number_array::<4>(value)?),
                        None => None,
                    };
                    if custom_uv.is_some_and(|uv| uv.iter().any(|v| *v < 0.0 || *v > 16.0)) {
                        return None;
                    }
                    let turn = quarter_turn(face.get("rotation"))? as usize / 90;
                    let mut model_positions = corners(direction, from, to);
                    for point in &mut model_positions {
                        if let Some((origin, axis, angle, rescale)) = rotation {
                            *point = rotate_about(*point, origin, axis, angle, rescale);
                        }
                        *point = rotate_about(*point, [8.0; 3], 'x', x as f32, false);
                        *point =
                            rotate_about(*point, [8.0; 3], 'y', blockstate_y_rotation(y), false);
                    }
                    let base = if uvlock {
                        let locked_direction = rotate_face(direction, x, y)?;
                        let uv = if let Some(custom_uv) = custom_uv {
                            locked_uv(locked_direction, model_positions, custom_uv)
                        } else {
                            model_positions
                                .map(|point| uv_at(locked_direction, point).map(normalized_uv))
                        };
                        uv
                    } else {
                        let uv = custom_uv.unwrap_or_else(|| {
                            default_uv(direction, from, to).map(|value| value.clamp(0.0, 16.0))
                        });
                        let [u1, v1, u2, v2] = uv.map(|v| v / 16.0);
                        if direction == "up" || direction == "down" {
                            [[u1, v1], [u1, v2], [u2, v2], [u2, v1]]
                        } else {
                            [[u2, v2], [u2, v1], [u1, v1], [u1, v2]]
                        }
                    };
                    let uvs = std::array::from_fn(|i| base[(i + 4 - turn) % 4]);
                    if faces.len() == MAX_FACES {
                        return None;
                    }
                    let positions =
                        model_positions.map(|point| point.map(|value| value / 16.0 - 0.5));
                    faces.push(Face {
                        positions,
                        uvs,
                        texture,
                        force_translucent,
                    });
                }
            }
        }
        if faces.is_empty() {
            None
        } else {
            Some(BlockModel { faces })
        }
    }

    /// Look up a PNG texture by resource location (the default namespace is `minecraft`).
    pub fn texture(&self, id: &str) -> Option<&RgbaImage> {
        self.textures.get(&location(id, "minecraft")?)
    }

    fn json(&self, path: &str) -> Option<Value> {
        serde_json::from_slice(self.files.get(path)?).ok()
    }

    fn resolve_model(
        &self,
        id: &str,
        seen: &mut HashSet<String>,
        depth: usize,
    ) -> Option<ResolvedModel> {
        if depth >= MAX_DEPTH || !seen.insert(id.to_owned()) {
            return None;
        }
        let (namespace, path) = id.split_once(':')?;
        let source = self.json(&format!(
            "{}assets/{namespace}/models/{path}.json",
            self.root
        ))?;
        let object = source.as_object()?;
        let mut model = if let Some(parent) = object.get("parent") {
            let parent = location(parent.as_str()?, namespace)?;
            self.resolve_model(&parent, seen, depth + 1)?
        } else {
            ResolvedModel {
                textures: HashMap::new(),
                elements: None,
                elements_namespace: namespace.to_owned(),
            }
        };
        if let Some(textures) = object.get("textures") {
            for (key, value) in textures.as_object()? {
                let (sprite, force_translucent) = match value {
                    Value::String(sprite) => (sprite.as_str(), false),
                    Value::Object(texture) => {
                        let sprite = texture.get("sprite")?.as_str()?;
                        let force_translucent = match texture.get("force_translucent") {
                            Some(value) => value.as_bool()?,
                            None => false,
                        };
                        (sprite, force_translucent)
                    }
                    _ => return None,
                };
                let sprite = if sprite.starts_with('#') {
                    sprite.to_owned()
                } else {
                    location(sprite, namespace)?
                };
                model.textures.insert(
                    key.clone(),
                    TextureReference {
                        location: sprite,
                        force_translucent,
                    },
                );
            }
        }
        if let Some(elements) = object.get("elements") {
            elements.as_array()?;
            model.elements = Some(elements.clone());
            model.elements_namespace = namespace.to_owned();
        }
        seen.remove(id);
        Some(model)
    }
}

// ZipArchive deduplicates names, so check the central-directory count first.
fn zip_entry_count(bytes: &[u8]) -> Result<usize, String> {
    let start = bytes.len().saturating_sub(22 + u16::MAX as usize);
    let end = bytes.len().checked_sub(22).ok_or("invalid ZIP directory")?;
    for pos in (start..=end).rev() {
        if &bytes[pos..pos + 4] != b"PK\x05\x06" {
            continue;
        }
        let word =
            |offset: usize| u16::from_le_bytes([bytes[pos + offset], bytes[pos + offset + 1]]);
        if pos + 22 + word(20) as usize != bytes.len() {
            continue;
        }
        if word(4) != 0 || word(6) != 0 || word(8) != word(10) {
            return Err("multi-disk ZIP is not supported".into());
        }
        let count = word(10) as usize;
        if count > MAX_ENTRIES {
            return Err(format!("ZIP contains more than {MAX_ENTRIES} entries"));
        }
        let dword = |offset: usize| {
            u32::from_le_bytes(bytes[pos + offset..pos + offset + 4].try_into().unwrap())
        };
        if dword(12) == u32::MAX || dword(16) == u32::MAX {
            return Err("ZIP64 directories are not supported".into());
        }
        return Ok(count);
    }
    Err("invalid ZIP directory".into())
}

fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains(['\\', ':', '\0'])
        && path
            .trim_end_matches('/')
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn location(value: &str, default_namespace: &str) -> Option<String> {
    let (namespace, path) = value.split_once(':').unwrap_or((default_namespace, value));
    if namespace.is_empty()
        || path.is_empty()
        || !namespace
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_.-".contains(&c))
        || !path
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_./-".contains(&c))
        || path
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
    {
        return None;
    }
    Some(format!("{namespace}:{path}"))
}

fn parse_block(block: &str) -> Option<(String, BTreeMap<String, String>)> {
    let (id, properties) = if let Some((id, rest)) = block.split_once('[') {
        (id, Some(rest.strip_suffix(']')?))
    } else {
        (block, None)
    };
    let mut result = BTreeMap::new();
    if let Some(properties) = properties.filter(|s| !s.is_empty()) {
        for part in properties.split(',') {
            let (key, value) = part.split_once('=')?;
            if key.is_empty()
                || value.is_empty()
                || result.insert(key.to_owned(), value.to_owned()).is_some()
            {
                return None;
            }
        }
    }
    Some((location(id, "minecraft")?, result))
}

fn selected(value: &Value) -> Option<&Value> {
    let value = if let Some(array) = value.as_array() {
        array.first()?
    } else {
        value
    };
    value.as_object()?;
    Some(value)
}

fn select_actions<'a>(
    state: &'a Value,
    properties: &BTreeMap<String, String>,
) -> Option<Vec<&'a Value>> {
    if let Some(variants) = state.get("variants") {
        let variants = variants.as_object()?;
        let selected_variant = if properties.is_empty() {
            variants.get("").or_else(|| {
                variants
                    .iter()
                    .min_by_key(|(key, _)| *key)
                    .map(|(_, value)| value)
            })?
        } else {
            variants
                .iter()
                .filter(|(key, _)| variant_matches(key, properties))
                .max_by(|(a, _), (b, _)| {
                    variant_specificity(a)
                        .cmp(&variant_specificity(b))
                        .then_with(|| b.cmp(a))
                })?
                .1
        };
        return Some(vec![selected(selected_variant)?]);
    }
    let mut actions = Vec::new();
    for part in state.get("multipart")?.as_array()? {
        if part
            .get("when")
            .map_or(true, |when| condition_matches(when, properties, 0))
        {
            if actions.len() == MAX_FACES {
                return None;
            }
            actions.push(selected(part.get("apply")?)?);
        }
    }
    if actions.is_empty() {
        None
    } else {
        Some(actions)
    }
}

fn variant_specificity(key: &str) -> usize {
    if key.is_empty() {
        0
    } else {
        key.split(',').count()
    }
}

fn variant_matches(key: &str, properties: &BTreeMap<String, String>) -> bool {
    key.is_empty()
        || key.split(',').all(|part| {
            part.split_once('=')
                .is_some_and(|(key, value)| properties.get(key).is_some_and(|v| v == value))
        })
}

fn condition_matches(
    condition: &Value,
    properties: &BTreeMap<String, String>,
    depth: usize,
) -> bool {
    if depth >= MAX_DEPTH {
        return false;
    }
    let Some(object) = condition.as_object() else {
        return false;
    };
    object.iter().all(|(key, value)| match key.as_str() {
        "OR" => value.as_array().is_some_and(|conditions| {
            conditions
                .iter()
                .any(|c| condition_matches(c, properties, depth + 1))
        }),
        "AND" => value.as_array().is_some_and(|conditions| {
            conditions
                .iter()
                .all(|c| condition_matches(c, properties, depth + 1))
        }),
        _ => value.as_str().is_some_and(|v| {
            properties
                .get(key)
                .is_some_and(|p| v.split('|').any(|v| v == p))
        }),
    })
}

fn resolve_texture(
    value: &str,
    textures: &HashMap<String, TextureReference>,
    namespace: &str,
) -> Option<(String, bool)> {
    let mut current = value.to_owned();
    let mut seen = HashSet::new();
    let mut force_translucent = false;
    while let Some(key) = current.strip_prefix('#').map(str::to_owned) {
        if seen.len() >= MAX_DEPTH || !seen.insert(key.clone()) {
            return None;
        }
        let texture = textures.get(&key)?;
        force_translucent |= texture.force_translucent;
        current.clone_from(&texture.location);
    }
    Some((location(&current, namespace)?, force_translucent))
}

fn number_array<const N: usize>(value: &Value) -> Option<[f32; N]> {
    let array = value.as_array()?;
    if array.len() != N {
        return None;
    }
    let mut result = [0.0; N];
    for (out, value) in result.iter_mut().zip(array) {
        *out = value.as_f64()? as f32;
        if !out.is_finite() {
            return None;
        }
    }
    Some(result)
}

fn quarter_turn(value: Option<&Value>) -> Option<u16> {
    match value {
        None => Some(0),
        Some(v) => match v.as_u64()? {
            n @ (0 | 90 | 180 | 270) => Some(n as u16),
            _ => None,
        },
    }
}

fn element_rotation(value: Option<&Value>) -> Option<Option<([f32; 3], char, f32, bool)>> {
    let Some(value) = value else {
        return Some(None);
    };
    let origin = number_array::<3>(value.get("origin")?)?;
    if origin.iter().any(|v| *v < -16.0 || *v > 32.0) {
        return None;
    }
    let axis = match value.get("axis")?.as_str()? {
        "x" => 'x',
        "y" => 'y',
        "z" => 'z',
        _ => return None,
    };
    let angle = value.get("angle")?.as_f64()? as f32;
    if ![-45.0, -22.5, 0.0, 22.5, 45.0].contains(&angle) {
        return None;
    }
    let rescale = match value.get("rescale") {
        Some(v) => v.as_bool()?,
        None => false,
    };
    Some(Some((origin, axis, angle, rescale)))
}

fn rotate_about(
    point: [f32; 3],
    origin: [f32; 3],
    axis: char,
    angle: f32,
    rescale: bool,
) -> [f32; 3] {
    let [x, y, z] = std::array::from_fn(|i| point[i] - origin[i]);
    let (s, c) = angle.to_radians().sin_cos();
    let mut rotated = match axis {
        'x' => [x, y * c - z * s, y * s + z * c],
        'y' => [x * c + z * s, y, -x * s + z * c],
        _ => [x * c - y * s, x * s + y * c, z],
    };
    if rescale {
        for (i, value) in rotated.iter_mut().enumerate() {
            if i != match axis {
                'x' => 0,
                'y' => 1,
                _ => 2,
            } {
                *value /= c.abs();
            }
        }
    }
    std::array::from_fn(|i| rotated[i] + origin[i])
}

fn blockstate_y_rotation(y: u16) -> f32 {
    -(y as f32)
}

fn default_uv(direction: &str, from: [f32; 3], to: [f32; 3]) -> [f32; 4] {
    let [x1, y1, z1] = from;
    let [x2, y2, z2] = to;
    match direction {
        "down" => [x1, 16.0 - z2, x2, 16.0 - z1],
        "up" => [x1, z1, x2, z2],
        "north" => [16.0 - x2, 16.0 - y2, 16.0 - x1, 16.0 - y1],
        "south" => [x1, 16.0 - y2, x2, 16.0 - y1],
        "west" => [z1, 16.0 - y2, z2, 16.0 - y1],
        _ => [16.0 - z2, 16.0 - y2, 16.0 - z1, 16.0 - y1],
    }
}

fn rotate_face(direction: &str, x: u16, y: u16) -> Option<&'static str> {
    let normal = match direction {
        "down" => [0.0, -1.0, 0.0],
        "up" => [0.0, 1.0, 0.0],
        "north" => [0.0, 0.0, -1.0],
        "south" => [0.0, 0.0, 1.0],
        "west" => [-1.0, 0.0, 0.0],
        "east" => [1.0, 0.0, 0.0],
        _ => return None,
    };
    let normal = rotate_about(normal, [0.0; 3], 'x', x as f32, false);
    let normal = rotate_about(normal, [0.0; 3], 'y', blockstate_y_rotation(y), false);
    let normal = normal.map(|component| component.round() as i32);
    match normal {
        [0, -1, 0] => Some("down"),
        [0, 1, 0] => Some("up"),
        [0, 0, -1] => Some("north"),
        [0, 0, 1] => Some("south"),
        [-1, 0, 0] => Some("west"),
        [1, 0, 0] => Some("east"),
        _ => None,
    }
}

fn uv_at(direction: &str, point: [f32; 3]) -> [f32; 2] {
    let [x, y, z] = point;
    match direction {
        "down" => [x, 16.0 - z],
        "up" => [x, z],
        "north" => [16.0 - x, 16.0 - y],
        "south" => [x, 16.0 - y],
        "west" => [z, 16.0 - y],
        _ => [16.0 - z, 16.0 - y],
    }
}

fn normalized_uv(value: f32) -> f32 {
    let value = value.clamp(0.0, 16.0);
    if value < 0.00001 {
        0.0
    } else if 16.0 - value < 0.00001 {
        1.0
    } else {
        value / 16.0
    }
}

fn locked_uv(direction: &str, positions: [[f32; 3]; 4], custom_uv: [f32; 4]) -> [[f32; 2]; 4] {
    let projected = positions.map(|point| uv_at(direction, point));
    let min = std::array::from_fn::<_, 2, _>(|axis| {
        projected
            .iter()
            .map(|point| point[axis])
            .fold(f32::INFINITY, f32::min)
    });
    let max = std::array::from_fn::<_, 2, _>(|axis| {
        projected
            .iter()
            .map(|point| point[axis])
            .fold(f32::NEG_INFINITY, f32::max)
    });
    projected.map(|point| {
        std::array::from_fn(|axis| {
            let extent = max[axis] - min[axis];
            let fraction = if extent > 0.0 {
                (point[axis] - min[axis]) / extent
            } else {
                0.0
            };
            let (start, end) = if axis == 0 {
                (custom_uv[0], custom_uv[2])
            } else {
                (custom_uv[1], custom_uv[3])
            };
            normalized_uv(start + (end - start) * fraction)
        })
    })
}

fn corners(direction: &str, from: [f32; 3], to: [f32; 3]) -> [[f32; 3]; 4] {
    let [x1, y1, z1] = from;
    let [x2, y2, z2] = to;
    match direction {
        "down" => [[x1, y1, z2], [x1, y1, z1], [x2, y1, z1], [x2, y1, z2]],
        "up" => [[x1, y2, z1], [x1, y2, z2], [x2, y2, z2], [x2, y2, z1]],
        "north" => [[x1, y1, z1], [x1, y2, z1], [x2, y2, z1], [x2, y1, z1]],
        "south" => [[x2, y1, z2], [x2, y2, z2], [x1, y2, z2], [x1, y1, z2]],
        "west" => [[x1, y1, z2], [x1, y2, z2], [x1, y2, z1], [x1, y1, z1]],
        _ => [[x2, y1, z1], [x2, y2, z1], [x2, y2, z2], [x2, y1, z2]],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = RgbaImage::from_pixel(width, height, image::Rgba([1, 2, 3, 255]));
        let mut bytes = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut bytes, ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in files {
            writer.start_file(*name, options).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn close(a: f32, b: f32) {
        assert!((a - b).abs() < 0.00001, "{a} != {b}");
    }

    fn bounds(model: &BlockModel) -> ([f32; 3], [f32; 3]) {
        let mut min = [f32::INFINITY; 3];
        let mut max = [f32::NEG_INFINITY; 3];
        for point in model.faces.iter().flat_map(|face| face.positions) {
            for axis in 0..3 {
                min[axis] = min[axis].min(point[axis]);
                max[axis] = max[axis].max(point[axis]);
            }
        }
        (min, max)
    }

    fn assert_bounds(model: &BlockModel, expected_min: [f32; 3], expected_max: [f32; 3]) {
        let (min, max) = bounds(model);
        for axis in 0..3 {
            close(min[axis], expected_min[axis]);
            close(max[axis], expected_max[axis]);
        }
    }

    #[test]
    fn inheritance_default_variant_and_texture() {
        let image = png(2, 2);
        let data = zip(&[
            ("pack/assets/minecraft/blockstates/custom.json", br#"{"variants":{"":{"model":"demo:block/child"},"axis=x":{"model":"demo:block/missing"}}}"#),
            ("pack/assets/demo/models/block/child.json", br##"{"parent":"demo:block/base","textures":{"all":"#side","side":"demo:block/test"}}"##),
            ("pack/assets/demo/models/block/base.json", br##"{"textures":{"all":"demo:block/missing"},"elements":[{"from":[0,0,0],"to":[8,16,16],"faces":{"east":{"texture":"#all","uv":[0,0,8,16],"rotation":90},"west":{"texture":"#all"}}}]}"##),
            ("pack/assets/demo/textures/block/test.png", &image),
        ]);
        let pack = ResourcePack::from_zip(&data).unwrap();
        assert_eq!(
            pack.texture("demo:block/test").unwrap().dimensions(),
            (2, 2)
        );
        let model = pack.model("minecraft:custom").unwrap();
        assert_eq!(model.faces.len(), 2);
        assert_eq!(model.faces[0].texture, "demo:block/test");
        assert_eq!(model.faces[0].positions[0][0], -0.5);
        assert_eq!(model.faces[1].positions[0][0], 0.0);
        assert_eq!(model.faces[1].uvs[0], [0.0, 1.0]);
        assert!(pack.model("minecraft:custom[axis=x]").is_none());
    }

    #[test]
    fn partial_properties_select_the_most_specific_matching_variant() {
        let image = png(1, 1);
        let data = zip(&[
            ("assets/minecraft/blockstates/custom.json", br#"{"variants":{"":{"model":"block/full"},"facing=north":{"model":"block/half"}}}"#),
            ("assets/minecraft/models/block/full.json", br##"{"textures":{"all":"block/test"},"elements":[{"from":[0,0,0],"to":[16,16,16],"faces":{"north":{"texture":"#all"}}}]}"##),
            ("assets/minecraft/models/block/half.json", br##"{"textures":{"all":"block/test"},"elements":[{"from":[0,0,0],"to":[8,16,16],"faces":{"north":{"texture":"#all"}}}]}"##),
            ("assets/minecraft/textures/block/test.png", &image),
        ]);
        let pack = ResourcePack::from_zip(&data).unwrap();

        let north = pack.model("custom[facing=north,half=bottom]").unwrap();
        let east = pack.model("custom[facing=east,half=bottom]").unwrap();
        assert_eq!(north.faces[0].positions[2][0], 0.0);
        assert_eq!(east.faces[0].positions[2][0], 0.5);
    }

    #[test]
    fn door_blockstate_y_rotation_matches_all_cardinal_facings() {
        let image = png(1, 1);
        let data = zip(&[
            ("assets/minecraft/blockstates/door.json", br#"{"variants":{"facing=north,open=false":{"model":"block/door","y":0},"facing=east,open=false":{"model":"block/door","y":90},"facing=south,open=false":{"model":"block/door","y":180},"facing=west,open=false":{"model":"block/door","y":270},"facing=north,open=true":{"model":"block/door","y":90}}}"#),
            ("assets/minecraft/models/block/door.json", br##"{"textures":{"all":"block/test"},"elements":[{"from":[0,0,0],"to":[3,16,16],"faces":{"down":{"texture":"#all"},"up":{"texture":"#all"},"north":{"texture":"#all"},"south":{"texture":"#all"},"west":{"texture":"#all"},"east":{"texture":"#all"}}}]}"##),
            ("assets/minecraft/textures/block/test.png", &image),
        ]);
        let pack = ResourcePack::from_zip(&data).unwrap();

        let north = pack.model("door[facing=north,open=false]").unwrap();
        assert_bounds(&north, [-0.5, -0.5, -0.5], [-0.3125, 0.5, 0.5]);
        let east = pack.model("door[facing=east,open=false]").unwrap();
        assert_bounds(&east, [-0.5, -0.5, -0.5], [0.5, 0.5, -0.3125]);
        let south = pack.model("door[facing=south,open=false]").unwrap();
        assert_bounds(&south, [0.3125, -0.5, -0.5], [0.5, 0.5, 0.5]);
        let west = pack.model("door[facing=west,open=false]").unwrap();
        assert_bounds(&west, [-0.5, -0.5, 0.3125], [0.5, 0.5, 0.5]);

        let open = pack.model("door[facing=north,open=true]").unwrap();
        assert_bounds(&open, [-0.5, -0.5, -0.5], [0.5, 0.5, -0.3125]);
    }

    #[test]
    fn vanilla_door_blockstate_rotations_match_all_cardinal_facings() {
        let image = png(1, 1);
        let data = zip(&[
            ("assets/minecraft/blockstates/oak_door.json", br#"{"variants":{"facing=east,half=lower,hinge=left,open=false":{"model":"block/door"},"facing=north,half=lower,hinge=left,open=false":{"model":"block/door","y":270},"facing=south,half=lower,hinge=left,open=false":{"model":"block/door","y":90},"facing=west,half=lower,hinge=left,open=false":{"model":"block/door","y":180}}}"#),
            ("assets/minecraft/models/block/door.json", br##"{"textures":{"bottom":"block/test"},"elements":[{"from":[0,0,0],"to":[3,16,16],"faces":{"down":{"texture":"#bottom","uv":[16,13,0,16],"rotation":90},"north":{"texture":"#bottom","uv":[3,0,0,16]},"south":{"texture":"#bottom","uv":[0,0,3,16]},"west":{"texture":"#bottom","uv":[0,0,16,16]},"east":{"texture":"#bottom","uv":[16,0,0,16]}}}]}"##),
            ("assets/minecraft/textures/block/test.png", &image),
        ]);
        let pack = ResourcePack::from_zip(&data).unwrap();

        let east = pack
            .model("oak_door[facing=east,half=lower,hinge=left,open=false,powered=false]")
            .unwrap();
        assert_bounds(&east, [-0.5, -0.5, -0.5], [-0.3125, 0.5, 0.5]);
        let north = pack
            .model("oak_door[facing=north,half=lower,hinge=left,open=false,powered=false]")
            .unwrap();
        assert_bounds(&north, [-0.5, -0.5, 0.3125], [0.5, 0.5, 0.5]);
        let south = pack
            .model("oak_door[facing=south,half=lower,hinge=left,open=false,powered=false]")
            .unwrap();
        assert_bounds(&south, [-0.5, -0.5, -0.5], [0.5, 0.5, -0.3125]);
        let west = pack
            .model("oak_door[facing=west,half=lower,hinge=left,open=false,powered=false]")
            .unwrap();
        assert_bounds(&west, [0.3125, -0.5, -0.5], [0.5, 0.5, 0.5]);
    }

    #[test]
    fn uvlocked_y_rotation_resolves_and_keeps_top_uvs_world_aligned() {
        let image = png(1, 1);
        let data = zip(&[
            ("assets/minecraft/blockstates/locked.json", br#"{"variants":{"":{"model":"block/locked","y":90,"uvlock":true}}}"#),
            ("assets/minecraft/models/block/locked.json", br##"{"textures":{"all":"block/test"},"elements":[{"from":[0,0,0],"to":[16,16,16],"faces":{"up":{"texture":"#all"}}}]}"##),
            ("assets/minecraft/textures/block/test.png", &image),
        ]);
        let pack = ResourcePack::from_zip(&data).unwrap();

        let face = &pack.model("locked").unwrap().faces[0];
        assert_eq!(face.uvs, [[1.0, 0.0], [0.0, 0.0], [0.0, 1.0], [1.0, 1.0]]);
    }

    #[test]
    fn object_form_texture_definitions_resolve_through_parent_models() {
        let image = png(1, 1);
        let data = zip(&[
            ("assets/minecraft/blockstates/glass.json", br#"{"variants":{"":{"model":"block/glass"}}}"#),
            ("assets/minecraft/blockstates/invalid_texture.json", br#"{"variants":{"":{"model":"block/invalid_texture"}}}"#),
            ("assets/minecraft/models/block/glass.json", br##"{"parent":"block/cube_all","textures":{"all":{"force_translucent":true,"sprite":"block/glass"}}}"##),
            ("assets/minecraft/models/block/cube_all.json", br##"{"elements":[{"from":[0,0,0],"to":[16,16,16],"faces":{"down":{"texture":"#all"},"up":{"texture":"#all"},"north":{"texture":"#all"},"south":{"texture":"#all"},"west":{"texture":"#all"},"east":{"texture":"#all"}}}]}"##),
            ("assets/minecraft/models/block/invalid_texture.json", br##"{"textures":{"all":{"force_translucent":"true","sprite":"block/glass"}}}"##),
            ("assets/minecraft/textures/block/glass.png", &image),
        ]);
        let pack = ResourcePack::from_zip(&data).unwrap();

        let glass = pack.model("glass").unwrap();
        assert_eq!(glass.faces.len(), 6);
        assert!(glass.faces.iter().all(|face| face.force_translucent));
        assert!(pack.model("invalid_texture").is_none());
    }

    #[test]
    fn multipart_conditions_rotation_and_winding() {
        let image = png(1, 1);
        let data = zip(&[
            ("assets/minecraft/blockstates/test.json", br#"{"multipart":[{"apply":{"model":"block/cube"}},{"when":{"OR":[{"axis":"x|z"},{"powered":"true"}]},"apply":[{"model":"block/cube","y":90},{"model":"block/missing"}]}]}"#),
            ("assets/minecraft/models/block/cube.json", br##"{"textures":{"all":"block/test"},"elements":[{"from":[0,0,0],"to":[16,16,16],"faces":{"down":{"texture":"#all"},"up":{"texture":"#all"},"north":{"texture":"#all"},"south":{"texture":"#all"},"west":{"texture":"#all"},"east":{"texture":"#all"}}}]}"##),
            ("assets/minecraft/textures/block/test.png", &image),
        ]);
        let pack = ResourcePack::from_zip(&data).unwrap();
        let plain = pack.model("test").unwrap();
        assert_eq!(plain.faces.len(), 6);
        for face in &plain.faces {
            let [a, b, c, _] = face.positions;
            let u = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
            let v = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
            let n = [
                u[1] * v[2] - u[2] * v[1],
                u[2] * v[0] - u[0] * v[2],
                u[0] * v[1] - u[1] * v[0],
            ];
            assert!(n.iter().zip(a).map(|(n, p)| n * p).sum::<f32>() > 0.0);
        }
        let model = pack.model("test[axis=x]").unwrap();
        assert_eq!(model.faces.len(), 12);
        let north = &model.faces[8];
        close(north.positions[0][0], 0.5);
        close(north.positions[0][2], -0.5);
        assert_eq!(pack.model("test[axis=y]").unwrap().faces.len(), 6);
    }

    #[test]
    fn element_rotation_rescale_and_block_x_rotation() {
        let image = png(1, 1);
        let data = zip(&[
            ("assets/minecraft/blockstates/turned.json", br#"{"variants":{"":{"model":"block/turned","x":90}}}"#),
            ("assets/minecraft/models/block/turned.json", br##"{"textures":{"all":"block/test"},"elements":[{"from":[0,0,0],"to":[16,16,16],"rotation":{"origin":[8,8,8],"axis":"y","angle":45,"rescale":true},"faces":{"north":{"texture":"#all"}}}]}"##),
            ("assets/minecraft/textures/block/test.png", &image),
        ]);
        let pack = ResourcePack::from_zip(&data).unwrap();
        let p = pack.model("turned").unwrap().faces[0].positions[0];
        close(p[0], -1.0);
        close(p[1], 0.0);
        close(p[2], -0.5);
    }

    #[test]
    fn missing_malformed_and_cycles_fall_back() {
        let image = png(1, 1);
        let data = zip(&[
            ("assets/minecraft/blockstates/parent_cycle.json", br#"{"variants":{"":{"model":"block/a"}}}"#),
            ("assets/minecraft/blockstates/texture_cycle.json", br#"{"variants":{"":{"model":"block/texture_cycle"}}}"#),
            ("assets/minecraft/blockstates/bad.json", b"not json"),
            ("assets/minecraft/blockstates/missing.json", br#"{"variants":{"":{"model":"block/missing"}}}"#),
            ("assets/minecraft/blockstates/missing_texture.json", br#"{"variants":{"":{"model":"block/missing_texture"}}}"#),
            ("assets/minecraft/models/block/a.json", br#"{"parent":"block/b"}"#),
            ("assets/minecraft/models/block/b.json", br#"{"parent":"block/a"}"#),
            ("assets/minecraft/models/block/texture_cycle.json", br##"{"textures":{"a":"#b","b":"#a"},"elements":[{"from":[0,0,0],"to":[16,16,16],"faces":{"north":{"texture":"#a"}}}]}"##),
            ("assets/minecraft/models/block/missing_texture.json", br#"{"elements":[{"from":[0,0,0],"to":[16,16,16],"faces":{"north":{"texture":"block/missing"}}}]}"#),
            ("assets/minecraft/textures/block/test.png", &image),
            ("assets/minecraft/textures/block/missing.png", b"not a PNG"),
        ]);
        let pack = ResourcePack::from_zip(&data).unwrap();
        for name in [
            "parent_cycle",
            "texture_cycle",
            "bad",
            "missing",
            "missing_texture",
            "absent",
            "../bad",
        ] {
            assert!(pack.model(name).is_none(), "{name}");
        }
        assert!(pack.texture("block/nope").is_none());
    }

    #[test]
    fn rejects_bad_zip_unsafe_paths_and_oversized_texture() {
        assert!(ResourcePack::from_zip(b"not a zip").is_err());
        for path in [
            "../escape",
            "assets/../escape",
            "/absolute",
            "C:/drive",
            "assets\\escape",
        ] {
            assert!(
                ResourcePack::from_zip(&zip(&[(path, b"bad")])).is_err(),
                "{path}"
            );
        }
        let image = png(1025, 1);
        assert!(ResourcePack::from_zip(&zip(&[(
            "assets/minecraft/textures/block/large.png",
            &image
        )]))
        .is_err());
        let mut damaged = zip(&[("readme.txt", b"contents")]);
        damaged.truncate(damaged.len() - 10);
        assert!(ResourcePack::from_zip(&damaged).is_err());

        let mut too_large = zip(&[("file", b"contents")]);
        let directory = too_large
            .windows(4)
            .position(|bytes| bytes == b"PK\x01\x02")
            .unwrap();
        too_large[directory + 24..directory + 28]
            .copy_from_slice(&((MAX_ENTRY as u32) + 1).to_le_bytes());
        assert!(
            matches!(ResourcePack::from_zip(&too_large), Err(message) if message.contains("16 MiB"))
        );
    }

    #[test]
    fn rejects_duplicate_entries_and_excess_directory_count() {
        let mut duplicate = zip(&[("a", b"first"), ("b", b"second")]);
        let headers: Vec<_> = duplicate
            .windows(4)
            .enumerate()
            .filter_map(|(i, bytes)| (bytes == b"PK\x01\x02").then_some(i))
            .collect();
        assert_eq!(headers.len(), 2);
        duplicate[headers[1] + 46] = b'a';
        assert!(ResourcePack::from_zip(&duplicate).is_err());

        let mut too_many = zip(&[]);
        let end = too_many.len() - 22;
        let count = (MAX_ENTRIES as u16 + 1).to_le_bytes();
        too_many[end + 8..end + 10].copy_from_slice(&count);
        too_many[end + 10..end + 12].copy_from_slice(&count);
        assert!(ResourcePack::from_zip(&too_many).is_err());
    }

    #[test]
    fn accepts_asset_archives_with_more_than_ten_thousand_entries() {
        let files: Vec<_> = (0..12_000)
            .map(|index| (format!("asset/{index}"), b"".as_slice()))
            .collect();
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data) in &files {
            writer
                .start_file(name, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(data).unwrap();
        }
        let bytes = writer.finish().unwrap().into_inner();

        assert!(ResourcePack::from_zip(&bytes).is_ok());
    }

    #[test]
    fn deterministic_variants_and_missing_textures() {
        let image = png(1, 1);
        let data = zip(&[
            ("assets/minecraft/blockstates/test.json", br#"{"variants":{"axis=z":{"model":"block/missing"},"axis=x":[{"model":"block/a"},{"model":"block/missing"}]}}"#),
            ("assets/minecraft/models/block/a.json", br##"{"elements":[{"from":[0,0,0],"to":[16,16,16],"faces":{"north":{"texture":"block/test"}}}]}"##),
            ("assets/minecraft/textures/block/test.png", &image),
        ]);
        let pack = ResourcePack::from_zip(&data).unwrap();
        assert_eq!(pack.model("test").unwrap().faces.len(), 1);
        assert!(pack.model("test[axis=z]").is_none());
        assert!(pack.model("test[axis=y]").is_none());
    }
}
