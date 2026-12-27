// Attaches a title to a video element. hls.js is loaded with the first title that needs it.
let library;

// The hls.js instance of a video element, for the track observer below.
const hlsByVideo = new WeakMap();
// Track observers waiting for (or holding) the hls.js instance of a video element.
const trackBinders = new WeakMap();

function notifyTrackBinders(video, hls, events) {
  trackBinders.get(video)?.forEach(bind => bind(hls, events));
}

function loadLibrary(src) {
  library ??= new Promise((resolve, reject) => {
    const script = document.createElement('script');
    script.src = src;
    script.onload = () => resolve(window.Hls);
    script.onerror = () => { library = undefined; script.remove(); reject(new Error('hls')); };
    document.head.append(script);
  });
  return library;
}

const MP4 = {
  video: { h264: 'avc1.640028', hevc: 'hvc1.1.6.L120.90', av1: 'av01.0.08M.08' },
  audio: { aac: 'mp4a.40.2', mp3: 'mp4a.40.34', ac3: 'ac-3', eac3: 'ec-3', opus: 'opus', flac: 'flac' },
};
const NATIVE_HLS = 'application/vnd.apple.mpegurl';

// What this browser plays, with ffprobe names, as JSON.
export function capabilities() {
  const video = document.createElement('video');
  const source = window.ManagedMediaSource ?? window.MediaSource;
  const plays = (kind, codec) => {
    const type = `${kind}/mp4; codecs="${codec}"`;
    return video.canPlayType(type) !== '' && (!source || source.isTypeSupported(type));
  };
  const names = kind => Object.keys(MP4[kind]).filter(name => plays(kind, MP4[kind][name]));
  return JSON.stringify({
    hls: Boolean(source) || video.canPlayType(NATIVE_HLS) !== '',
    containers: ['mp4', 'webm', 'ogg'].filter(name => video.canPlayType(`video/${name}`) !== ''),
    video: [...names('video'), ...(video.canPlayType('video/webm; codecs="vp9"') !== '' ? ['vp9', 'vp8'] : [])],
    audio: names('audio'),
  });
}

// The first playlist of a channel can take as long as the server waits for the source, which is 45 seconds.
const MANIFEST_WAIT = 50000;

// How long the picture may stand still until the wanted place of a film is loaded.
const BEGIN_WAIT = 5000;

const UNDECODABLE = 'undecodable';

// Every title gets a new video element, which would start at full volume.
let sound;

