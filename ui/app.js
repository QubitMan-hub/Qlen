(() => {
  const api = window.__QLEN_API__ || { baseUrl: '', token: '', initialView: 'library' };

  const state = {
    view: api.initialView || 'library',
    filter: 'all',
    search: '',
    clips: [],
    currentClip: null,
    config: null,
    trimIn: 0,
    trimOut: 1,
    zoom: 1,
    panX: 0,
    panY: 0,
    draggingHandle: null,
    audioCtx: null,
    gainNode: null,
    mediaSource: null,
    speeds: [0.5, 1.0, 1.5, 2.0],
    speedIdx: 1,
    tracks: [
      { id: 'game', name: 'Game', val: 100, muted: false },
      { id: 'comms', name: 'Discord', val: 90, muted: false },
      { id: 'mic', name: 'Mic', val: 95, muted: false },
      { id: 'system', name: 'System', val: 85, muted: false }
    ]
  };

  const $ = (id) => document.getElementById(id);
  const video = $('video-el');
  const stage = $('stage');
  const scrubber = $('scrubber');

  async function apiFetch(path, options = {}) {
    const headers = Object.assign(
      { Authorization: `Bearer ${api.token}` },
      options.headers || {}
    );
    const res = await fetch(`${api.baseUrl}${path}`, Object.assign({}, options, { headers }));
    if (!res.ok) {
      let msg = `HTTP ${res.status}`;
      try {
        const j = await res.json();
        if (j && j.error) msg = j.error;
      } catch (_) {}
      throw new Error(msg);
    }
    return res.json();
  }

  function mediaUrl(fileName) {
    return `${api.baseUrl}/media/${encodeURIComponent(fileName)}?token=${encodeURIComponent(api.token)}`;
  }

  function formatTime(secs, tenths = true) {
    if (!Number.isFinite(secs) || secs < 0) secs = 0;
    const m = Math.floor(secs / 60);
    const s = secs % 60;
    if (tenths) {
      return `${String(m).padStart(2, '0')}:${s.toFixed(1).padStart(4, '0')}`;
    }
    return `${String(m).padStart(2, '0')}:${String(Math.floor(s)).padStart(2, '0')}`;
  }

  function formatBytes(bytes) {
    if (bytes >= 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024 * 1024)).toFixed(1)} GB`;
    if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
    return `${Math.max(1, Math.round(bytes / 1024))} KB`;
  }

  let toastTimer = null;
  function showToast(msg) {
    const el = $('toast');
    $('toast-text').textContent = msg;
    el.classList.remove('hidden');
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => el.classList.add('hidden'), 2600);
  }

  function closePopovers() {
    $('panel-share').classList.add('hidden');
    $('panel-audio').classList.add('hidden');
  }

  function togglePopover(which) {
    const el = $(`panel-${which}`);
    const wasHidden = el.classList.contains('hidden');
    closePopovers();
    if (wasHidden) el.classList.remove('hidden');
  }

  // ZergVOD Lesson #23: Strict media & WebAudio teardown on clip switch/delete
  function releaseActiveMedia() {
    video.pause();
    video.removeAttribute('src');
    video.load();
    if (state.mediaSource) {
      try { state.mediaSource.disconnect(); } catch (_) {}
      state.mediaSource = null;
    }
    if (state.gainNode) {
      try { state.gainNode.disconnect(); } catch (_) {}
      state.gainNode = null;
    }
    if (state.audioCtx) {
      try { state.audioCtx.close(); } catch (_) {}
      state.audioCtx = null;
    }
    resetZoom();
  }

  function switchView(view) {
    state.view = view;
    closePopovers();
    ['library', 'viewer', 'settings'].forEach((v) => {
      $(`view-${v}`).classList.toggle('hidden', v !== view);
      $(`nav-${v}`).classList.toggle('active', v === view);
    });
    if (view !== 'viewer' && !video.paused) {
      video.pause();
      syncPlayIcons();
    }
    if (view === 'settings') {
      loadSettingsAndProbe();
    }
  }

  document.querySelectorAll('.nav-tab').forEach((btn) => {
    btn.addEventListener('click', () => switchView(btn.dataset.view));
  });
  $('back-to-library').addEventListener('click', () => switchView('library'));

  // ======================================================
  // LIBRARY
  // ======================================================
  async function loadLibrary() {
    if (!api.baseUrl) return;
    try {
      const data = await apiFetch('/api/clips');
      state.clips = data.clips || [];
      $('storage-usage').textContent = `${formatBytes(data.total_bytes || 0)} / ${data.retention_max_gb || 50} GB`;
      renderLibrary();
    } catch (err) {
      showToast(`Failed to load library: ${err.message}`);
    }
  }

  function renderLibrary() {
    const grid = $('clip-grid');
    const empty = $('library-empty');
    const q = state.search.trim().toLowerCase();
    const filtered = state.clips.filter((c) => {
      if (state.filter === 'clips' && !c.is_clip) return false;
      if (state.filter === 'recordings' && c.is_clip) return false;
      if (q && !c.title.toLowerCase().includes(q) && !c.file_name.toLowerCase().includes(q)) return false;
      return true;
    });

    grid.innerHTML = '';
    empty.classList.toggle('hidden', filtered.length > 0);

    for (const clip of filtered) {
      const btn = document.createElement('button');
      btn.className = 'clip-item';
      const durText = clip.duration_ms > 0 ? formatTime(clip.duration_ms / 1000, false) : '00:00';
      const meta = `${clip.height}p${clip.fps} · ${formatBytes(clip.size_bytes)}`;

      const thumb = document.createElement('div');
      thumb.className = 'clip-thumb';

      const vid = document.createElement('video');
      vid.preload = 'metadata';
      vid.muted = true;
      vid.src = mediaUrl(clip.file_name);
      thumb.appendChild(vid);

      const durBadge = document.createElement('span');
      durBadge.className = 'clip-duration q-mono';
      durBadge.textContent = durText;
      thumb.appendChild(durBadge);

      const title = document.createElement('div');
      title.className = 'clip-title';
      title.textContent = clip.title;

      const metaEl = document.createElement('div');
      metaEl.className = 'clip-meta q-mono';
      metaEl.textContent = meta;

      btn.appendChild(thumb);
      btn.appendChild(title);
      btn.appendChild(metaEl);
      btn.addEventListener('click', () => openClip(clip));
      grid.appendChild(btn);
    }
  }

  document.querySelectorAll('.filter-btn').forEach((btn) => {
    btn.addEventListener('click', () => {
      state.filter = btn.dataset.filter;
      document.querySelectorAll('.filter-btn').forEach((b) => b.classList.toggle('active', b === btn));
      renderLibrary();
    });
  });

  $('search-input').addEventListener('input', (e) => {
    state.search = e.target.value;
    renderLibrary();
  });
  $('refresh-btn').addEventListener('click', () => loadLibrary());

  // ======================================================
  // PRO MINIMAL VIDEO PLAYER
  // ======================================================
  function openClip(clip) {
    releaseActiveMedia();
    state.currentClip = clip;
    state.trimIn = 0;
    state.trimOut = 1;
    state.speedIdx = 1;
    $('speed-btn').textContent = '1.0x';
    $('viewer-filename').textContent = clip.file_name;
    $('viewer-specs').textContent = `${clip.width}x${clip.height} · ${clip.fps} fps · ${formatBytes(clip.size_bytes)}`;

    video.src = mediaUrl(clip.file_name);
    video.playbackRate = 1.0;
    renderWaveform();
    renderMarkers();
    updateTrimVisuals();
    switchView('viewer');
    video.play().catch(() => {});
  }

  function renderWaveform() {
    const wf = $('waveform');
    wf.innerHTML = '';
    for (let i = 0; i < 96; i++) {
      const h = 18 + Math.round(Math.abs(Math.sin(i * 0.42) * 50 + Math.cos(i * 1.15) * 24));
      const bar = document.createElement('div');
      bar.className = 'waveform-bar';
      bar.style.height = `${Math.min(88, h)}%`;
      wf.appendChild(bar);
    }
  }

  function renderMarkers() {
    const layer = $('markers-layer');
    layer.innerHTML = '';
    if (!state.currentClip) return;
    const durMs = (video.duration > 0 ? video.duration * 1000 : state.currentClip.duration_ms) || 1;
    for (const m of state.currentClip.markers || []) {
      const pct = Math.max(0, Math.min(100, (m.t_ms / durMs) * 100));
      const btn = document.createElement('button');
      btn.className = 'marker-tick';
      btn.style.left = `${pct}%`;
      btn.title = m.label ? `${m.label} (${formatTime(m.t_ms / 1000, false)})` : `Bookmark ${formatTime(m.t_ms / 1000, false)}`;
      const line = document.createElement('span');
      btn.appendChild(line);
      btn.addEventListener('click', (e) => {
        e.stopPropagation();
        if (video.duration > 0) {
          video.currentTime = Math.min(video.duration, m.t_ms / 1000);
        }
      });
      layer.appendChild(btn);
    }
  }

  function syncPlayIcons() {
    const paused = video.paused;
    stage.classList.toggle('is-paused', paused);
    $('bar-play-label').textContent = paused ? 'Play' : 'Pause';
    const svg = paused
      ? '<polygon points="6,4 20,12 6,20" fill="currentColor" stroke="none" />'
      : '<rect x="6" y="4" width="4" height="16" fill="currentColor" stroke="none" /><rect x="14" y="4" width="4" height="16" fill="currentColor" stroke="none" />';
    $('bar-play-svg').innerHTML = svg;
    $('stage-play-svg').innerHTML = svg;
  }

  function togglePlay() {
    if (!video.src) return;
    if (video.paused) video.play().catch(() => {});
    else video.pause();
    syncPlayIcons();
  }

  // ZergVOD Lesson #24: Single click toggles play/pause without accidentally exiting fullscreen
  let clickTimer = null;
  stage.addEventListener('click', (e) => {
    if (e.target.closest('.toast')) return;
    clearTimeout(clickTimer);
    clickTimer = setTimeout(() => togglePlay(), 140);
  });
  stage.addEventListener('dblclick', () => {
    clearTimeout(clickTimer);
    toggleFullscreen();
  });

  // Smooth exponential trackpad pinch/wheel zoom (ZergVOD Lesson #24)
  function applyZoom() {
    video.style.transform = `translate(${state.panX}px, ${state.panY}px) scale(${state.zoom.toFixed(3)})`;
  }
  function resetZoom() {
    state.zoom = 1;
    state.panX = 0;
    state.panY = 0;
    applyZoom();
  }
  stage.addEventListener('wheel', (e) => {
    if (!e.ctrlKey && Math.abs(e.deltaY) < 4) return;
    e.preventDefault();
    const factor = Math.exp(-e.deltaY * 0.004);
    state.zoom = Math.max(1, Math.min(4, state.zoom * factor));
    if (state.zoom === 1) { state.panX = 0; state.panY = 0; }
    applyZoom();
  }, { passive: false });

  function toggleFullscreen() {
    if (!document.fullscreenElement) {
      $('view-viewer').requestFullscreen().catch(() => {});
    } else {
      document.exitFullscreen().catch(() => {});
    }
  }

  $('play-btn').addEventListener('click', togglePlay);
  $('fs-btn').addEventListener('click', toggleFullscreen);
  $('speed-btn').addEventListener('click', () => {
    state.speedIdx = (state.speedIdx + 1) % state.speeds.length;
    const sp = state.speeds[state.speedIdx];
    video.playbackRate = sp;
    $('speed-btn').textContent = `${sp.toFixed(1)}x`;
  });

  // Hover-expand volume control
  $('vol-slider').addEventListener('input', (e) => {
    const v = Number(e.target.value) / 100;
    video.volume = v;
    video.muted = v === 0;
  });
  $('mute-btn').addEventListener('click', () => {
    video.muted = !video.muted;
    $('vol-slider').value = video.muted ? '0' : String(Math.round(video.volume * 100));
  });

  video.addEventListener('play', syncPlayIcons);
  video.addEventListener('pause', syncPlayIcons);
  video.addEventListener('loadedmetadata', () => {
    $('time-dur').textContent = formatTime(video.duration, true);
    updateTrimVisuals();
    renderMarkers();
  });
  video.addEventListener('timeupdate', () => {
    if (!Number.isFinite(video.duration) || video.duration <= 0) return;
    const pct = (video.currentTime / video.duration) * 100;
    $('playhead').style.left = `${pct.toFixed(2)}%`;
    $('time-cur').textContent = formatTime(video.currentTime, true);
    scrubber.setAttribute('aria-valuenow', String(Math.round(pct)));
  });

  // Trim handle drag + scrub
  function updateTrimVisuals() {
    const inPct = state.trimIn * 100;
    const outPct = state.trimOut * 100;
    const band = $('trim-band');
    band.style.left = `${inPct}%`;
    band.style.width = `${Math.max(0, outPct - inPct)}%`;
    $('handle-in').style.left = `${inPct}%`;
    $('handle-out').style.left = `${outPct}%`;

    const dur = Number.isFinite(video.duration) && video.duration > 0
      ? video.duration
      : (state.currentClip ? state.currentClip.duration_ms / 1000 : 0);
    const s = state.trimIn * dur;
    const e = state.trimOut * dur;
    $('trim-label').innerHTML = `Trim ${formatTime(s, false)} to ${formatTime(e, false)} <strong>(${Math.max(0, e - s).toFixed(1)}s)</strong>`;
  }

  function fracFromPointer(e) {
    const rect = scrubber.getBoundingClientRect();
    return Math.max(0, Math.min(1, (e.clientX - rect.left) / rect.width));
  }

  $('handle-in').addEventListener('mousedown', (e) => { e.stopPropagation(); state.draggingHandle = 'in'; });
  $('handle-out').addEventListener('mousedown', (e) => { e.stopPropagation(); state.draggingHandle = 'out'; });
  window.addEventListener('mousemove', (e) => {
    if (!state.draggingHandle) return;
    const f = fracFromPointer(e);
    if (state.draggingHandle === 'in') state.trimIn = Math.min(f, state.trimOut - 0.01);
    else state.trimOut = Math.max(f, state.trimIn + 0.01);
    updateTrimVisuals();
  });
  window.addEventListener('mouseup', () => { state.draggingHandle = null; });

  scrubber.addEventListener('click', (e) => {
    if (e.target.closest('.trim-handle') || e.target.closest('.marker-tick')) return;
    if (!Number.isFinite(video.duration) || video.duration <= 0) return;
    video.currentTime = fracFromPointer(e) * video.duration;
  });

  // Bookmarks (Alt+M / M)
  async function addMarkerAtPlayhead() {
    if (!state.currentClip) return;
    const tMs = Math.round((video.currentTime || 0) * 1000);
    try {
      const resp = await apiFetch('/api/markers', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ file_name: state.currentClip.file_name, t_ms: tMs, label: null })
      });
      state.currentClip.markers = resp.markers || [];
      renderMarkers();
      showToast(`Added bookmark at ${formatTime(tMs / 1000, true)}.`);
    } catch (err) {
      showToast(`Marker failed: ${err.message}`);
    }
  }
  $('add-marker-btn').addEventListener('click', addMarkerAtPlayhead);

  // Lossless Trim Save
  $('save-trim-btn').addEventListener('click', async () => {
    if (!state.currentClip) return;
    const durMs = Math.round(((video.duration > 0 ? video.duration : state.currentClip.duration_ms / 1000) || 1) * 1000);
    const startMs = Math.round(state.trimIn * durMs);
    const endMs = Math.round(state.trimOut * durMs);
    try {
      const res = await apiFetch('/api/trim', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ file_name: state.currentClip.file_name, start_ms: startMs, end_ms: endMs })
      });
      showToast(`Saved lossless trim (${res.file_name}) in ${Math.round(res.elapsed_ms)} ms.`);
      loadLibrary();
    } catch (err) {
      showToast(`Trim failed: ${err.message}`);
    }
  });

  // Share Popover
  $('share-panel-btn').addEventListener('click', (e) => { e.stopPropagation(); togglePopover('share'); });
  $('audio-panel-btn').addEventListener('click', (e) => { e.stopPropagation(); togglePopover('audio'); });

  document.querySelectorAll('[data-share]').forEach((btn) => {
    btn.addEventListener('click', () => runShare(btn.dataset.share));
  });

  async function runShare(target) {
    closePopovers();
    if (!state.currentClip) return;
    const durMs = Math.round(((video.duration > 0 ? video.duration : state.currentClip.duration_ms / 1000) || 0) * 1000);
    const isTrimmed = state.trimIn > 0.005 || state.trimOut < 0.995;
    showToast('Preparing clip...');
    try {
      const res = await apiFetch('/api/share', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          file_name: state.currentClip.file_name,
          target,
          trim_start_ms: isTrimmed ? Math.round(state.trimIn * durMs) : null,
          trim_end_ms: isTrimmed ? Math.round(state.trimOut * durMs) : null,
          sdr_tonemap_for_web: $('sdr-tonemap-chk').checked
        })
      });
      showToast(res.summary || 'Ready.');
    } catch (err) {
      showToast(`Share failed: ${err.message}`);
    }
  }

  $('reveal-btn').addEventListener('click', async () => {
    if (!state.currentClip) return;
    await apiFetch('/api/reveal', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ file_name: state.currentClip.file_name })
    }).catch(() => {});
  });

  $('delete-btn').addEventListener('click', async () => {
    if (!state.currentClip) return;
    const name = state.currentClip.file_name;
    releaseActiveMedia();
    state.currentClip = null;
    try {
      await apiFetch(`/api/clips/${encodeURIComponent(name)}`, { method: 'DELETE' });
      switchView('library');
      await loadLibrary();
    } catch (err) {
      showToast(`Delete failed: ${err.message}`);
    }
  });

  // Live Isolated Audio Mixer UI
  function renderMixer() {
    const wrap = $('mixer-rows');
    wrap.innerHTML = '';
    state.tracks.forEach((t, idx) => {
      const row = document.createElement('div');
      row.className = `mixer-row${t.muted ? ' muted' : ''}`;

      const lbl = document.createElement('button');
      lbl.className = 'mixer-label';
      lbl.textContent = t.name;
      lbl.addEventListener('click', () => {
        t.muted = !t.muted;
        if (!t.muted && t.val === 0) t.val = 80;
        renderMixer();
      });

      const slider = document.createElement('input');
      slider.type = 'range';
      slider.min = '0';
      slider.max = '100';
      slider.value = t.muted ? '0' : String(t.val);
      slider.className = 'q-slider';
      slider.setAttribute('aria-label', `${t.name} volume`);
      slider.addEventListener('input', (e) => {
        t.val = Number(e.target.value);
        t.muted = t.val === 0;
        if (idx === 0) video.volume = t.val / 100;
        renderMixer();
      });

      const val = document.createElement('span');
      val.className = 'mixer-val q-mono';
      val.textContent = t.muted ? 'Mute' : `${t.val}%`;

      row.appendChild(lbl);
      row.appendChild(slider);
      row.appendChild(val);
      wrap.appendChild(row);
    });
  }

  // Click outside closes popovers cleanly
  document.addEventListener('click', (e) => {
    if (!e.target.closest('.popover') && !e.target.closest('#share-panel-btn') && !e.target.closest('#audio-panel-btn')) {
      closePopovers();
    }
  });

  // Full pro player keyboard shortcuts (ZergVOD Lesson #24)
  document.addEventListener('keydown', (e) => {
    if (e.target.tagName === 'INPUT' || e.target.tagName === 'SELECT') return;
    if (e.key === 'Escape') { closePopovers(); return; }
    if (state.view !== 'viewer') return;

    const k = e.key.toLowerCase();
    if (k === ' ' || k === 'k') { e.preventDefault(); togglePlay(); }
    else if (k === 'j') { video.currentTime = Math.max(0, video.currentTime - 5); }
    else if (k === 'l') { video.currentTime = Math.min(video.duration || 0, video.currentTime + 5); }
    else if (k === ',') { video.pause(); video.currentTime = Math.max(0, video.currentTime - 1 / 60); }
    else if (k === '.') { video.pause(); video.currentTime = Math.min(video.duration || 0, video.currentTime + 1 / 60); }
    else if (k === 'i' && video.duration > 0) { state.trimIn = Math.min(video.currentTime / video.duration, state.trimOut - 0.01); updateTrimVisuals(); }
    else if (k === 'o' && video.duration > 0) { state.trimOut = Math.max(video.currentTime / video.duration, state.trimIn + 0.01); updateTrimVisuals(); }
    else if (k === 'm') { addMarkerAtPlayhead(); }
    else if (k === 'y') { runShare('you_tube'); }
    else if (k === 'f') { toggleFullscreen(); }
    else if (k === '0') { resetZoom(); }
  });

  // ======================================================
  // SETTINGS & HARDWARE PROBE
  // ======================================================
  async function loadSettingsAndProbe() {
    if (!api.baseUrl) return;
    try {
      const cfg = await apiFetch('/api/config');
      state.config = cfg;
      $('cfg-codec').value = cfg.video_codec || 'h264';
      $('cfg-fps').value = String(cfg.fps || 60);
      $('cfg-hdr').value = cfg.hdr_mode || 'tone_map_sdr';
      $('cfg-replay-secs').value = String(cfg.replay_duration_secs || 120);
      $('cfg-rnnoise').checked = Boolean(cfg.audio && cfg.audio.clean_mic_rnnoise);
      $('rnnoise-quick-chk').checked = Boolean(cfg.audio && cfg.audio.clean_mic_rnnoise);
      $('cfg-mic-gate').checked = Boolean(cfg.audio && cfg.audio.mic_gate_enabled);
      $('cfg-xlr').checked = Boolean(cfg.audio && cfg.audio.xlr_auto_center);
    } catch (_) {}

    try {
      const probe = await apiFetch('/api/probe');
      const bt = $('bt-warning');
      if (probe.bluetooth_warning) {
        bt.textContent = probe.bluetooth_warning;
        bt.classList.remove('hidden');
      } else {
        bt.classList.add('hidden');
      }

      const list = $('hardware-list');
      list.innerHTML = '';
      const addRow = (label, desc, value) => {
        const row = document.createElement('div');
        row.className = 'setting-row';
        row.innerHTML = `<div class="setting-info"><span class="setting-label"></span><span class="setting-desc"></span></div><span class="q-mono" style="color:var(--qlen-text-secondary);font-size:12px;"></span>`;
        row.querySelector('.setting-label').textContent = label;
        row.querySelector('.setting-desc').textContent = desc;
        row.querySelector('.q-mono').textContent = value;
        list.appendChild(row);
      };

      (probe.monitors || []).forEach((m) => {
        addRow(m.name, `${m.width}x${m.height} @ ${m.refresh_hz} Hz`, m.is_hdr ? 'HDR' : 'SDR');
      });
      (probe.encoders || []).forEach((e) => {
        addRow(e.display_name, `${e.vendor} hardware zero-copy`, e.codec.toUpperCase());
      });
      (probe.audio_devices || []).forEach((d) => {
        addRow(d.name, `${d.is_input ? 'Microphone' : 'Playback'} · ${d.native_sample_rate_hz} Hz`, d.is_default ? 'Default' : '');
      });
    } catch (_) {}
  }

  async function saveConfig() {
    if (!state.config || !api.baseUrl) return;
    state.config.video_codec = $('cfg-codec').value;
    state.config.fps = Number($('cfg-fps').value);
    state.config.hdr_mode = $('cfg-hdr').value;
    state.config.replay_duration_secs = Number($('cfg-replay-secs').value);
    if (state.config.audio) {
      state.config.audio.clean_mic_rnnoise = $('cfg-rnnoise').checked;
      state.config.audio.mic_gate_enabled = $('cfg-mic-gate').checked;
      state.config.audio.xlr_auto_center = $('cfg-xlr').checked;
    }
    try {
      await apiFetch('/api/config', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(state.config)
      });
      showToast('Settings saved.');
    } catch (err) {
      showToast(`Save failed: ${err.message}`);
    }
  }

  ['cfg-codec', 'cfg-fps', 'cfg-hdr', 'cfg-replay-secs', 'cfg-rnnoise', 'cfg-mic-gate', 'cfg-xlr'].forEach((id) => {
    $(id).addEventListener('change', saveConfig);
  });
  $('rnnoise-quick-chk').addEventListener('change', (e) => {
    $('cfg-rnnoise').checked = e.target.checked;
    saveConfig();
  });

  // In-app SHA-256 verified GitHub Releases auto-updater
  const checkUpdateBtn = $('check-update-btn');
  const applyUpdateBtn = $('apply-update-btn');
  if (checkUpdateBtn) {
    checkUpdateBtn.addEventListener('click', async () => {
      const desc = $('update-status-desc');
      checkUpdateBtn.disabled = true;
      desc.textContent = 'Checking GitHub Releases...';
      try {
        const res = await apiFetch('/api/update/check');
        $('update-version-label').textContent = `Qlen v${res.current_version || '0.1.0'}`;
        if (res.error) {
          desc.textContent = `Update check unavailable: ${res.error}`;
          applyUpdateBtn.classList.add('hidden');
        } else if (res.update_available) {
          desc.textContent = `Version ${res.latest_version} available. ${res.notes_summary || ''}`;
          applyUpdateBtn.classList.remove('hidden');
          showToast(`Qlen v${res.latest_version} is available.`);
        } else {
          desc.textContent = `You are up to date (v${res.current_version}).`;
          applyUpdateBtn.classList.add('hidden');
          showToast('Qlen is up to date.');
        }
      } catch (err) {
        desc.textContent = `Update check failed: ${err.message}`;
      } finally {
        checkUpdateBtn.disabled = false;
      }
    });
  }
  if (applyUpdateBtn) {
    applyUpdateBtn.addEventListener('click', async () => {
      const desc = $('update-status-desc');
      applyUpdateBtn.disabled = true;
      desc.textContent = 'Downloading and verifying SHA-256 checksum...';
      try {
        const res = await apiFetch('/api/update/apply', { method: 'POST' });
        desc.textContent = res.note || 'Update installed.';
        showToast(res.note || 'Update installed.');
      } catch (err) {
        desc.textContent = `Update failed: ${err.message}`;
        showToast(`Update failed: ${err.message}`);
        applyUpdateBtn.disabled = false;
      }
    });
  }

  renderMixer();
  switchView(state.view);
  loadLibrary();
  loadSettingsAndProbe();
})();
