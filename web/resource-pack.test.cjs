const assert = require('node:assert/strict');
const test = require('node:test');
const { testing } = require('./resource-pack.js');

function storedZip(files) {
  const localRecords = [];
  const centralRecords = [];
  let localOffset = 0;
  for (const [path, content] of Object.entries(files)) {
    const name = Buffer.from(path);
    const data = Buffer.isBuffer(content) ? content : Buffer.from(content);
    const local = Buffer.alloc(30 + name.length + data.length);
    local.writeUInt32LE(0x04034b50, 0);
    local.writeUInt16LE(20, 4);
    local.writeUInt16LE(0, 6);
    local.writeUInt16LE(0, 8);
    local.writeUInt32LE(data.length, 18);
    local.writeUInt32LE(data.length, 22);
    local.writeUInt16LE(name.length, 26);
    name.copy(local, 30);
    data.copy(local, 30 + name.length);
    localRecords.push(local);

    const central = Buffer.alloc(46 + name.length);
    central.writeUInt32LE(0x02014b50, 0);
    central.writeUInt16LE(20, 4);
    central.writeUInt16LE(20, 6);
    central.writeUInt16LE(0, 8);
    central.writeUInt16LE(0, 10);
    central.writeUInt32LE(data.length, 20);
    central.writeUInt32LE(data.length, 24);
    central.writeUInt16LE(name.length, 28);
    central.writeUInt32LE(localOffset, 42);
    name.copy(central, 46);
    centralRecords.push(central);
    localOffset += local.length;
  }
  const centralSize = centralRecords.reduce((sum, record) => sum + record.length, 0);
  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0);
  eocd.writeUInt16LE(centralRecords.length, 8);
  eocd.writeUInt16LE(centralRecords.length, 10);
  eocd.writeUInt32LE(centralSize, 12);
  eocd.writeUInt32LE(localOffset, 16);
  return Buffer.concat([...localRecords, ...centralRecords, eocd]);
}

function packFiles(texture = 'demo:block/texture') {
  return {
    'folder/pack.mcmeta': JSON.stringify({ pack: { pack_format: 15, description: 'fixture' } }),
    'folder/assets/minecraft/blockstates/custom.json': JSON.stringify({
      variants: { '': { model: 'demo:block/child' }, 'axis=x': { model: 'demo:block/not-selected' } },
    }),
    'folder/assets/demo/models/block/child.json': JSON.stringify({
      parent: 'demo:block/base',
      textures: { all: texture },
    }),
    'folder/assets/demo/models/block/base.json': JSON.stringify({
      textures: { all: 'demo:block/parent_texture' },
      elements: [{
        from: [0, 0, 0], to: [8, 16, 16],
        faces: {
          east: { texture: '#all', uv: [0, 0, 16, 16] },
          west: { texture: '#all' },
        },
      }],
    }),
    [`folder/assets/demo/textures/block/${texture.split(':').pop().split('/').pop()}.png`]: Buffer.from('fake png'),
  };
}

function createBrowserStubs(t) {
  const oldDocument = global.document;
  const oldCreateImageBitmap = global.createImageBitmap;
  global.document = {
    createElement() {
      return { getContext: () => ({ drawImage() {} }) };
    },
  };
  global.createImageBitmap = async () => ({ width: 16, height: 16, close() {} });
  t.after(() => {
    if (oldDocument === undefined) delete global.document;
    else global.document = oldDocument;
    if (oldCreateImageBitmap === undefined) delete global.createImageBitmap;
    else global.createImageBitmap = oldCreateImageBitmap;
  });
}

test('ZIP reader rejects malformed paths and reads stored entries', async () => {
  const zip = new Uint8Array(storedZip({ 'folder/data.txt': 'ok', '../outside.txt': 'ignored' }));
  const archive = new testing.ZipArchive(zip);
  assert.equal(new TextDecoder().decode(await archive.read('folder/data.txt')), 'ok');
  assert.equal(await archive.read('../outside.txt'), null);
  assert.throws(() => new testing.ZipArchive(new Uint8Array([1, 2, 3])), /ZIP archive/);
});

