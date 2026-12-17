import { expect, test } from '@playwright/test';
import { mock } from 'node:test';
import { catchUp, watch } from '../src/player';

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
