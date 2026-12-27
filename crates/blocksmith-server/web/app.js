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
  const maxTurns = document.querySelector('#max-turns');
  const maxTurnsValue = document.querySelector('#max-turns-value');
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
  const sessionInput = document.querySelector('#session-id');
  const copySessionButton = document.querySelector('#copy-session-id');
  const sessionStatus = document.querySelector('#session-status');
  const joinSessionButton = document.querySelector('#join-session');
  const agentSelect = document.querySelector('#agent-select');
  const directionsBox = document.querySelector('#directions');
  const activityTabs = [...document.querySelectorAll('.activity-tab')];
  const layerList = document.querySelector('#layer-list');
  const layersStatus = document.querySelector('#layers-status');
  const savedBuildList = document.querySelector('#saved-build-list');
  const savedBuildsStatus = document.querySelector('#saved-builds-status');
  const savedBuildReturn = document.querySelector('#saved-build-return');

  const newSessionAction = '__new_session__';
  const maxTurnOptions = [32, 64, 128, 256, 512, 'infinity'];
  const knownSessionsStorageKey = 'blocksmith.knownSessions';
  const sessionRecords = new Map();
  const knownSessionIds = [];
  const hiddenLayersBySession = new Map();
  let publicSessionsEnabled = false;
  let publicSessionsChecked = false;
  let publicSessionsBusy = false;
  let maxUploadBytes = 1024 * 1024;
  let sessionId = '';
  let agentId = '';
  let sessionGeneration = 0;
  let agentGeneration = 0;
  let sessionRequestSequence = 0;
  let sessionPending = false;
  let sessionExpired = false;
  const sessionPath = id => `/api/sessions/${encodeURIComponent(id)}`;
  const agentPath = (session, agent) => `${sessionPath(session)}/agents/${encodeURIComponent(agent)}`;
  const agentSelection = (session, agent) => `agent:${encodeURIComponent(JSON.stringify([session, agent]))}`;
  const sessionSelection = session => `session:${encodeURIComponent(session)}`;
  const current = (session, agent) => session === sessionGeneration && agent === agentGeneration;

  function getSessionRecord(id) {
    let record = sessionRecords.get(id);
    if (!record) {
      record = { agents: [], expired: false, loaded: false, refreshSequence: 0 };
      sessionRecords.set(id, record);
    }
    return record;
  }

  function saveKnownSessionIds() {
    try {
      const activeIds = knownSessionIds.filter(id => !getSessionRecord(id).expired);
      window.localStorage.setItem(knownSessionsStorageKey, JSON.stringify(activeIds));
    } catch {
      // Session switching remains available for this page when browser storage is disabled.
    }
  }

  function rememberSession(id) {
    const record = getSessionRecord(id);
    record.expired = false;
    record.refreshSequence++;
    const previousIndex = knownSessionIds.indexOf(id);
    if (previousIndex >= 0) knownSessionIds.splice(previousIndex, 1);
    knownSessionIds.push(id);
    while (knownSessionIds.length > 32) {
      const forgotten = knownSessionIds.shift();
      if (forgotten !== sessionId) sessionRecords.delete(forgotten);
    }
    saveKnownSessionIds();
    renderAgentSelector();
  }

  function markSessionExpired(id) {
    const record = getSessionRecord(id);
    record.expired = true;
    record.loaded = true;
    record.refreshSequence++;
    saveKnownSessionIds();
    renderAgentSelector();
  }

  function loadKnownSessions() {
    try {
      const stored = JSON.parse(window.localStorage.getItem(knownSessionsStorageKey) || '[]');
      if (!Array.isArray(stored)) return;
      for (const id of stored) {
        if (typeof id === 'string' && id.trim() && !knownSessionIds.includes(id)) {
          knownSessionIds.push(id);
          getSessionRecord(id);
        }
      }
      while (knownSessionIds.length > 32) {
        const forgotten = knownSessionIds.shift();
        sessionRecords.delete(forgotten);
      }
    } catch {
      // A malformed or unavailable browser storage entry does not block the current session.
    }
  }

  function updateSessionSummary(id, state) {
    const record = getSessionRecord(id);
    record.refreshSequence++;
    record.loaded = true;
    record.expired = false;
    record.agents = Array.isArray(state.agents) ? state.agents : [];
    renderAgentSelector();
  }

  function renderAgentSelector() {
    const options = document.createDocumentFragment();
    const newAgent = document.createElement('option');
    newAgent.value = '';
    newAgent.textContent = '+ New agent in this session';
    options.append(newAgent);
    const newSession = document.createElement('option');
    newSession.value = newSessionAction;
    newSession.textContent = '+ New session';
    options.append(newSession);

    for (const id of knownSessionIds) {
      const record = getSessionRecord(id);
      const group = document.createElement('optgroup');
      const shortId = id.length > 12 ? `${id.slice(0, 8)}…${id.slice(-3)}` : id;
      group.label = `Session ${shortId}${id === sessionId ? ' · current' : ''}${record.expired ? ' · expired' : ''}`;

      if (id !== sessionId) {
        const open = document.createElement('option');
        open.value = sessionSelection(id);
        open.textContent = record.expired ? 'Session expired' : 'Open this session';
        open.disabled = record.expired;
        group.append(open);
      }
      if (!record.agents.length) {
        const empty = document.createElement('option');
        empty.disabled = true;
        empty.textContent = record.expired ? 'No active agents' : record.loaded ? 'No agents yet' : 'Checking agents…';
        group.append(empty);
      }
      for (const agent of [...record.agents].sort((a, b) => a.agent_id.localeCompare(b.agent_id))) {
        const option = document.createElement('option');
        option.value = agentSelection(id, agent.agent_id);
        option.textContent = `${agent.agent_id} · ${agent.phase}${agent.error ? ' · error' : ''}`;
        option.disabled = record.expired;
        group.append(option);
      }
      options.append(group);
    }

    agentSelect.replaceChildren(options);
    agentSelect.value = agentId && sessionId ? agentSelection(sessionId, agentId) : '';
  }

  function decodeSelection(value) {
    if (value.startsWith('agent:')) {
      try {
        const target = JSON.parse(decodeURIComponent(value.slice('agent:'.length)));
        if (Array.isArray(target) && target.length === 2 && target.every(item => typeof item === 'string')) {
          return { kind: 'agent', session: target[0], agent: target[1] };
        }
      } catch {
        return null;
      }
    }
    if (value.startsWith('session:')) {
      try {
        return { kind: 'session', session: decodeURIComponent(value.slice('session:'.length)) };
      } catch {
        return null;
      }
    }
    return null;
  }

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
  let agentReadOnly = false;
  let latestLayerState = null;
  let latestLayerStateSignature = '';
  let layerMutationBusy = false;
  let latestSavedBuilds = [];
  let savedBuildsSignature = '';
  let selectedSavedBuild = null;

  function errorText(error, fallback) {
    return (error && error.message) || (typeof error === 'string' && error) || fallback;
  }

  function updateSendButton() {
    sendButton.disabled = sessionPending || sessionExpired || runStopping || promptBusy
      || agentReadOnly || (Boolean(agentId) && !agentRunning);
  }

  function updateSessionControls() {
    const disabled = sessionPending || promptBusy;
    joinSessionButton.disabled = disabled;
    sessionInput.disabled = disabled;
    agentSelect.disabled = disabled;
    copySessionButton.disabled = disabled || !sessionInput.value.trim();
    updateSendButton();
  }

  function activateInputTab(tab, focus = false) {
    for (const inputTab of inputTabs) {
      const selected = inputTab === tab;
      inputTab.setAttribute('aria-selected', String(selected));
      inputTab.tabIndex = selected ? 0 : -1;
      document.getElementById(inputTab.getAttribute('aria-controls')).hidden = !selected;
    }
    if (!sessionId && !agentId) {
      sendLabel.textContent = tab === inputTabs[0] ? 'Start agent in new session' : 'Start agent in this session';
    }
    if (focus) tab.focus();
  }

  function activateActivityTab(tab, focus = false) {
    const activeTab = activityTabs.find(activityTab => activityTab.getAttribute('aria-selected') === 'true');
    if (activeTab && activeTab !== tab && selectedSavedBuild) restoreLiveScene();
    for (const activityTab of activityTabs) {
      const selected = activityTab === tab;
      activityTab.setAttribute('aria-selected', String(selected));
      activityTab.tabIndex = selected ? 0 : -1;
      document.getElementById(activityTab.getAttribute('aria-controls')).hidden = !selected;
    }
    if (focus) tab.focus();
  }

  function hiddenLayersFor(id) {
    let hidden = hiddenLayersBySession.get(id);
    if (!hidden) {
      hidden = new Set();
      hiddenLayersBySession.set(id, hidden);
    }
    return hidden;
  }

  function renderLayers(state, force = false, statusText = null, statusError = false) {
    const signature = JSON.stringify(state || null);
    latestLayerState = state;
    if (!force && signature === latestLayerStateSignature) return;
    latestLayerStateSignature = signature;
    layerList.replaceChildren();
    const layers = state && Array.isArray(state.layers) ? state.layers : [];
    if (!sessionId) {
      layersStatus.textContent = 'Join a session to manage layers.';
      layersStatus.classList.remove('error');
      return;
    }
    if (!layers.length) {
      layersStatus.textContent = 'No layers in this build yet.';
      layersStatus.classList.remove('error');
      return;
    }

    layersStatus.textContent = statusText || 'Visibility changes apply only to your view.';
    layersStatus.classList.toggle('error', statusError);
    const hidden = hiddenLayersFor(sessionId);
    const layerNames = new Set(layers.map(layer => layer.name));
    for (const name of hidden) {
      if (!layerNames.has(name)) hidden.delete(name);
    }
    for (const layer of layers) {
      const row = document.createElement('div');
      row.className = 'layer-row';
      const name = document.createElement('span');
      name.className = 'layer-name';
      name.textContent = layer.name;
      const metadata = document.createElement('span');
      metadata.className = 'layer-meta';
      const count = Number.isSafeInteger(layer.blocks) ? layer.blocks.toLocaleString() : '0';
      metadata.textContent = `${count} blocks${state.active_layer === layer.name ? ' · Active' : ''}`;

      const visibleLabel = document.createElement('label');
      visibleLabel.className = 'layer-toggle';
      const visible = document.createElement('input');
      visible.type = 'checkbox';
      visible.checked = !hidden.has(layer.name);
      visible.setAttribute('aria-label', `${layer.name} visible`);
      visible.addEventListener('change', () => {
        if (visible.checked) hidden.delete(layer.name);
        else hidden.add(layer.name);
        sceneFetchSequence++;
        sceneRevision = -1;
        scheduleSceneFetch();
      });
      visibleLabel.append(visible, document.createTextNode('Visible'));

      const enabledLabel = document.createElement('label');
      enabledLabel.className = 'layer-toggle';
      const enabled = document.createElement('input');
      enabled.type = 'checkbox';
      enabled.checked = layer.enabled === true;
      enabled.disabled = layerMutationBusy || layer.name === 'default' || layer.read_only === true;
      enabled.setAttribute('aria-label', `${layer.name} enabled`);
      enabled.addEventListener('change', () => setLayerEnabled(layer.name, enabled.checked));
      enabledLabel.append(enabled, document.createTextNode('Enabled'));

      row.append(name, metadata, visibleLabel, enabledLabel);
      layerList.append(row);
    }
  }

  function updateSavedBuildButtons() {
    for (const button of savedBuildList.querySelectorAll('.saved-build-row')) {
      button.setAttribute('aria-pressed', String(
        Boolean(selectedSavedBuild && selectedSavedBuild.name === button.dataset.savedName),
      ));
    }
  }

  function showSavedBuildListStatus() {
    savedBuildsStatus.classList.remove('error');
    savedBuildsStatus.textContent = !sessionId || sessionExpired
      ? 'Join a session to see saved builds.'
      : latestSavedBuilds.length
        ? 'Select a saved build to render it independently; the live world is unchanged.'
        : 'The model has not saved any builds in this session.';
  }

  function renderSavedBuilds(builds, force = false) {
    latestSavedBuilds = Array.isArray(builds) ? builds : [];
    const signature = JSON.stringify(latestSavedBuilds);
    if (!force && signature === savedBuildsSignature) return;
    savedBuildsSignature = signature;
    savedBuildList.replaceChildren();
    if (!sessionId || sessionExpired) {
      savedBuildsStatus.textContent = 'Join a session to see saved builds.';
      savedBuildsStatus.classList.remove('error');
      return;
    }
    if (!latestSavedBuilds.length) {
      savedBuildsStatus.textContent = 'The model has not saved any builds in this session.';
      savedBuildsStatus.classList.remove('error');
    } else {
      savedBuildsStatus.textContent = 'Select a saved build to render it independently; the live world is unchanged.';
      savedBuildsStatus.classList.remove('error');
    }

    for (const build of latestSavedBuilds) {
      if (!build || typeof build.name !== 'string' || !Array.isArray(build.size) || build.size.length !== 3) continue;
      const button = document.createElement('button');
      button.type = 'button';
      button.className = 'saved-build-row';
      button.dataset.savedName = build.name;
      button.setAttribute('aria-pressed', String(
        Boolean(selectedSavedBuild && selectedSavedBuild.name === build.name),
      ));
      const name = document.createElement('span');
      name.className = 'saved-build-name';
      name.textContent = build.name;
      const metadata = document.createElement('span');
      metadata.className = 'saved-build-meta';
      const dimensions = build.size.map(value => Number.isSafeInteger(value) ? value : '?').join(' × ');
      const count = Number.isSafeInteger(build.block_count) ? build.block_count.toLocaleString() : '?';
      metadata.textContent = `${dimensions} · ${count} blocks`;
      button.append(name, metadata);
      savedBuildList.append(button);
    }

    if (selectedSavedBuild && selectedSavedBuild.sessionId === sessionId) {
      const latest = latestSavedBuilds.find(build => build && build.name === selectedSavedBuild.name);
      if (!latest) {
        restoreLiveScene();
      } else if (latest.revision !== selectedSavedBuild.revision) {
        previewSavedBuild(latest);
      }
    }
    updateSavedBuildButtons();
  }

  async function setLayerEnabled(name, enabled) {
    if (!sessionId || sessionExpired || layerMutationBusy) return;
    const id = sessionId;
    const session = sessionGeneration;
    layerMutationBusy = true;
    let statusText = `${name} ${enabled ? 'enabled' : 'disabled'}.`;
    let statusError = false;
    renderLayers(latestLayerState, true, 'Updating layer…');
    try {
      const response = await fetch(`${sessionPath(id)}/layers/${encodeURIComponent(name)}`, {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ enabled }),
      });
      await checkResponse(response, 'Could not update layer');
      const body = await response.json();
      if (session !== sessionGeneration || id !== sessionId) return;
      renderLayers(body.layers, true);
      if (Number.isSafeInteger(body.revision)) latestRevision = Math.max(latestRevision, body.revision);
      sceneFetchSequence++;
      sceneRevision = -1;
      scheduleSceneFetch();
    } catch (error) {
      if (session !== sessionGeneration || id !== sessionId) return;
      statusText = errorText(error, 'Could not update layer.');
      statusError = true;
    } finally {
      layerMutationBusy = false;
      if (session === sessionGeneration && id === sessionId) {
        renderLayers(latestLayerState, true, statusText, statusError);
      }
    }
  }

  function uploadLimitLabel() {
    if (maxUploadBytes % (1024 * 1024) === 0) return `${maxUploadBytes / (1024 * 1024)} MiB`;
    if (maxUploadBytes % 1024 === 0) return `${maxUploadBytes / 1024} KiB`;
    return `${maxUploadBytes} bytes`;
  }

  function uploadLimitMessage() {
    return maxUploadBytes === 0
      ? 'Schematic uploads are disabled.'
      : `The schematic file must be at most ${uploadLimitLabel()}.`;
  }

  function updateUploadVisibility() {
    const uploadsDisabled = maxUploadBytes === 0;
    uploadSchematic.hidden = uploadsDisabled || Boolean(agentId);
    uploadSchematic.setAttribute('aria-label', uploadsDisabled
      ? 'Schematic uploads are disabled'
      : `Upload a .litematic schematic, up to ${uploadLimitLabel()}`);
  }

  function updateSchematicSelection() {
    const file = schematicFile.files && schematicFile.files[0];
    const hasSchematic = Boolean(file);
    schematicSelection.hidden = !hasSchematic;
    schematicName.textContent = file ? file.name : '';
    if (agentReadOnly) {
      promptLabel.textContent = 'SUBAGENT (VIEW ONLY)';
      promptBox.placeholder = 'Viewing a subagent run. Feedback is disabled.';
      return;
    }
    promptLabel.textContent = hasSchematic ? 'DESCRIBE YOUR COMPLETION' : 'DESCRIBE YOUR BUILD';
    promptBox.placeholder = hasSchematic
      ? 'Extend the uploaded build with a matching entrance and roof...'
      : 'A cozy hillside cabin with a stone chimney...';
  }

  function updateSchematicControls() {
    const disabled = sessionPending || sessionExpired || agentReadOnly || Boolean(agentId) || promptBusy;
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
    updateTemperatureDisplay();
  }

  function updateTemperatureDisplay() {
    const selected = Number(temperature.value);
    temperatureValue.value = String(selected);
    if (selected < 1.3) {
      temperature.style.removeProperty('--temperature-accent');
      return;
    }
    const max = Number(temperature.max);
    const progress = max > 1.3 ? Math.min((selected - 1.3) / (max - 1.3), 1) : 1;
    const hue = 32 * (1 - progress);
    temperature.style.setProperty('--temperature-accent', `hsl(${hue} 90% 58%)`);
  }

  function selectedMaxTurns() {
    return maxTurnOptions[Number(maxTurns.value)];
  }

  function updateMaxTurnsValue() {
    const value = selectedMaxTurns();
    maxTurnsValue.value = value === 'infinity' ? '∞' : String(value);
    maxTurns.setAttribute('aria-valuetext', value === 'infinity' ? 'Infinity turns' : `${value} turns`);
    maxTurns.classList.toggle('infinity-selected', value === 'infinity');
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
    const error = new Error(body.error || `${fallback} (${response.status})`);
    error.status = response.status;
    throw error;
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
      if (sequence !== packSequence) return;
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
      if (sequence !== packSequence) return;
      module.clear_resource_pack();
      updateResourcePack('', sequence);
    });
  });

  function scheduleSceneFetch(delay = 0) {
    if (!sessionId || sessionExpired || schematicPreviewPending || schematicPreviewActive) return;
    if (sceneBusy) {
      scenePending = true;
      return;
    }
    window.clearTimeout(sceneRetryTimer);
    sceneRetryTimer = window.setTimeout(fetchScene, delay);
  }

  async function fetchScene() {
    if (!sessionId || sessionExpired || sceneBusy || !renderer || schematicPreviewPending || schematicPreviewActive) return;
    sceneBusy = true;
    scenePending = false;
    const sequence = sceneFetchSequence;
    const session = sessionGeneration;
    const agent = agentGeneration;
    const id = sessionId;
    try {
      const query = new URLSearchParams();
      const hidden = [...hiddenLayersFor(id)];
      if (hidden.length) query.set('hidden_layers', hidden.join(','));
      const suffix = query.size ? `?${query}` : '';
      const response = await fetch(`${sessionPath(id)}/scene${suffix}`, { cache: 'no-store' });
      await checkResponse(response, 'Scene request failed');
      const scene = await response.json();
      if (!current(session, agent)) return;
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
      if (!current(session, agent)) return;
      if (sequence === sceneFetchSequence && !schematicPreviewPending && !schematicPreviewActive) {
        setRenderError(errorText(error, 'The world snapshot could not be loaded.'));
        sceneRetryTimer = window.setTimeout(fetchScene, 1400);
      } else if (!schematicPreviewPending && !schematicPreviewActive) {
        scenePending = true;
      }
    } finally {
      if (!current(session, agent)) return;
      sceneBusy = false;
      if (scenePending) scheduleSceneFetch(80);
    }
  }

  function restoreLiveScene() {
    schematicPreviewSequence++;
    schematicPreviewPending = false;
    schematicPreviewActive = false;
    selectedSavedBuild = null;
    savedBuildReturn.hidden = true;
    showSavedBuildListStatus();
    updateSavedBuildButtons();
    sceneFetchSequence++;
    scenePending = false;
    sceneRevision = -1;
    scheduleSceneFetch();
  }

  async function previewSavedBuild(build) {
    if (!sessionId || sessionExpired || !build || typeof build.name !== 'string') return;
    const sequence = ++schematicPreviewSequence;
    const session = sessionGeneration;
    const agent = agentGeneration;
    const id = sessionId;
    const selection = { sessionId: id, name: build.name, revision: build.revision };
    selectedSavedBuild = selection;
    updateSavedBuildButtons();
    savedBuildsStatus.textContent = `Rendering “${build.name}”…`;
    savedBuildsStatus.classList.remove('error');
    schematicPreviewPending = true;
    schematicPreviewActive = false;
    sceneFetchSequence++;
    scenePending = false;
    window.clearTimeout(sceneRetryTimer);
    const query = new URLSearchParams({ name: build.name });

    try {
      const response = await fetch(`${sessionPath(id)}/saved-scene?${query}`, { cache: 'no-store' });
      await checkResponse(response, 'Could not load the saved build');
      const scene = await response.json();
      if (scene.name !== build.name || !Number.isSafeInteger(scene.revision) ||
          !Array.isArray(scene.bounds) || scene.bounds.length !== 2 ||
          !scene.bounds.every(point => Array.isArray(point) && point.length === 3 && point.every(Number.isSafeInteger)) ||
          !Array.isArray(scene.voxels) || !scene.voxels.length) {
        throw new Error('The server returned an invalid saved build preview.');
      }
      const module = await rendererReady;
      if (!current(session, agent) || id !== sessionId || sequence !== schematicPreviewSequence ||
          selectedSavedBuild !== selection) return;
      schematicPreviewPending = false;
      schematicPreviewActive = true;
      selectedSavedBuild = { ...selection, revision: scene.revision };
      sceneFetchSequence++;
      scenePending = false;
      clearHighlight();
      module.set_scene(JSON.stringify({ voxels: scene.voxels }));
      voxelCount = scene.voxels.length;
      renderMessage.classList.toggle('hidden', voxelCount > 0);
      frameSchematicPreview(scene.bounds);
      savedBuildReturn.hidden = false;
      savedBuildsStatus.textContent = `Previewing “${scene.name}” · ${voxelCount.toLocaleString()} blocks. The current world has not changed.`;
      updateSavedBuildButtons();
      clearRenderError();
    } catch (error) {
      if (!current(session, agent) || id !== sessionId || sequence !== schematicPreviewSequence ||
          selectedSavedBuild !== selection) return;
      restoreLiveScene();
      savedBuildsStatus.textContent = errorText(error, 'Could not preview the saved build.');
      savedBuildsStatus.classList.add('error');
    }
  }

  async function previewSchematic(file) {
    const sequence = ++schematicPreviewSequence;
    if (!file) {
      schematicPreviewPending = false;
      schematicPreviewActive = false;
      selectedSavedBuild = null;
      savedBuildReturn.hidden = true;
      updateSavedBuildButtons();
      showSavedBuildListStatus();
      sceneFetchSequence++;
      scenePending = false;
      sceneRevision = -1;
      scheduleSceneFetch();
      return;
    }

    selectedSavedBuild = null;
    savedBuildReturn.hidden = true;
    updateSavedBuildButtons();
    showSavedBuildListStatus();
    schematicPreviewPending = true;
    sceneFetchSequence++;
    scenePending = false;
    window.clearTimeout(sceneRetryTimer);
    if (!file.name.toLowerCase().endsWith('.litematic')) {
      finishSchematicPreviewError(sequence, 'Choose a file with the .litematic extension.');
      return;
    }
    if (maxUploadBytes === 0 || file.size > maxUploadBytes) {
      finishSchematicPreviewError(sequence, uploadLimitMessage());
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
    if (event.kind === 'thinking' && event.id !== undefined && event.id !== null) {
      article.dataset.eventId = String(event.id);
    }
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
    if (event.kind === 'thinking') message.tabIndex = 0;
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
    if (!sessionId || !agentId) return;
    if (highlightedEvent === eventId) {
      clearHighlight();
      return;
    }
    const sequence = ++highlightSequence;
    const session = sessionGeneration;
    const agent = agentGeneration;
    const path = agentPath(sessionId, agentId);
    highlightedEvent = eventId;
    if (renderer) renderer.set_highlights('[]');
    updateHighlightButtons();
    try {
      const response = await fetch(`${path}/events/${encodeURIComponent(eventId)}/affected`, { cache: 'no-store' });
      await checkResponse(response, 'Could not load affected positions');
      const positions = await response.json();
      if (!Array.isArray(positions) || !positions.every(item => Array.isArray(item.pos) &&
          item.pos.length === 3 && item.pos.every(Number.isSafeInteger))) {
        throw new Error('The server returned invalid affected positions.');
      }
      const module = await rendererReady;
      if (!current(session, agent) || sequence !== highlightSequence) return;
      module.set_highlights(JSON.stringify(positions.map(item => item.pos)));
    } catch (error) {
      if (!current(session, agent) || sequence !== highlightSequence) return;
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
    const signature = JSON.stringify(events);
    if (signature === latestEventsSignature) return;
    latestEventsSignature = signature;
    if (highlightedEvent !== null && !events.some(event => event.id === highlightedEvent)) clearHighlight();
    const thinkingPositions = new Map();
    for (const article of eventsBox.querySelectorAll('.event.thinking[data-event-id]')) {
      const message = article.querySelector('.event-message');
      if (!message) continue;
      thinkingPositions.set(article.dataset.eventId, {
        scrollTop: message.scrollTop,
        focused: message === document.activeElement,
      });
    }
    const expanded = new Set([...eventsBox.querySelectorAll('details.tool-card[open]')]
      .map(card => card.dataset.cardKey));
    const previousScrollTop = eventsBox.scrollTop;
    const wasAtBottom = eventsBox.scrollHeight - eventsBox.scrollTop - eventsBox.clientHeight < 20;
    function restoreScrollPosition() {
      eventsBox.scrollTop = wasAtBottom ? eventsBox.scrollHeight : previousScrollTop;
      for (const article of eventsBox.querySelectorAll('.event.thinking[data-event-id]')) {
        const previous = thinkingPositions.get(article.dataset.eventId);
        if (!previous) continue;
        const message = article.querySelector('.event-message');
        if (!message) continue;
        message.scrollTop = previous.scrollTop;
        if (previous.focused) message.focus({ preventScroll: true });
      }
    }
    eventsBox.replaceChildren();
    if (!events.length) {
      const empty = document.createElement('div');
      empty.className = 'empty-log';
      empty.innerHTML = '<span class="empty-icon">✳</span><p>Your build story<br>will unfold here.</p>';
      eventsBox.append(empty);
      restoreScrollPosition();
      return;
    }
    for (const card of buildEventCards(events)) {
      const element = card.type === 'event' ? addEvent(card.event) : addToolCard(card);
      if (card.type !== 'event') element.open = expanded.has(element.dataset.cardKey);
      eventsBox.append(element);
    }
    updateHighlightButtons();
    restoreScrollPosition();
  }

  function displaySessionState(state) {
    if (Number.isSafeInteger(state.max_upload_bytes) && state.max_upload_bytes >= 0) {
      if (state.max_upload_bytes !== maxUploadBytes) {
        maxUploadBytes = state.max_upload_bytes;
        if (maxUploadBytes === 0 && schematicFile.files && schematicFile.files.length) {
          schematicFile.value = '';
          updateSchematicSelection();
          previewSchematic(null);
        }
        updateSchematicControls();
      }
      updateUploadVisibility();
    }
    connection.classList.add('connected');
    connection.innerHTML = '<i></i> Connected';
    blockCount.textContent = state.block_count.toLocaleString();
    download.classList.toggle('disabled', !state.download_ready);
    download.setAttribute('aria-disabled', String(!state.download_ready));
    renderLayers(state.layers);
    renderSavedBuilds(state.saved_builds || []);
    updateSessionSummary(sessionId, state);
    if (Number.isSafeInteger(state.pack_revision) && state.pack_revision !== serverPackRevision) {
      loadServerDefaultPack(state.pack_revision);
    }
    if (state.revision > latestRevision) {
      latestRevision = state.revision;
      scheduleSceneFetch();
    }
  }

  function displayAgentState(state) {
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
    directionsBox.replaceChildren();
    const directions = Array.isArray(state.directions) ? state.directions : [];
    directionsBox.hidden = !directions.length;
    if (directions.length) {
      const heading = document.createElement('strong');
      heading.textContent = 'Queued directions';
      directionsBox.append(heading);
      for (const direction of directions) {
        const item = document.createElement('p');
        item.textContent = direction;
        directionsBox.append(item);
      }
    }
    runStopping = state.phase === 'stopping';
    const agentYielded = state.phase === 'yielded';
    const agentBusy = state.phase === 'running' || state.phase === 'starting';
    agentRunning = agentBusy || agentYielded;
    agentReadOnly = state.read_only === true;
    promptBox.disabled = agentReadOnly;
    updateSchematicControls();
    stopButton.hidden = agentReadOnly || (!agentBusy && !runStopping);
    updateUploadVisibility();
    stopButton.disabled = agentReadOnly || runStopping || stopBusy;
    stopButton.textContent = runStopping ? 'Stopping…' : 'Stop agent';
    updateSendButton();
    phasePill.className = `phase-pill ${state.phase}`;
    const labels = { idle: 'Waiting', starting: 'Starting', running: question ? 'Feedback needed' : 'Building', yielded: 'Paused · awaiting input', stopping: 'Stopping', stopped: 'Stopped', completed: 'Complete', error: 'Needs attention' };
    const dot = document.createElement('i');
    phasePill.replaceChildren(dot, document.createTextNode(` ${labels[state.phase] || state.phase}`));
    if (agentReadOnly) {
      promptLabel.textContent = 'SUBAGENT (VIEW ONLY)';
      promptBox.placeholder = 'Viewing a subagent run. Feedback is disabled.';
    } else {
      promptLabel.textContent = question ? 'YOUR FEEDBACK'
        : agentYielded ? 'YOUR RESPONSE TO CONTINUE'
        : schematicFile.files && schematicFile.files.length ? 'DESCRIBE YOUR COMPLETION' : 'DESCRIBE YOUR BUILD';
      promptBox.placeholder = schematicFile.files && schematicFile.files.length
        ? 'Extend the uploaded build with a matching entrance and roof...'
        : 'A cozy hillside cabin with a stone chimney...';
    }
    sendLabel.textContent = question ? 'Send feedback'
      : agentYielded ? 'Continue agent' : agentRunning ? 'Send direction'
        : agentId ? 'Agent finished' : !sessionId && inputTabs[0].getAttribute('aria-selected') === 'true'
          ? 'Start agent in new session' : 'Start agent in this session';
    if (state.phase === 'completed') document.querySelector('#world-name').textContent = 'Build complete';
    else if (state.phase === 'stopping') document.querySelector('#world-name').textContent = 'Stopping agent';
    else if (state.phase === 'stopped') document.querySelector('#world-name').textContent = 'Build stopped';
    else if (agentYielded) document.querySelector('#world-name').textContent = 'Agent paused, ready for input';
    else if (question) document.querySelector('#world-name').textContent = 'Waiting for feedback';
    else if (agentRunning) document.querySelector('#world-name').textContent = 'Agent at work';
    else document.querySelector('#world-name').textContent = 'Untitled build';
    if (state.error) {
      formError.textContent = state.error;
      formError.dataset.kind = 'run';
    } else if (formError.dataset.kind === 'run') {
      formError.textContent = '';
      delete formError.dataset.kind;
    }
    showEvents(state.events || []);
  }

  async function pollState() {
    if (!sessionId || sessionExpired || pollBusy) return;
    pollBusy = true;
    const session = sessionGeneration;
    const agent = agentGeneration;
    const id = sessionId;
    const selected = agentId;
    try {
      const response = await fetch(`${sessionPath(id)}/state`, { cache: 'no-store' });
      if (response.status === 404 && current(session, agent)) {
        sessionExpired = true;
        renderLayers(null, true);
        latestSavedBuilds = [];
        savedBuildsSignature = '';
        restoreLiveScene();
        renderSavedBuilds([], true);
        markSessionExpired(id);
        sessionGeneration++;
        pollBusy = false;
        sceneBusy = false;
        schematicPreviewSequence++;
        sceneFetchSequence++;
        clearTimeout(sceneRetryTimer);
        clearHighlight();
        sessionStatus.textContent = 'Session not found or expired. Create a new session or join another.';
        sessionStatus.classList.add('error');
        connection.classList.remove('connected');
        connection.innerHTML = '<i></i> Session expired';
        updateSessionControls();
        stopButton.disabled = true;
        download.classList.add('disabled');
        download.setAttribute('aria-disabled', 'true');
        updateSchematicControls();
        return;
      }
      await checkResponse(response, 'Status request failed');
      const state = await response.json();
      if (!current(session, agent)) return;
      displaySessionState(state);
      if (selected) {
        const eventsResponse = await fetch(`${agentPath(id, selected)}/events`, { cache: 'no-store' });
        await checkResponse(eventsResponse, 'Agent status request failed');
        const events = await eventsResponse.json();
        if (!current(session, agent)) return;
        displayAgentState(events);
      } else {
        displayAgentState({ phase: 'idle', events: [], directions: [] });
      }
    } catch (error) {
      if (!current(session, agent)) return;
      connection.classList.remove('connected');
      connection.innerHTML = '<i></i> Reconnecting';
      if (selected) formError.textContent = errorText(error, 'Could not load agent status.');
    } finally {
      if (!current(session, agent)) return;
      pollBusy = false;
    }
  }

  async function refreshPublicSessions() {
    if (publicSessionsBusy) return;
    publicSessionsBusy = true;
    try {
      const response = await fetch('/api/sessions', { cache: 'no-store' });
      if (!response.ok) return;
      const body = await response.json();
      publicSessionsChecked = true;
      publicSessionsEnabled = Boolean(body.public_sessions);
      if (!publicSessionsEnabled || !Array.isArray(body.sessions)) return;
      let added = false;
      for (const id of body.sessions) {
        if (typeof id !== 'string' || !id.trim() || knownSessionIds.includes(id)) continue;
        knownSessionIds.push(id);
        getSessionRecord(id);
        added = true;
      }
      if (added) {
        saveKnownSessionIds();
        renderAgentSelector();
        await refreshKnownSessions();
      }
    } catch {
      // Public session discovery retries on the next interval.
    } finally {
      publicSessionsBusy = false;
    }
  }

  async function refreshKnownSessions() {
    const ids = knownSessionIds.filter(id => id !== sessionId && !getSessionRecord(id).expired);
    await Promise.all(ids.map(async id => {
      const record = getSessionRecord(id);
      const sequence = ++record.refreshSequence;
      try {
        const response = await fetch(`${sessionPath(id)}/state`, { cache: 'no-store' });
        if (sequence !== record.refreshSequence) return;
        if (response.status === 404) {
          markSessionExpired(id);
          return;
        }
        await checkResponse(response, 'Session status request failed');
        const state = await response.json();
        if (sequence === record.refreshSequence) updateSessionSummary(id, state);
      } catch {
        // Keep the last known summary so a temporary network failure does not hide agents.
      }
    }));
  }

  function selectAgent(id, preserveDraft = false) {
    agentGeneration++;
    agentId = id;
    pollBusy = false;
    sceneBusy = false;
    if (!preserveDraft) promptBusy = false;
    stopBusy = false;
    runStopping = false;
    previousFeedbackQuestion = '';
    latestEventsSignature = '';
    clearHighlight();
    if (!preserveDraft) schematicFile.value = '';
    updateSchematicSelection();
    if (!preserveDraft) restoreLiveScene();
    if (!preserveDraft) promptBox.value = '';
    formError.textContent = '';
    delete formError.dataset.kind;
    displayAgentState({ phase: 'idle', events: [], directions: [] });
    renderAgentSelector();
    updateSessionControls();
    if (agentId) sendButton.disabled = true;
    pollState();
  }

  async function openSession(id = '', targetAgent = null, preserveDraft = false, initial = false) {
    if (sessionPending || (promptBusy && !preserveDraft)) return false;
    const previousSessionId = sessionId;
    const previousAgentId = agentId;
    const sequence = ++sessionRequestSequence;
    sessionPending = true;
    updateSessionControls();
    sessionStatus.classList.remove('error');
    sessionStatus.textContent = id ? 'Joining session…' : 'Creating session…';
    try {
      const response = await fetch(id ? `${sessionPath(id)}/join` : '/api/sessions', { method: 'POST' });
      await checkResponse(response, 'Could not open session');
      const body = await response.json();
      if (sequence !== sessionRequestSequence) return false;
      if (typeof body.session_id !== 'string' || !body.session_id) throw new Error('Invalid session ID returned by server.');
      sessionGeneration++;
      sessionId = body.session_id;
      sessionExpired = false;
      latestSavedBuilds = [];
      savedBuildsSignature = '';
      selectedSavedBuild = null;
      savedBuildReturn.hidden = true;
      renderSavedBuilds([], true);
      latestLayerState = null;
      latestLayerStateSignature = '';
      renderLayers(null, true);
      rememberSession(sessionId);
      sessionInput.value = sessionId;
      sessionStatus.textContent = `Session ${sessionId} · Share this ID to collaborate. Choose a session group below to return to its agents.`;
      const selectedAgent = targetAgent === null && sessionId === previousSessionId ? previousAgentId : (targetAgent || '');
      agentId = '';
      latestRevision = -1;
      sceneRevision = -1;
      blockCount.textContent = '0';
      download.href = `${sessionPath(sessionId)}/download`;
      download.classList.add('disabled');
      download.setAttribute('aria-disabled', 'true');
      renderMessage.classList.remove('hidden');
      if (renderer && !preserveDraft) renderer.set_scene(JSON.stringify({ voxels: [] }));
      clearRenderError();
      const url = new URL(window.location.href);
      url.searchParams.set('session', sessionId);
      window.history.replaceState(null, '', url);
      selectAgent(selectedAgent, preserveDraft);
      refreshKnownSessions();
      return true;
    } catch (error) {
      if (sequence !== sessionRequestSequence) return false;
      if (id && error.status === 404) {
        markSessionExpired(id);
        if (initial) activateInputTab(inputTabs[2]);
      }
      renderAgentSelector();
      sessionStatus.classList.add('error');
      const message = error.status === 404
        ? 'Session not found or expired. Check the ID or create a new session.'
        : errorText(error, 'Could not open session.');
      sessionStatus.textContent = sessionId && !sessionExpired ? `${message} Still in session ${sessionId}.` : message;
      return false;
    } finally {
      if (sequence === sessionRequestSequence) {
        sessionPending = false;
        updateSessionControls();
      }
    }
  }

  joinSessionButton.addEventListener('click', () => {
    const id = sessionInput.value.trim();
    if (id) openSession(id);
    else {
      sessionStatus.classList.add('error');
      sessionStatus.textContent = 'Enter a session ID to join.';
    }
  });
  sessionInput.addEventListener('keydown', event => {
    if (event.key !== 'Enter') return;
    event.preventDefault();
    joinSessionButton.click();
  });
  agentSelect.addEventListener('change', () => {
    const value = agentSelect.value;
    if (value === newSessionAction) {
      renderAgentSelector();
      openSession();
      return;
    }
    const target = decodeSelection(value);
    if (!target) {
      selectAgent('');
    } else if (target.kind === 'session') {
      openSession(target.session);
    } else if (target.session === sessionId) {
      selectAgent(target.agent);
    } else {
      openSession(target.session, target.agent);
    }
  });
  copySessionButton.addEventListener('click', async () => {
    const id = sessionInput.value.trim();
    if (!id || !navigator.clipboard || typeof navigator.clipboard.writeText !== 'function') {
      sessionStatus.classList.add('error');
      sessionStatus.textContent = 'Clipboard access is unavailable. Select the session ID and copy it manually.';
      return;
    }
    try {
      await navigator.clipboard.writeText(id);
      sessionStatus.classList.remove('error');
      sessionStatus.textContent = 'Session ID copied to clipboard.';
    } catch {
      sessionStatus.classList.add('error');
      sessionStatus.textContent = 'Could not copy the session ID. Select it and copy it manually.';
    }
  });
  sessionInput.addEventListener('input', updateSessionControls);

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

  for (const [index, tab] of activityTabs.entries()) {
    tab.addEventListener('click', () => activateActivityTab(tab));
    tab.addEventListener('keydown', event => {
      if (event.altKey || event.ctrlKey || event.metaKey) return;
      let nextIndex;
      if (event.key === 'ArrowRight') nextIndex = (index + 1) % activityTabs.length;
      else if (event.key === 'ArrowLeft') nextIndex = (index + activityTabs.length - 1) % activityTabs.length;
      else if (event.key === 'Home') nextIndex = 0;
      else if (event.key === 'End') nextIndex = activityTabs.length - 1;
      else return;
      event.preventDefault();
      activateActivityTab(activityTabs[nextIndex], true);
    });
  }

  savedBuildList.addEventListener('click', event => {
    const button = event.target instanceof Element ? event.target.closest('.saved-build-row') : null;
    if (!button) return;
    const build = latestSavedBuilds.find(item => item && item.name === button.dataset.savedName);
    if (!build) return;
    if (selectedSavedBuild && selectedSavedBuild.sessionId === sessionId && selectedSavedBuild.name === build.name) {
      restoreLiveScene();
    } else {
      previewSavedBuild(build);
    }
  });
  savedBuildReturn.addEventListener('click', restoreLiveScene);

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

  temperature.addEventListener('input', updateTemperatureDisplay);
  maxTurns.addEventListener('input', updateMaxTurnsValue);
  updateMaxTurnsValue();
  thinkingEffort.addEventListener('change', updateTemperatureVisibility);
  modelInput.addEventListener('input', requestModelCapabilities);

  form.addEventListener('submit', async event => {
    event.preventDefault();
    if (sessionPending || sessionExpired || promptBusy || runStopping || agentReadOnly || (agentId && !agentRunning)) return;
    formError.textContent = '';
    const prompt = promptBox.value.trim();
    if (!prompt) {
      formError.textContent = 'Write a prompt before sending.';
      activateInputTab(inputTabs[0]);
      promptBox.focus();
      return;
    }
    const selectedSchematic = schematicFile.files && schematicFile.files[0];
    const starting = !agentId;
    const startingCompletion = starting && Boolean(selectedSchematic);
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
      if (maxUploadBytes === 0 || selectedSchematic.size > maxUploadBytes) {
        formError.textContent = uploadLimitMessage();
        activateInputTab(inputTabs[0]);
        uploadSchematic.focus();
        return;
      }
    }
    promptBusy = true;
    updateSessionControls();
    updateSchematicControls();
    if (!sessionId && !await openSession('', null, true)) {
      formError.textContent = sessionStatus.textContent;
      promptBusy = false;
      updateSessionControls();
      updateSchematicControls();
      return;
    }
    if (selectedSchematic) previewSchematic(selectedSchematic);
    const session = sessionGeneration;
    const agent = agentGeneration;
    const id = sessionId;
    const selected = agentId;
    try {
      let response;
      if (startingCompletion) {
        const data = new FormData();
        data.append('prompt', prompt);
        data.append('thinking_effort', thinkingEffort.value);
        data.append('temperature', temperature.disabled ? '' : String(Number(temperature.value)));
        data.append('model', modelInput.value.trim());
        data.append('max_turns', String(selectedMaxTurns()));
        data.append('schematic', selectedSchematic, selectedSchematic.name);
        response = await fetch(`${sessionPath(id)}/completion`, { method: 'POST', body: data });
      } else {
        response = await fetch(starting ? `${sessionPath(id)}/agents` : `${agentPath(id, selected)}/prompt`, {
          method: 'POST', headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            prompt,
            thinking_effort: thinkingEffort.value,
            temperature: temperature.disabled ? null : Number(temperature.value),
            model: modelInput.value.trim() || null,
            ...(starting ? { max_turns: selectedMaxTurns() } : {}),
          }),
        });
      }
      await checkResponse(response, 'Could not send prompt');
      const body = await response.json().catch(() => ({}));
      if (!current(session, agent)) return;
      if (starting && (typeof body.agent_id !== 'string' || !body.agent_id)) throw new Error('Invalid agent ID returned by server.');
      promptBox.value = '';
      if (startingCompletion) {
        schematicFile.value = '';
        updateSchematicSelection();
        previewSchematic(null);
      }
      if (starting) {
        const record = getSessionRecord(id);
        if (!record.agents.some(agent => agent.agent_id === body.agent_id)) {
          record.agents.push({ agent_id: body.agent_id, phase: 'starting', error: null, read_only: false });
        }
        record.loaded = true;
        renderAgentSelector();
        selectAgent(body.agent_id);
      } else {
        formError.textContent = body.message || '';
        formError.dataset.kind = 'run';
        await pollState();
      }
    } catch (error) {
      if (!current(session, agent)) return;
      formError.textContent = error.message || 'Could not send prompt.';
    } finally {
      if (!current(session, agent)) return;
      promptBusy = false;
      updateSessionControls();
      updateSchematicControls();
    }
  });

  stopButton.addEventListener('click', async () => {
    if (!sessionId || !agentId || sessionExpired || agentReadOnly || stopBusy || runStopping) return;
    stopBusy = true;
    stopButton.disabled = true;
    formError.textContent = '';
    const session = sessionGeneration;
    const agent = agentGeneration;
    const path = agentPath(sessionId, agentId);
    try {
      const response = await fetch(`${path}/stop`, {
        method: 'POST', headers: { 'X-Requested-With': 'MinecraftBuildHarness' },
      });
      await checkResponse(response, 'Could not stop the agent');
      const body = await response.json().catch(() => ({}));
      if (!current(session, agent)) return;
      formError.textContent = body.message || 'Stopping the agent.';
      formError.dataset.kind = 'run';
      await pollState();
    } catch (error) {
      if (!current(session, agent)) return;
      formError.textContent = error.message || 'Could not stop the agent.';
    } finally {
      if (!current(session, agent)) return;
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
  displayAgentState({ phase: 'idle', events: [], directions: [] });
  updateSessionControls();
  loadKnownSessions();
  renderAgentSelector();
  refreshPublicSessions();
  const savedSession = new URL(window.location.href).searchParams.get('session');
  if (savedSession) {
    sessionInput.value = savedSession;
    openSession(savedSession, null, false, true);
  } else {
    refreshKnownSessions();
  }
  window.setInterval(pollState, 1100);
  window.setInterval(refreshKnownSessions, 5000);
  window.setInterval(() => {
    if (!publicSessionsChecked || publicSessionsEnabled) refreshPublicSessions();
  }, 5000);
})();