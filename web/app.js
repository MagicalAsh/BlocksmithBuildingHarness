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
  const renderImage = document.querySelector('#render');
  const renderMessage = document.querySelector('#render-message');
  const renderError = document.querySelector('#render-error');
  const renderStatus = document.querySelector('#render-status');
  const renderIndicator = document.querySelector('.render-indicator');
  const viewport = document.querySelector('#viewport');

  const view = { target: [0, 5, 0], yaw: 44, pitch: -32, distance: 34 };
  let latestRevision = -1;
  let latestEventIds = '';
  let timer = 0;
  let pollBusy = false;
  let renderBusy = false;
  let renderPending = false;
  let renderSequence = 0;
  let currentObjectUrl = null;
  let drag = null;

  function cameraQuery() {
    const yaw = view.yaw * Math.PI / 180;
    const pitch = view.pitch * Math.PI / 180;
    const forward = [-Math.sin(yaw) * Math.cos(pitch), Math.sin(pitch), -Math.cos(yaw) * Math.cos(pitch)];
    const pos = view.target.map((value, index) => Math.round(value - forward[index] * view.distance));
    const width = Math.max(16, Math.min(1024, Math.floor(viewport.clientWidth * devicePixelRatio)));
    const height = Math.max(16, Math.min(1024, Math.floor(viewport.clientHeight * devicePixelRatio)));
    const scale = Math.min(1, Math.sqrt(786432 / (width * height)));
    const params = new URLSearchParams({
      x: pos[0], y: pos[1], z: pos[2], yaw: view.yaw.toFixed(2), pitch: view.pitch.toFixed(2),
      width: Math.max(16, Math.floor(width * scale)), height: Math.max(16, Math.floor(height * scale)),
    });
    return params.toString();
  }

  function scheduleRender() {
    window.clearTimeout(timer);
    timer = window.setTimeout(() => {
      if (renderBusy) {
        renderPending = true;
        return;
      }
      renderWorld();
    }, 220);
  }

  async function renderWorld() {
    if (renderBusy) return;
    renderBusy = true;
    const sequence = ++renderSequence;
    renderIndicator.classList.add('busy');
    renderIndicator.classList.remove('error');
    renderStatus.textContent = 'Rendering snapshot…';
    renderError.classList.remove('visible');
    try {
      const response = await fetch(`/api/render.png?${cameraQuery()}`, { cache: 'no-store' });
      if (!response.ok) {
        const body = await response.json().catch(() => ({}));
        throw new Error(body.error || `Render failed (${response.status})`);
      }
      const blob = await response.blob();
      if (sequence !== renderSequence) return;
      const url = URL.createObjectURL(blob);
      if (currentObjectUrl) URL.revokeObjectURL(currentObjectUrl);
      currentObjectUrl = url;
      renderImage.src = url;
      renderImage.hidden = false;
      renderMessage.classList.add('hidden');
      renderStatus.textContent = 'Snapshot up to date';
    } catch (error) {
      renderError.textContent = error.message || 'The renderer could not capture this view.';
      renderError.classList.add('visible');
      renderStatus.textContent = 'Renderer unavailable';
      renderIndicator.classList.add('error');
    } finally {
      renderBusy = false;
      renderIndicator.classList.remove('busy');
      if (renderPending) {
        renderPending = false;
        scheduleRender();
      }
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
    if (state.revision !== latestRevision) {
      latestRevision = state.revision;
      scheduleRender();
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
    scheduleRender();
  });
  for (const eventName of ['pointerup', 'pointercancel', 'lostpointercapture']) {
    viewport.addEventListener(eventName, () => { drag = null; });
  }
  viewport.addEventListener('wheel', event => {
    event.preventDefault();
    view.distance = Math.max(3, Math.min(240, view.distance * Math.exp(event.deltaY * .001)));
    scheduleRender();
  }, { passive: false });
  window.addEventListener('resize', scheduleRender);

  pollState();
  window.setInterval(pollState, 1100);
})();