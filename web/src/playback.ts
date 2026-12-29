import { contentType } from './player';

/**
 * Listed bounds in Unix seconds, rounded outwards by the recorder. A segment
 * that continues has no keyframe at its start and needs the ones before it.
 */
export type Span = [start: number, end: number, continues?: boolean];

export interface Events {
  time: (seconds: number) => void;
  skipped: (from: number, to: number, damaged?: boolean, unsupported?: boolean) => void;
  ended: () => void;
  failed: (message: string) => void;
  expired: () => void;
}

interface Failure {
  message: string;
  media: boolean;
  unsupported?: boolean;
}

const failure = (message: string, media = false, unsupported = false): Failure => ({ message, media, unsupported });
const UNSUPPORTED_MESSAGE = 'This browser does not support this video format.';
const UNSUPPORTED_LOOKAHEAD = 3;

const AHEAD = 30;
const BEHIND = 30;
// Media time zero lies before any segment that overlaps the selected hour.
const LEAD = 300;

/** Start of the local clock hour, including zones with half-hour offsets. */
export function hourOf(time: number, offsetMinutes = new Date(time * 1000).getTimezoneOffset()) {
  const local = time - offsetMinutes * 60;
  return time - (((local % 3600) + 3600) % 3600);
}

/** The segment holding this time, otherwise the first one after it. */
export function locate(spans: Span[], time: number) {
  const after = spans.findIndex(span => span[0] > time);
  const last = (after < 0 ? spans.length : after) - 1;
  if (last >= 0 && spans[last][1] > time) return last;
  return after < 0 ? undefined : after;
}

/** The segment to load first so that this one can be decoded. */
export function headOf(spans: Span[], index: number) {
  while (index > 0 && spans[index][2]) index--;
  return index;
}

function child(data: DataView, path: string[], from = 0, to = data.byteLength): number {
  for (let at = from; at + 8 <= to;) {
    const size = data.getUint32(at);
    const kind = String.fromCharCode(...[4, 5, 6, 7].map(i => data.getUint8(at + i)));
    if (size < 8 || at + size > to) break;
    if (kind === path[0]) return path.length === 1 ? at + 8 : child(data, path.slice(1), at + 8, at + size);
    at += size;
  }
  throw Error('Invalid recording');
}

/** Without the header, which would make the browser wait for a keyframe. */
export function mediaOnly(clip: ArrayBuffer) {
  return clip.slice(child(new DataView(clip), ['moof']) - 8);
}

/** First sample on the camera's own stream clock, in seconds. */
export function streamTime(clip: ArrayBuffer) {
  const data = new DataView(clip);
  const scale = data.getUint32(child(data, ['moov', 'trak', 'mdia', 'mdhd']) + 12);
  return Number(data.getBigUint64(child(data, ['moof', 'traf', 'tfdt']) + 4)) / scale;
}

/**
 * Shift from the stream clock to media time. Keep the previous shift while it
 * agrees with the listed second, so consecutive segments join without a seam.
 * A reconnected camera restarts its clock and needs a new shift.
 */
export function shift(previous: number | undefined, stream: number, listed: number) {
  if (previous !== undefined && Math.abs(stream + previous - listed) < 1.05) return previous;
  return listed - stream;
}

const pause = (ms: number) => new Promise<void>(resolve => setTimeout(resolve, ms));

/** null: retention removed the footage. Transient failures are retried. */
async function download(url: string, signal: AbortSignal): Promise<ArrayBuffer | null | 'expired'> {
  for (let attempt = 1; ; attempt++) {
    try {
      const reply = await fetch(url, { cache: 'no-store', signal });
      if (reply.status === 404) return null;
      if (reply.status === 401 || reply.status === 403) return 'expired';
      if (reply.ok) return await reply.arrayBuffer();
    } catch (error) { if (signal.aborted) throw error; }
    if (attempt === 3) throw Error('The recorder did not send this footage.');
    await pause(1000);
  }
}