test('models inherit textures and partial elements, and variants choose the default', async t => {
  createBrowserStubs(t);
  const archive = new testing.ZipArchive(new Uint8Array(storedZip(packFiles())));
  const pack = new testing.ResourcePack(archive);
  const model = await pack.model('demo:block/child');
  assert.equal(model.textures.all, 'demo:block/texture');
  assert.equal(model.elements.length, 1);
  assert.equal(testing.stateApplies(await archive.json('folder/assets/minecraft/blockstates/custom.json'))[0].model, 'demo:block/child');

  const scene = await pack.buildScene([{ block: 'minecraft:custom', pos: [4, 5, 6], color: [10, 20, 30] }]);
  assert.equal(scene.texturedBlocks, 1);
  assert.equal(scene.fallbackBlocks, 0);
  assert.equal(scene.models[0].vertexCount, 12);
  assert.equal(scene.positions[0], 4);
  const xs = Array.from(scene.vertices).filter((_, index) => index % 6 === 0);
  assert.equal(Math.min(...xs), -0.5);
  assert.equal(Math.max(...xs), 0);
  pack.dispose();
});

test('face UVs and block/model rotations preserve expected partial bounds', () => {
  assert.deepEqual(testing.defaultFaceUv('up', [0, 0, 0], [8, 16, 16]), [0, 0, 8, 16]);
  assert.deepEqual(testing.rotateBlockPoint([0, 8, 8], { x: 0, y: 90 }), [8, 8, 16]);
  const turned = testing.rotateElementPoint([8, 8, 0], { axis: 'y', angle: 45 });
  const diagonal = 8 - 8 * Math.SQRT1_2;
  assert.ok(Math.abs(turned[0] - diagonal) < 1e-8);
  assert.ok(Math.abs(turned[2] - diagonal) < 1e-8);
  assert.equal(testing.validElementRotation({ axis: 'y', angle: 45 }), true);
  assert.equal(testing.validElementRotation({ axis: 'y', angle: 90 }), false);
  const rotatedFace = testing.modelFaces({
    namespace: 'minecraft',
    textures: { side: 'minecraft:block/stone' },
    elements: [{ from: [0, 0, 0], to: [16, 16, 16], faces: {
      north: { texture: '#side', uv: [0, 0, 8, 16], rotation: 90 },
    } }],
  }, { x: 0, y: 0 });
  assert.deepEqual(rotatedFace[0].vertices[0].uv, [8, 16]);
  assert.equal(testing.modelFaces({
    namespace: 'minecraft',
    textures: { side: 'minecraft:block/stone' },
    elements: [{ from: [0, 0, 0], to: [16, 16, 16], faces: {
      north: { texture: '#side', rotation: 45 },
    } }],
  }, { x: 0, y: 0 }), null);
});

test('missing models fall back and replacement packs do not share model caches', async t => {
  createBrowserStubs(t);
  const missing = new testing.ResourcePack(new testing.ZipArchive(new Uint8Array(storedZip({
    'assets/minecraft/blockstates/custom.json': JSON.stringify({ variants: { '': { model: 'demo:block/absent' } } }),
  }))));
  const fallback = await missing.buildScene([{ block: 'minecraft:custom', pos: [0, 0, 0], color: [1, 2, 3] }]);
  assert.equal(fallback.fallbackBlocks, 1);
  assert.equal(fallback.models.length, 0);

  const missingTexture = new testing.ResourcePack(new testing.ZipArchive(new Uint8Array(storedZip({
    'assets/minecraft/blockstates/custom.json': JSON.stringify({ variants: { '': { model: 'demo:block/no_texture' } } }),
    'assets/demo/models/block/no_texture.json': JSON.stringify({
      textures: { all: 'demo:block/not_present' },
      elements: [{ from: [0, 0, 0], to: [16, 16, 16], faces: { east: { texture: '#all' } } }],
    }),
  }))));
  const textureFallback = await missingTexture.buildScene([
    { block: 'minecraft:custom', pos: [0, 0, 0], color: [1, 2, 3] },
  ]);
  assert.equal(textureFallback.fallbackBlocks, 1);
  assert.equal(textureFallback.models.length, 0);

  const first = new testing.ResourcePack(new testing.ZipArchive(new Uint8Array(storedZip(packFiles('demo:block/first')))));
  const second = new testing.ResourcePack(new testing.ZipArchive(new Uint8Array(storedZip(packFiles('demo:block/second')))));
  const [firstScene, secondScene] = await Promise.all([
    first.buildScene([{ block: 'minecraft:custom', pos: [0, 0, 0], color: [0, 0, 0] }]),
    second.buildScene([{ block: 'minecraft:custom', pos: [0, 0, 0], color: [0, 0, 0] }]),
  ]);
  assert.equal(firstScene.texturedBlocks, 1);
  assert.equal(secondScene.texturedBlocks, 1);
  assert.notEqual(first.textureCache, second.textureCache);
  missing.dispose();
  missingTexture.dispose();
  first.dispose();
  second.dispose();
});