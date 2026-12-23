(() => {
  const form = document.querySelector('#prompt-form');
  const promptBox = document.querySelector('#prompt');
  const thinkingEffort = document.querySelector('#thinking-effort');
  const promptLabel = document.querySelector('#prompt-label');
  const feedbackQuestion = document.querySelector('#feedback-question');
  const stopButton = document.querySelector('#stop');
  const sendButton = document.querySelector('#send');
  const sendLabel = sendButton.querySelector('span');
  const promptHint = document.querySelector('#prompt-hint');
  const formError = document.querySelector('#form-error');
  const eventsBox = document.querySelector('#events');
  const connection = document.querySelector('#connection');
  const phasePill = document.querySelector('#phase');
  const blockCount = document.querySelector('#block-count');
  const download = document.querySelector('#download');
  const renderMessage = document.querySelector('#render-message');
  const renderError = document.querySelector('#render-error');
  const renderStatus = document.querySelector('#render-status');
  const renderIndicator = document.querySelector('.render-indicator');
  const viewport = document.querySelector('#viewport');
  const resourcePackInput = document.querySelector('#resource-pack-file');
  const resourcePackStatus = document.querySelector('#resource-pack-status');
  const clearResourcePack = document.querySelector('#clear-resource-pack');

  const view = { target: [0, 5, 0], yaw: 44, pitch: -32, distance: 34 };
  let latestRevision = -1;
  let latestEventIds = '';
  let pollBusy = false;
  let sceneBusy = false;
  let scenePending = false;
  let sceneRetryTimer = 0;
  let sceneRevision = -1;
  let voxelCount = 0;
  let currentPack = false;
  let packName = '';
  let packSequence = 0;
  let packQueue = Promise.resolve();
  let serverPackRevision = -1;
  let syncingPack = false;
  let renderer = null;
  let drag = null;
  let promptBusy = false;
  let stopBusy = false;
  let runStopping = false;

  function errorText(error, fallback) {
    return (error && error.message) || (typeof error === 'string' && error) || fallback;
  }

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

  function updateRenderStatus() {
    renderStatus.textContent = currentPack
      ? `${voxelCount.toLocaleString()} blocks · ${packName}`
      : `${voxelCount.toLocaleString()} blocks · flat preview`;
  }

  function requestDraw() {
    if (renderer) renderer.set_camera(...view.target, view.yaw, view.pitch, view.distance);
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
    updateRenderStatus();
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
    if (sceneBusy) {
      scenePending = true;
      return;
    }
    window.clearTimeout(sceneRetryTimer);
    sceneRetryTimer = window.setTimeout(fetchScene, delay);
  }

  async function fetchScene() {
    if (sceneBusy || !renderer) return;
    sceneBusy = true;
    scenePending = false;
    renderIndicator.classList.add('busy');
    renderIndicator.classList.remove('error');
    renderStatus.textContent = 'Updating world snapshot…';
    try {
      const response = await fetch('/api/scene', { cache: 'no-store' });
      await checkResponse(response, 'Scene request failed');
      const scene = await response.json();
      if (!Number.isSafeInteger(scene.revision) || !Array.isArray(scene.voxels)) {
        throw new Error('The server returned an invalid scene snapshot.');
      }
      if (scene.revision < latestRevision || scene.revision < sceneRevision) {
        scenePending = true;
      } else if (scene.revision !== sceneRevision) {
        renderer.set_scene(JSON.stringify(scene));
        sceneRevision = scene.revision;
        voxelCount = scene.voxels.length;
        renderMessage.classList.toggle('hidden', voxelCount > 0);
      }
      clearRenderError();
      renderIndicator.classList.remove('busy');
      updateRenderStatus();
    } catch (error) {
      setRenderError(errorText(error, 'The world snapshot could not be loaded.'));
      sceneRetryTimer = window.setTimeout(fetchScene, 1400);
    } finally {
      sceneBusy = false;
      if (scenePending) scheduleSceneFetch(80);
    }
  }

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
    const question = typeof state.feedback_question === 'string' ? state.feedback_question : '';
    feedbackQuestion.hidden = !question;
    feedbackQuestion.textContent = question;
    runStopping = state.phase === 'stopping';
    stopButton.hidden = !state.running;
    stopButton.disabled = runStopping || stopBusy;
    stopButton.textContent = runStopping ? 'Stopping…' : 'Stop agent';
    sendButton.disabled = runStopping || promptBusy;
    phasePill.className = `phase-pill ${state.phase}`;
    const labels = { idle: 'Waiting', running: question ? 'Feedback needed' : 'Building', stopping: 'Stopping', stopped: 'Stopped', completed: 'Complete', error: 'Needs attention' };
    phasePill.innerHTML = `<i></i> ${labels[state.phase] || state.phase}`;
    promptLabel.textContent = question ? 'YOUR FEEDBACK' : 'DESCRIBE YOUR BUILD';
    sendLabel.textContent = question ? 'Send feedback' : state.running ? 'Send direction' : 'Start building';
    promptHint.textContent = question
      ? 'Reply to resume the agent'
      : state.running ? 'Send a direction for the next agent round' : 'Be as specific as you like';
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

  form.addEventListener('submit', async event => {
    event.preventDefault();
    if (runStopping) return;
    formError.textContent = '';
    const prompt = promptBox.value.trim();
    if (!prompt) {
      formError.textContent = 'Write a prompt before sending.';
      return;
    }
    promptBusy = true;
    sendButton.disabled = true;
    try {
      const response = await fetch('/api/prompt', {
        method: 'POST', headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ prompt, thinking_effort: thinkingEffort.value }),
      });
      await checkResponse(response, 'Could not send prompt');
      const body = await response.json().catch(() => ({}));
      promptBox.value = '';
      formError.textContent = body.message || '';
      formError.dataset.kind = 'run';
      await pollState();
    } catch (error) {
      formError.textContent = error.message || 'Could not send prompt.';
    } finally {
      promptBusy = false;
      sendButton.disabled = runStopping;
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

  pollState();
  window.setInterval(pollState, 1100);
})();