// onFailure is called at most once, after hls.js gave up recovering, with the answer of the server if there is one,
// or with UNDECODABLE when the browser cannot show the picture or play the sound.
// A film that is cut by the server starts at the keyframe before the wanted place, which is `beginAt` seconds further.
// A channel has no end (`isLive`), so its source broke off when the browser reports one.
export function attach(video, url, isHls, librarySrc, beginAt, isLive, onFailure) {
  let waiting = beginAt > 0;
  let hls;
  let closed = false;
  let recoveries = [];
  const fail = answer => { if (!closed) { detach(); onFailure(answer); } };
  const play = () => { video.play().catch(() => {}); };
  const native = () => {
    if (waiting) video.addEventListener('loadedmetadata', () => { video.currentTime = beginAt; }, { once: true });
    video.src = url;
    play();
  };
  // Plays once the wanted place is loaded, or from the keyframe on when that takes too long.
  let patience;
  const begin = () => {
    if (!waiting) return;
    waiting = false;
    clearTimeout(patience);
    if (wanted) play();
  };
  // A place that cannot be decoded gets a second try and is then skipped, further each time.
  let brokenAt = -Infinity;
  let skip = 0;
  let goOnAt;
  const onError = () => {
    if (!hls) { fail([3, 4].includes(video.error?.code) ? UNDECODABLE : undefined); return; }
    const at = video.currentTime;
    skip = Math.abs(at - brokenAt) < 10 ? skip + 3 : 0;
    brokenAt = at;
    goOnAt = skip > 0 ? at + skip : undefined;
  };
  const onEnd = () => { if (isLive) fail(); };
  // The browser pauses a video it cannot decode; only a pause without an error is the wish of the viewer.
  let wanted = true;
  const onPlay = () => { wanted = true; };
  const onPause = () => { if (!video.error) wanted = false; };
  const onVolume = () => { sound = { volume: video.volume, muted: video.muted }; };
  if (sound) Object.assign(video, sound);
  video.addEventListener('error', onError);
  video.addEventListener('ended', onEnd);
  video.addEventListener('volumechange', onVolume);
  video.addEventListener('play', onPlay);
  video.addEventListener('pause', onPause);

  function detach() {
    if (closed) return;
    closed = true;
    clearTimeout(patience);
    video.removeEventListener('error', onError);
    video.removeEventListener('ended', onEnd);
    video.removeEventListener('volumechange', onVolume);
    video.removeEventListener('play', onPlay);
    video.removeEventListener('pause', onPause);
    hlsByVideo.delete(video);
    notifyTrackBinders(video, null);
    trackBinders.delete(video);
    hls?.destroy();
    video.removeAttribute('src');
    video.load();
  }

  if (!isHls) {
    native();
  } else if (!(window.ManagedMediaSource ?? window.MediaSource)) {
    native();
  } else {
    loadLibrary(librarySrc).then(Hls => {
      if (closed) return;
      if (!Hls?.isSupported()) { native(); return; }
      const policy = Hls.DefaultConfig.manifestLoadPolicy.default;
      hls = new Hls({
        backBufferLength: 30,
        maxBufferLength: 30 + beginAt,
        manifestLoadPolicy: {
          default: { ...policy, maxTimeToFirstByteMs: MANIFEST_WAIT, maxLoadTimeMs: MANIFEST_WAIT },
        },
      });
      hls.on(Hls.Events.MANIFEST_PARSED, () => {
        if (waiting) patience = setTimeout(begin, BEGIN_WAIT);
        else if (wanted) play();
      });
      hls.on(Hls.Events.FRAG_BUFFERED, () => { if (waiting && seekLoaded(video, beginAt)) begin(); });
      // After an error the library attaches the video again, but leaves it paused.
      hls.on(Hls.Events.MEDIA_ATTACHED, () => {
        if (goOnAt !== undefined) hls.startLoad(goOnAt);
        goOnAt = undefined;
        if (wanted && !waiting) play();
      });
      hls.on(Hls.Events.ERROR, (_, data) => {
        if (!data.fatal) return;
        const now = Date.now();
        recoveries = [...recoveries.filter(at => now - at < 30000), now];
        const undecodable = data.type === Hls.ErrorTypes.MEDIA_ERROR;
        if (recoveries.length <= 3 && undecodable) hls.recoverMediaError();
        else if (undecodable) fail(UNDECODABLE);
        else fail(answerText(data.networkDetails));
      });
      hls.loadSource(url);
      hls.attachMedia(video);
      hlsByVideo.set(video, { hls, events: Hls.Events });
      notifyTrackBinders(video, hls, Hls.Events);
    }, () => fail());
  }
  return { detach };
}

// Playlists are requested as text; any other kind of request has no `responseText` to read.
function answerText(request) {
  return ['', 'text'].includes(request?.responseType) ? request.responseText : undefined;
}

// Gives the place back when the tab closes or goes into the back/forward cache: a normal request would be cut off.
export function onLeave(callback) {
  const listener = () => callback();
  window.addEventListener('pagehide', listener);
  return { detach: () => window.removeEventListener('pagehide', listener) };
}

// The page comes back from the back/forward cache, its session already gone.
export function onReturn(callback) {
  const listener = event => { if (event.persisted) callback(); };
  window.addEventListener('pageshow', listener);
  return { detach: () => window.removeEventListener('pageshow', listener) };
}

export function stopOnLeave(url, token) {
  fetch(url, { method: 'DELETE', keepalive: true, headers: token ? { Authorization: `Bearer ${token}` } : {} })
    .catch(() => {});
}

export function seekTo(video, seconds) {
  if (!video || !Number.isFinite(seconds) || seconds <= 0) return;
  const duration = video.duration;
  video.currentTime = Number.isFinite(duration) && duration > 0
    ? Math.min(seconds, Math.max(0, duration - 1))
    : seconds;
}

// Whether the video stands at `seconds` now. What is not loaded has to be asked for by the caller.
export function seekLoaded(video, seconds) {
  if (Math.abs(video.currentTime - seconds) < 1) return true;
  const { buffered } = video;
  for (let i = 0; i < buffered.length; i += 1) {
    if (seconds >= buffered.start(i) && seconds < buffered.end(i)) {
      video.currentTime = seconds;
      return true;
    }
  }
  return false;
}

export function position(video) {
  return Math.floor(video.currentTime || 0);
}

