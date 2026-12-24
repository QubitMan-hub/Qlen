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
    thumbObserver: null,
    busyAction: false,
    // Text shown while an export runs, or null.
    exporting: null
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
    const res = await fetch(`${api.baseUrl}${path}`, Object.assign({}, options, { headers })).catch(() => {
      throw new Error('Qlen is no longer running. Close this window and open Qlen again.');
    });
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

  function postJson(path, body = {}) {
    return apiFetch(path, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body)
    });
  }

  function mediaUrl(fileName) {
    return `${api.baseUrl}/media/${encodeURIComponent(fileName)}?token=${encodeURIComponent(api.token)}`;
  }

  function formatTime(secs, tenths = true) {
    if (!Number.isFinite(secs) || secs < 0) secs = 0;
    secs = Math.round(secs * 10) / 10;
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
  let errorUntil = 0;
  function showToast(msg, isError = false) {
    // An export in progress keeps its own message, unless something failed.
    if (state.exporting && !isError) return;
    // An error stays long enough to be read.
    if (!isError && Date.now() < errorUntil) return;
    errorUntil = isError ? Date.now() + 2000 : 0;
    const el = $('toast');
    $('toast-cancel').classList.add('hidden');
    $('toast-text').textContent = msg;
    el.classList.toggle('is-error', isError);
    $('toast-icon-ok').classList.toggle('hidden', isError);
    $('toast-icon-err').classList.toggle('hidden', !isError);
    el.classList.remove('hidden');
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => {
      el.classList.add('hidden');
      if (state.exporting) showExportToast();
    }, isError ? 5000 : 2600);
  }

  // Stays on screen with a Cancel button until the export ends.
  function showExportToast() {
    clearTimeout(toastTimer);
    $('toast').classList.remove('hidden', 'is-error');
    $('toast-icon-ok').classList.add('hidden');
    $('toast-icon-err').classList.add('hidden');
    $('toast-cancel').classList.remove('hidden');
    $('toast-text').textContent = state.exporting;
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

  // Strict media teardown on clip switch/delete
  function releaseActiveMedia() {
    video.pause();
    video.removeAttribute('src');
    video.load();
    $('video-error-banner').classList.add('hidden');
    resetZoom();
  }

  function switchView(view) {
    state.view = view;
    closePopovers();
    ['library', 'viewer', 'settings'].forEach((v) => {
      $(`view-${v}`).classList.toggle('hidden', v !== view);
      $(`nav-${v}`).classList.toggle('active', v === view);
    });
    if (view !== 'viewer' && document.fullscreenElement) document.exitFullscreen();
    if (view !== 'viewer' && !video.paused) {
      video.pause();
      syncPlayIcons();
    }
    if (view === 'settings') {
      loadSettings().then(probeHardware);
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
    } else if (mode === 'buffering') {
      dot.classList.add('is-armed');
      if (tail) tail.setAttribute('fill', '#F59E0B');
      const bufS = Math.floor(st.ring_buffered_secs || 0);
      const maxS = st.replay_duration_secs || 120;
      txt.textContent = `Replay armed · ${Math.min(bufS, maxS)}s / ${maxS}s`;
      recBtn.classList.remove('btn-recording');
      recLabel.textContent = 'Record';
      recSvg.innerHTML = '<circle cx="12" cy="12" r="6" fill="currentColor" stroke="none" />';
    } else {
      dot.classList.add('is-idle');
      if (tail) tail.setAttribute('fill', '#A1A1AA');
      txt.textContent = st.last_error || 'Idle';
      recBtn.classList.remove('btn-recording');
      recLabel.textContent = 'Record';
      recSvg.innerHTML = '<circle cx="12" cy="12" r="6" fill="currentColor" stroke="none" />';
    }

    txt.title = txt.textContent;
    $('cfg-codec-fallback').classList.toggle('hidden', !st.codec_fallback || st.codec_fallback !== $('cfg-codec').value);
    if (st.hotkeys) {
      syncHotkeyButtons(st.hotkeys, st.hotkey_conflicts || []);
    }
  }

  let listeningHotkeyBtn = null;

  const HOTKEYS = {
    toggle_record: 'hk-record',
    save_replay: 'hk-replay',
    add_bookmark: 'hk-bookmark'
  };

  function syncHotkeyButtons(hk, conflicts) {
    for (const [field, id] of Object.entries(HOTKEYS)) {
      const btn = $(`${id}-btn`);
      if (listeningHotkeyBtn !== btn) btn.textContent = hk[field];
      if (conflicts) $(`${id}-conflict`).classList.toggle('hidden', !conflicts.includes(field));
    }
    $('record-toggle-btn').title = `Start or Stop Recording (${hk.toggle_record})`;
    $('save-replay-btn').title = `Save Instant Replay (${hk.save_replay})`;
    $('empty-hk-record').textContent = hk.toggle_record;
    $('empty-hk-replay').textContent = hk.save_replay;
  }

  async function pollLiveStatus() {
    if (!api.baseUrl) return;
    try {
      const prev = state.liveStatus;
      const st = await apiFetch('/api/status');
      applyLiveStatus(st);
      if (st.show_view) {
        switchView(st.show_view);
        if (window.ipc) window.ipc.postMessage('focus');
      }
      // Clips saved with a hotkey while you play show up on their own.
      if (prev && prev.library_changed_ms !== st.library_changed_ms) loadLibrary();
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

  // The saved value is the program name, so the choice still works after the program restarts.
  // Programs with several windows are told apart by title.
  function windowOptions(windows) {
    const perApp = {};
    const nameOf = (w) => (w.process_name || '').trim().toLowerCase();
    windows.forEach((w) => { perApp[nameOf(w)] = (perApp[nameOf(w)] || 0) + 1; });
    return windows.slice(0, 40).map((w) => {
      const name = nameOf(w);
      const byName = name && name !== 'unknown.exe' && perApp[name] === 1;
      return {
        value: `window:${byName ? w.process_name : w.title}`,
        text: `Window: ${w.title.slice(0, 42)}`
      };
    });
  }

  function targetName(t) {
    if (t && t.mode === 'window') return `Window: ${t.title_hint} (not open)`;
    return 'Saved display (not connected)';
  }

  // Selects a saved value. One that is not in the list stays as an entry of its own, so opening
  // Settings never changes it.
  function selectOrKeep(sel, value, label) {
    sel.value = value;
    if (sel.value !== value) {
      sel.add(new Option(label, value));
      sel.value = value;
    }
  }

  async function loadTargets() {
    if (!api.baseUrl) return;
    try {
      const data = await apiFetch('/api/targets');
      // Only what works on this system is shown.
      const pickable = data.os === 'windows' || data.desktop_picks_screen;
      state.desktopPicksScreen = data.desktop_picks_screen;
      $('select-region-btn').classList.toggle('hidden', !pickable);
      $('cfg-select-region-btn').classList.toggle('hidden', !pickable);
      if (data.desktop_picks_screen) {
        $('select-region-btn').title = 'Choose what to share';
        $('select-region-btn').querySelector('span').textContent = 'Choose';
        $('cfg-select-region-btn').textContent = 'Choose';
        $('cfg-target-desc').textContent = 'Your desktop asks which screen or window Qlen may record.';
      } else if (!pickable) {
        $('cfg-target-desc').textContent = 'Display or application window.';
      }
      const currentTarget = state.config ? state.config.capture_target : null;
      const currentVal = targetToSelectValue(currentTarget);
      const selects = [$('capture-target-select'), $('cfg-target')];
      selects.forEach((sel) => {
        if (!sel) return;
        sel.innerHTML = '';
        const add = (value, text) => sel.add(new Option(text, value));
        sel.disabled = data.desktop_picks_screen;
        if (data.desktop_picks_screen) {
          add('primary_monitor', 'Shared screen or window');
          return;
        }
        add('primary_monitor', 'Primary Display');
        if (currentTarget && currentTarget.mode === 'region') {
          add(currentVal, `Region (${currentTarget.width}x${currentTarget.height})`);
        }
        (data.monitors || []).forEach((m) => add(`monitor:${m.id}`, `${m.name} (${m.width}x${m.height})`));
        windowOptions(data.windows || []).forEach((w) => add(w.value, w.text));
        selectOrKeep(sel, currentVal, targetName(currentTarget));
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
        const saved = (savedVal || '').trim();
        el.innerHTML = '';
        el.add(new Option(noneLabel, ''));
        appNames.forEach((name) => el.add(new Option(name, name)));
        const running = appNames.find((name) => name.toLowerCase() === saved.toLowerCase());
        selectOrKeep(el, running || saved, `${saved} (not running)`);
      };
      const audioCfg = (state.config && state.config.audio) || {};
      populateAppSelect($('cfg-comms-app'), 'None (Off)', audioCfg.comms_app_hint);
      populateAppSelect($('cfg-exclude-app'), 'None (Capture all)', audioCfg.excluded_app_hint);
    } catch (_) {}
  }

  async function pickScreenRegion() {
    if (!api.baseUrl || state.pickingRegion) return;
    state.pickingRegion = true;
    try {
      if (state.desktopPicksScreen) {
        await apiFetch('/api/screen/pick', { method: 'POST' });
        const armed = state.config && state.config.instant_replay_enabled;
        showToast(armed ? 'Now sharing your choice.' : 'You can choose when you start a recording.');
        return;
      }
      showToast('Drag on screen to pick capture region (Esc to cancel)...');
      const res = await apiFetch('/api/region/select', { method: 'POST' });
      if (res.cancelled) {
        showToast('Region selection cancelled.');
        return;
      }
      if (res.region) {
        await loadSettings();
        showToast(`Capture region set to ${res.region.width}x${res.region.height}.`);
        pollLiveStatus();
      }
    } catch (err) {
      const what = state.desktopPicksScreen ? 'Not sharing' : 'Region select failed';
      showToast(`${what}: ${err.message}`, true);
    } finally {
      state.pickingRegion = false;
      pollLiveStatus();
    }
  }
  if ($('select-region-btn')) $('select-region-btn').addEventListener('click', pickScreenRegion);
  if ($('cfg-select-region-btn')) $('cfg-select-region-btn').addEventListener('click', pickScreenRegion);

  $('capture-target-select').addEventListener('change', (e) => {
    selectOrKeep($('cfg-target'), e.target.value, e.target.selectedOptions[0].textContent);
    saveConfig('cfg-target');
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
        showToast('Recording started.');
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
      const res = await postJson('/api/replay/save');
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
      const changed = JSON.stringify(data.clips) !== JSON.stringify(state.clips);
      state.clips = data.clips || [];
      forgetOldStills();
      const used = data.total_bytes || 0;
      const budget = (data.retention_max_gb || 50) * 1024 ** 3;
      const low = data.free_bytes != null && data.free_bytes < 5 * 1024 ** 3;
      const usage = $('storage-usage');
      usage.textContent = `${used ? formatBytes(used) : '0 MB'} / ${data.retention_max_gb || 50} GB`
        + (low ? ` · ${formatBytes(data.free_bytes)} free on disk` : '');
      usage.classList.toggle('is-over', low || used > budget);
      usage.title = used > budget
        ? 'The library is over its budget. Delete clips you no longer need.'
        : 'Library size and budget. Nothing is deleted automatically.';
      if (changed || !state.thumbObserver) renderLibrary();
    } catch (err) {
      showToast(`Failed to load library: ${err.message}`, true);
    }
  }

  // One small picture per file, made once. The library then keeps no video open.
  const stills = new Map();
  const stillKey = (clip) => `${clip.file_name}|${clip.modified_unix_ms}|${clip.size_bytes}`;
  // The pictures on screen that are still missing, with their clips.
  const wanted = new Map();
  let loadingStills = false;

  function forgetOldStills() {
    const keys = new Set(state.clips.map(stillKey));
    for (const [key, url] of stills) {
      if (keys.has(key)) continue;
      URL.revokeObjectURL(url);
      stills.delete(key);
    }
  }

  // Loads the start of a clip, or the first picture of a GIF.
  async function openStill(clip) {
    const isGif = /\.gif$/i.test(clip.file_name);
    const media = document.createElement(isGif ? 'img' : 'video');
    const loaded = (name) => new Promise((resolve, reject) => {
      media.addEventListener(name, resolve, { once: true });
      media.addEventListener('error', reject, { once: true });
      setTimeout(reject, 8000);
    });
    const ready = loaded(isGif ? 'load' : 'loadedmetadata');
    if (!isGif) {
      media.muted = true;
      media.preload = 'metadata';
    }
    media.src = mediaUrl(clip.file_name);
    try {
      await ready;
      if (!isGif) {
        const jumped = loaded('seeked');
        media.currentTime = Math.min(0.1, media.duration / 2);
        await jumped;
      }
      const [w, h] = [media.videoWidth || media.naturalWidth, media.videoHeight || media.naturalHeight];
      const canvas = document.createElement('canvas');
      canvas.width = Math.min(480, w);
      canvas.height = Math.round(canvas.width * h / w);
      canvas.getContext('2d').drawImage(media, 0, 0, canvas.width, canvas.height);
      return await new Promise((resolve) => { canvas.toBlob(resolve, 'image/jpeg', 0.85); });
    } finally {
      media.removeAttribute('src');
      if (!isGif) media.load();
    }
  }

  // One at a time, and only for what is still on screen when its turn comes.
  async function loadStills() {
    if (loadingStills) return;
    loadingStills = true;
    for (const [img, clip] of wanted) {
      const key = stillKey(clip);
      if (!stills.has(key)) {
        const url = await openStill(clip).then((still) => URL.createObjectURL(still)).catch(() => '');
        // A minimized window may not load videos. It goes on when the window is back.
        if (!url && document.hidden) break;
        // A clip that another program holds right now is tried again with the next list.
        if (url) stills.set(key, url);
      }
      wanted.delete(img);
      state.thumbObserver.unobserve(img);
      if (stills.get(key)) img.src = stills.get(key);
    }
    loadingStills = false;
  }
  document.addEventListener('visibilitychange', () => { if (!document.hidden) loadStills(); });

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

    if (state.thumbObserver) state.thumbObserver.disconnect();
    wanted.clear();
    grid.innerHTML = '';

    const hasAnyClips = state.clips.length > 0;
    empty.classList.toggle('hidden', hasAnyClips);
    noMatches.classList.toggle('hidden', !hasAnyClips || filtered.length > 0);

    state.thumbObserver = new IntersectionObserver((entries) => {
      for (const entry of entries) {
        const img = entry.target;
        if (entry.isIntersecting) wanted.set(img, filtered[Number(img.dataset.index)]);
        else wanted.delete(img);
      }
      loadStills();
    }, { rootMargin: '120px' });

    filtered.forEach((clip, index) => {
      const btn = document.createElement('button');
      btn.className = 'clip-item';
      const isGif = /\.gif$/i.test(clip.file_name);
      const durText = isGif ? 'GIF' : formatTime(clip.duration_ms / 1000, false);
      const meta = isGif
        ? formatBytes(clip.size_bytes)
        : `${Math.min(clip.width, clip.height)}p${clip.fps} · ${formatBytes(clip.size_bytes)}`;

      const thumb = document.createElement('div');
      thumb.className = 'clip-thumb';

      const img = document.createElement('img');
      img.alt = '';
      thumb.appendChild(img);
      const still = stills.get(stillKey(clip));
      if (still) {
        img.src = still;
      } else {
        img.dataset.index = index;
        state.thumbObserver.observe(img);
      }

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
      // The viewer plays video files. A GIF is ready to share as it is.
      if (isGif) btn.title = 'Show in folder';
      btn.addEventListener('click', () => (isGif ? revealFile(clip) : openClip(clip)));
      grid.appendChild(btn);
    });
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
  function openClip(clip) {
    // Pause & reset without emitting a spurious empty-src `error` before the new src binds.
    video.pause();
    $('video-error-banner').classList.add('hidden');
    resetZoom();

    state.currentClip = clip;
    state.trimIn = 0;
    state.trimOut = 1;
    state.speedIdx = 1;
    $('speed-btn').textContent = '1.0x';
    $('viewer-filename').textContent = clip.file_name;
    $('viewer-specs').textContent = `${clip.width}x${clip.height} · ${clip.fps} fps · ${formatBytes(clip.size_bytes)}`;
    $('viewer-specs').title = clip.audio_track_names.join(', ');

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
      // 72 bars do not need the full sound. This takes a sixth of the memory.
      const decoded = await new OfflineAudioContext(1, 1, 8000).decodeAudioData(buf);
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
        for (let j = start; j < end; j += 1) {
          const a = Math.abs(ch[j]);
          if (a > m) m = a;
        }
        peaks.push(m);
        if (m > maxPeak) maxPeak = m;
      }
      renderBars(peaks.map((p) => (p / maxPeak) * 0.9 + 0.08));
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
    $('mixer-val').textContent = muted ? 'Muted' : `${pct}%`;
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

  document.addEventListener('fullscreenchange', () => {
    if (window.ipc) window.ipc.postMessage(document.fullscreenElement ? 'fullscreen' : 'window');
    // Only what is inside the fullscreen element is visible.
    (document.fullscreenElement || document.body).appendChild($('toast'));
  });

  // In fullscreen the controls leave when the mouse rests while the clip plays.
  let idleTimer = null;
  function showControls(e) {
    // The browser also sends a move when something changes under a resting mouse.
    if (e.type === 'mousemove' && !e.movementX && !e.movementY) return;
    const view = $('view-viewer');
    view.classList.remove('is-idle');
    clearTimeout(idleTimer);
    if (!document.fullscreenElement) return;
    idleTimer = setTimeout(() => {
      if (!video.paused && !view.querySelector('.popover:not(.hidden)')) view.classList.add('is-idle');
    }, 2000);
  }
  ['fullscreenchange', 'mousemove', 'click', 'keydown'].forEach((name) => document.addEventListener(name, showControls));
  ['play', 'pause'].forEach((name) => video.addEventListener(name, showControls));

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
        msg = /Linux/.test(navigator.userAgent)
          ? 'To play clips here, install the GStreamer FFmpeg plugin (gstreamer1.0-libav or gst-libav).'
          : 'Clip could not be loaded (codec extension missing or file moved).';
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

    const dur = clipSecs();
    const s = state.trimIn * dur;
    const e = state.trimOut * dur;
    $('trim-label').innerHTML = `Trim ${formatTime(s, false)} to ${formatTime(e, false)} <strong>(${Math.max(0, e - s).toFixed(1)}s)</strong>`;
    $('save-trim-btn').disabled = state.busyAction || !isTrimmed();
  }

  function clipSecs() {
    if (Number.isFinite(video.duration) && video.duration > 0) return video.duration;
    return state.currentClip ? state.currentClip.duration_ms / 1000 : 0;
  }

  const isTrimmed = () => state.trimIn > 0 || state.trimOut < 1;

  // Keeps at least half a second between the handles, in clips of any length.
  function setTrim(which, frac) {
    const gap = Math.min(1, 0.5 / Math.max(clipSecs(), 0.5));
    if (which === 'in') state.trimIn = Math.max(0, Math.min(frac, state.trimOut - gap));
    else state.trimOut = Math.min(1, Math.max(frac, state.trimIn + gap));
    updateTrimVisuals();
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
      setTrim(state.draggingHandle, f);
      seekToFrac(state.draggingHandle === 'in' ? state.trimIn : state.trimOut);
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
      const clip = state.currentClip;
      const resp = await postJson('/api/markers', { file_name: clip.file_name, t_ms: tMs, label: null });
      clip.markers = resp.markers || [];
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
    const durMs = Math.round(clipSecs() * 1000);
    const startMs = Math.round(state.trimIn * durMs);
    const endMs = Math.round(state.trimOut * durMs);
    const btn = $('save-trim-btn');
    const label = btn.querySelector('span');
    state.busyAction = true;
    btn.disabled = true;
    label.textContent = 'Saving...';
    try {
      const res = await postJson('/api/trim', {
        file_name: state.currentClip.file_name, start_ms: startMs, end_ms: endMs
      });
      showToast(`Saved a copy of this part, ${formatBytes(res.bytes_written)}. The original is still there.`);
      loadLibrary();
    } catch (err) {
      showToast(`Trim failed: ${err.message}`, true);
    } finally {
      label.textContent = 'Save Trim';
      state.busyAction = false;
      updateTrimVisuals();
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
    const durMs = Math.round(clipSecs() * 1000);
    const trimmed = isTrimmed();
    state.busyAction = true;
    state.exporting = 'Preparing clip...';
    $('share-panel-btn').disabled = true;
    updateTrimVisuals();
    showExportToast();
    const progress = setInterval(async () => {
      const st = await apiFetch('/api/export').catch(() => null);
      if (!st || !st.active || !state.exporting || !st.percent) return;
      state.exporting = `Preparing clip... ${st.percent}%`;
      if (!$('toast').classList.contains('is-error')) showExportToast();
    }, 400);
    let done = null;
    try {
      const res = await postJson('/api/share', {
        file_name: state.currentClip.file_name,
        target,
        trim_start_ms: trimmed ? Math.round(state.trimIn * durMs) : null,
        trim_end_ms: trimmed ? Math.round(state.trimOut * durMs) : null,
        sdr_tonemap_for_web: $('sdr-tonemap-chk').checked
      });
      done = [res.summary || 'Ready.'];
      loadLibrary();
    } catch (err) {
      done = /cancel/i.test(err.message) ? ['Export cancelled.'] : [`Share failed: ${err.message}`, true];
    } finally {
      clearInterval(progress);
      state.exporting = null;
      state.busyAction = false;
      $('share-panel-btn').disabled = false;
      updateTrimVisuals();
    }
    showToast(...done);
  }
  $('toast-cancel').addEventListener('click', () => {
    postJson('/api/export/cancel').catch(() => {});
  });

  function revealFile(clip) {
    postJson('/api/reveal', { file_name: clip.file_name })
      .catch((err) => showToast(`Could not open the folder: ${err.message}`, true));
  }
  $('reveal-btn').addEventListener('click', () => {
    if (state.currentClip) revealFile(state.currentClip);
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

  // The player can only play the first track, which holds the full mix. The others are for editing.
  function renderMixer() {
    const names = state.currentClip.audio_track_names;
    $('mixer-track-count').textContent = names.length === 1 ? '1 track' : `${names.length} tracks`;
    const wrap = $('mixer-rows');
    wrap.innerHTML = '';
    if (names.length === 0) wrap.textContent = 'This recording has no sound.';
    names.forEach((name, i) => {
      const row = document.createElement('div');
      row.className = 'mixer-row';
      const label = document.createElement('span');
      label.className = 'mixer-label';
      label.textContent = name;
      const use = document.createElement('span');
      use.className = 'mixer-val';
      use.textContent = i === 0 ? 'Playing' : 'In the file';
      row.append(label, use);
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
    // Physical keys: Shift+1 types "!", and other layouts type other characters with Alt.
    const typed = /^(?:Digit|Key)([0-9A-Z])$/.exec(e.code);
    if (/^Digit/.test(e.code) || (typed && !/^[a-z]$/i.test(key))) key = typed[1];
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

  // The current hotkeys pause while a new one is pressed. Otherwise pressing one would run it.
  let hotkeyTimer = null;
  // One at a time: clicking from one hotkey to the next sends "go on" and "pause" at once.
  let pauseQueue = Promise.resolve();
  function setHotkeyListening(btn) {
    clearTimeout(hotkeyTimer);
    listeningHotkeyBtn = btn;
    if (state.config) syncHotkeyButtons(state.config.hotkeys);
    if (btn) {
      btn.textContent = 'Press keys...';
      hotkeyTimer = setTimeout(() => setHotkeyListening(null), 10000);
    }
    pauseQueue = pauseQueue.then(() => postJson('/api/hotkeys/pause', { paused: Boolean(btn) })).catch(() => {});
    return pauseQueue;
  }

  document.querySelectorAll('[data-hotkey-field]').forEach((btn) => {
    btn.addEventListener('click', () => setHotkeyListening(listeningHotkeyBtn === btn ? null : btn));
    btn.addEventListener('blur', () => { if (listeningHotkeyBtn === btn) setHotkeyListening(null); });
  });

  document.addEventListener('keydown', async (e) => {
    if (listeningHotkeyBtn) {
      e.preventDefault();
      e.stopPropagation();
      const field = listeningHotkeyBtn.dataset.hotkeyField;
      if (e.key === 'Escape') {
        setHotkeyListening(null);
        return;
      }
      const combo = keyEventToCombo(e);
      if (!combo || !state.config) return;
      await setHotkeyListening(null);
      sendConfig({ hotkeys: { [field]: combo } });
      return;
    }
    if (e.target.tagName === 'INPUT' || e.target.tagName === 'SELECT') return;
    if (e.key === 'Escape') { closePopovers(); return; }
    if (e.ctrlKey || e.altKey || e.metaKey) return;
    if (state.view !== 'viewer') return;

    if (!state.currentClip) return;
    const frameSecs = () => 1 / (state.currentClip.fps || 60);
    const k = e.key.toLowerCase();
    if (k === ' ' || k === 'k') { e.preventDefault(); togglePlay(); }
    else if (k === 'j') { video.currentTime = Math.max(0, video.currentTime - 5); }
    else if (k === 'l') { video.currentTime = Math.min(video.duration || 0, video.currentTime + 5); }
    else if (e.key === 'ArrowLeft') { e.preventDefault(); video.currentTime = Math.max(0, video.currentTime - (e.shiftKey ? 1 : 5)); }
    else if (e.key === 'ArrowRight') { e.preventDefault(); video.currentTime = Math.min(video.duration || 0, video.currentTime + (e.shiftKey ? 1 : 5)); }
    else if (k === ',') { video.pause(); video.currentTime = Math.max(0, video.currentTime - frameSecs()); }
    else if (k === '.') { video.pause(); video.currentTime = Math.min(video.duration || 0, video.currentTime + frameSecs()); }
    else if (k === 'i' && video.duration > 0) { setTrim('in', video.currentTime / video.duration); }
    else if (k === 'o' && video.duration > 0) { setTrim('out', video.currentTime / video.duration); }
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

  function showConfig(cfg) {
    state.config = cfg;
    $('cfg-codec').value = cfg.video_codec;
    selectOrKeep($('cfg-fps'), String(cfg.fps), `${cfg.fps} fps`);
    selectOrKeep($('cfg-bitrate'), String(cfg.video_bitrate_kbps), `${cfg.video_bitrate_kbps / 1000} Mbps`);
    $('cfg-hdr').value = cfg.hdr_mode;
    $('cfg-replay-enabled').checked = cfg.instant_replay_enabled;
    selectOrKeep($('cfg-replay-secs'), String(cfg.replay_duration_secs), `${cfg.replay_duration_secs}s`);
    $('cfg-hud').checked = cfg.show_hud_pill;
    $('cfg-output-dir').value = cfg.output_dir || '';
    selectOrKeep($('cfg-retention-gb'), String(cfg.retention_max_gb), `${cfg.retention_max_gb} GB`);
    $('cfg-autostart').checked = cfg.launch_at_startup;
    $('cfg-rnnoise').checked = cfg.audio.clean_mic_rnnoise;
    $('cfg-mic-gate').checked = cfg.audio.mic_gate_enabled;
    $('cfg-xlr').checked = cfg.audio.xlr_auto_center;
    selectOrKeep($('cfg-mic-mode'), micModeToSelectValue(cfg.audio.mic_mode), 'Saved microphone');
    syncHotkeyButtons(cfg.hotkeys);

    // Same sum as the recorder: video and up to 3 audio tracks, plus 5 seconds.
    const kbps = (cfg.video_bitrate_kbps || 20000) + 3 * cfg.audio.bitrate_kbps;
    const mb = Math.min(cfg.replay_max_ram_mb, Math.round(kbps * (cfg.replay_duration_secs + 5) / 8 / 1024));
    $('replay-ram-desc').textContent =
      `Recent seconds kept in memory. Uses up to about ${mb} MB of RAM${cfg.video_bitrate_kbps ? '' : ' at 1080p60'} in fast scenes, far less on a calm screen.`;
  }

  async function loadSettings() {
    if (!api.baseUrl) return;
    try {
      showConfig(await apiFetch('/api/config'));
    } catch (err) {
      showToast(`Cannot load settings: ${err.message}`, true);
      return;
    }

    await loadTargets();
  }

  // Only for the settings page: it asks the graphics driver what it can do.
  async function probeHardware() {
    if (!api.baseUrl || !state.config) return;
    try {
      const probe = await apiFetch('/api/probe');
      const windows = probe.os === 'windows';
      const showRow = (id, on) => $(id).closest('.setting-row').classList.toggle('hidden', !on);
      $('pick-folder-btn').classList.toggle('hidden', !windows);
      showRow('cfg-comms-app', windows || probe.app_audio_supported);
      showRow('cfg-exclude-app', windows);
      showRow('cfg-autostart', probe.os !== 'macos');
      showRow('cfg-hud', probe.os !== 'linux');
      ['cfg-comms-app', 'cfg-exclude-app'].forEach((id) => {
        $(id).disabled = !probe.app_audio_supported;
        $(id).title = probe.app_audio_supported ? '' : 'Needs Windows 11';
      });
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
      const savedMic = micModeToSelectValue(state.config.audio.mic_mode);
      selectOrKeep(micSel, savedMic, 'Saved microphone (not connected)');

      const codecs = (probe.encoders || []).map((e) => e.codec);
      for (const opt of $('cfg-codec').options) {
        opt.disabled = opt.value !== 'h264' && !codecs.includes(opt.value);
      }
      const hdr = (probe.encoders || []).some((e) => e.supports_hdr10);
      $('cfg-hdr').closest('.setting-row').classList.toggle('hidden', !hdr);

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
        const mode = e.hardware_accelerated ? `${e.vendor} hardware${e.zero_copy_gpu ? ' zero-copy' : ''}` : 'Software fallback';
        addRow(e.display_name, mode, e.codec.toUpperCase());
      });
      (probe.audio_devices || []).forEach((d) => {
        addRow(d.name, `${d.is_input ? 'Microphone' : 'Playback'} · ${d.native_sample_rate_hz} Hz`, d.is_default ? 'Default' : '');
      });
    } catch (_) {}
  }

  // What each settings control changes. Only that is sent, on top of the newest settings.
  const CONTROLS = {
    'cfg-target': (el) => ({ capture_target: selectValueToTarget(el.value) }),
    'cfg-codec': (el) => ({ video_codec: el.value }),
    'cfg-fps': (el) => ({ fps: Number(el.value) }),
    'cfg-bitrate': (el) => ({ video_bitrate_kbps: Number(el.value) }),
    'cfg-hdr': (el) => ({ hdr_mode: el.value }),
    'cfg-replay-enabled': (el) => ({ instant_replay_enabled: el.checked }),
    'cfg-replay-secs': (el) => ({ replay_duration_secs: Number(el.value) }),
    'cfg-hud': (el) => ({ show_hud_pill: el.checked }),
    'cfg-output-dir': (el) => ({ output_dir: el.value.trim() || null }),
    'cfg-retention-gb': (el) => ({ retention_max_gb: Number(el.value) }),
    'cfg-autostart': (el) => ({ launch_at_startup: el.checked }),
    'cfg-mic-mode': (el) => ({ audio: { mic_mode: selectValueToMicMode(el.value) } }),
    'cfg-comms-app': (el) => ({ audio: { comms_app_hint: el.value || null } }),
    'cfg-exclude-app': (el) => ({ audio: { excluded_app_hint: el.value || null } }),
    'cfg-rnnoise': (el) => ({ audio: { clean_mic_rnnoise: el.checked } }),
    'cfg-mic-gate': (el) => ({ audio: { mic_gate_enabled: el.checked } }),
    'cfg-xlr': (el) => ({ audio: { xlr_auto_center: el.checked } })
  };
  // Changing any other control starts the capture again, with an empty replay buffer.
  const KEEPS_BUFFER = ['cfg-hud', 'cfg-output-dir', 'cfg-retention-gb', 'cfg-autostart', 'cfg-replay-enabled'];

  function saveConfig(id) {
    const wasArmed = state.liveStatus && state.liveStatus.state === 'buffering';
    return sendConfig(CONTROLS[id]($(id)), wasArmed && !KEEPS_BUFFER.includes(id));
  }

  // One change at a time. Each one reads the settings and writes them back, so two at once would
  // undo each other.
  let configQueue = Promise.resolve();
  let configsWaiting = 0;
  function sendConfig(change, restartsReplay) {
    configsWaiting += 1;
    configQueue = configQueue.then(() => applyConfig(change, restartsReplay));
    return configQueue;
  }

  async function applyConfig(change, restartsReplay = false) {
    configsWaiting -= 1;
    if (!state.config || !api.baseUrl) return;
    try {
      const cfg = await apiFetch('/api/config');
      const next = {
        ...cfg,
        ...change,
        audio: { ...cfg.audio, ...change.audio },
        hotkeys: { ...cfg.hotkeys, ...change.hotkeys }
      };
      state.config = await postJson('/api/config', next);
      showToast(restartsReplay ? 'Settings applied. The replay buffer starts again.' : 'Settings applied.');
    } catch (err) {
      showToast(`Not saved: ${err.message}`, true);
    }
    // The controls already show the changes that still wait.
    if (configsWaiting > 0) return;
    showConfig(state.config);
    loadTargets();
    pollLiveStatus();
    loadLibrary();
  }

  Object.keys(CONTROLS).forEach((id) => $(id).addEventListener('change', () => saveConfig(id)));

  $('pick-folder-btn').addEventListener('click', async (e) => {
    const btn = e.currentTarget;
    btn.disabled = true;
    try {
      const res = await postJson('/api/folder/pick');
      if (res.path) sendConfig({ output_dir: res.path });
    } catch (err) {
      showToast(err.message, true);
    } finally {
      btn.disabled = false;
    }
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
        $('update-version-label').textContent = `Qlen v${res.current_version}`;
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
      state.shortcutPlace = res.app_menu ? 'app menu' : 'Desktop';
      if (res.app_menu) {
        $('shortcut-banner-text').textContent = 'Add Qlen to your app menu?';
        $('add-shortcut-btn').textContent = 'Add to app menu';
        $('cfg-shortcut-label').textContent = 'App menu entry';
        $('cfg-shortcut-desc').textContent = 'Shows Qlen with your other apps.';
        chk.setAttribute('aria-label', 'App menu entry');
      }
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
        showToast(`Added Qlen to the ${state.shortcutPlace}.`);
      } else if (enabled === false) {
        showToast(`Removed Qlen from the ${state.shortcutPlace}.`);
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
  // Opening the settings page has loaded them already.
  if (state.view !== 'settings') loadSettings();
  loadShortcutState();
  pollLiveStatus();
  // No polling while the window is minimized.
  setInterval(() => { if (!document.hidden) pollLiveStatus(); }, 1000);
})();