function supports(source: MediaSource, type: string) {
  return (source.constructor as typeof MediaSource).isTypeSupported(type);
}

function mediaSource(video: HTMLVideoElement): MediaSource | undefined {
  if (window.MediaSource) return new MediaSource();
  // iPhone offers only the managed variant, and only without remote playback.
  const managed = (window as { ManagedMediaSource?: typeof MediaSource }).ManagedMediaSource;
  if (!managed) return undefined;
  video.disableRemotePlayback = true;
  return new managed();
}

/** Plays one hour of listed segments. Holds about a minute of video, or more if keyframes are sparse. */
export function play(video: HTMLVideoElement, camera: string, spans: Span[], start: number, events: Events) {
  let source = mediaSource(video);
  if (!source) {
    events.failed('This browser cannot play recordings.');
    return { seek: () => {}, stop: () => {} };
  }
  const base = spans[0][0] - LEAD;
  let url = URL.createObjectURL(source);
  let buffer: SourceBuffer | undefined;
  let request = new AbortController();
  let closed = false;
  let delay: number | undefined;
  let next = 0;
  let loadedTo = 0;
  // Media times of loaded segments that start with a keyframe.
  let keyframes: number[] = [];
  let last = -1;
  let attempted = -1;
  let generation = 0;
  let ready = false;
  let damagedThrough = -1;
  let pendingNotice: { from: number; to: number; unsupported?: boolean } | undefined;
  let unsupportedFrom = -1;
  let unsupportedTries = 0;
  let unsupportedPending = false;
  let playable = false;

  function active(signal: AbortSignal, current: number) {
    return !closed && !signal.aborted && current === generation;
  }
  function asFailure(error: unknown): Failure {
    if (typeof error === 'object' && error !== null && 'media' in error) return error as Failure;
    return {
      message: error instanceof DOMException && error.name === 'NotSupportedError'
        ? UNSUPPORTED_MESSAGE
        : error instanceof Error && !(error instanceof DOMException)
          ? error.message : 'This browser cannot play this footage.',
      media: error instanceof DOMException && error.name === 'SyntaxError',
      unsupported: error instanceof DOMException && error.name === 'NotSupportedError',
    };
  }
  function showPending() {
    if (!pendingNotice || !ready || video.paused || video.readyState < 2) return;
    if (video.currentTime + base + 0.05 < pendingNotice.to) return;
    events.skipped(pendingNotice.from, pendingNotice.to, !pendingNotice.unsupported, pendingNotice.unsupported);
    pendingNotice = undefined;
  }
  function nextKeyframe(after: number) {
    const floor = Math.max(after, damagedThrough);
    for (let index = floor + 1; index < spans.length; index++) {
      if (!spans[index][2]) return index;
    }
    return undefined;
  }
  function fail(error: unknown, playback = false, current = generation) {
    if (closed || current !== generation || !ready) return;
    const failure = asFailure(error);
    const currentIndex = playback ? locate(spans, video.currentTime + base) : undefined;
    const candidate = failure.media ? nextKeyframe(currentIndex ?? attempted) : undefined;
    if (candidate === undefined) {
      stop();
      events.failed(failure.message);
      return;
    }
    damagedThrough = Math.max(damagedThrough, candidate);
    pendingNotice = {
      from: currentIndex !== undefined ? spans[currentIndex][0]
        : attempted < 0 ? video.currentTime + base : spans[attempted][0],
      to: spans[candidate][0],
    };
    // A media element cannot continue after a decode error. Replace both the
    // source and the element state before loading the next keyframe.
    recover(candidate);
  }
  function apply(change: (target: SourceBuffer) => void) {
    return new Promise<void>((resolve, reject) => {
      const target = buffer!;
      target.onupdateend = () => resolve();
      target.onerror = () => reject(failure('This footage is damaged or uses an unsupported format.', true));
      change(target);
      if (!target.updating) resolve();
    });
  }
  // Removal runs on to the next keyframe, so stop exactly at one.
  async function evict() {
    if (!buffer?.buffered.length || video.currentTime - buffer.buffered.start(0) <= BEHIND * 2) return;
    const start = keyframes.filter(time => time <= video.currentTime - BEHIND).pop();
    if (start === undefined || start === keyframes[0]) return;
    keyframes = keyframes.filter(time => time >= start);
    await apply(target => target.remove(0, start));
  }
  function checkSupported(clip: ArrayBuffer) {
    let type: string;
    try { type = contentType(clip); } catch { throw failure('Invalid recording', true); }
    if (!supports(source!, type)) throw failure(UNSUPPORTED_MESSAGE, false, true);
    return type;
  }
  async function append(clip: ArrayBuffer, listed: number, previous?: number) {
    let stream: number;
    let offset: number;
    try {
      stream = streamTime(clip);
      offset = shift(previous, stream, listed);
    } catch {
      throw failure('Invalid recording', true);
    }
    const type = checkSupported(clip);
    if (buffer) buffer.changeType(type);
    else buffer = source!.addSourceBuffer(type);
    buffer.timestampOffset = offset;
    keyframes.push(stream + offset);
    await apply(target => target.appendBuffer(clip));
    return offset;
  }
  async function fill(time: number, index: number, signal: AbortSignal) {
    const current = generation;
    if (!active(signal, current)) return;
    source!.duration = spans[spans.length - 1][1] - base + LEAD;
    if (buffer?.buffered.length) await apply(target => target.remove(0, Infinity));
    if (!active(signal, current)) return;
    keyframes = [];
    unsupportedFrom = -1;
    unsupportedTries = 0;
    unsupportedPending = false;
    playable = false;
    const position = Math.max(time, spans[index][0]);
    video.currentTime = position - base;
    next = headOf(spans, index);
    loadedTo = spans[next][0];
    let offset: number | undefined;
    // After a missing or unsupported segment, wait for the next keyframe.
    let decodable = false;
    void video.play().catch(() => {});
    showPending();
    while (active(signal, current)) {
      if (next >= spans.length) {
        if (unsupportedFrom >= 0) {
          unsupportedPending = true;
          if (!playable) { stop(); return events.failed(UNSUPPORTED_MESSAGE); }
        }
        await pause(250);
        continue;
      }
      if (loadedTo - (video.currentTime + base) > AHEAD && (playable || unsupportedFrom < 0)) {
        await pause(250);
        continue;
      }
      const [from, to, continues] = spans[next];
      if (continues && !decodable) { next++; continue; }
      // Bound the probe after an unsupported keyframe. A supported clip resets
      // the probe; missing or unsupported clips still count as attempts.
      if (unsupportedFrom >= 0 && !continues) unsupportedTries++;
      attempted = next;
      const clip = await download(`/api/${encodeURIComponent(camera)}/recordings/${from}-${to}.mp4`, signal);
      if (!active(signal, current)) return;
      if (clip === 'expired') { stop(); return events.expired(); }
      decodable = !!clip;
      if (clip) await evict();
      if (!active(signal, current)) return;
      try {
        if (clip && continues) {
          checkSupported(clip);
          let media: ArrayBuffer;
          try { media = mediaOnly(clip); } catch { throw failure('Invalid recording', true); }
          await apply(target => target.appendBuffer(media));
        } else if (clip) offset = await append(clip, from - base, offset);
        if (clip) {
          playable = true;
          if (unsupportedFrom >= 0) {
            pendingNotice = { from: unsupportedFrom, to: from, unsupported: true };
            unsupportedFrom = -1;
            unsupportedTries = 0;
            unsupportedPending = false;
          }
        }
      } catch (error) {
        if (!asFailure(error).unsupported) throw error;
        if (unsupportedFrom < 0) unsupportedFrom = from;
        decodable = false;
      }
      if (!active(signal, current)) return;
      if (unsupportedFrom >= 0 && unsupportedTries >= UNSUPPORTED_LOOKAHEAD) {
        unsupportedPending = true;
        next = spans.length;
        if (!playable) { stop(); return events.failed(UNSUPPORTED_MESSAGE); }
      }
      // Skipped footage is not loaded: waiting for it to play would never end.
      if (clip && decodable) loadedTo = to;
      next++;
    }
  }
  function bind(current: number) {
    video.ontimeupdate = () => {
      if (!ready || !buffer) return;
      events.time(video.currentTime + base);
      showPending();
    };
    video.onplaying = showPending;
    video.oncanplay = showPending;
    video.onseeked = showPending;
    video.onerror = () => {
      if (closed || current !== generation || !ready || !video.error) return;
      fail(failure('This browser cannot play this footage.', true), true, current);
    };
  }
  function recover(index: number) {
    request.abort();
    clearTimeout(delay);
    const previous = url;
    generation++;
    const current = generation;
    ready = false;
    buffer = undefined;
    keyframes = [];
    attempted = -1;
    unsupportedFrom = -1;
    unsupportedTries = 0;
    unsupportedPending = false;
    playable = false;
    source = mediaSource(video)!;
    url = URL.createObjectURL(source);
    const opened = new Promise<void>(resolve => {
      source!.onsourceopen = () => {
        if (current !== generation) return;
        ready = true;
        resolve();
      };
    });
    video.src = url;
    video.load();
    URL.revokeObjectURL(previous);
    bind(current);
    work = opened;
    const { signal } = request = new AbortController();
    work = work.then(() => fill(spans[index][0], index, signal)).catch(error => {
      if (active(signal, current)) fail(error, false, current);
    });
  }
  function seek(time: number) {
    if (closed) return;
    pendingNotice = undefined;
    damagedThrough = -1;
    unsupportedFrom = -1;
    unsupportedTries = 0;
    unsupportedPending = false;
    request.abort();
    clearTimeout(delay);
    const index = locate(spans, time);
    if (index === undefined) { video.pause(); return events.ended(); }
    if (spans[index][0] > time) events.skipped(time, spans[index][0]);
    // Dragging the slider must not request a clip for every step.
    const current = generation;
    delay = window.setTimeout(() => {
      if (closed || current !== generation) return;
      const { signal } = request = new AbortController();
      work = work.then(() => fill(time, index, signal)).catch(error => {
        if (active(signal, current)) fail(error, false, current);
      });
    }, 150);
  }

  // Move over missing footage once playback has used up everything before it.
  function watchGaps() {
    const now = video.currentTime;
    const stuck = now === last && !video.paused && !video.seeking;
    last = now;
    const ranges = buffer?.buffered;
    if (!ready || !ranges?.length || request.signal.aborted) return;
    let edge = now;
    for (let i = 0; i < ranges.length; i++) {
      if (ranges.start(i) <= now + 0.05 && now < ranges.end(i)) edge = ranges.end(i);
      if (ranges.start(i) > now + 0.05 && edge - now <= (stuck ? 2 : 0.05)) {
        const to = ranges.start(i);
        if (to - edge > 2) events.skipped(edge + base, to + base);
        video.currentTime = to;
        return;
      }
    }
    if (next >= spans.length && edge - now <= (stuck ? 2 : 0.05) && (unsupportedPending || !video.paused)) {
      if (unsupportedPending) {
        stop();
        events.failed(UNSUPPORTED_MESSAGE);
      } else {
        video.pause();
        events.ended();
      }
    }
  }
  const timer = window.setInterval(watchGaps, 400);
  const opened = new Promise<void>(resolve => {
    source!.onsourceopen = () => {
      if (generation !== 0) return;
      ready = true;
      resolve();
    };
  });
  let work: Promise<void> = opened;
  bind(0);
  video.src = url;
  video.load();
  seek(start);
  function stop() {
    closed = true;
    clearInterval(timer);
    clearTimeout(delay);
    request.abort();
    video.ontimeupdate = video.onerror = video.onplaying = video.oncanplay = video.onseeked = null;
    video.removeAttribute('src');
    video.load();
    URL.revokeObjectURL(url);
  }
  return { seek, stop };
}
