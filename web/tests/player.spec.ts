import { expect, test } from '@playwright/test';
import { mock } from 'node:test';
import { catchUp, contentType, watch } from '../src/player';

// @REQ-STR-002
test('seek only forward, inside the newest range with headroom', () => {
  expect(catchUp(4, 0, 10)).toBeUndefined();
  expect(catchUp(10, 10, 11)).toBeUndefined();
  expect(catchUp(12, 0, 11)).toBeUndefined();
  expect(catchUp(3.99, 0, 10)).toBe(8);
  expect(catchUp(0, 99, 100)).toBe(99);
  expect(catchUp(8, 9, 10)).toBe(9);
});

// @REQ-STR-002 @REQ-UI-009
test('only forward playback renews the deadline; teardown cancels retries', () => {
  // Drive the native fallback with a deterministic media clock. Chrome covers MSE.
  mock.timers.enable({apis:['setTimeout']});
  Object.defineProperty(globalThis, 'window', {configurable:true, value:globalThis});
  const media = {
    currentTime: 0, paused: false, seeking: false,
    canPlayType: () => 'maybe', play: async () => {}, load() {}, removeAttribute() {},
  };
  const video = media as unknown as HTMLVideoElement;
  const events: string[] = [];
  const advance = (ms: number) => mock.timers.tick(ms);
  function frame(time: number) {
    media.currentTime = time;
    video.ontimeupdate!(new Event('timeupdate'));
  }
  try {
    const stop = watch(video, 'door', state => events.push(state));
    advance(10000);
    frame(5);
    advance(11999);
    expect(events).toEqual(['Connecting']);
    frame(4);
    frame(5);
    media.seeking = true;
    frame(6);
    media.seeking = false;
    media.paused = true;
    frame(7);
    advance(1);
    expect(events).toEqual(['Connecting', 'Stream down']);
    expect(video.ontimeupdate).toBeNull();
    advance(1999);
    expect(video.ontimeupdate).toBeNull();
    advance(1);
    expect(events).toEqual(['Connecting', 'Stream down']);
    const wait = () => video.onwaiting!(new Event('waiting'));
    wait();
    expect(events.at(-1)).toBe('Stream down');
    video.onplaying!(new Event('playing'));
    wait();
    expect(events.slice(-2)).toEqual(['Live', 'Buffering']);
    advance(12000);
    expect(events.at(-1)).toBe('Stream down');
    stop();
    advance(15000);
    expect(video.ontimeupdate).toBeNull();
    expect(video.onplaying).toBeNull();
    expect(events).toHaveLength(5);
  } finally {
    Reflect.deleteProperty(globalThis, 'window');
    mock.timers.reset();
  }
});

function init(marker: string, payload: number[], audio = false) {
  const suffix = audio ? [...new TextEncoder().encode('mp4a')] : [];
  const bytes = new Uint8Array(8 + payload.length + suffix.length);
  new DataView(bytes.buffer).setUint32(0, bytes.length);
  bytes.set([...new TextEncoder().encode(marker)], 4);
  bytes.set(payload, 8);
  bytes.set(suffix, 8 + payload.length);
  return bytes.buffer;
}

// @REQ-REC-008
test('uses the AVC profile, constraints and level from avcC', () => {
  expect(contentType(init('avcC', [1, 0x42, 0xc0, 0x0a, 0xff], true)))
    .toBe('video/mp4; codecs="avc1.42c00a,mp4a.40.2"');
});

// @REQ-REC-008
test('uses the HEVC profile, reversed compatibility bits, tier and constraints from hvcC', () => {
  const payload = [
    1, 0x04, 0x08, 0, 0, 0,
    0x9e, 0x08, 0, 0, 0, 0,
    0x1e,
  ];
  expect(contentType(init('hvcC', payload)))
    .toBe('video/mp4; codecs="hvc1.4.10.L30.9E.08"');
});

// @REQ-REC-008
test('signals HEVC profile space and high tier', () => {
  const payload = [
    1, 0x62, 0x60, 0, 0, 0,
    0xb0, 0, 0, 0, 0, 0,
    93,
  ];
  expect(contentType(init('hvcC', payload)))
    .toBe('video/mp4; codecs="hvc1.A2.6.H93.B0"');
});