export function saveProgressOnLeave(url, token, bodyJson) {
  const headers = { 'Content-Type': 'application/json' };
  if (token) headers.Authorization = `Bearer ${token}`;
  fetch(url, { method: 'PUT', keepalive: true, headers, body: bodyJson }).catch(() => {});
}

// Tracks playback position and lifecycle events for resume/save; detach() removes all listeners.
export function observeProgress(video, onEvent) {
  let closed = false;
  let lastKnownTime = 0;
  let lastKnownDuration = 0;

  const readState = () => {
    const ready = video.readyState > 0;
    const rawTime = ready ? video.currentTime : lastKnownTime;
    const rawDur = video.duration;
    const position = Number.isFinite(rawTime) && rawTime >= 0 ? Math.floor(rawTime) : lastKnownTime;
    let duration = null;
    if (Number.isFinite(rawDur) && rawDur > 0) {
      duration = Math.floor(rawDur);
      lastKnownDuration = duration;
    } else if (!ready && lastKnownDuration > 0) {
      duration = lastKnownDuration;
    }
    if (ready && Number.isFinite(rawTime) && rawTime >= 0) {
      lastKnownTime = position;
    }
    return {
      position,
      duration,
      playing: !video.paused && !video.ended,
      ended: Boolean(video.ended),
    };
  };

  const emit = kind => {
    if (closed) return;
    onEvent(JSON.stringify({ kind, ...readState() }));
  };

  const onLoadedMetadata = () => emit('metadata');
  const onDurationChange = () => {
    if (Number.isFinite(video.duration) && video.duration > 0) emit('metadata');
  };
  const onTimeUpdate = () => { readState(); };
  const onPause = () => {
    if (!video.ended) emit('pause');
  };
  // At the start already, so that a viewer who leaves before the picture is there saves no place that was not played.
  const onSeeking = () => emit('seeking');
  const onEnded = () => emit('ended');
  const onPlay = () => emit('play');

  video.addEventListener('loadedmetadata', onLoadedMetadata);
  video.addEventListener('durationchange', onDurationChange);
  video.addEventListener('timeupdate', onTimeUpdate);
  video.addEventListener('pause', onPause);
  video.addEventListener('seeking', onSeeking);
  video.addEventListener('ended', onEnded);
  video.addEventListener('play', onPlay);

  if (video.readyState >= 1 && Number.isFinite(video.duration) && video.duration > 0) {
    queueMicrotask(() => emit('metadata'));
  }

  function detach() {
    if (closed) return;
    closed = true;
    video.removeEventListener('loadedmetadata', onLoadedMetadata);
    video.removeEventListener('durationchange', onDurationChange);
    video.removeEventListener('timeupdate', onTimeUpdate);
    video.removeEventListener('pause', onPause);
    video.removeEventListener('seeking', onSeeking);
    video.removeEventListener('ended', onEnded);
    video.removeEventListener('play', onPlay);
  }

  return { detach, snapshot: () => JSON.stringify(readState()) };
}

// Player controls around the video; every call stays silent when the browser cannot do it.
export function togglePlay(video) {
  if (!video) return;
  if (video.paused || video.ended) video.play().catch(() => {});
  else video.pause();
}

export function toggleMute(video) {
  if (video) video.muted = !video.muted;
}

// Whether the page can set the loudness at all. Some browsers, Safari on iPhone among them,
// ignore video.volume and always play at full loudness, so a slider there would lie.
export function volumeSettable() {
  try {
    const probe = document.createElement('video');
    probe.volume = 0.5;
    return Math.abs(probe.volume - 0.5) < 0.01;
  } catch {
    return false;
  }
}

// The loudness in percent, 0 while muted.
export function setLoudness(video, percent) {
  if (!video) return;
  video.muted = percent === 0;
  if (percent > 0) video.volume = Math.min(percent, 100) / 100;
}

export function observeLoudness(video, onChange) {
  const report = () => onChange(video.muted ? 0 : Math.round(video.volume * 100));
  report();
  video.addEventListener('volumechange', report);
  return { detach: () => video.removeEventListener('volumechange', report) };
}

export function seekBy(video, deltaSeconds) {
  if (!video || !Number.isFinite(deltaSeconds)) return;
  const duration = video.duration;
  const target = (video.currentTime || 0) + deltaSeconds;
  video.currentTime = Number.isFinite(duration) && duration > 0
    ? Math.min(Math.max(target, 0), duration)
    : Math.max(target, 0);
}

