(() => {
  const form = document.querySelector('#prompt-form');
  const promptBox = document.querySelector('#prompt');
  const schematicFile = document.querySelector('#schematic-file');
  const uploadSchematic = document.querySelector('#upload-schematic');
  const schematicSelection = document.querySelector('#schematic-selection');
  const schematicName = document.querySelector('#schematic-name');
  const clearSchematic = document.querySelector('#clear-schematic');
  const inputTabs = [...document.querySelectorAll('.prompt-tab')];
  const thinkingEffort = document.querySelector('#thinking-effort');
  const temperatureSlider = document.querySelector('#temperature-slider');
  const temperatureStatus = document.querySelector('#temperature-status');
  const temperature = document.querySelector('#temperature');
  const temperatureValue = document.querySelector('#temperature-value');
  const modelInput = document.querySelector('#model-id');
  const modelOptions = document.querySelector('#provider-models');
  const modelStatus = document.querySelector('#model-status');
  const imageInputSupported = document.querySelector('#image-input-supported');
  const imageInputStatus = document.querySelector('#image-input-status');
  const promptLabel = document.querySelector('#prompt-label');
  const feedbackQuestion = document.querySelector('#feedback-question');
  const stopButton = document.querySelector('#stop');
  const sendButton = document.querySelector('#send');
  const sendLabel = sendButton.querySelector('span');
  const formError = document.querySelector('#form-error');
  const eventsBox = document.querySelector('#events');
  const connection = document.querySelector('#connection');
  const phasePill = document.querySelector('#phase');
  const blockCount = document.querySelector('#block-count');
  const download = document.querySelector('#download');
  const renderMessage = document.querySelector('#render-message');
  const renderError = document.querySelector('#render-error');
  const usageStatus = document.querySelector('#usage-status');
  const viewport = document.querySelector('#viewport');
  const resourcePackInput = document.querySelector('#resource-pack-file');
  const resourcePackStatus = document.querySelector('#resource-pack-status');
  const clearResourcePack = document.querySelector('#clear-resource-pack');

  const defaultTemperature = 0.2;
  const view = { target: [0, 5, 0], yaw: 44, pitch: -32, distance: 34 };
  let latestRevision = -1;
  let latestEventsSignature = '';
  let pollBusy = false;
  let sceneBusy = false;
  let scenePending = false;
  let sceneRetryTimer = 0;
  let sceneRevision = -1;
  let sceneFetchSequence = 0;
  let schematicPreviewSequence = 0;
  let schematicPreviewPending = false;
  let schematicPreviewActive = false;
  let voxelCount = 0;
  let currentPack = false;
  let packName = '';
  let packSequence = 0;
  let packQueue = Promise.resolve();
  let serverPackRevision = -1;
  let syncingPack = false;
  let renderer = null;
  let drag = null;
  const movementKeys = new Set();
  let movementFrame = 0;
  let lastMovementTime = null;
  let promptBusy = false;
  let previousFeedbackQuestion = '';
  let stopBusy = false;
  let runStopping = false;
  let highlightedEvent = null;
  let highlightSequence = 0;
  let samplingSupport = 'unknown';
  let capabilitySequence = 0;
  let capabilityTimer = 0;
  let agentRunning = false;

  function errorText(error, fallback) {
    return (error && error.message) || (typeof error === 'string' && error) || fallback;
  }

  function activateInputTab(tab, focus = false) {
    for (const inputTab of inputTabs) {
      const selected = inputTab === tab;
      inputTab.setAttribute('aria-selected', String(selected));
      inputTab.tabIndex = selected ? 0 : -1;
      document.getElementById(inputTab.getAttribute('aria-controls')).hidden = !selected;
    }
    if (focus) tab.focus();
  }

  function updateSchematicSelection() {
    const file = schematicFile.files && schematicFile.files[0];
    const hasSchematic = Boolean(file);
    schematicSelection.hidden = !hasSchematic;
    schematicName.textContent = file ? file.name : '';
    promptLabel.textContent = hasSchematic ? 'DESCRIBE YOUR COMPLETION' : 'DESCRIBE YOUR BUILD';
    promptBox.placeholder = hasSchematic
      ? 'Extend the uploaded build with a matching entrance and roof...'
      : 'A cozy hillside cabin with a stone chimney...';
  }

  function updateSchematicControls() {
    const disabled = agentRunning || promptBusy;
    uploadSchematic.disabled = disabled;
    clearSchematic.disabled = disabled;
  }

  function updateTemperatureVisibility() {
    const supported = samplingSupport === 'any'
      || (samplingSupport === 'reasoning_off' && thinkingEffort.value === 'off');
    temperatureSlider.hidden = !supported;
    temperature.disabled = !supported;
    temperatureStatus.hidden = supported;
    temperatureStatus.textContent = 'Not supported by model';
  }

  function setTemperature(value) {
    const min = Number(temperature.min);
    const max = Number(temperature.max);
    const validDefault = typeof value === 'number'
      && Number.isFinite(value)
      && value >= min
      && value <= max;
    temperature.value = String(validDefault ? value : defaultTemperature);
    temperatureValue.value = String(Number(temperature.value));
  }

  function setImageInputSupport(support, status = null) {
    const known = typeof support === 'boolean';
    imageInputSupported.checked = support === true;
    imageInputSupported.indeterminate = !known;
    imageInputStatus.textContent = status || (support === true
      ? 'Supported'
      : support === false ? 'Not supported' : 'Unknown');
  }

  function requestModelCapabilities() {
    const sequence = ++capabilitySequence;
    clearTimeout(capabilityTimer);
    setTemperature(defaultTemperature);
    setImageInputSupport(null, 'Checking model support…');
    samplingSupport = 'unknown';
    updateTemperatureVisibility();
    const model = modelInput.value.trim();
    capabilityTimer = setTimeout(async () => {
      try {
        const query = model ? `?${new URLSearchParams({ model })}` : '';
        const response = await fetch(`/api/model-capabilities${query}`, { cache: 'no-store' });
        await checkResponse(response, 'Could not check model capabilities');
        const body = await response.json();
        if (sequence !== capabilitySequence) return;
        samplingSupport = body.sampling;
        setTemperature(body.default_temperature);
        setImageInputSupport(body.image_input);
        updateTemperatureVisibility();
      } catch (_) {
        if (sequence === capabilitySequence) {
          samplingSupport = 'unknown';
          setImageInputSupport(null);
          updateTemperatureVisibility();
        }
      }
    }, 150);
  }

  async function loadModels() {
    try {
      const response = await fetch('/api/models');
      await checkResponse(response, 'Could not load models');
      const body = await response.json();
      const defaultModel = typeof body.configured_model === 'string' && body.configured_model
        ? body.configured_model
        : 'configured model';
      modelInput.placeholder = `default (${defaultModel})`;
      const options = document.createDocumentFragment();
      for (const model of Array.isArray(body.models) ? body.models : []) {
        if (typeof model.id !== 'string' || !model.id) continue;
        const option = document.createElement('option');
        option.value = model.id;
        if (typeof model.name === 'string' && model.name !== model.id) option.label = model.name;
        options.append(option);
      }
      modelOptions.replaceChildren(options);
      if (typeof body.error === 'string' && body.error) {
        modelStatus.textContent = body.error;
        modelStatus.hidden = false;
        modelStatus.classList.add('error');
      } else {
        modelStatus.textContent = '';
        modelStatus.hidden = true;
        modelStatus.classList.remove('error');
      }
    } catch (error) {
      modelInput.placeholder = 'default (configured model)';
      modelStatus.textContent = errorText(error, 'Model listing unavailable');
      modelStatus.hidden = false;
      modelStatus.classList.add('error');
    }
  }

  function setRenderError(message) {
    renderError.textContent = message;
    renderError.classList.add('visible');
  }

  function clearRenderError() {
    renderError.classList.remove('visible');
  }

  function requestDraw() {
    if (renderer) renderer.set_camera(...view.target, view.yaw, view.pitch, view.distance);
  }

  function frameSchematicPreview(bounds) {
    const min = bounds[0];
    const max = bounds[1];
    const center = min.map((coordinate, axis) => (coordinate + max[axis]) / 2);
    const halfSizes = min.map((coordinate, axis) => (max[axis] - coordinate + 1) / 2);
    const yaw = 44;
    const pitch = -32;
    const yawRadians = yaw * Math.PI / 180;
    const pitchRadians = pitch * Math.PI / 180;
    const forward = [
      -Math.sin(yawRadians) * Math.cos(pitchRadians),
      Math.sin(pitchRadians),
      -Math.cos(yawRadians) * Math.cos(pitchRadians),
    ];
    const right = [Math.cos(yawRadians), 0, -Math.sin(yawRadians)];
    const up = [
      right[1] * forward[2] - right[2] * forward[1],
      right[2] * forward[0] - right[0] * forward[2],
      right[0] * forward[1] - right[1] * forward[0],
    ];
    const aspect = Math.max(1, viewport.clientWidth) / Math.max(1, viewport.clientHeight);
    const tanVertical = Math.tan(Math.PI / 8);
    const tanHorizontal = tanVertical * aspect;
    let distance = 1;
    for (const sx of [-1, 1]) {
      for (const sy of [-1, 1]) {
        for (const sz of [-1, 1]) {
          const corner = [sx * halfSizes[0], sy * halfSizes[1], sz * halfSizes[2]];
          const dot = (a, b) => a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
          const depth = dot(corner, forward);
          distance = Math.max(
            distance,
            Math.abs(dot(corner, right)) / tanHorizontal - depth,
            Math.abs(dot(corner, up)) / tanVertical - depth,
          );
        }
      }
    }
    view.target = center;
    view.yaw = yaw;
    view.pitch = pitch;
    view.distance = distance * 1.08 + 1;
    requestDraw();
  }

  function moveView(timestamp) {
    movementFrame = 0;
    if (!movementKeys.size || document.hidden || !viewport.contains(document.activeElement)) {
      lastMovementTime = null;
      return;
    }

    const elapsed = lastMovementTime === null ? 0 : Math.min((timestamp - lastMovementTime) / 1000, .05);
    lastMovementTime = timestamp;
    if (elapsed > 0) {
      const yaw = view.yaw * Math.PI / 180;
      const pitch = view.pitch * Math.PI / 180;
      const forward = [-Math.sin(yaw) * Math.cos(pitch), Math.sin(pitch), -Math.cos(yaw) * Math.cos(pitch)];
      const right = [Math.cos(yaw), 0, -Math.sin(yaw)];
      const direction = [0, 0, 0];
      if (movementKeys.has('w')) for (let axis = 0; axis < 3; axis++) direction[axis] += forward[axis];
      if (movementKeys.has('s')) for (let axis = 0; axis < 3; axis++) direction[axis] -= forward[axis];
      if (movementKeys.has('d')) for (let axis = 0; axis < 3; axis++) direction[axis] += right[axis];
      if (movementKeys.has('a')) for (let axis = 0; axis < 3; axis++) direction[axis] -= right[axis];
      if (movementKeys.has('space')) direction[1] += 1;
      if (movementKeys.has('shiftleft') || movementKeys.has('shiftright')) direction[1] -= 1;
      const magnitude = Math.hypot(...direction);
      if (magnitude > 0) {
        const distance = 10 * elapsed / magnitude;
        view.target = view.target.map((coordinate, axis) => coordinate + direction[axis] * distance);
        requestDraw();
      }
    }
    movementFrame = requestAnimationFrame(moveView);
  }

  function startMoving() {
    if (!movementFrame) movementFrame = requestAnimationFrame(moveView);
  }

  function stopMoving() {
    movementKeys.clear();
    if (movementFrame) cancelAnimationFrame(movementFrame);
    movementFrame = 0;
    lastMovementTime = null;
  }

  const rendererReady = (async () => {
    const module = await import('/renderer/minecraft_render.js');
    await module.default();
    module.start_renderer();
    renderer = module;
    requestDraw();
    scheduleSceneFetch();
    return module;
  })();
  rendererReady.catch(error => setRenderError(errorText(error, 'The browser renderer could not initialize.')));

  function setResourcePackStatus(message, failed = false) {
    resourcePackStatus.textContent = message;
    resourcePackStatus.classList.toggle('error', failed);
  }

  function updateResourcePack(name, sequence = packSequence) {
    currentPack = Boolean(name);
    packName = name;
    clearResourcePack.hidden = !currentPack;
    if (sequence === packSequence) setResourcePackStatus(name || 'No resource pack');
  }

  async function checkResponse(response, fallback) {
    if (response.ok) return;
    const body = await response.json().catch(() => ({}));
    throw new Error(body.error || `${fallback} (${response.status})`);
  }

  function queuePackChange(action) {
    const sequence = ++packSequence;
    setResourcePackStatus('Updating resource pack…');
    packQueue = packQueue.then(async () => {
      if (sequence !== packSequence) return;
      const module = await rendererReady;
      if (sequence !== packSequence) return;
      await action(module, sequence);
    }).catch(error => {
      if (sequence === packSequence) setResourcePackStatus(errorText(error, 'Could not update the resource pack.'), true);
    });
  }

  async function loadServerDefaultPack(revision) {
    if (syncingPack) return;
    syncingPack = true;
    const sequence = packSequence;
    try {
      const response = await fetch('/api/resource-pack', { cache: 'no-store' });
      const module = await rendererReady;
      if (sequence !== packSequence) return;
      if (response.status === 404) {
        module.clear_resource_pack();
        packName = '';
      } else {
        await checkResponse(response, 'Server resource pack request failed');
        const bytes = new Uint8Array(await response.arrayBuffer());
        if (sequence !== packSequence) return;
        module.set_resource_pack(bytes);
        packName = response.headers.get('x-resource-pack-name') || 'Server resource pack';
      }
      updateResourcePack(packName, sequence);
      serverPackRevision = revision;
    } catch (error) {
      if (sequence === packSequence) setResourcePackStatus(errorText(error, 'Could not load the server resource pack.'), true);
    } finally {
      syncingPack = false;
    }
  }

  resourcePackInput.addEventListener('change', () => {
    const file = resourcePackInput.files && resourcePackInput.files[0];
    resourcePackInput.value = '';
    if (!file) return;
    queuePackChange(async (module, sequence) => {
      if (file.size > 64 * 1024 * 1024) throw new Error('Resource pack ZIP exceeds 64 MiB.');
      const bytes = new Uint8Array(await file.arrayBuffer());
      if (sequence !== packSequence) return;
      module.validate_resource_pack(bytes);
      const response = await fetch('/api/resource-pack', {
        method: 'POST', headers: { 'Content-Type': 'application/octet-stream' }, body: bytes,
      });
      await checkResponse(response, 'Resource pack upload failed');
      module.set_resource_pack(bytes);
      updateResourcePack(file.name || 'Resource pack', sequence);
    });
  });

  clearResourcePack.addEventListener('click', () => {
    queuePackChange(async (module, sequence) => {
      const response = await fetch('/api/resource-pack', {
        method: 'DELETE', headers: { 'X-Requested-With': 'MinecraftBuildHarness' },
      });
      await checkResponse(response, 'Resource pack removal failed');
      module.clear_resource_pack();
      updateResourcePack('', sequence);
    });
  });

  function scheduleSceneFetch(delay = 0) {
    if (schematicPreviewPending || schematicPreviewActive) return;
    if (sceneBusy) {
      scenePending = true;
      return;
    }
    window.clearTimeout(sceneRetryTimer);
    sceneRetryTimer = window.setTimeout(fetchScene, delay);
  }

  async function fetchScene() {
    if (sceneBusy || !renderer || schematicPreviewPending || schematicPreviewActive) return;
    sceneBusy = true;
    scenePending = false;
    const sequence = sceneFetchSequence;
    try {
      const response = await fetch('/api/scene', { cache: 'no-store' });
      await checkResponse(response, 'Scene request failed');
      const scene = await response.json();
      if (!Number.isSafeInteger(scene.revision) || !Array.isArray(scene.voxels)) {
        throw new Error('The server returned an invalid scene snapshot.');
      }
      if (sequence !== sceneFetchSequence || schematicPreviewPending || schematicPreviewActive) {
        scenePending = !schematicPreviewPending && !schematicPreviewActive;
      } else if (scene.revision < latestRevision || scene.revision < sceneRevision) {
        scenePending = true;
      } else if (scene.revision !== sceneRevision) {
        renderer.set_scene(JSON.stringify(scene));
        sceneRevision = scene.revision;
        voxelCount = scene.voxels.length;
        renderMessage.classList.toggle('hidden', voxelCount > 0);
      }
      clearRenderError();
    } catch (error) {
      if (sequence === sceneFetchSequence && !schematicPreviewPending && !schematicPreviewActive) {
        setRenderError(errorText(error, 'The world snapshot could not be loaded.'));
        sceneRetryTimer = window.setTimeout(fetchScene, 1400);
      } else if (!schematicPreviewPending && !schematicPreviewActive) {
        scenePending = true;
      }
    } finally {
      sceneBusy = false;
      if (scenePending) scheduleSceneFetch(80);
    }
  }

  function restoreLiveScene() {
    schematicPreviewSequence++;
    schematicPreviewPending = false;
    schematicPreviewActive = false;
    sceneFetchSequence++;
    scenePending = false;
    sceneRevision = -1;
    scheduleSceneFetch();
  }

  async function previewSchematic(file) {
    const sequence = ++schematicPreviewSequence;
    if (!file) {
      schematicPreviewPending = false;
      schematicPreviewActive = false;
      sceneFetchSequence++;
      scenePending = false;
      sceneRevision = -1;
      scheduleSceneFetch();
      return;
    }

    schematicPreviewPending = true;
    sceneFetchSequence++;
    scenePending = false;
    window.clearTimeout(sceneRetryTimer);
    if (!file.name.toLowerCase().endsWith('.litematic')) {
      finishSchematicPreviewError(sequence, 'Choose a file with the .litematic extension.');
      return;
    }
    if (file.size > 16 * 1024 * 1024) {
      finishSchematicPreviewError(sequence, 'The schematic file must be at most 16 MiB.');
      return;
    }

    try {
      const response = await fetch('/api/schematic-preview', {
        method: 'POST', headers: { 'Content-Type': 'application/octet-stream' }, body: file,
      });
      await checkResponse(response, 'Could not preview the schematic');
      const scene = await response.json();
      if (!Array.isArray(scene.bounds) || scene.bounds.length !== 2 ||
          !scene.bounds.every(point => Array.isArray(point) && point.length === 3 && point.every(Number.isSafeInteger)) ||
          !Array.isArray(scene.voxels) || !scene.voxels.length) {
        throw new Error('The server returned an invalid schematic preview.');
      }
      const module = await rendererReady;
      if (sequence !== schematicPreviewSequence) return;
      schematicPreviewPending = false;
      schematicPreviewActive = true;
      sceneFetchSequence++;
      scenePending = false;
      module.set_scene(JSON.stringify({ voxels: scene.voxels }));
      voxelCount = scene.voxels.length;
      renderMessage.classList.toggle('hidden', voxelCount > 0);
      frameSchematicPreview(scene.bounds);
      clearRenderError();
    } catch (error) {
      finishSchematicPreviewError(sequence, errorText(error, 'Could not preview the schematic.'));
    }
  }

  function finishSchematicPreviewError(sequence, message) {
    if (sequence !== schematicPreviewSequence) return;
    schematicPreviewPending = false;
    schematicPreviewActive = false;
    sceneFetchSequence++;
    scenePending = false;
    sceneRevision = -1;
    formError.textContent = message;
    scheduleSceneFetch();
  }

  function parseToolCall(message) {
    const separator = message.indexOf('(');
    const name = message.slice(0, separator).trim();
    if (separator <= 0 || !message.endsWith(')') || !/^[a-zA-Z0-9_]+$/.test(name)) return null;
    return { name, args: message.slice(separator + 1, -1) };
  }

  function parseToolResult(message) {
    const separator = message.indexOf(':');
    const name = message.slice(0, separator).trim();
    if (separator <= 0 || !/^[a-zA-Z0-9_]+$/.test(name)) return null;
    return { name, response: message.slice(separator + 1).trimStart() };
  }

  function buildEventCards(events) {
    const cards = [];
    const pending = new Map();
    for (const event of events) {
      if (event.kind === 'tool') {
        const call = parseToolCall(event.message);
        if (call) {
          const card = { type: 'tool', call, callEvent: event, result: null };
          cards.push(card);
          const calls = pending.get(call.name) || [];
          calls.push(card);
          pending.set(call.name, calls);
          continue;
        }
      } else if (event.kind === 'result') {
        const result = parseToolResult(event.message);
        if (result) {
          const calls = pending.get(result.name);
          if (calls && calls.length) {
            calls.shift().result = { ...result, event };
          } else {
            cards.push({ type: 'orphan-result', result, event });
          }
          continue;
        }
      }
      cards.push({ type: 'event', event });
    }
    return cards;
  }

  function addEvent(event) {
    const article = document.createElement('article');
    article.className = `event ${event.kind}${event.discarded ? ' thinking-discarded' : ''}`;
    const heading = document.createElement('div');
    heading.className = 'event-top';
    const dot = document.createElement('i');
    dot.className = 'event-dot';
    const label = document.createElement('span');
    label.textContent = event.kind === 'thinking'
      ? `${event.discarded ? 'THINKING · DISCARDED RETRY' : 'THINKING'}${Number.isSafeInteger(event.turn) ? ` · TURN ${event.turn}` : ''}`
      : event.kind === 'result' ? 'Tool result' : event.kind;
    heading.append(dot, label);
    const message = document.createElement('p');
    message.className = 'event-message';
    message.textContent = event.message;
    article.append(heading, message);
    return article;
  }

  function addToolCard(card) {
    const item = document.createElement('details');
    const callEvent = card.callEvent;
    const name = card.call ? card.call.name : card.result.name;
    item.className = 'event tool-card';
    item.dataset.cardKey = callEvent
      ? JSON.stringify([callEvent.id, callEvent.message])
      : JSON.stringify(['result', card.event.id, card.event.message]);

    const summary = document.createElement('summary');
    summary.className = 'event-top';
    const dot = document.createElement('i');
    dot.className = 'event-dot';
    const label = document.createElement('span');
    label.className = 'tool-kind';
    label.textContent = callEvent ? 'TOOL CALL' : 'TOOL RESULT';
    label.classList.add(...toolTipClasses(name, card.result));
    const toolName = document.createElement('span');
    toolName.className = 'tool-name';
    toolName.textContent = name;
    summary.append(dot, label, toolName);

    const details = document.createElement('div');
    details.className = 'tool-details';
    if (callEvent) {
      appendToolField(details, 'Call', callEvent.message);
    } else {
      appendToolField(details, 'Call', 'Call is no longer in the retained log.');
    }
    if (card.result) {
      const failed = isToolError(card.result.response);
      appendToolField(details, 'Response', card.result.response, failed);
      const viewpoint = name === 'render' && !failed ? renderViewpoint(card.result.response) : null;
      if (viewpoint) {
        const button = document.createElement('button');
        button.type = 'button';
        button.className = 'tool-action';
        button.textContent = 'View viewpoint';
        button.addEventListener('click', () => moveToViewpoint(viewpoint));
        details.append(button);
      }
      const resultEvent = card.result.event || card.event;
      const affected = resultEvent.affected;
      if (isPlacementTool(name) && affected) {
        const button = document.createElement('button');
        button.type = 'button';
        button.className = 'tool-action highlight-action';
        button.dataset.eventId = resultEvent.id;
        button.dataset.available = String(affected.available && affected.total > 0);
        button.title = !affected.available ? 'Affected positions are no longer available.'
          : affected.total === 0 ? 'This call changed no blocks.' : '';
        button.addEventListener('click', () => toggleHighlight(resultEvent.id));
        details.append(button);
        if (affected.truncated) {
          const note = document.createElement('p');
          note.className = 'tool-pending';
          note.textContent = `Showing up to ${affected.retained} of ${affected.total} changed positions.`;
          details.append(note);
        }
      }
    } else {
      const pending = document.createElement('p');
      pending.className = 'tool-pending';
      pending.textContent = 'Waiting for response…';
      details.append(pending);
    }
    item.append(summary, details);
    return item;
  }

  function updateHighlightButtons() {
    for (const button of eventsBox.querySelectorAll('.highlight-action')) {
      const selected = Number(button.dataset.eventId) === highlightedEvent;
      button.disabled = !selected && button.dataset.available !== 'true';
      button.textContent = selected ? 'Remove highlight' : 'Highlight';
      button.setAttribute('aria-pressed', String(selected));
    }
  }

  function clearHighlight() {
    highlightSequence++;
    highlightedEvent = null;
    if (renderer) renderer.set_highlights('[]');
    updateHighlightButtons();
  }

  async function toggleHighlight(eventId) {
    if (highlightedEvent === eventId) {
      clearHighlight();
      return;
    }
    const sequence = ++highlightSequence;
    highlightedEvent = eventId;
    if (renderer) renderer.set_highlights('[]');
    updateHighlightButtons();
    try {
      const response = await fetch(`/api/events/${eventId}/affected`, { cache: 'no-store' });
      await checkResponse(response, 'Could not load affected positions');
      const positions = await response.json();
      if (!Array.isArray(positions) || !positions.every(item => Array.isArray(item.pos) &&
          item.pos.length === 3 && item.pos.every(Number.isSafeInteger))) {
        throw new Error('The server returned invalid affected positions.');
      }
      const module = await rendererReady;
      if (sequence !== highlightSequence) return;
      module.set_highlights(JSON.stringify(positions.map(item => item.pos)));
    } catch (error) {
      if (sequence !== highlightSequence) return;
      clearHighlight();
      setRenderError(errorText(error, 'Could not highlight affected positions.'));
    }
  }

  function renderViewpoint(response) {
    try {
      const value = JSON.parse(response);
      if (!Array.isArray(value.camera_pos) || value.camera_pos.length !== 3 ||
          !value.camera_pos.every(Number.isFinite) || !Number.isFinite(value.yaw) ||
          !Number.isFinite(value.pitch) || Math.abs(value.pitch) > 90) return null;
      return { position: value.camera_pos, yaw: value.yaw % 360, pitch: value.pitch };
    } catch {
      return null;
    }
  }

  function moveToViewpoint(camera) {
    const yaw = camera.yaw * Math.PI / 180;
    const pitch = camera.pitch * Math.PI / 180;
    const direction = [-Math.sin(yaw) * Math.cos(pitch), Math.sin(pitch), -Math.cos(yaw) * Math.cos(pitch)];
    view.target = camera.position.map((coordinate, index) => coordinate + direction[index] * view.distance);
    view.yaw = camera.yaw;
    view.pitch = camera.pitch;
    requestDraw();
  }

  function toolTipClasses(name, result) {
    if (result && isToolError(result.response)) return ['tip-red'];
    if (name === 'export_litematic') return ['tip-export'];
    if (name === 'validate') return [`tip-${validationTipState(result)}`];
    if (name === 'undo') return ['tip-orange'];
    if (name.startsWith('layer_') || name === 'clear_layer' || name === 'copy_layer') return ['tip-layer'];
    if (isPlacementTool(name)) return ['tip-placement'];
    return [];
  }

  function validationTipState(result) {
    if (!result) return 'yellow';
    try {
      const value = JSON.parse(result.response);
      if (value?.error != null || value?.ok === false || (Array.isArray(value?.errors) && value.errors.length > 0)) {
        return 'red';
      }
      if (value?.ok === true) {
        return Array.isArray(value.warnings) && value.warnings.length > 0 ? 'yellow' : 'green';
      }
    } catch {
      return 'yellow';
    }
    return 'yellow';
  }

  function isPlacementTool(name) {
    return [
      'place', 'fill', 'replace', 'fill_weighted', 'replace_weighted', 'shell', 'hollow_shell',
      'outline', 'line', 'slope', 'ball', 'cylinder', 'cone', 'torus', 'copy', 'move',
      'mirror', 'rotate', 'clear', 'paste',
    ].includes(name);
  }

  function appendToolField(parent, labelText, value, failed = false) {
    const field = document.createElement('div');
    field.className = 'tool-field';
    const label = document.createElement('span');
    label.className = 'tool-field-label';
    label.textContent = labelText;
    const message = document.createElement('pre');
    message.className = `event-message${failed ? ' tool-failed' : ''}`;
    message.textContent = value;
    field.append(label, message);
    parent.append(field);
  }

  function isToolError(response) {
    try {
      const value = JSON.parse(response);
      return value !== null && typeof value === 'object' && value.error != null;
    } catch {
      return false;
    }
  }

  function showEvents(events) {
    const signature = JSON.stringify(events.map(event => [event.id, event.kind, event.message, event.affected]));
    if (signature === latestEventsSignature) return;
    latestEventsSignature = signature;
    if (highlightedEvent !== null && !events.some(event => event.id === highlightedEvent)) clearHighlight();
    const expanded = new Set([...eventsBox.querySelectorAll('details.tool-card[open]')]
      .map(card => card.dataset.cardKey));
    const wasAtBottom = eventsBox.scrollHeight - eventsBox.scrollTop - eventsBox.clientHeight < 20;
    eventsBox.replaceChildren();
    if (!events.length) {
      const empty = document.createElement('div');
      empty.className = 'empty-log';
      empty.innerHTML = '<span class="empty-icon">✳</span><p>Your build story<br>will unfold here.</p>';
      eventsBox.append(empty);
      if (wasAtBottom) eventsBox.scrollTop = eventsBox.scrollHeight;
      return;
    }
    for (const card of buildEventCards(events)) {
      const element = card.type === 'event' ? addEvent(card.event) : addToolCard(card);
      if (card.type !== 'event') element.open = expanded.has(element.dataset.cardKey);
      eventsBox.append(element);
    }
    updateHighlightButtons();
    if (wasAtBottom) eventsBox.scrollTop = eventsBox.scrollHeight;
  }

  function displayState(state) {
    connection.classList.add('connected');
    connection.innerHTML = '<i></i> Connected';
    blockCount.textContent = state.block_count.toLocaleString();
    const usage = state.usage;
    if (!usage || !usage.requests) {
      usageStatus.textContent = 'No model usage yet';
      usageStatus.title = '';
    } else {
      const input = Number.isSafeInteger(usage.input_tokens) ? usage.input_tokens.toLocaleString() : '?';
      const output = Number.isSafeInteger(usage.output_tokens) ? usage.output_tokens.toLocaleString() : '?';
      if (typeof usage.estimated_cost_usd === 'number' && Number.isFinite(usage.estimated_cost_usd)) {
        const label = usage.cost_complete ? 'Total estimated cost' : 'Known cost subtotal';
        const marker = usage.cost_complete ? '≈' : '≥';
        usageStatus.textContent = `${label}: ${marker}$${usage.estimated_cost_usd.toFixed(6)} USD`;
      } else {
        usageStatus.textContent = 'Total estimated cost: unavailable';
      }
      const tokens = usage.has_token_usage
        ? `${input} input / ${output} output tokens${usage.tokens_complete ? '' : ' (partial)'}`
        : 'Token usage unavailable';
      usageStatus.title = `${usage.requests} completed model calls; ${tokens}. ${usage.cost_complete
        ? 'Estimated using cost reported or calculated by Rig.'
        : 'Some completed calls had missing or incomplete pricing; in-flight failed calls may also be unreported.'}`;
    }
    const question = typeof state.feedback_question === 'string' ? state.feedback_question : '';
    if (question && question !== previousFeedbackQuestion) activateInputTab(inputTabs[0]);
    previousFeedbackQuestion = question;
    feedbackQuestion.hidden = !question;
    feedbackQuestion.textContent = question;
    runStopping = state.phase === 'stopping';
    agentRunning = state.running;
    updateSchematicControls();
    stopButton.hidden = !state.running;
    uploadSchematic.hidden = state.running;
    stopButton.disabled = runStopping || stopBusy;
    stopButton.textContent = runStopping ? 'Stopping…' : 'Stop agent';
    sendButton.disabled = runStopping || promptBusy;
    phasePill.className = `phase-pill ${state.phase}`;
    const labels = { idle: 'Waiting', running: question ? 'Feedback needed' : 'Building', stopping: 'Stopping', stopped: 'Stopped', completed: 'Complete', error: 'Needs attention' };
    phasePill.innerHTML = `<i></i> ${labels[state.phase] || state.phase}`;
    promptLabel.textContent = question ? 'YOUR FEEDBACK'
      : schematicFile.files && schematicFile.files.length ? 'DESCRIBE YOUR COMPLETION' : 'DESCRIBE YOUR BUILD';
    sendLabel.textContent = question ? 'Send feedback'
      : state.running ? 'Send direction'
        : 'Start building';
    download.classList.toggle('disabled', !state.download_ready);
    download.setAttribute('aria-disabled', String(!state.download_ready));
    if (state.completed) document.querySelector('#world-name').textContent = 'Build complete';
    else if (state.phase === 'stopping') document.querySelector('#world-name').textContent = 'Stopping agent';
    else if (state.phase === 'stopped') document.querySelector('#world-name').textContent = 'Build stopped';
    else if (question) document.querySelector('#world-name').textContent = 'Waiting for feedback';
    else if (state.running) document.querySelector('#world-name').textContent = 'Agent at work';
    else document.querySelector('#world-name').textContent = 'Untitled build';
    if (state.error) {
      formError.textContent = state.error;
    } else if (formError.dataset.kind === 'run') {
      formError.textContent = '';
      delete formError.dataset.kind;
    }
    showEvents(state.events);
    if (Number.isSafeInteger(state.pack_revision) && state.pack_revision !== serverPackRevision) {
      loadServerDefaultPack(state.pack_revision);
    }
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
      await checkResponse(response, 'Status request failed');
      displayState(await response.json());
    } catch (error) {
      connection.classList.remove('connected');
      connection.innerHTML = '<i></i> Reconnecting';
    } finally {
      pollBusy = false;
    }
  }

  for (const [index, tab] of inputTabs.entries()) {
    tab.addEventListener('click', () => activateInputTab(tab));
    tab.addEventListener('keydown', event => {
      if (event.altKey || event.ctrlKey || event.metaKey) return;
      let nextIndex;
      if (event.key === 'ArrowRight') nextIndex = (index + 1) % inputTabs.length;
      else if (event.key === 'ArrowLeft') nextIndex = (index + inputTabs.length - 1) % inputTabs.length;
      else if (event.key === 'Home') nextIndex = 0;
      else if (event.key === 'End') nextIndex = inputTabs.length - 1;
      else return;
      event.preventDefault();
      activateInputTab(inputTabs[nextIndex], true);
    });
  }

  uploadSchematic.addEventListener('click', () => schematicFile.click());
  schematicFile.addEventListener('change', () => {
    updateSchematicSelection();
    formError.textContent = '';
    previewSchematic(schematicFile.files && schematicFile.files[0]);
  });
  clearSchematic.addEventListener('click', () => {
    schematicFile.value = '';
    updateSchematicSelection();
    formError.textContent = '';
    previewSchematic(null);
  });

  temperature.addEventListener('input', () => {
    temperatureValue.value = String(Number(temperature.value));
  });
  thinkingEffort.addEventListener('change', updateTemperatureVisibility);
  modelInput.addEventListener('input', requestModelCapabilities);

  form.addEventListener('submit', async event => {
    event.preventDefault();
    if (runStopping) return;
    formError.textContent = '';
    const prompt = promptBox.value.trim();
    if (!prompt) {
      formError.textContent = 'Write a prompt before sending.';
      activateInputTab(inputTabs[0]);
      promptBox.focus();
      return;
    }
    const selectedSchematic = schematicFile.files && schematicFile.files[0];
    const startingCompletion = !agentRunning && Boolean(selectedSchematic);
    if (startingCompletion && imageInputSupported.checked === false && !imageInputSupported.indeterminate) {
      formError.textContent = 'The selected model does not support image input. Choose a vision-capable model in Model settings.';
      activateInputTab(inputTabs[1]);
      return;
    }
    if (startingCompletion && selectedSchematic) {
      if (!selectedSchematic.name.toLowerCase().endsWith('.litematic')) {
        formError.textContent = 'Choose a file with the .litematic extension.';
        activateInputTab(inputTabs[0]);
        uploadSchematic.focus();
        return;
      }
      if (selectedSchematic.size > 16 * 1024 * 1024) {
        formError.textContent = 'The schematic file must be at most 16 MiB.';
        activateInputTab(inputTabs[0]);
        uploadSchematic.focus();
        return;
      }
    }
    promptBusy = true;
    sendButton.disabled = true;
    updateSchematicControls();
    try {
      let response;
      if (startingCompletion) {
        const data = new FormData();
        data.append('prompt', prompt);
        data.append('thinking_effort', thinkingEffort.value);
        data.append('temperature', temperature.disabled ? '' : String(Number(temperature.value)));
        data.append('model', modelInput.value.trim());
        data.append('schematic', selectedSchematic, selectedSchematic.name);
        response = await fetch('/api/completion', { method: 'POST', body: data });
      } else {
        response = await fetch('/api/prompt', {
          method: 'POST', headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            prompt,
            thinking_effort: thinkingEffort.value,
            temperature: temperature.disabled ? null : Number(temperature.value),
            model: modelInput.value.trim() || null,
          }),
        });
      }
      await checkResponse(response, 'Could not send prompt');
      const body = await response.json().catch(() => ({}));
      promptBox.value = '';
      if (startingCompletion) {
        schematicFile.value = '';
        updateSchematicSelection();
        previewSchematic(null);
      }
      formError.textContent = body.message || '';
      formError.dataset.kind = 'run';
      await pollState();
    } catch (error) {
      formError.textContent = error.message || 'Could not send prompt.';
    } finally {
      promptBusy = false;
      sendButton.disabled = runStopping;
      updateSchematicControls();
    }
  });

  stopButton.addEventListener('click', async () => {
    if (stopBusy || runStopping) return;
    stopBusy = true;
    stopButton.disabled = true;
    formError.textContent = '';
    try {
      const response = await fetch('/api/stop', {
        method: 'POST', headers: { 'X-Requested-With': 'MinecraftBuildHarness' },
      });
      await checkResponse(response, 'Could not stop the agent');
      const body = await response.json().catch(() => ({}));
      formError.textContent = body.message || 'Stopping the agent.';
      formError.dataset.kind = 'run';
      await pollState();
    } catch (error) {
      formError.textContent = error.message || 'Could not stop the agent.';
    } finally {
      stopBusy = false;
      stopButton.disabled = runStopping;
    }
  });

  download.addEventListener('click', event => {
    if (download.classList.contains('disabled')) event.preventDefault();
  });

  viewport.addEventListener('contextmenu', event => event.preventDefault());
  viewport.addEventListener('pointerdown', event => {
    if (event.button !== 0 && event.button !== 1 && event.button !== 2) return;
    viewport.focus({ preventScroll: true });
    viewport.setPointerCapture(event.pointerId);
    drag = { x: event.clientX, y: event.clientY, pan: event.button !== 0 || event.shiftKey };
  });
  viewport.addEventListener('keydown', event => {
    if (event.altKey || event.ctrlKey || event.metaKey) return;
    const key = event.key.toLowerCase();
    const movementKey = event.code === 'ShiftLeft' || event.code === 'ShiftRight'
      ? event.code.toLowerCase()
      : event.code === 'Space' ? 'space'
        : ['w', 'a', 's', 'd'].includes(key) ? key : null;
    if (!movementKey) return;
    event.preventDefault();
    movementKeys.add(movementKey);
    startMoving();
  });
  viewport.addEventListener('keyup', event => {
    const key = event.key.toLowerCase();
    const movementKey = event.code === 'ShiftLeft' || event.code === 'ShiftRight'
      ? event.code.toLowerCase()
      : event.code === 'Space' ? 'space'
        : ['w', 'a', 's', 'd'].includes(key) ? key : null;
    if (!movementKey || !movementKeys.has(movementKey)) return;
    event.preventDefault();
    movementKeys.delete(movementKey);
    if (!movementKeys.size) stopMoving();
  });
  viewport.addEventListener('focusout', event => {
    if (!viewport.contains(event.relatedTarget)) stopMoving();
  });
  window.addEventListener('blur', stopMoving);
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) stopMoving();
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
      view.pitch = Math.max(-89, Math.min(89, view.pitch + dy * .4));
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

  requestModelCapabilities();
  loadModels();
  pollState();
  window.setInterval(pollState, 1100);
})();