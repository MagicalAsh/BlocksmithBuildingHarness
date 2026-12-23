(() => {
  const form = document.querySelector('#prompt-form');
  const promptBox = document.querySelector('#prompt');
  const sendButton = document.querySelector('#send');
  const sendLabel = sendButton.querySelector('span');
  const promptHint = document.querySelector('#prompt-hint');
  const formError = document.querySelector('#form-error');
  const eventsBox = document.querySelector('#events');
  const connection = document.querySelector('#connection');
  const phasePill = document.querySelector('#phase');
  const blockCount = document.querySelector('#block-count');
  const download = document.querySelector('#download');
  const renderCanvas = document.querySelector('#render');
  const renderMessage = document.querySelector('#render-message');
  const renderError = document.querySelector('#render-error');
  const renderStatus = document.querySelector('#render-status');
  const renderIndicator = document.querySelector('.render-indicator');
  const viewport = document.querySelector('#viewport');
  const gl = renderCanvas.getContext('webgl2', { alpha: false, antialias: true, powerPreference: 'high-performance' });

  const view = { target: [0, 5, 0], yaw: 44, pitch: -32, distance: 34 };
  let latestRevision = -1;
  let latestEventIds = '';
  let pollBusy = false;
  let sceneBusy = false;
  let scenePending = false;
  let sceneRetryTimer = 0;
  let sceneRevision = -1;
  let rendererReady = false;
  let framePending = false;
  let instanceBuffer = null;
  let instanceCount = 0;
  let viewProjectionLocation = null;
  let drag = null;

  function setRenderError(message) {
    renderError.textContent = message;
    renderError.classList.add('visible');
    renderStatus.textContent = 'Renderer unavailable';
    renderIndicator.classList.remove('busy');
    renderIndicator.classList.add('error');
  }

  function clearRenderError() {
    renderError.classList.remove('visible');
    renderIndicator.classList.remove('error');
  }

  function compileShader(type, source) {
    const shader = gl.createShader(type);
    gl.shaderSource(shader, source);
    gl.compileShader(shader);
    if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
      const message = gl.getShaderInfoLog(shader) || 'Unknown shader compilation error';
      gl.deleteShader(shader);
      throw new Error(message);
    }
    return shader;
  }

  function initializeRenderer() {
    if (!gl) throw new Error('This browser does not support WebGL 2.');
    const vertexSource = `#version 300 es
      in vec4 aCube;
      in vec3 aOffset;
      in vec3 aColor;
      uniform mat4 uViewProjection;
      out vec3 vColor;
      void main() {
        gl_Position = uViewProjection * vec4(aCube.xyz + aOffset, 1.0);
        vColor = aColor * aCube.w;
      }`;
    const fragmentSource = `#version 300 es
      precision highp float;
      in vec3 vColor;
      out vec4 outColor;
      void main() { outColor = vec4(vColor, 1.0); }`;
    const vertexShader = compileShader(gl.VERTEX_SHADER, vertexSource);
    const fragmentShader = compileShader(gl.FRAGMENT_SHADER, fragmentSource);
    const program = gl.createProgram();
    gl.attachShader(program, vertexShader);
    gl.attachShader(program, fragmentShader);
    gl.linkProgram(program);
    gl.deleteShader(vertexShader);
    gl.deleteShader(fragmentShader);
    if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
      throw new Error(gl.getProgramInfoLog(program) || 'Could not link the WebGL renderer.');
    }
    gl.useProgram(program);
    viewProjectionLocation = gl.getUniformLocation(program, 'uViewProjection');

    const faces = [
      [1, [[.5, -.5, -.5], [.5, .5, -.5], [.5, .5, .5], [.5, -.5, .5]]],
      [.5, [[-.5, -.5, .5], [-.5, .5, .5], [-.5, .5, -.5], [-.5, -.5, -.5]]],
      [1, [[-.5, .5, -.5], [-.5, .5, .5], [.5, .5, .5], [.5, .5, -.5]]],
      [.5, [[-.5, -.5, .5], [-.5, -.5, -.5], [.5, -.5, -.5], [.5, -.5, .5]]],
      [.82, [[.5, -.5, .5], [.5, .5, .5], [-.5, .5, .5], [-.5, -.5, .5]]],
      [.68, [[-.5, -.5, -.5], [-.5, .5, -.5], [.5, .5, -.5], [.5, -.5, -.5]]],
    ];
    const cubeVertices = [];
    for (const [shade, corners] of faces) {
      for (const index of [0, 1, 2, 0, 2, 3]) cubeVertices.push(...corners[index], shade);
    }
    const cubeBuffer = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, cubeBuffer);
    gl.bufferData(gl.ARRAY_BUFFER, new Float32Array(cubeVertices), gl.STATIC_DRAW);
    const cubeLocation = gl.getAttribLocation(program, 'aCube');
    gl.enableVertexAttribArray(cubeLocation);
    gl.vertexAttribPointer(cubeLocation, 4, gl.FLOAT, false, 16, 0);

    instanceBuffer = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, instanceBuffer);
    const offsetLocation = gl.getAttribLocation(program, 'aOffset');
    gl.enableVertexAttribArray(offsetLocation);
    gl.vertexAttribPointer(offsetLocation, 3, gl.FLOAT, false, 24, 0);
    gl.vertexAttribDivisor(offsetLocation, 1);
    const colorLocation = gl.getAttribLocation(program, 'aColor');
    gl.enableVertexAttribArray(colorLocation);
    gl.vertexAttribPointer(colorLocation, 3, gl.FLOAT, false, 24, 12);
    gl.vertexAttribDivisor(colorLocation, 1);
    gl.enable(gl.DEPTH_TEST);
    gl.enable(gl.CULL_FACE);
    gl.cullFace(gl.BACK);
    gl.clearColor(.11, .17, .15, 1);
    rendererReady = true;
    requestDraw();
  }

  function normalize(vector) {
    const length = Math.hypot(...vector) || 1;
    return vector.map(value => value / length);
  }

  function cross(a, b) {
    return [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];
  }

  function dot(a, b) {
    return a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
  }

  function viewMatrix(eye, center) {
    const forward = normalize(center.map((value, index) => value - eye[index]));
    const side = normalize(cross(forward, [0, 1, 0]));
    const up = cross(side, forward);
    return new Float32Array([
      side[0], up[0], -forward[0], 0,
      side[1], up[1], -forward[1], 0,
      side[2], up[2], -forward[2], 0,
      -dot(side, eye), -dot(up, eye), dot(forward, eye), 1,
    ]);
  }

  function perspectiveMatrix(aspect) {
    const near = .1;
    const far = 1000;
    const scale = 1 / Math.tan(Math.PI / 8);
    return new Float32Array([
      scale / aspect, 0, 0, 0,
      0, scale, 0, 0,
      0, 0, (far + near) / (near - far), -1,
      0, 0, (2 * far * near) / (near - far), 0,
    ]);
  }

  function multiplyMatrices(a, b) {
    const result = new Float32Array(16);
    for (let column = 0; column < 4; column++) {
      for (let row = 0; row < 4; row++) {
        for (let index = 0; index < 4; index++) {
          result[column * 4 + row] += a[index * 4 + row] * b[column * 4 + index];
        }
      }
    }
    return result;
  }

  function drawFrame() {
    framePending = false;
    if (!rendererReady) return;
    const width = Math.max(1, Math.floor(renderCanvas.clientWidth * Math.min(window.devicePixelRatio || 1, 2)));
    const height = Math.max(1, Math.floor(renderCanvas.clientHeight * Math.min(window.devicePixelRatio || 1, 2)));
    if (renderCanvas.width !== width || renderCanvas.height !== height) {
      renderCanvas.width = width;
      renderCanvas.height = height;
    }
    gl.viewport(0, 0, width, height);
    gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT);
    if (!instanceCount) return;

    const yaw = view.yaw * Math.PI / 180;
    const pitch = view.pitch * Math.PI / 180;
    const forward = [-Math.sin(yaw) * Math.cos(pitch), Math.sin(pitch), -Math.cos(yaw) * Math.cos(pitch)];
    const eye = view.target.map((value, index) => value - forward[index] * view.distance);
    const viewProjection = multiplyMatrices(perspectiveMatrix(width / height), viewMatrix(eye, view.target));
    gl.uniformMatrix4fv(viewProjectionLocation, false, viewProjection);
    gl.bindBuffer(gl.ARRAY_BUFFER, instanceBuffer);
    gl.drawArraysInstanced(gl.TRIANGLES, 0, 36, instanceCount);
  }

  function requestDraw() {
    if (!rendererReady || framePending) return;
    framePending = true;
    window.requestAnimationFrame(drawFrame);
  }

  function uploadScene(scene) {
    if (!Array.isArray(scene.voxels)) throw new Error('The scene response did not contain voxel data.');
    if (scene.revision < latestRevision) {
      scenePending = true;
      return;
    }
    const data = new Float32Array(scene.voxels.length * 6);
    scene.voxels.forEach((voxel, index) => {
      const offset = index * 6;
      data[offset] = voxel.pos[0];
      data[offset + 1] = voxel.pos[1];
      data[offset + 2] = voxel.pos[2];
      data[offset + 3] = voxel.color[0] / 255;
      data[offset + 4] = voxel.color[1] / 255;
      data[offset + 5] = voxel.color[2] / 255;
    });
    gl.bindBuffer(gl.ARRAY_BUFFER, instanceBuffer);
    gl.bufferData(gl.ARRAY_BUFFER, data, gl.DYNAMIC_DRAW);
    instanceCount = scene.voxels.length;
    sceneRevision = scene.revision;
    renderMessage.classList.toggle('hidden', instanceCount > 0);
    renderStatus.textContent = `${instanceCount.toLocaleString()} blocks · world ready`;
    clearRenderError();
    renderIndicator.classList.remove('busy');
    requestDraw();
  }

  function scheduleSceneFetch(delay = 0) {
    if (sceneBusy) {
      scenePending = true;
      return;
    }
    window.clearTimeout(sceneRetryTimer);
    sceneRetryTimer = window.setTimeout(fetchScene, delay);
  }

  async function fetchScene() {
    if (sceneBusy || !rendererReady) return;
    sceneBusy = true;
    scenePending = false;
    renderIndicator.classList.add('busy');
    renderIndicator.classList.remove('error');
    renderStatus.textContent = 'Updating world snapshot…';
    try {
      const response = await fetch('/api/scene', { cache: 'no-store' });
      if (!response.ok) {
        const body = await response.json().catch(() => ({}));
        throw new Error(body.error || `Scene request failed (${response.status})`);
      }
      const scene = await response.json();
      if (!Number.isSafeInteger(scene.revision) || !Array.isArray(scene.voxels)) {
        throw new Error('The server returned an invalid scene snapshot.');
      }
      if (scene.revision < latestRevision) {
        scenePending = true;
      } else if (scene.revision !== sceneRevision) {
        uploadScene(scene);
      } else {
        clearRenderError();
        renderIndicator.classList.remove('busy');
        renderStatus.textContent = `${instanceCount.toLocaleString()} blocks · world ready`;
      }
    } catch (error) {
      setRenderError(error.message || 'The world snapshot could not be loaded.');
      sceneRetryTimer = window.setTimeout(fetchScene, 1400);
    } finally {
      sceneBusy = false;
      if (scenePending) scheduleSceneFetch(80);
    }
  }

  try {
    initializeRenderer();
  } catch (error) {
    setRenderError(error.message || 'WebGL 2 could not initialize.');
  }
  renderCanvas.addEventListener('webglcontextlost', event => {
    event.preventDefault();
    rendererReady = false;
    setRenderError('The browser lost the WebGL context. Reload the page to restore the world view.');
  });

  function addEvent(event) {
    const article = document.createElement('article');
    article.className = `event ${event.kind}`;
    const heading = document.createElement('div');
    heading.className = 'event-top';
    const dot = document.createElement('i');
    dot.className = 'event-dot';
    const label = document.createElement('span');
    label.textContent = event.kind === 'result' ? 'Tool result' : event.kind;
    heading.append(dot, label);
    const message = document.createElement('p');
    message.className = 'event-message';
    message.textContent = event.message;
    article.append(heading, message);
    return article;
  }

  function showEvents(events) {
    const signature = events.map(event => event.id).join(',');
    if (signature === latestEventIds) return;
    latestEventIds = signature;
    eventsBox.replaceChildren();
    if (!events.length) {
      const empty = document.createElement('div');
      empty.className = 'empty-log';
      empty.innerHTML = '<span class="empty-icon">✳</span><p>Your build story<br>will unfold here.</p>';
      eventsBox.append(empty);
      return;
    }
    for (const event of events) eventsBox.append(addEvent(event));
    eventsBox.scrollTop = eventsBox.scrollHeight;
  }

  function displayState(state) {
    connection.classList.add('connected');
    connection.innerHTML = '<i></i> Connected';
    blockCount.textContent = state.block_count.toLocaleString();
    phasePill.className = `phase-pill ${state.phase}`;
    const labels = { idle: 'Waiting', running: 'Building', completed: 'Complete', error: 'Needs attention' };
    phasePill.innerHTML = `<i></i> ${labels[state.phase] || state.phase}`;
    sendLabel.textContent = state.running ? 'Send direction' : 'Start building';
    promptHint.textContent = state.running ? 'Send a direction for the next agent round' : 'Be as specific as you like';
    download.classList.toggle('disabled', !state.download_ready);
    download.setAttribute('aria-disabled', String(!state.download_ready));
    if (state.completed) document.querySelector('#world-name').textContent = 'Build complete';
    else if (state.running) document.querySelector('#world-name').textContent = 'Agent at work';
    else document.querySelector('#world-name').textContent = 'Untitled build';
    if (state.error) {
      formError.textContent = state.error;
    } else if (formError.dataset.kind === 'run') {
      formError.textContent = '';
      delete formError.dataset.kind;
    }
    showEvents(state.events);
    if (state.revision > latestRevision) {
      latestRevision = state.revision;
      scheduleSceneFetch();
    }
  }

  async function pollState() {
    if (pollBusy) return;
    pollBusy = true;
    try {
      const response = await fetch('/api/state', { cache: 'no-store' });
      if (!response.ok) throw new Error(`Status request failed (${response.status})`);
      displayState(await response.json());
    } catch (error) {
      connection.classList.remove('connected');
      connection.innerHTML = '<i></i> Reconnecting';
    } finally {
      pollBusy = false;
    }
  }

  form.addEventListener('submit', async event => {
    event.preventDefault();
    formError.textContent = '';
    const prompt = promptBox.value.trim();
    if (!prompt) {
      formError.textContent = 'Write a prompt before sending.';
      return;
    }
    sendButton.disabled = true;
    try {
      const response = await fetch('/api/prompt', {
        method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ prompt }),
      });
      const body = await response.json().catch(() => ({}));
      if (!response.ok) throw new Error(body.error || `Could not send prompt (${response.status})`);
      promptBox.value = '';
      formError.textContent = body.message || '';
      formError.dataset.kind = 'run';
      await pollState();
    } catch (error) {
      formError.textContent = error.message || 'Could not send prompt.';
    } finally {
      sendButton.disabled = false;
    }
  });

  download.addEventListener('click', event => {
    if (download.classList.contains('disabled')) event.preventDefault();
  });

  viewport.addEventListener('contextmenu', event => event.preventDefault());
  viewport.addEventListener('pointerdown', event => {
    if (event.button !== 0 && event.button !== 1 && event.button !== 2) return;
    viewport.setPointerCapture(event.pointerId);
    drag = { x: event.clientX, y: event.clientY, pan: event.button !== 0 || event.shiftKey };
  });
  viewport.addEventListener('pointermove', event => {
    if (!drag) return;
    const dx = event.clientX - drag.x;
    const dy = event.clientY - drag.y;
    drag.x = event.clientX;
    drag.y = event.clientY;
    if (drag.pan) {
      const yaw = view.yaw * Math.PI / 180;
      const amount = view.distance * .0035;
      view.target[0] += (-dx * Math.cos(yaw) + dy * Math.sin(yaw)) * amount;
      view.target[2] += (-dx * Math.sin(yaw) - dy * Math.cos(yaw)) * amount;
      view.target[1] += dy * amount * .45;
    } else {
      view.yaw += dx * .48;
      view.pitch = Math.max(-88, Math.min(-5, view.pitch + dy * .4));
    }
    requestDraw();
  });
  for (const eventName of ['pointerup', 'pointercancel', 'lostpointercapture']) {
    viewport.addEventListener(eventName, () => { drag = null; });
  }
  viewport.addEventListener('wheel', event => {
    event.preventDefault();
    view.distance = Math.max(3, Math.min(240, view.distance * Math.exp(event.deltaY * .001)));
    requestDraw();
  }, { passive: false });
  window.addEventListener('resize', requestDraw);
  if ('ResizeObserver' in window) new ResizeObserver(requestDraw).observe(viewport);

  pollState();
  window.setInterval(pollState, 1100);
})();