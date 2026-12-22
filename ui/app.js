(() => {
  const api = window.__QLEN_API__ || { baseUrl: '', token: '', initialView: 'library' };

  const state = {
    view: api.initialView || 'library',
    filter: 'all',
    search: '',
    clips: [],
    currentClip: null,
    config: null,
    liveStatus: null,
    trimIn: 0,
    trimOut: 1,
    zoom: 1,
    panX: 0,
    panY: 0,
    draggingHandle: null,
    draggingScrub: false,
    justFinishedDrag: false,
    lastVol: 0.85,
    speeds: [0.5, 1.0, 1.5, 2.0],
    speedIdx: 1,
    tracks: [],
    audioCtx: null,
    thumbObserver: null,
    busyAction: false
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
        if (j && (j.error || j.message)) msg = j.error || j.message;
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
  function showToast(msg, isError = false) {
    const el = $('toast');
    $('toast-text').textContent = msg;
    el.classList.toggle('is-error', isError);
    $('toast-icon-ok').classList.toggle('hidden', isError);
    $('toast-icon-err').classList.toggle('hidden', !isError);
    el.classList.remove('hidden');
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => el.classList.add('hidden'), isError ? 4200 : 2600);
  }

  function closePopovers() {
    $('panel-share').classList.add('hidden');
    $('panel-audio').classList.add('hidden');
  }

  function togglePopover(which) {
    const el = $(`panel-${which}`);
    const wasHidden = el.classList.contains('hidden');
    closePopovers();
    if (wasHidden) {
      if (which === 'audio') {
        const btn = $('audio-panel-btn');
        const bar = btn.closest('.action-bar');
        if (btn && bar) {
          const left = Math.max(12, btn.offsetLeft - 24);
          el.style.left = `${left}px`;
        }
      }
      el.classList.remove('hidden');
    }
  }

  // Strict media & WebAudio teardown on clip switch/delete (ZergVOD Lesson #23)
  function releaseActiveMedia() {
    video.pause();
    video.removeAttribute('src');
    video.load();
    $('video-error-banner').classList.add('hidden');
    if (state.audioCtx) {
      try { state.audioCtx.close(); } catch (_) {}
      state.audioCtx = null;
    }
    resetZoom();
  }

  function releaseGridVideos() {
    if (state.thumbObserver) {
      state.thumbObserver.disconnect();
      state.thumbObserver = null;
    }
    document.querySelectorAll('#clip-grid video').forEach((v) => {
      v.pause();
      v.removeAttribute('src');
      v.load();
    });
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
  // LIVE DAEMON STATUS & CAPTURE CONTROLS
  // ======================================================
  function applyLiveStatus(st) {
    state.liveStatus = st;
    const dot = $('live-status-dot');
    const txt = $('live-status-text');
    const tail = $('brand-tail');
    const recBtn = $('record-toggle-btn');
    const recLabel = $('record-btn-label');
    const recSvg = $('record-btn-svg');

    const mode = st.state || 'idle';
    dot.classList.remove('is-idle', 'is-armed', 'is-recording');

    if (mode === 'recording') {
      dot.classList.add('is-recording');
      if (tail) tail.setAttribute('fill', '#FF3B30');
      txt.textContent = `Recording ${formatTime(st.elapsed_secs || 0, false)}`;
      recBtn.classList.add('btn-recording');
      recLabel.textContent = 'Stop';
      recSvg.innerHTML = '<rect x="6" y="6" width="12" height="12" rx="2" fill="currentColor" stroke="none" />';
    } else if (mode === 'buffering' || mode === 'saving_replay') {
      dot.classList.add('is-armed');
      if (tail) tail.setAttribute('fill', '#F59E0B');
      const bufS = Math.floor(st.ring_buffered_secs || 0);
      const maxS = st.replay_duration_secs || 120;
      txt.textContent = `Replay Armed · ${bufS}s / ${maxS}s`;
      recBtn.classList.remove('btn-recording');
      recLabel.textContent = 'Record';
      recSvg.innerHTML = '<circle cx="12" cy="12" r="6" fill="currentColor" stroke="none" />';
    } else {
      dot.classList.add('is-idle');
      if (tail) tail.setAttribute('fill', '#A1A1AA');
      txt.textContent = st.last_error ? `Idle (${st.last_error})` : 'Idle';
      recBtn.classList.remove('btn-recording');
      recLabel.textContent = 'Record';
      recSvg.innerHTML = '<circle cx="12" cy="12" r="6" fill="currentColor" stroke="none" />';
    }

    if (st.hotkeys) {
      syncHotkeyButtons(st.hotkeys);
    }
  }

  let listeningHotkeyBtn = null;

  function syncHotkeyButtons(hk) {
    if (!hk) return;
    if ($('hk-record-btn') && listeningHotkeyBtn !== $('hk-record-btn')) {
      $('hk-record-btn').textContent = hk.toggle_record || 'Alt+F9';
    }
    if ($('hk-replay-btn') && listeningHotkeyBtn !== $('hk-replay-btn')) {
      $('hk-replay-btn').textContent = hk.save_replay || 'Alt+F10';
    }
    if ($('hk-bookmark-btn') && listeningHotkeyBtn !== $('hk-bookmark-btn')) {
      $('hk-bookmark-btn').textContent = hk.add_bookmark || 'Alt+M';
    }
    if ($('record-toggle-btn')) {
      $('record-toggle-btn').title = `Start or Stop Recording (${hk.toggle_record || 'Alt+F9'})`;
    }
    if ($('save-replay-btn')) {
      $('save-replay-btn').title = `Save Instant Replay (${hk.save_replay || 'Alt+F10'})`;
    }
  }

  async function pollLiveStatus() {
    if (!api.baseUrl) return;
    try {
      const prev = state.liveStatus ? state.liveStatus.state : null;
      const st = await apiFetch('/api/status');
      applyLiveStatus(st);
      if (prev === 'recording' && st.state !== 'recording') {
        loadLibrary();
      }
    } catch (_) {}
  }

  function targetToSelectValue(t) {
    if (!t || !t.mode) return 'primary_monitor';
    if (t.mode === 'monitor' && t.id) return `monitor:${t.id}`;
    if (t.mode === 'window' && t.title_hint) return `window:${t.title_hint}`;
    if (t.mode === 'region') return `region:${t.monitor_id || ''}:${t.x || 0}:${t.y || 0}:${t.width || 640}:${t.height || 360}`;
    return 'primary_monitor';
  }

  function selectValueToTarget(val) {
    if (val.startsWith('monitor:')) return { mode: 'monitor', id: val.slice('monitor:'.length) };
    if (val.startsWith('window:')) return { mode: 'window', title_hint: val.slice('window:'.length) };
    if (val.startsWith('region:')) {
      const parts = val.slice('region:'.length).split(':');
      if (parts.length >= 5) {
        const height = Number(parts.pop()) || 360;
        const width = Number(parts.pop()) || 640;
        const y = Number(parts.pop()) || 0;
        const x = Number(parts.pop()) || 0;
        const monitor_id = parts.join(':');
        return { mode: 'region', monitor_id, x, y, width, height };
      }
    }
    return { mode: 'primary_monitor' };
  }

  async function loadTargets() {
    if (!api.baseUrl) return;
    try {
      const data = await apiFetch('/api/targets');
      const currentTarget = state.config ? state.config.capture_target : null;
      const currentVal = targetToSelectValue(currentTarget);
      const selects = [$('capture-target-select'), $('cfg-target')];
      selects.forEach((sel) => {
        if (!sel) return;
        sel.innerHTML = '';
        const optPrimary = document.createElement('option');
        optPrimary.value = 'primary_monitor';
        optPrimary.textContent = 'Primary Display';
        sel.appendChild(optPrimary);

        if (currentTarget && currentTarget.mode === 'region') {
          const optReg = document.createElement('option');
          optReg.value = currentVal;
          optReg.textContent = `Region (${currentTarget.width}x${currentTarget.height})`;
          sel.appendChild(optReg);
        }

        (data.monitors || []).forEach((m) => {
          const opt = document.createElement('option');
          opt.value = `monitor:${m.id}`;
          opt.textContent = `${m.name} (${m.width}x${m.height})`;
          sel.appendChild(opt);
        });

        (data.windows || []).slice(0, 20).forEach((w) => {
          const opt = document.createElement('option');
          opt.value = `window:${w.id}`;
          opt.textContent = `Window: ${w.title.slice(0, 42)}`;
          sel.appendChild(opt);
        });

        sel.value = currentVal;
        if (sel.value !== currentVal) sel.value = 'primary_monitor';
      });

      // Populate per-app Comms track & Excluded app dropdowns from running processes.
      const seenApps = new Set();
      const appNames = [];
      (data.windows || []).forEach((w) => {
        const proc = (w.process_name || '').trim();
        if (!proc) return;
        const key = proc.toLowerCase();
        if (!seenApps.has(key)) {
          seenApps.add(key);
          appNames.push(proc);
        }
      });
      appNames.sort((a, b) => a.localeCompare(b));

      const populateAppSelect = (el, noneLabel, savedVal) => {
        if (!el) return;
        el.innerHTML = '';
        const noneOpt = document.createElement('option');
        noneOpt.value = '';
        noneOpt.textContent = noneLabel;
        el.appendChild(noneOpt);
        const cur = (savedVal || '').trim();
        if (cur && !seenApps.has(cur.toLowerCase())) {
          const savedOpt = document.createElement('option');
          savedOpt.value = cur;
          savedOpt.textContent = `${cur} (not running)`;
          el.appendChild(savedOpt);
        }
        appNames.forEach((name) => {
          const opt = document.createElement('option');
          opt.value = name;
          opt.textContent = name;
          el.appendChild(opt);
        });
        el.value = cur;
      };
      const audioCfg = (state.config && state.config.audio) || {};
      populateAppSelect($('cfg-comms-app'), 'None (Off)', audioCfg.comms_app_hint);
      populateAppSelect($('cfg-exclude-app'), 'None (Capture all)', audioCfg.excluded_app_hint);
    } catch (_) {}
  }

  async function pickScreenRegion() {
    if (!api.baseUrl) return;
    showToast('Drag on screen to pick capture region (Esc to cancel)...');
    try {
      const res = await apiFetch('/api/region/select', { method: 'POST' });
      if (res.cancelled) {
        showToast('Region selection cancelled.');
        return;
      }
      if (res.region) {
        if (state.config) {
          state.config.capture_target = {
            mode: 'region',
            monitor_id: res.region.monitor_id,
            x: res.region.x,
            y: res.region.y,
            width: res.region.width,
            height: res.region.height
          };
        }
        await loadTargets();
        showToast(`Capture region set to ${res.region.width}x${res.region.height}.`);
        pollLiveStatus();
      }
    } catch (err) {
      showToast(`Region select failed: ${err.message}`, true);
    }
  }
  if ($('select-region-btn')) $('select-region-btn').addEventListener('click', pickScreenRegion);
  if ($('cfg-select-region-btn')) $('cfg-select-region-btn').addEventListener('click', pickScreenRegion);

  $('capture-target-select').addEventListener('change', (e) => {
    $('cfg-target').value = e.target.value;
    saveConfig();
  });

  $('record-toggle-btn').addEventListener('click', async () => {
    const btn = $('record-toggle-btn');
    btn.disabled = true;
    try {
      const res = await apiFetch('/api/record/toggle', { method: 'POST' });
      await pollLiveStatus();
      if (res.data && res.data.file_name) {
        showToast(`Saved ${res.data.file_name}.`);
        await loadLibrary();
      } else {
        showToast(res.message || 'Recording started.');
      }
    } catch (err) {
      showToast(`Record failed: ${err.message}`, true);
    } finally {
      btn.disabled = false;
    }
  });

  $('save-replay-btn').addEventListener('click', async () => {
    const btn = $('save-replay-btn');
    btn.disabled = true;
    try {
      const res = await apiFetch('/api/replay/save', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({})
      });
      const fname = res.data && res.data.file_name ? res.data.file_name : 'replay clip';
      showToast(`Saved ${fname}.`);
      await loadLibrary();
    } catch (err) {
      showToast(err.message, true);
    } finally {
      btn.disabled = false;
    }
  });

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
      showToast(`Failed to load library: ${err.message}`, true);
    }
  }

  function renderLibrary() {
    const grid = $('clip-grid');
    const empty = $('library-empty');
    const noMatches = $('library-no-matches');
    const q = state.search.trim().toLowerCase();
    const filtered = state.clips.filter((c) => {
      if (state.filter === 'clips' && !c.is_clip) return false;
      if (state.filter === 'recordings' && c.is_clip) return false;
      if (q && !c.title.toLowerCase().includes(q) && !c.file_name.toLowerCase().includes(q)) return false;
      return true;
    });

    releaseGridVideos();
    grid.innerHTML = '';

    const hasAnyClips = state.clips.length > 0;
    empty.classList.toggle('hidden', hasAnyClips);
    noMatches.classList.toggle('hidden', !hasAnyClips || filtered.length > 0);

    state.thumbObserver = new IntersectionObserver((entries) => {
      for (const entry of entries) {
        const v = entry.target;
        if (entry.isIntersecting && !v.src && v.dataset.src) {
          v.src = v.dataset.src;
        } else if (!entry.isIntersecting && v.src) {
          v.pause();
          v.removeAttribute('src');
          v.load();
        }
      }
    }, { rootMargin: '120px' });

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
      vid.dataset.src = mediaUrl(clip.file_name);
      thumb.appendChild(vid);
      state.thumbObserver.observe(vid);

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
  $('clear-filter-btn').addEventListener('click', () => {
    state.filter = 'all';
    state.search = '';
    $('search-input').value = '';
    document.querySelectorAll('.filter-btn').forEach((b) => b.classList.toggle('active', b.dataset.filter === 'all'));
    renderLibrary();
  });
  $('refresh-btn').addEventListener('click', () => { loadLibrary(); loadTargets(); });

  // ======================================================
  // PRO MINIMAL VIDEO PLAYER
  // ======================================================
  function buildRealTracksForClip(clip) {
    const count = Math.max(0, Number(clip.audio_tracks || 1));
    const currentPct = video.muted ? 0 : Math.round(video.volume * 100);
    if (count === 0) return [];
    const list = [{ id: 'mix', name: 'Playback', val: currentPct || 100, muted: video.muted, live: true }];
    if (count >= 2) {
      list.push({ id: 'mic', name: 'Mic Track', val: 100, muted: false, live: false });
    }
    return list;
  }

  function openClip(clip) {
    // Pause & reset without emitting a spurious empty-src `error` before the new src binds.
    video.pause();
    $('video-error-banner').classList.add('hidden');
    if (state.audioCtx) {
      try { state.audioCtx.close(); } catch (_) {}
      state.audioCtx = null;
    }
    resetZoom();

    state.currentClip = clip;
    state.trimIn = 0;
    state.trimOut = 1;
    state.speedIdx = 1;
    state.tracks = buildRealTracksForClip(clip);
    $('speed-btn').textContent = '1.0x';
    $('viewer-filename').textContent = clip.file_name;
    $('viewer-specs').textContent = `${clip.width}x${clip.height} · ${clip.fps} fps · ${formatBytes(clip.size_bytes)}`;

    video.src = mediaUrl(clip.file_name);
    video.load();
    video.playbackRate = 1.0;
    renderRealWaveform(clip);
    renderMarkers();
    renderMixer();
    updateTrimVisuals();
    syncVolumeUi();
    switchView('viewer');
    video.play().catch(() => {});
  }

  // Real audio peak waveform (or clean minimal track line if silent / large file)
  async function renderRealWaveform(clip) {
    const wf = $('waveform');
    wf.innerHTML = '';
    const renderBars = (peaks) => {
      wf.innerHTML = '';
      for (const p of peaks) {
        const bar = document.createElement('div');
        bar.className = 'waveform-bar';
        bar.style.height = `${Math.max(8, Math.min(88, Math.round(p * 86)))}%`;
        wf.appendChild(bar);
      }
    };
    // Start with a clean minimal neutral hairline until real peaks decode
    renderBars(new Array(72).fill(0.12));

    if (!api.baseUrl || !clip || (clip.size_bytes && clip.size_bytes > 20 * 1024 * 1024)) {
      return;
    }
    try {
      const resp = await fetch(mediaUrl(clip.file_name));
      if (!resp.ok || state.currentClip !== clip) return;
      const buf = await resp.arrayBuffer();
      if (state.currentClip !== clip) return;
      const ctx = new (window.AudioContext || window.webkitAudioContext)();
      state.audioCtx = ctx;
      const decoded = await ctx.decodeAudioData(buf.slice(0));
      if (state.currentClip !== clip) return;
      const ch = decoded.getChannelData(0);
      const buckets = 72;
      const step = Math.max(1, Math.floor(ch.length / buckets));
      const peaks = [];
      let maxPeak = 0.01;
      for (let i = 0; i < buckets; i++) {
        let m = 0;
        const start = i * step;
        const end = Math.min(ch.length, start + step);
        for (let j = start; j < end; j += 8) {
          const a = Math.abs(ch[j]);
          if (a > m) m = a;
        }
        peaks.push(m);
        if (m > maxPeak) maxPeak = m;
      }
      renderBars(peaks.map((p) => (p / maxPeak) * 0.9 + 0.08));
      try { ctx.close(); } catch (_) {}
      if (state.audioCtx === ctx) state.audioCtx = null;
    } catch (_) {
      // Silent or unsupported WebAudio container -> keep clean minimal neutral track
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

  function syncVolumeUi() {
    const muted = video.muted || video.volume === 0;
    const pct = muted ? 0 : Math.round(video.volume * 100);
    $('vol-slider').value = String(pct);
    $('vol-svg').innerHTML = muted
      ? '<polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5" /><line x1="23" y1="9" x2="17" y2="15" /><line x1="17" y1="9" x2="23" y2="15" />'
      : '<polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5" /><path d="M15.54 8.46a5 5 0 0 1 0 7.07" /><path d="M19.07 4.93a10 10 0 0 1 0 14.14" />';
    if (state.tracks.length > 0 && state.tracks[0].live) {
      state.tracks[0].muted = muted;
      state.tracks[0].val = pct;
      const row = $('mixer-rows').firstElementChild;
      if (row) {
        row.classList.toggle('muted', muted);
        const sl = row.querySelector('input[type="range"]');
        const val = row.querySelector('.mixer-val');
        if (sl && document.activeElement !== sl) sl.value = String(pct);
        if (val) val.textContent = muted ? 'Mute' : `${pct}%`;
      }
    }
  }

  function toggleMute() {
    if (video.muted || video.volume === 0) {
      video.muted = false;
      video.volume = state.lastVol > 0.02 ? state.lastVol : 0.8;
    } else {
      state.lastVol = video.volume;
      video.muted = true;
    }
    syncVolumeUi();
  }

  function togglePlay() {
    if (!video.src) return;
    if (video.paused) video.play().catch(() => {});
    else video.pause();
    syncPlayIcons();
  }

  let clickTimer = null;
  stage.addEventListener('click', (e) => {
    if (e.target.closest('.video-error')) return;
    clearTimeout(clickTimer);
    clickTimer = setTimeout(() => togglePlay(), 220);
  });
  stage.addEventListener('dblclick', (e) => {
    if (e.target.closest('.video-error')) return;
    clearTimeout(clickTimer);
    toggleFullscreen();
  });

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

  $('vol-slider').addEventListener('input', (e) => {
    const v = Number(e.target.value) / 100;
    if (v > 0) state.lastVol = v;
    video.volume = v;
    video.muted = v === 0;
    syncVolumeUi();
  });
  $('mute-btn').addEventListener('click', toggleMute);

  video.addEventListener('play', syncPlayIcons);
  video.addEventListener('pause', syncPlayIcons);
  video.addEventListener('error', () => {
    if (!video.src || !state.currentClip) return;
    const err = video.error;
    let msg = 'Unable to play this clip in the built-in player.';
    if (err) {
      if (err.code === 2) {
        msg = 'Lost connection to the Qlen background daemon. Click Retry or reopen Qlen.';
      } else if (err.code === 3) {
        msg = 'Video decode error in the built-in player. Try Retry or open the file in an external player.';
      } else if (err.code === 4) {
        msg = 'Clip could not be loaded (codec extension missing or file moved).';
      }
    }
    $('video-error-text').textContent = msg;
    $('video-error-banner').classList.remove('hidden');
  });
  $('video-error-retry').addEventListener('click', () => {
    if (state.currentClip) openClip(state.currentClip);
  });
  $('video-error-reveal').addEventListener('click', () => $('reveal-btn').click());

  video.addEventListener('loadedmetadata', () => {
    $('video-error-banner').classList.add('hidden');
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

  // Trim handle drag with live video preview + click-and-drag playhead scrubbing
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

  function seekToFrac(f) {
    if (!Number.isFinite(video.duration) || video.duration <= 0) return;
    video.currentTime = f * video.duration;
    $('playhead').style.left = `${(f * 100).toFixed(2)}%`;
    $('time-cur').textContent = formatTime(video.currentTime, true);
  }

  $('handle-in').addEventListener('mousedown', (e) => { e.stopPropagation(); state.draggingHandle = 'in'; });
  $('handle-out').addEventListener('mousedown', (e) => { e.stopPropagation(); state.draggingHandle = 'out'; });
  scrubber.addEventListener('mousedown', (e) => {
    if (e.target.closest('.trim-handle') || e.target.closest('.marker-tick')) return;
    state.draggingScrub = true;
    seekToFrac(fracFromPointer(e));
  });

  window.addEventListener('mousemove', (e) => {
    if (state.draggingHandle) {
      const f = fracFromPointer(e);
      if (state.draggingHandle === 'in') {
        state.trimIn = Math.min(f, state.trimOut - 0.01);
        seekToFrac(state.trimIn);
      } else {
        state.trimOut = Math.max(f, state.trimIn + 0.01);
        seekToFrac(state.trimOut);
      }
      updateTrimVisuals();
    } else if (state.draggingScrub) {
      seekToFrac(fracFromPointer(e));
    }
  });

  window.addEventListener('mouseup', () => {
    if (state.draggingHandle || state.draggingScrub) {
      state.justFinishedDrag = true;
      setTimeout(() => { state.justFinishedDrag = false; }, 0);
    }
    state.draggingHandle = null;
    state.draggingScrub = false;
  });

  scrubber.addEventListener('click', (e) => {
    if (state.justFinishedDrag || e.target.closest('.trim-handle') || e.target.closest('.marker-tick')) return;
    seekToFrac(fracFromPointer(e));
  });

  // Bookmarks (M)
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
      showToast(`Marker failed: ${err.message}`, true);
    }
  }
  $('add-marker-btn').addEventListener('click', addMarkerAtPlayhead);

  // Lossless Trim Save (disabled while in flight)
  $('save-trim-btn').addEventListener('click', async () => {
    if (!state.currentClip || state.busyAction) return;
    const durMs = Math.round(((video.duration > 0 ? video.duration : state.currentClip.duration_ms / 1000) || 1) * 1000);
    const startMs = Math.round(state.trimIn * durMs);
    const endMs = Math.round(state.trimOut * durMs);
    const btn = $('save-trim-btn');
    state.busyAction = true;
    btn.disabled = true;
    try {
      const res = await apiFetch('/api/trim', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ file_name: state.currentClip.file_name, start_ms: startMs, end_ms: endMs })
      });
      showToast(`Saved lossless trim (${res.file_name}) in ${Math.round(res.elapsed_ms)} ms.`);
      loadLibrary();
    } catch (err) {
      showToast(`Trim failed: ${err.message}`, true);
    } finally {
      state.busyAction = false;
      btn.disabled = false;
    }
  });

  // Share Popover (buttons disabled while in flight)
  $('share-panel-btn').addEventListener('click', (e) => { e.stopPropagation(); togglePopover('share'); });
  $('audio-panel-btn').addEventListener('click', (e) => { e.stopPropagation(); togglePopover('audio'); });

  document.querySelectorAll('[data-share]').forEach((btn) => {
    btn.addEventListener('click', () => runShare(btn.dataset.share));
  });

  async function runShare(target) {
    if (!state.currentClip || state.busyAction) return;
    closePopovers();
    const durMs = Math.round(((video.duration > 0 ? video.duration : state.currentClip.duration_ms / 1000) || 0) * 1000);
    const isTrimmed = state.trimIn > 0.005 || state.trimOut < 0.995;
    const shareBtn = $('share-panel-btn');
    state.busyAction = true;
    shareBtn.disabled = true;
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
      loadLibrary();
    } catch (err) {
      showToast(`Share failed: ${err.message}`, true);
    } finally {
      state.busyAction = false;
      shareBtn.disabled = false;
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

  // Confirmed Recycle Bin delete: await server DELETE cleanly and restore if error
  $('delete-btn').addEventListener('click', async () => {
    if (!state.currentClip) return;
    const clip = state.currentClip;
    if (!window.confirm(`Move "${clip.file_name}" to Recycle Bin?`)) return;
    releaseActiveMedia();
    try {
      await apiFetch(`/api/clips/${encodeURIComponent(clip.file_name)}`, { method: 'DELETE' });
      state.currentClip = null;
      showToast(`Moved ${clip.file_name} to Recycle Bin.`);
      switchView('library');
      await loadLibrary();
    } catch (err) {
      openClip(clip);
      showToast(`Delete failed: ${err.message}`, true);
    }
  });

  // Audio Tracks Popover: updates nodes IN PLACE (never destroys active slider while dragging!)
  function renderMixer() {
    const wrap = $('mixer-rows');
    wrap.innerHTML = '';
    const count = state.tracks.length;
    $('mixer-track-count').textContent = count === 1 ? '1 track' : `${count} tracks`;

    if (count === 0) {
      const empty = document.createElement('div');
      empty.className = 'setting-desc';
      empty.textContent = 'No audio tracks in this recording.';
      wrap.appendChild(empty);
      return;
    }

    state.tracks.forEach((t) => {
      const row = document.createElement('div');
      row.className = `mixer-row${t.muted ? ' muted' : ''}`;

      const lbl = document.createElement('button');
      lbl.className = 'mixer-label';
      lbl.textContent = t.name;

      const slider = document.createElement('input');
      slider.type = 'range';
      slider.min = '0';
      slider.max = '100';
      slider.value = t.muted ? '0' : String(t.val);
      slider.className = 'q-slider';
      slider.setAttribute('aria-label', `${t.name} volume`);
      if (!t.live) slider.disabled = true;

      const val = document.createElement('span');
      val.className = 'mixer-val q-mono';
      val.textContent = t.live ? (t.muted ? 'Mute' : `${t.val}%`) : 'ISO';

      const syncRow = () => {
        row.classList.toggle('muted', t.muted);
        val.textContent = t.live ? (t.muted ? 'Mute' : `${t.val}%`) : 'ISO';
      };

      lbl.addEventListener('click', () => {
        if (!t.live) return;
        toggleMute();
      });

      slider.addEventListener('input', (e) => {
        if (!t.live) return;
        t.val = Number(e.target.value);
        t.muted = t.val === 0;
        if (t.val > 0) state.lastVol = t.val / 100;
        video.volume = t.val / 100;
        video.muted = t.muted;
        syncRow();
        syncVolumeUi();
      });

      row.appendChild(lbl);
      row.appendChild(slider);
      row.appendChild(val);
      wrap.appendChild(row);
    });
  }

  document.addEventListener('click', (e) => {
    if (!e.target.closest('.popover') && !e.target.closest('#share-panel-btn') && !e.target.closest('#audio-panel-btn')) {
      closePopovers();
    }
  });

  // Full pro player keyboard shortcuts (and click-to-rebind hotkey capture in Settings)
  function keyEventToCombo(e) {
    const ignored = ['Control', 'Shift', 'Alt', 'Meta'];
    if (ignored.includes(e.key)) return null;
    let key = e.key;
    if (key === ' ') key = 'Space';
    else if (key.length === 1) key = key.toUpperCase();
    else if (/^F([1-9]|1[0-9]|2[0-4])$/i.test(key)) key = key.toUpperCase();
    else if (key === 'Insert' || key === 'Delete' || key === 'Home' || key === 'End' || key === 'Pause' || key === 'PrintScreen') {
      // Supported named keys
    } else {
      return null;
    }
    const parts = [];
    if (e.ctrlKey) parts.push('Ctrl');
    if (e.altKey) parts.push('Alt');
    if (e.shiftKey) parts.push('Shift');
    if (parts.length === 0 && !/^F\d+$/.test(key) && key !== 'PrintScreen' && key !== 'Pause') {
      return null;
    }
    parts.push(key);
    return parts.join('+');
  }

  document.querySelectorAll('[data-hotkey-field]').forEach((btn) => {
    btn.addEventListener('click', () => {
      if (listeningHotkeyBtn === btn) {
        listeningHotkeyBtn = null;
        if (state.config && state.config.hotkeys) syncHotkeyButtons(state.config.hotkeys);
        return;
      }
      listeningHotkeyBtn = btn;
      btn.textContent = 'Press keys...';
    });
  });

  document.addEventListener('keydown', (e) => {
    if (listeningHotkeyBtn) {
      e.preventDefault();
      e.stopPropagation();
      if (e.key === 'Escape') {
        listeningHotkeyBtn = null;
        if (state.config && state.config.hotkeys) syncHotkeyButtons(state.config.hotkeys);
        return;
      }
      const combo = keyEventToCombo(e);
      if (!combo) return;
      const field = listeningHotkeyBtn.dataset.hotkeyField;
      listeningHotkeyBtn = null;
      if (state.config && state.config.hotkeys && field) {
        state.config.hotkeys[field] = combo;
        syncHotkeyButtons(state.config.hotkeys);
        saveConfig();
      }
      return;
    }
    if (e.target.tagName === 'INPUT' || e.target.tagName === 'SELECT') return;
    if (e.key === 'Escape') { closePopovers(); return; }
    if (e.ctrlKey || e.altKey || e.metaKey) return;
    if (state.view !== 'viewer') return;

    const k = e.key.toLowerCase();
    if (k === ' ' || k === 'k') { e.preventDefault(); togglePlay(); }
    else if (k === 'j') { video.currentTime = Math.max(0, video.currentTime - 5); }
    else if (k === 'l') { video.currentTime = Math.min(video.duration || 0, video.currentTime + 5); }
    else if (e.key === 'ArrowLeft') { e.preventDefault(); video.currentTime = Math.max(0, video.currentTime - (e.shiftKey ? 1 : 5)); }
    else if (e.key === 'ArrowRight') { e.preventDefault(); video.currentTime = Math.min(video.duration || 0, video.currentTime + (e.shiftKey ? 1 : 5)); }
    else if (k === ',') { video.pause(); video.currentTime = Math.max(0, video.currentTime - 1 / 60); }
    else if (k === '.') { video.pause(); video.currentTime = Math.min(video.duration || 0, video.currentTime + 1 / 60); }
    else if (k === 'i' && video.duration > 0) { state.trimIn = Math.min(video.currentTime / video.duration, state.trimOut - 0.01); updateTrimVisuals(); }
    else if (k === 'o' && video.duration > 0) { state.trimOut = Math.max(video.currentTime / video.duration, state.trimIn + 0.01); updateTrimVisuals(); }
    else if (k === 'm' && e.shiftKey) { e.preventDefault(); toggleMute(); }
    else if (k === 'm') { addMarkerAtPlayhead(); }
    else if (k === 'y') { runShare('you_tube'); }
    else if (k === 'f') { toggleFullscreen(); }
    else if (k === '0') { resetZoom(); }
  });

  // ======================================================
  // SETTINGS & HARDWARE PROBE (Hot-Reloaded via /api/config)
  // ======================================================
  function micModeToSelectValue(mode) {
    if (mode === 'none') return 'none';
    if (mode && typeof mode === 'object' && mode.specific) return `specific:${mode.specific}`;
    return 'auto_safe';
  }

  function selectValueToMicMode(val) {
    if (val === 'none') return 'none';
    if (val.startsWith('specific:')) return { specific: val.slice('specific:'.length) };
    return 'auto_safe';
  }

  async function loadSettingsAndProbe() {
    if (!api.baseUrl) return;
    try {
      const cfg = await apiFetch('/api/config');
      state.config = cfg;
      $('cfg-codec').value = cfg.video_codec || 'h264';
      $('cfg-fps').value = String(cfg.fps || 60);
      $('cfg-bitrate').value = String(cfg.video_bitrate_kbps || 16000);
      $('cfg-hdr').value = cfg.hdr_mode || 'tone_map_sdr';
      $('cfg-replay-enabled').checked = Boolean(cfg.instant_replay_enabled);
      $('cfg-replay-secs').value = String(cfg.replay_duration_secs || 120);
      $('cfg-hud').checked = Boolean(cfg.show_hud_pill);
      $('cfg-output-dir').value = cfg.output_dir || '';
      $('cfg-retention-gb').value = String(cfg.retention_max_gb || 50);
      $('cfg-autostart').checked = Boolean(cfg.launch_at_startup);
      $('cfg-rnnoise').checked = Boolean(cfg.audio && cfg.audio.clean_mic_rnnoise);
      $('rnnoise-quick-chk').checked = Boolean(cfg.audio && cfg.audio.clean_mic_rnnoise);
      $('cfg-mic-gate').checked = Boolean(cfg.audio && cfg.audio.mic_gate_enabled);
      $('cfg-xlr').checked = Boolean(cfg.audio && cfg.audio.xlr_auto_center);
      if (cfg.hotkeys) syncHotkeyButtons(cfg.hotkeys);
      const tVal = targetToSelectValue(cfg.capture_target);
      $('capture-target-select').value = tVal;
      $('cfg-target').value = tVal;
    } catch (_) {}

    await loadTargets();

    try {
      const probe = await apiFetch('/api/probe');
      const bt = $('bt-warning');
      if (probe.bluetooth_warning) {
        bt.textContent = probe.bluetooth_warning;
        bt.classList.remove('hidden');
      } else {
        bt.classList.add('hidden');
      }

      // Populate real microphone endpoints into #cfg-mic-mode
      const micSel = $('cfg-mic-mode');
      micSel.innerHTML = '';
      const optAuto = document.createElement('option');
      optAuto.value = 'auto_safe';
      optAuto.textContent = 'Auto Safe (Default)';
      const optNone = document.createElement('option');
      optNone.value = 'none';
      optNone.textContent = 'Disabled';
      micSel.appendChild(optAuto);
      micSel.appendChild(optNone);
      (probe.audio_devices || []).filter((d) => d.is_input).forEach((d) => {
        const opt = document.createElement('option');
        opt.value = `specific:${d.id}`;
        opt.textContent = d.is_bluetooth ? `${d.name} (Bluetooth)` : d.name;
        micSel.appendChild(opt);
      });
      if (state.config && state.config.audio) {
        micSel.value = micModeToSelectValue(state.config.audio.mic_mode);
      }

      const list = $('hardware-list');
      list.innerHTML = '';
      const addRow = (label, desc, value) => {
        const row = document.createElement('div');
        row.className = 'setting-row';
        row.innerHTML = '<div class="setting-info"><span class="setting-label"></span><span class="setting-desc"></span></div><span class="q-mono" style="color:var(--qlen-text-secondary);font-size:12px;"></span>';
        row.querySelector('.setting-label').textContent = label;
        row.querySelector('.setting-desc').textContent = desc;
        row.querySelector('.q-mono').textContent = value;
        list.appendChild(row);
      };

      (probe.monitors || []).forEach((m) => {
        addRow(m.name, `${m.width}x${m.height} @ ${m.refresh_hz} Hz`, m.is_hdr ? 'HDR' : 'SDR');
      });
      (probe.encoders || []).forEach((e) => {
        const mode = e.hardware_accelerated ? `${e.vendor} hardware zero-copy` : 'Software fallback';
        addRow(e.display_name, mode, e.codec.toUpperCase());
      });
      (probe.audio_devices || []).forEach((d) => {
        addRow(d.name, `${d.is_input ? 'Microphone' : 'Playback'} · ${d.native_sample_rate_hz} Hz`, d.is_default ? 'Default' : '');
      });
    } catch (_) {}
  }

  async function saveConfig() {
    if (!state.config || !api.baseUrl) return;
    state.config.capture_target = selectValueToTarget($('cfg-target').value);
    $('capture-target-select').value = $('cfg-target').value;
    state.config.video_codec = $('cfg-codec').value;
    state.config.fps = Number($('cfg-fps').value);
    state.config.video_bitrate_kbps = Number($('cfg-bitrate').value);
    state.config.hdr_mode = $('cfg-hdr').value;
    state.config.instant_replay_enabled = $('cfg-replay-enabled').checked;
    state.config.replay_duration_secs = Number($('cfg-replay-secs').value);
    state.config.show_hud_pill = $('cfg-hud').checked;
    const outDir = $('cfg-output-dir').value.trim();
    state.config.output_dir = outDir ? outDir : null;
    state.config.retention_max_gb = Number($('cfg-retention-gb').value);
    state.config.launch_at_startup = $('cfg-autostart').checked;
    if (state.config.audio) {
      state.config.audio.mic_mode = selectValueToMicMode($('cfg-mic-mode').value);
      state.config.audio.clean_mic_rnnoise = $('cfg-rnnoise').checked;
      state.config.audio.mic_gate_enabled = $('cfg-mic-gate').checked;
      state.config.audio.xlr_auto_center = $('cfg-xlr').checked;
      const commsVal = $('cfg-comms-app') ? $('cfg-comms-app').value.trim() : '';
      const exclVal = $('cfg-exclude-app') ? $('cfg-exclude-app').value.trim() : '';
      state.config.audio.comms_app_hint = commsVal ? commsVal : null;
      state.config.audio.excluded_app_hint = exclVal ? exclVal : null;
    }
    try {
      await apiFetch('/api/config', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(state.config)
      });
      showToast('Settings applied.');
      pollLiveStatus();
      loadLibrary();
    } catch (err) {
      showToast(`Save failed: ${err.message}`, true);
    }
  }

  [
    'cfg-target', 'cfg-codec', 'cfg-fps', 'cfg-bitrate', 'cfg-hdr',
    'cfg-replay-enabled', 'cfg-replay-secs', 'cfg-hud', 'cfg-mic-mode',
    'cfg-comms-app', 'cfg-exclude-app',
    'cfg-rnnoise', 'cfg-mic-gate', 'cfg-xlr', 'cfg-output-dir',
    'cfg-retention-gb', 'cfg-autostart'
  ].forEach((id) => {
    if ($(id)) $(id).addEventListener('change', saveConfig);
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
        showToast(`Update check failed: ${err.message}`, true);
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
        showToast(`Update failed: ${err.message}`, true);
        applyUpdateBtn.disabled = false;
      }
    });
  }

  const copyDiagBtn = $('copy-diag-btn');
  if (copyDiagBtn) {
    copyDiagBtn.addEventListener('click', async () => {
      copyDiagBtn.disabled = true;
      try {
        const res = await apiFetch('/api/diagnostics/copy', { method: 'POST' });
        if (!res.copied && res.text && navigator.clipboard && navigator.clipboard.writeText) {
          await navigator.clipboard.writeText(res.text);
        }
        showToast('Diagnostics copied to clipboard.');
      } catch (err) {
        showToast(`Diagnostics copy failed: ${err.message}`, true);
      } finally {
        copyDiagBtn.disabled = false;
      }
    });
  }

  // Desktop shortcut first-run strip + Settings switch
  async function loadShortcutState() {
    if (!api.baseUrl) return;
    const banner = $('shortcut-banner');
    const row = $('cfg-desktop-shortcut-row');
    const chk = $('cfg-desktop-shortcut');
    try {
      const res = await apiFetch('/api/shortcut');
      if (!res.supported) {
        if (banner) banner.classList.add('hidden');
        if (row) row.classList.add('hidden');
        return;
      }
      if (row) row.classList.remove('hidden');
      if (chk) chk.checked = !!res.exists;
      if (banner) {
        banner.classList.toggle('hidden', !!res.exists || !!res.dismissed);
      }
    } catch (_) {}
  }

  async function setDesktopShortcut(enabled, dismiss) {
    if (!api.baseUrl) return;
    const banner = $('shortcut-banner');
    const chk = $('cfg-desktop-shortcut');
    try {
      const res = await apiFetch('/api/shortcut', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ enabled, dismiss: !!dismiss })
      });
      if (chk) chk.checked = !!res.exists;
      if (banner && (res.exists || res.dismissed)) {
        banner.classList.add('hidden');
      }
      if (enabled === true) {
        showToast('Added Qlen shortcut to Desktop.');
      } else if (enabled === false) {
        showToast('Removed Desktop shortcut.');
      }
    } catch (err) {
      showToast(`Shortcut update failed: ${err.message}`, true);
      loadShortcutState();
    }
  }

  const addShortcutBtn = $('add-shortcut-btn');
  const dismissShortcutBtn = $('dismiss-shortcut-btn');
  const cfgShortcutChk = $('cfg-desktop-shortcut');
  if (addShortcutBtn) {
    addShortcutBtn.addEventListener('click', () => setDesktopShortcut(true, true));
  }
  if (dismissShortcutBtn) {
    dismissShortcutBtn.addEventListener('click', () => setDesktopShortcut(null, true));
  }
  if (cfgShortcutChk) {
    cfgShortcutChk.addEventListener('change', (e) => setDesktopShortcut(e.target.checked, true));
  }

  switchView(state.view);
  loadLibrary();
  loadSettingsAndProbe();
  loadShortcutState();
  pollLiveStatus();
  setInterval(pollLiveStatus, 1000);
})();
