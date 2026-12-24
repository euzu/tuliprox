// Attaches a title to a video element. hls.js is loaded with the first title that needs it.
let library;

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

// The first playlist of a channel can take as long as the server waits for the source.
const MANIFEST_WAIT = 30000;

// onFailure is called at most once, after hls.js gave up recovering, with the answer of the server if there is one.
export function attach(video, url, isHls, librarySrc, onFailure) {
  let hls;
  let closed = false;
  let recoveries = [];
  const fail = answer => { if (!closed) { detach(); onFailure(answer); } };
  const play = () => { video.play().catch(() => {}); };
  const native = () => { video.src = url; play(); };
  const onError = () => { if (!hls) fail(); };
  video.addEventListener('error', onError);

  function detach() {
    if (closed) return;
    closed = true;
    video.removeEventListener('error', onError);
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
        maxBufferLength: 30,
        manifestLoadPolicy: {
          default: { ...policy, maxTimeToFirstByteMs: MANIFEST_WAIT, maxLoadTimeMs: MANIFEST_WAIT },
        },
      });
      hls.on(Hls.Events.MANIFEST_PARSED, play);
      hls.on(Hls.Events.ERROR, (_, data) => {
        if (!data.fatal) return;
        const now = Date.now();
        recoveries = [...recoveries.filter(at => now - at < 30000), now];
        if (recoveries.length <= 3 && data.type === Hls.ErrorTypes.MEDIA_ERROR) hls.recoverMediaError();
        else fail(answerText(data.networkDetails));
      });
      hls.loadSource(url);
      hls.attachMedia(video);
    }, () => fail());
  }
  return { detach };
}

// Playlists are requested as text; any other kind of request has no `responseText` to read.
function answerText(request) {
  return ['', 'text'].includes(request?.responseType) ? request.responseText : undefined;
}

// Gives the place back when the tab closes: a normal request would be cut off.
export function onLeave(callback) {
  const listener = event => { if (!event.persisted) callback(); };
  window.addEventListener('pagehide', listener);
  return { detach: () => window.removeEventListener('pagehide', listener) };
}

export function stopOnLeave(url, token) {
  fetch(url, { method: 'DELETE', keepalive: true, headers: token ? { Authorization: `Bearer ${token}` } : {} })
    .catch(() => {});
}