export function toggleFullscreen(element) {
  if (!element) return;
  if (document.fullscreenElement) document.exitFullscreen()?.catch(() => {});
  else if (element.requestFullscreen) element.requestFullscreen()?.catch(() => {});
  // An iPhone shows only the video itself in full screen.
  else element.querySelector('video')?.webkitEnterFullscreen?.();
}

export function isFullscreen() {
  return Boolean(document.fullscreenElement);
}

export function isVideoFullscreen() {
  return document.fullscreenElement?.tagName === 'VIDEO';
}

// What the pointer pressed last, until the keyboard moves the focus.
let pressed = null;
addEventListener('pointerdown', (event) => { pressed = event.target; }, true);
addEventListener('keydown', (event) => { if (event.key === 'Tab') pressed = null; }, true);

// Whether the focus came to `target` by a click. The browser shows such a focus as soon as any
// key is pressed, so :focus-visible does not tell.
export function wasClicked(target) {
  return Boolean(pressed && target?.contains?.(pressed));
}

// A button keeps the focus after a click; only a focus the user moves with the keyboard counts.
export function hasVisibleFocus(target) {
  return Boolean(target?.matches?.(':focus-visible'));
}

export function popupMenuOpen() {
  return Boolean(document.querySelector('.tp__popup-menu:not(.hidden)'));
}

export function togglePictureInPicture(video) {
  if (!video) return;
  if (document.pictureInPictureElement) document.exitPictureInPicture().catch(() => {});
  else video.requestPictureInPicture?.().catch(() => {});
}

export function pictureInPictureEnabled() {
  return Boolean(document.pictureInPictureEnabled);
}

export function dialogOpen() {
  return Boolean(document.querySelector('.tp__custom-dialog'));
}

// Brings one loaded channel into view; the guide names its playing row instead of an id.
export function scrollChannelIntoView(virtualId) {
  const listed = document.querySelectorAll(`[data-web-channel-id="${virtualId}"], .tp__epg__channel-active`);
  listed.forEach((row) => row.scrollIntoView({ block: 'nearest' }));
}

// The name of a language in another language, or '' when the browser does not know the code.
export function languageName(code, locale) {
  if (!code) return '';
  try {
    const name = new Intl.DisplayNames([locale || undefined], { type: 'language' }).of(code);
    return name && name.toLowerCase() !== code.toLowerCase() ? name : '';
  } catch {
    return '';
  }
}

const TEXT_KINDS = ['subtitles', 'captions'];

// The kind of text track that hls.js makes for a subtitle rendition. Captions inside the picture are tracks of their own.
const renditionKind = track => {
  const traits = track.characteristics ?? '';
  return /transcribes-spoken-dialog/i.test(traits) && /describes-music-and-sound/i.test(traits) ? 'captions' : 'subtitles';
};

