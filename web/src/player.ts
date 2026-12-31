const hex = (byte: number) => byte.toString(16).padStart(2, '0');

function reverseBits(value: number) {
  let reversed = 0;
  for (let bit = 0; bit < 32; bit++) {
    reversed = (reversed * 2 + ((value >>> bit) & 1)) >>> 0;
  }
  return reversed;
}

// hvcC starts with a version byte, then the profile/tier byte, 32 compatibility
// bits, six constraint bytes and the level byte. RFC 6381 reverses the
// compatibility bits and omits trailing zero constraint bytes.
function hevcCodec(bytes: Uint8Array, offset: number) {
  const profile = bytes[offset + 5];
  const space = profile >> 6;
  const profileSpace = space === 0 ? '' : 'ABC'[space - 1];
  const compatibility = reverseBits(new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength)
    .getUint32(offset + 6)).toString(16).toUpperCase();
  const constraints = bytes.slice(offset + 10, offset + 16);
  let last = constraints.length - 1;
  while (last > 0 && constraints[last] === 0) last--;
  const constraint = [...constraints.slice(0, last + 1)].map(byte => hex(byte).toUpperCase()).join('.');
  const tier = profile & 0x20 ? 'H' : 'L';
  return `hvc1.${profileSpace}${profile & 0x1f}.${compatibility}.${tier}${bytes[offset + 16]}.${constraint}`;
}

// The server starts each socket with an fMP4 init segment and disconnects on codec changes.
export function contentType(init: ArrayBuffer) {
  const bytes = new Uint8Array(init);
  const header = new TextDecoder('latin1').decode(init);
  const offset = header.indexOf('avcC');
  const profile = offset < 0 ? '' : [...bytes.slice(offset + 5, offset + 8)].map(hex).join('');
  const hvc = header.indexOf('hvcC');
  const video = profile ? `avc1.${profile}`
    : hvc >= 0 && hvc + 17 <= bytes.length ? hevcCodec(bytes, hvc) : 'hvc1.1.6.L93.B0';
  return `video/mp4; codecs="${video}${header.includes('mp4a') ? ',mp4a.40.2' : ''}"`;
}

// Stay within the newest range. Seeking to the oldest retained frame on each
// append replays the same second indefinitely once the decoder falls behind.
export function catchUp(position: number, start: number, end: number) {
  if (end - position > 6) return Math.max(start, end - 2);
  if (position < start) return start;
}

// Serialize append/remove operations; never accumulate an unbounded queue for a stalled decoder.
function consumer(video: HTMLVideoElement, source: MediaSource, failed: () => void) {
  const pending: ArrayBuffer[] = [];
  let buffer: SourceBuffer | undefined;
  let started = false;
  function pump() {
    try {
      if (!buffer || buffer.updating || source.readyState !== 'open') return;
      const spans = buffer.buffered;
      if (spans.length) {
        const last = spans.length - 1;
        const target = catchUp(video.currentTime, spans.start(last), spans.end(last));
        if (target !== undefined) video.currentTime = target;
        if (!started) {
          started = true;
          void video.play().catch(failed);
        }
        if (video.currentTime - spans.start(0) > 16) {
          buffer.remove(0, video.currentTime - 8);
          return;
        }
      }
      const next = pending.shift();
      if (next) buffer.appendBuffer(next);
    } catch { failed(); }
  }
  return (data: ArrayBuffer) => {
    if (!buffer) {
      buffer = source.addSourceBuffer(contentType(data));
      buffer.onupdateend = pump;
      buffer.onerror = failed;
    }
    if (pending.length >= 4) return failed();
    pending.push(data);
    pump();
  };
}

function mse(video: HTMLVideoElement, path: string, retry: () => void, fallback: () => void) {
  const source = new MediaSource();
  const url = URL.createObjectURL(source);
  let socket: WebSocket | undefined;
  source.onsourceopen = () => {
    const consume = consumer(video, source, retry);
    const ws = new WebSocket(`wss://${location.host}${path}/mse`);
    socket = ws;
    ws.binaryType = 'arraybuffer';
    ws.onmessage = event => {
      try { consume(event.data); } catch { fallback(); }
    };
    ws.onclose = retry;
  };
  video.src = url;
  return () => {
    source.onsourceopen = null;
    if (socket) {
      socket.onmessage = socket.onclose = null;
      if (socket.readyState === WebSocket.CONNECTING) socket.onopen = () => socket?.close();
      else socket.close();
    }
    URL.revokeObjectURL(url);
  };
}

// Three four-second fragment intervals allow for keyframe spacing and jitter.
// Socket traffic, repeated playing events and backward jumps are not progress.
function monitor(video: HTMLVideoElement, retry: () => void) {
  let highWater = 0;
  const deadline = () => window.setTimeout(retry, 12000);
  let timer = deadline();
  video.ontimeupdate = () => {
    if (video.paused || video.seeking || video.currentTime <= highWater) return;
    highWater = video.currentTime;
    clearTimeout(timer);
    timer = deadline();
  };
  return () => {
    clearTimeout(timer);
    video.ontimeupdate = null;
  };
}

export function watch(video: HTMLVideoElement, id: string, status: (s: string) => void) {
  const path = `/api/live/${encodeURIComponent(id)}`;
  let closed = false;
  let generation = 0;
  let timer: number | undefined;
  let stopMonitor: (() => void) | undefined;
  let detach: (() => void) | undefined;
  const hls = Boolean(video.canPlayType('application/vnd.apple.mpegurl'));
  function reset() {
    generation++;
    stopMonitor?.();
    stopMonitor = undefined;
    detach?.();
    detach = undefined;
    video.onplaying = video.onwaiting = video.onerror = null;
    video.removeAttribute('src');
    video.load();
  }
  function start(native: boolean) {
    const current = generation;
    if (native && !hls) return status('Unsupported codec');
    function retry() {
      if (closed || current !== generation) return;
      reset();
      status('Stream down');
      timer = window.setTimeout(() => start(native), 2000);
    }
    stopMonitor = monitor(video, retry);
    // Keep the failure visible until a replacement actually plays.
    let playing = false;
    video.onplaying = () => { playing = true; status('Live'); };
    video.onwaiting = () => { if (playing) status('Buffering'); };
    video.onerror = retry;
    if (native) {
      video.src = `${path}/index.m3u8`;
      void video.play().catch(retry);
    } else {
      detach = mse(video, path, retry, () => { reset(); start(true); });
    }
  }
  status('Connecting');
  start(!window.MediaSource);
  return () => { closed = true; clearTimeout(timer); reset(); };
}
