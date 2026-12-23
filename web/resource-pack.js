(function (root) {
  'use strict';

  const MAX_ARCHIVE_BYTES = 64 * 1024 * 1024;
  const MAX_UNCOMPRESSED_BYTES = 128 * 1024 * 1024;
  const MAX_ENTRY_BYTES = 16 * 1024 * 1024;
  const MAX_ENTRIES = 10000;
  const MAX_TEXTURES = 512;
  const MAX_TEXTURE_SIZE = 1024;
  const MAX_ATLAS_SIZE = 4096;
  const TRIANGLE_CORNERS = [0, 1, 2, 0, 2, 3];
  const FACE_SHADE = { down: 0.5, up: 1, north: 0.68, south: 0.82, west: 0.5, east: 1 };

  function zipEntries(source) {
    if (source.byteLength > MAX_ARCHIVE_BYTES) throw new Error('Resource pack ZIP exceeds 64 MiB.');
    const view = new DataView(source.buffer, source.byteOffset, source.byteLength);
    const firstEocd = Math.max(0, source.byteLength - 22 - 65535);
    let eocd = -1;
    for (let offset = source.byteLength - 22; offset >= firstEocd; offset--) {
      if (view.getUint32(offset, true) === 0x06054b50) {
        eocd = offset;
        break;
      }
    }
    if (eocd < 0) throw new Error('The selected file is not a supported ZIP archive.');
    if (view.getUint16(eocd + 4, true) !== 0 || view.getUint16(eocd + 6, true) !== 0) {
      throw new Error('Multi-disk ZIP archives are not supported.');
    }
    const entryCount = view.getUint16(eocd + 10, true);
    const centralSize = view.getUint32(eocd + 12, true);
    const centralOffset = view.getUint32(eocd + 16, true);
    if (entryCount === 0xffff || centralSize === 0xffffffff || centralOffset === 0xffffffff) {
      throw new Error('ZIP64 resource packs are not supported.');
    }
    if (entryCount > MAX_ENTRIES || centralOffset + centralSize > eocd) {
      throw new Error('The ZIP directory is invalid or contains too many files.');
    }

    const entries = new Map();
    let offset = centralOffset;
    let totalSize = 0;
    const decoder = new TextDecoder('utf-8', { fatal: true });
    for (let index = 0; index < entryCount; index++) {
      if (offset + 46 > source.byteLength || view.getUint32(offset, true) !== 0x02014b50) {
        throw new Error('The ZIP central directory is malformed.');
      }
      const flags = view.getUint16(offset + 8, true);
      const compression = view.getUint16(offset + 10, true);
      const compressedSize = view.getUint32(offset + 20, true);
      const uncompressedSize = view.getUint32(offset + 24, true);
      const nameLength = view.getUint16(offset + 28, true);
      const extraLength = view.getUint16(offset + 30, true);
      const commentLength = view.getUint16(offset + 32, true);
      const localOffset = view.getUint32(offset + 42, true);
      const next = offset + 46 + nameLength + extraLength + commentLength;
      if (next > source.byteLength) throw new Error('The ZIP central directory is truncated.');
      if (flags & 1) throw new Error('Encrypted ZIP entries are not supported.');
      if (compression !== 0 && compression !== 8) {
        throw new Error('Resource pack entries must use stored or deflate compression.');
      }
      if (uncompressedSize > MAX_ENTRY_BYTES || compressedSize > MAX_ARCHIVE_BYTES) {
        throw new Error('A resource pack file exceeds the 16 MiB per-file limit.');
      }
      totalSize += uncompressedSize;
      if (totalSize > MAX_UNCOMPRESSED_BYTES) {
        throw new Error('Resource pack expands beyond the 128 MiB safety limit.');
      }
      const name = decoder.decode(source.subarray(offset + 46, offset + 46 + nameLength));
      const normalized = normalizeZipPath(name);
      if (normalized && !name.endsWith('/')) {
        entries.set(normalized, { compression, compressedSize, uncompressedSize, localOffset });
      }
      offset = next;
    }
    return entries;
  }

  function normalizeZipPath(path) {
    const normalized = path.replace(/\\/g, '/').replace(/^\.\//, '');
    if (!normalized || normalized.startsWith('/') || normalized.split('/').some(part => part === '..')) return null;
    return normalized;
  }

  class ZipArchive {
    constructor(source) {
      this.source = source;
      this.entries = zipEntries(source);
      this.cache = new Map();
      this.inflatedBytes = 0;
    }

    has(path) {
      return this.entries.has(path);
    }

    async read(path) {
      if (this.cache.has(path)) return this.cache.get(path);
      const entry = this.entries.get(path);
      if (!entry) return null;
      const view = new DataView(this.source.buffer, this.source.byteOffset, this.source.byteLength);
      const offset = entry.localOffset;
      if (offset + 30 > this.source.byteLength || view.getUint32(offset, true) !== 0x04034b50) {
        throw new Error(`ZIP entry ${path} has an invalid local header.`);
      }
      const nameLength = view.getUint16(offset + 26, true);
      const extraLength = view.getUint16(offset + 28, true);
      const start = offset + 30 + nameLength + extraLength;
      const end = start + entry.compressedSize;
      if (end > this.source.byteLength) throw new Error(`ZIP entry ${path} is truncated.`);
      const compressed = this.source.subarray(start, end);
      let bytes;
      if (entry.compression === 0) {
        bytes = compressed.slice();
      } else {
        if (typeof DecompressionStream !== 'function') {
          throw new Error('This browser cannot decompress ZIP files; use a current Chromium, Firefox, or Safari release.');
        }
        try {
          const stream = new Blob([compressed]).stream().pipeThrough(new DecompressionStream('deflate-raw'));
          const reader = stream.getReader();
          const chunks = [];
          let length = 0;
          while (true) {
            const { done, value } = await reader.read();
            if (done) break;
            length += value.byteLength;
            if (length > entry.uncompressedSize || length > MAX_ENTRY_BYTES) {
              await reader.cancel();
              throw new Error('expanded data exceeds its declared size');
            }
            chunks.push(value);
          }
          bytes = new Uint8Array(length);
          let cursor = 0;
          for (const chunk of chunks) {
            bytes.set(chunk, cursor);
            cursor += chunk.byteLength;
          }
        } catch (error) {
          throw new Error(`Could not decompress ${path}: ${error.message || error}`);
        }
      }
      if (bytes.byteLength !== entry.uncompressedSize || bytes.byteLength > MAX_ENTRY_BYTES) {
        throw new Error(`ZIP entry ${path} has an invalid expanded size.`);
      }
      this.inflatedBytes += bytes.byteLength;
      if (this.inflatedBytes > MAX_UNCOMPRESSED_BYTES) {
        throw new Error('Resource pack expands beyond the 128 MiB safety limit.');
      }
      this.cache.set(path, bytes);
      return bytes;
    }

    async json(path) {
      const bytes = await this.read(path);
      if (!bytes) return null;
      try {
        return JSON.parse(new TextDecoder().decode(bytes));
      } catch (_) {
        return null;
      }
    }
  }

  function resourceLocation(value, defaultNamespace = 'minecraft') {
    if (typeof value !== 'string') return null;
    const split = value.indexOf(':');
    const namespace = split < 0 ? defaultNamespace : value.slice(0, split);
    const path = split < 0 ? value : value.slice(split + 1);
    if (!/^[a-z0-9_.-]+$/.test(namespace) || !/^[a-z0-9_./-]+$/.test(path)) return null;
    if (!path || path.startsWith('/') || path.split('/').some(part => part === '..')) return null;
    return { namespace, path, id: `${namespace}:${path}` };
  }

  function cubeParent(textureKeys) {
    const faces = {};
    for (const [direction, key] of Object.entries(textureKeys)) faces[direction] = { texture: `#${key}` };
    return {
      textures: {},
      elements: [{ from: [0, 0, 0], to: [16, 16, 16], faces }],
    };
  }

  function builtInParent(id) {
    const parents = {
      'minecraft:block/cube_all': cubeParent({ down: 'all', up: 'all', north: 'all', south: 'all', west: 'all', east: 'all' }),
      'minecraft:block/cube': cubeParent({ down: 'down', up: 'up', north: 'north', south: 'south', west: 'west', east: 'east' }),
      'minecraft:block/cube_column': cubeParent({ down: 'end', up: 'end', north: 'side', south: 'side', west: 'side', east: 'side' }),
      'minecraft:block/cube_bottom_top': cubeParent({ down: 'bottom', up: 'top', north: 'side', south: 'side', west: 'side', east: 'side' }),
      'minecraft:block/cube_top': cubeParent({ down: 'side', up: 'top', north: 'side', south: 'side', west: 'side', east: 'side' }),
    };
    return parents[id] || null;
  }

  function stateApplies(blockState) {
    if (!blockState || typeof blockState !== 'object') return [];
    if (blockState.variants && typeof blockState.variants === 'object') {
      const variants = blockState.variants;
      const key = Object.prototype.hasOwnProperty.call(variants, '') ? '' : Object.keys(variants)[0];
      const selected = key === undefined ? null : variants[key];
      const apply = Array.isArray(selected) ? selected[0] : selected;
      return apply && typeof apply === 'object' ? [apply] : [];
    }
    if (Array.isArray(blockState.multipart)) {
      return blockState.multipart
        .map(part => part && part.apply)
        .flatMap(apply => Array.isArray(apply) ? apply.slice(0, 1) : apply ? [apply] : [])
        .filter(apply => typeof apply === 'object');
    }
    return [];
  }

  function defaultFaceUv(direction, from, to) {
    const [x1, y1, z1] = from;
    const [x2, y2, z2] = to;
    const rects = {
      down: [x1, 16 - z2, x2, 16 - z1],
      up: [x1, z1, x2, z2],
      north: [16 - x2, 16 - y2, 16 - x1, 16 - y1],
      south: [x1, 16 - y2, x2, 16 - y1],
      west: [z1, 16 - y2, z2, 16 - y1],
      east: [16 - z2, 16 - y2, 16 - z1, 16 - y1],
    };
    return rects[direction] || [0, 0, 16, 16];
  }

  function faceCorners(direction, from, to) {
    const [x1, y1, z1] = from;
    const [x2, y2, z2] = to;
    return {
      down: [[x1, y1, z2], [x1, y1, z1], [x2, y1, z1], [x2, y1, z2]],
      up: [[x1, y2, z1], [x1, y2, z2], [x2, y2, z2], [x2, y2, z1]],
      north: [[x1, y1, z1], [x1, y2, z1], [x2, y2, z1], [x2, y1, z1]],
      south: [[x2, y1, z2], [x2, y2, z2], [x1, y2, z2], [x1, y1, z2]],
      west: [[x1, y1, z2], [x1, y2, z2], [x1, y2, z1], [x1, y1, z1]],
      east: [[x2, y1, z1], [x2, y2, z1], [x2, y2, z2], [x2, y1, z2]],
    }[direction];
  }

  function rotateVector(point, axis, degrees) {
    const angle = degrees * Math.PI / 180;
    const cosine = Math.cos(angle);
    const sine = Math.sin(angle);
    const [x, y, z] = point;
    if (axis === 'x') return [x, y * cosine - z * sine, y * sine + z * cosine];
    if (axis === 'y') return [x * cosine + z * sine, y, -x * sine + z * cosine];
    return [x * cosine - y * sine, x * sine + y * cosine, z];
  }

  function rotateElementPoint(point, rotation) {
    if (!rotation || !['x', 'y', 'z'].includes(rotation.axis) || !Number.isFinite(rotation.angle)) return point;
    const origin = Array.isArray(rotation.origin) && rotation.origin.length === 3 ? rotation.origin : [8, 8, 8];
    const offset = point.map((value, index) => value - origin[index]);
    const rotated = rotateVector(offset, rotation.axis, rotation.angle);
    if (rotation.rescale) {
      const factor = 1 / Math.max(0.01, Math.abs(Math.cos(rotation.angle * Math.PI / 180)));
      if (rotation.axis === 'x') { rotated[1] *= factor; rotated[2] *= factor; }
      if (rotation.axis === 'y') { rotated[0] *= factor; rotated[2] *= factor; }
      if (rotation.axis === 'z') { rotated[0] *= factor; rotated[1] *= factor; }
    }
    return rotated.map((value, index) => value + origin[index]);
  }

  function validElementRotation(rotation) {
    if (!rotation) return true;
    if (!['x', 'y', 'z'].includes(rotation.axis) || !Number.isFinite(rotation.angle)
      || Math.abs(rotation.angle) > 45) return false;
    if (rotation.origin !== undefined
      && (!Array.isArray(rotation.origin) || rotation.origin.length !== 3
        || rotation.origin.some(value => !Number.isFinite(value)))) return false;
    return rotation.rescale === undefined || typeof rotation.rescale === 'boolean';
  }

  function rotateBlockPoint(point, action) {
    let rotated = point;
    const x = Number.isFinite(action.x) ? action.x : 0;
    const y = Number.isFinite(action.y) ? action.y : 0;
    if (![0, 90, 180, 270].includes(x) || ![0, 90, 180, 270].includes(y)) return null;
    rotated = rotateVector(rotated.map(value => value - 8), 'x', x).map(value => value + 8);
    return rotateVector(rotated.map(value => value - 8), 'y', y).map(value => value + 8);
  }

  function shadeForNormal(normal) {
    const axis = normal
      .map(value => Math.abs(value))
      .reduce((best, value, index, values) => value > values[best] ? index : best, 0);
    const sign = normal[axis] >= 0 ? 1 : -1;
    if (axis === 1) return sign > 0 ? FACE_SHADE.up : FACE_SHADE.down;
    if (axis === 0) return sign > 0 ? FACE_SHADE.east : FACE_SHADE.west;
    return sign > 0 ? FACE_SHADE.south : FACE_SHADE.north;
  }

  function textureId(value, textures, namespace) {
    let current = value;
    const seen = new Set();
    for (let depth = 0; depth < 32; depth++) {
      if (typeof current !== 'string') return null;
      if (!current.startsWith('#')) return resourceLocation(current, namespace)?.id || null;
      const key = current.slice(1);
      if (seen.has(key) || !Object.prototype.hasOwnProperty.call(textures, key)) return null;
      seen.add(key);
      current = textures[key];
    }
    return null;
  }

  function makeFaceDescriptor(direction, element, face, model, action) {
    const from = element.from;
    const to = element.to;
    if (!Array.isArray(from) || !Array.isArray(to) || from.length !== 3 || to.length !== 3) return null;
    if (from.some(value => !Number.isFinite(value) || value < -16 || value > 32)
      || to.some(value => !Number.isFinite(value) || value < -16 || value > 32)) return null;
    if (from.some((value, index) => value > to[index])) return null;
    const texture = textureId(face.texture, model.textures, model.namespace);
    if (!texture) return null;
    const corners = faceCorners(direction, from, to);
    const faceRotation = face.rotation === undefined ? 0 : face.rotation;
    if (![0, 90, 180, 270].includes(faceRotation)) return null;
    const uv = Array.isArray(face.uv) && face.uv.length === 4 && face.uv.every(Number.isFinite)
      ? face.uv
      : defaultFaceUv(direction, from, to);
    const uvCorners = [[uv[0], uv[3]], [uv[0], uv[1]], [uv[2], uv[1]], [uv[2], uv[3]]];
    const rotation = faceRotation / 90;
    const elementRotation = element.rotation;
    const positions = corners.map(point => {
      const elementPoint = rotateElementPoint(point, elementRotation);
      const blockPoint = rotateBlockPoint(elementPoint, action);
      return blockPoint && blockPoint.map(value => value / 16 - 0.5);
    });
    if (positions.some(point => !point)) return null;
    const baseNormal = {
      down: [0, -1, 0], up: [0, 1, 0], north: [0, 0, -1],
      south: [0, 0, 1], west: [-1, 0, 0], east: [1, 0, 0],
    }[direction];
    let normal = elementRotation && elementRotation.axis
      ? rotateVector(baseNormal, elementRotation.axis, elementRotation.angle || 0)
      : baseNormal;
    normal = rotateVector(normal, 'x', Number.isFinite(action.x) ? action.x : 0);
    normal = rotateVector(normal, 'y', Number.isFinite(action.y) ? action.y : 0);
    const shade = shadeForNormal(normal);
    return {
      texture,
      vertices: TRIANGLE_CORNERS.map(index => ({
        pos: positions[index],
        uv: uvCorners[(index - rotation + 4) % 4],
        shade,
      })),
    };
  }

  function modelFaces(model, action) {
    if (!model || !Array.isArray(model.elements)) return null;
    const faces = [];
    for (const element of model.elements) {
      if (!element || !Array.isArray(element.from) || !Array.isArray(element.to)
        || !element.faces || typeof element.faces !== 'object') continue;
      if (!validElementRotation(element.rotation)) return null;
      for (const [direction, face] of Object.entries(element.faces)) {
        if (!face || !face.texture || !faceCorners(direction, element.from, element.to)) continue;
        const descriptor = makeFaceDescriptor(direction, element, face, model, action);
        if (!descriptor) return null;
        faces.push(descriptor);
      }
    }
    return faces.length ? faces : null;
  }

  function textureAssetCandidates(id) {
    const location = resourceLocation(id);
    if (!location) return [];
    const paths = [`assets/${location.namespace}/textures/${location.path}.png`];
    if (location.path.startsWith('block/')) {
      paths.push(`assets/${location.namespace}/textures/blocks/${location.path.slice(6)}.png`);
    }
    return paths;
  }

  function normalizedUv(value) {
    return Math.max(0, Math.min(1, value / 16));
  }

  class ResourcePack {
    constructor(archive) {
      this.archive = archive;
      this.modelCache = new Map();
      this.textureCache = new Map();
      this.rootPrefix = '';
      if (![...archive.entries.keys()].some(path => path.startsWith('assets/'))) {
        const roots = new Set();
        for (const path of archive.entries.keys()) {
          const assets = path.indexOf('/assets/');
          if (assets > 0) roots.add(path.slice(0, assets + 1));
        }
        if (roots.size === 1) this.rootPrefix = [...roots][0];
      }
    }

    dispose() {
      for (const texture of this.textureCache.values()) {
        Promise.resolve(texture).then(bitmap => bitmap.close()).catch(() => {});
      }
      this.textureCache.clear();
      this.modelCache.clear();
    }

    async texturePath(id) {
      for (const path of textureAssetCandidates(id)) {
        const archivePath = `${this.rootPrefix}${path}`;
        if (this.archive.has(archivePath)) return archivePath;
      }
      return null;
    }

    async texture(path) {
      if (this.textureCache.has(path)) return this.textureCache.get(path);
      const task = (async () => {
        const bytes = await this.archive.read(path);
        if (!bytes) throw new Error(`Missing texture ${path}.`);
        const bitmap = await createImageBitmap(new Blob([bytes], { type: 'image/png' }));
        if (bitmap.width > MAX_TEXTURE_SIZE || bitmap.height > MAX_TEXTURE_SIZE
          || bitmap.width * bitmap.height > 1024 * 1024) {
          bitmap.close();
          throw new Error(`Texture ${path} exceeds the 1024-pixel texture limit.`);
        }
        return bitmap;
      })();
      this.textureCache.set(path, task);
      return task;
    }

    async model(id, stack = []) {
      const location = resourceLocation(id);
      if (!location) return null;
      if (stack.includes(location.id)) return null;
      if (!stack.length && this.modelCache.has(location.id)) return this.modelCache.get(location.id);
      const path = `${this.rootPrefix}assets/${location.namespace}/models/${location.path}.json`;
      let source = await this.archive.json(path);
      if (!source) source = builtInParent(location.id);
      if (!source || typeof source !== 'object') return null;
      const parentId = source.parent ? resourceLocation(source.parent, location.namespace)?.id : null;
      const parent = parentId ? await this.model(parentId, [...stack, location.id]) : null;
      const model = {
        namespace: location.namespace,
        textures: { ...(parent?.textures || {}), ...(source.textures || {}) },
        elements: Array.isArray(source.elements) ? source.elements : parent?.elements || null,
      };
      if (!stack.length) this.modelCache.set(location.id, model);
      return model;
    }

    async blockFaces(block) {
      const location = resourceLocation(block);
      if (!location) return null;
      const statePath = `${this.rootPrefix}assets/${location.namespace}/blockstates/${location.path}.json`;
      const state = await this.archive.json(statePath);
      const applies = stateApplies(state);
      const selected = applies.length ? applies : [{ model: `${location.namespace}:block/${location.path}` }];
      const faces = [];
      for (const action of selected) {
        const modelId = resourceLocation(action.model, location.namespace)?.id;
        if (!modelId) return null;
        const model = await this.model(modelId);
        const part = modelFaces(model, action);
        if (!part) return null;
        faces.push(...part);
      }
      return faces.length ? faces : null;
    }

    async buildScene(voxels, maxAtlasSize = MAX_ATLAS_SIZE) {
      const built = new Map();
      const instancesByBlock = new Map();
      const textureBitmaps = new Map();
      const fallbacks = [];
      let texturedBlocks = 0;
      let missingAssets = 0;
      for (const voxel of voxels) {
        let geometry = built.get(voxel.block);
        if (geometry === undefined) {
          try {
            const faces = await this.blockFaces(voxel.block);
            if (!faces || faces.length > 20000) throw new Error('Model is missing or too complex.');
            for (const face of faces) {
              const path = await this.texturePath(face.texture);
              if (!path) throw new Error(`Missing texture ${face.texture}.`);
              face.texturePath = path;
              if (!textureBitmaps.has(path)) {
                if (textureBitmaps.size >= MAX_TEXTURES) {
                  throw new Error('This resource pack uses more than 512 textures in the current build.');
                }
                textureBitmaps.set(path, await this.texture(path));
              }
            }
            geometry = faces;
          } catch (_) {
            geometry = null;
            missingAssets++;
          }
          built.set(voxel.block, geometry);
        }
        if (geometry) {
          const instances = instancesByBlock.get(voxel.block) || [];
          instances.push(voxel.pos);
          instancesByBlock.set(voxel.block, instances);
        } else {
          fallbacks.push(voxel);
        }
      }

      if (textureBitmaps.size > MAX_TEXTURES) {
        throw new Error('This resource pack uses more than 512 textures in the current build.');
      }
      const atlas = createAtlas(textureBitmaps, Math.min(MAX_ATLAS_SIZE, maxAtlasSize));
      const vertices = [];
      const positions = [];
      const models = [];
      for (const [block, faces] of built) {
        if (!faces) continue;
        const vertexStart = vertices.length / 6;
        for (const face of faces) {
          const region = atlas.regions.get(face.texturePath);
          const bitmap = textureBitmaps.get(face.texturePath);
          for (const vertex of face.vertices) {
            const u = normalizedUv(vertex.uv[0]);
            const v = normalizedUv(vertex.uv[1]);
            vertices.push(
              vertex.pos[0], vertex.pos[1], vertex.pos[2],
              vertex.shade,
              (region.x + u * bitmap.width) / atlas.canvas.width,
              (region.y + v * bitmap.height) / atlas.canvas.height,
            );
          }
        }
        const instances = instancesByBlock.get(block) || [];
        const instanceStart = positions.length / 3;
        for (const position of instances) positions.push(...position);
        models.push({
          block,
          vertexStart,
          vertexCount: vertices.length / 6 - vertexStart,
          instanceStart,
          instanceCount: instances.length,
        });
        texturedBlocks += instances.length;
      }
      const fallbackData = new Float32Array(fallbacks.length * 6);
      fallbacks.forEach((voxel, index) => {
        const offset = index * 6;
        fallbackData[offset] = voxel.pos[0];
        fallbackData[offset + 1] = voxel.pos[1];
        fallbackData[offset + 2] = voxel.pos[2];
        fallbackData[offset + 3] = voxel.color[0] / 255;
        fallbackData[offset + 4] = voxel.color[1] / 255;
        fallbackData[offset + 5] = voxel.color[2] / 255;
      });
      return {
        vertices: new Float32Array(vertices),
        positions: new Float32Array(positions),
        models,
        fallback: fallbackData,
        atlas: atlas.canvas,
        texturedBlocks,
        fallbackBlocks: fallbacks.length,
        missingAssets,
      };
    }
  }

  function createAtlas(bitmaps, maxSize) {
    const canvas = document.createElement('canvas');
    if (!bitmaps.size) {
      canvas.width = canvas.height = 1;
      return { canvas, regions: new Map() };
    }
    const width = 2048;
    let x = 1;
    let y = 1;
    let rowHeight = 0;
    const regions = new Map();
    const placements = [];
    for (const [path, bitmap] of bitmaps) {
      const packedWidth = bitmap.width + 2;
      const packedHeight = bitmap.height + 2;
      if (x + packedWidth > width) {
        x = 1;
        y += rowHeight + 1;
        rowHeight = 0;
      }
      if (y + packedHeight > maxSize) throw new Error(`The resource-pack texture atlas exceeds ${maxSize} pixels.`);
      regions.set(path, { x: x + 1, y: y + 1 });
      placements.push({ bitmap, x, y });
      x += packedWidth + 1;
      rowHeight = Math.max(rowHeight, packedHeight);
    }
    canvas.width = width;
    canvas.height = Math.min(maxSize, y + rowHeight + 1);
    const context = canvas.getContext('2d', { alpha: true });
    for (const { bitmap, x: left, y: top } of placements) {
      context.drawImage(bitmap, left + 1, top + 1);
      context.drawImage(bitmap, 0, 0, bitmap.width, 1, left + 1, top, bitmap.width, 1);
      context.drawImage(bitmap, 0, bitmap.height - 1, bitmap.width, 1, left + 1, top + bitmap.height + 1, bitmap.width, 1);
      context.drawImage(bitmap, 0, 0, 1, bitmap.height, left, top + 1, 1, bitmap.height);
      context.drawImage(bitmap, bitmap.width - 1, 0, 1, bitmap.height, left + bitmap.width + 1, top + 1, 1, bitmap.height);
      context.drawImage(bitmap, 0, 0, 1, 1, left, top, 1, 1);
      context.drawImage(bitmap, bitmap.width - 1, 0, 1, 1, left + bitmap.width + 1, top, 1, 1);
      context.drawImage(bitmap, 0, bitmap.height - 1, 1, 1, left, top + bitmap.height + 1, 1, 1);
      context.drawImage(bitmap, bitmap.width - 1, bitmap.height - 1, 1, 1, left + bitmap.width + 1, top + bitmap.height + 1, 1, 1);
    }
    return { canvas, regions };
  }

  async function load(input) {
    let bytes;
    if (input instanceof ArrayBuffer) bytes = new Uint8Array(input);
    else if (ArrayBuffer.isView(input)) bytes = new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
    else if (input && typeof input.arrayBuffer === 'function') {
      if (Number.isFinite(input.size) && input.size > MAX_ARCHIVE_BYTES) {
        throw new Error('Resource pack ZIP exceeds 64 MiB.');
      }
      bytes = new Uint8Array(await input.arrayBuffer());
    }
    else throw new Error('Choose a resource-pack ZIP file.');
    return new ResourcePack(new ZipArchive(bytes));
  }

  root.MinecraftResourcePack = {
    load,
    testing: {
      ResourcePack,
      ZipArchive,
      defaultFaceUv,
      faceCorners,
      modelFaces,
      resourceLocation,
      rotateBlockPoint,
      rotateElementPoint,
      stateApplies,
      zipEntries,
      validElementRotation,
    },
  };
  if (typeof module !== 'undefined') module.exports = root.MinecraftResourcePack;
})(globalThis);