// Reports the sound and subtitle tracks of the attached title and calls back when they change.
// With hls.js the tracks come from it; its subtitle tracks also appear in `video.textTracks`,
// so a text track that hls.js already lists is not reported twice. Closed captions and the
// text tracks of MP4 files or Safari only live in `textTracks` and are reported from there.
// Which subtitle is on at the start is up to hls.js and the browser: one the stream marks as default, or none.
// Without hls.js the sound tracks come from `video.audioTracks` where the browser has it.
export function observeTracks(video, onChange) {
  let closed = false;
  let pending = false;
  let session = null;

  const textList = video.textTracks;
  const audioList = video.audioTracks;
  const trackKey = (language, label) => `${(language ?? '').toLowerCase()}|${(label ?? '').toLowerCase()}`;

  const readTextTracks = () => [...(textList ?? [])]
    .map((track, index) => ({ track, index }))
    .filter(({ track }) => TEXT_KINDS.includes(track.kind));

  const hlsTrackId = (prefix, track, index) =>
    `${prefix}-${encodeURIComponent(String(track.groupId ?? ''))}:${track.id ?? index}`;

  // The entries as the caller sees them; hls.js entries win over their textTrack doubles.
  function readEntries() {
    const hlsAudio = session?.hls.audioTracks ?? [];
    const audio = hlsAudio.length
      ? hlsAudio.map((track, index) => ({
          id: hlsTrackId('hls-audio', track, index),
          name: track.name ?? '',
          language: track.lang ?? '',
          selected: session.hls.audioTrack === index,
          default: Boolean(track.default),
          forced: false,
          source: 'hls',
          index,
        }))
      : [...(audioList ?? [])].map((track, index) => ({
          id: `native-audio-${track.id || index}`,
          name: track.label ?? '',
          language: track.language ?? '',
          selected: Boolean(track.enabled),
          default: false,
          forced: false,
          source: 'native',
          index,
        }));

    const hlsSubtitles = session?.hls.subtitleTracks ?? [];
    const seen = new Set(hlsSubtitles.map(track => renditionKind(track) + trackKey(track.lang, track.name)));
    const subtitles = hlsSubtitles.map((track, index) => ({
      id: hlsTrackId('hls-subtitle', track, index),
      name: track.name ?? '',
      language: track.lang ?? '',
      selected: session.hls.subtitleTrack === index,
      default: Boolean(track.default),
      forced: Boolean(track.forced),
      source: 'hls',
      index,
    }));
    for (const { track, index } of readTextTracks()) {
      if (seen.has(track.kind + trackKey(track.language, track.label))) continue;
      subtitles.push({
        id: `text-${index}`,
        name: track.label ?? '',
        language: track.language ?? '',
        selected: track.mode === 'showing',
        default: false,
        forced: false,
        source: 'text',
        index,
      });
    }
    return { audio, subtitles };
  }

  const payloadOf = entries => JSON.stringify({
    audio: entries.audio.map(({ source, index, ...entry }) => entry),
    subtitles: entries.subtitles.map(({ source, index, ...entry }) => entry),
  });

  function turnSubtitlesOff() {
    if (session?.hls.subtitleTracks?.length) session.hls.subtitleTrack = -1;
    for (const { track } of readTextTracks()) {
      if (track.mode === 'showing') track.mode = 'hidden';
    }
  }

  // Reports once after everything that happens now. hls.js makes its own first choice after its
  // events, so a choice made by the receiver has to come later.
  function emit() {
    if (closed || pending) return;
    pending = true;
    queueMicrotask(() => {
      pending = false;
      if (!closed) onChange(payloadOf(readEntries()));
    });
  }

  function chooseAudio(id) {
    if (closed || !id) return;
    const entry = readEntries().audio.find(item => item.id === id);
    if (!entry) return;
    if (entry.source === 'hls') session.hls.audioTrack = entry.index;
    else [...audioList].forEach((track, index) => { track.enabled = index === entry.index; });
    emit();
  }

  function chooseSubtitle(id) {
    if (closed) return;
    const entry = id && readEntries().subtitles.find(item => item.id === id);
    if (id && !entry) return;
    turnSubtitlesOff();
    if (entry) {
      if (entry.source === 'hls') {
        session.hls.subtitleTrack = entry.index;
      } else {
        textList[entry.index].mode = 'showing';
      }
    }
    emit();
  }

  function unbind() {
    if (!session) return;
    for (const name of session.names) session.hls.off(name, emit);
    session = null;
  }

  function bindHls(hls, events) {
    if (closed || session?.hls === hls) return;
    unbind();
    if (!hls) return;
    const names = [
      events.AUDIO_TRACKS_UPDATED,
      events.AUDIO_TRACK_SWITCHED,
      events.SUBTITLE_TRACKS_UPDATED,
      events.SUBTITLE_TRACK_SWITCH,
    ];
    for (const name of names) hls.on(name, emit);
    session = { hls, names };
    emit();
  }

  let binders = trackBinders.get(video);
  if (!binders) {
    binders = new Set();
    trackBinders.set(video, binders);
  }
  binders.add(bindHls);
  const known = hlsByVideo.get(video);
  if (known) bindHls(known.hls, known.events);

  textList?.addEventListener('addtrack', emit);
  textList?.addEventListener('removetrack', emit);
  textList?.addEventListener('change', emit);
  audioList?.addEventListener('addtrack', emit);
  audioList?.addEventListener('removetrack', emit);
  audioList?.addEventListener('change', emit);

  emit();

  return {
    chooseAudio: id => chooseAudio(id),
    chooseSubtitle: id => chooseSubtitle(id || null),
    detach() {
      if (closed) return;
      closed = true;
      binders.delete(bindHls);
      unbind();
      textList?.removeEventListener('addtrack', emit);
      textList?.removeEventListener('removetrack', emit);
      textList?.removeEventListener('change', emit);
      audioList?.removeEventListener('addtrack', emit);
      audioList?.removeEventListener('removetrack', emit);
      audioList?.removeEventListener('change', emit);
    },
  };
}
