import { expect, test, type Page, type Route } from '@playwright/test';
import { launch, signIn, start } from './fixture';

const video = (page: Page) => page.locator('.player video');
const width = (page: Page) => video(page).evaluate((v: HTMLVideoElement) => v.videoWidth);
const position = async (page: Page) => Number(await page.getByLabel('Time', { exact: true }).inputValue());

async function open(page: Page, time: number) {
  const value = await page.evaluate(seconds => {
    const date = new Date(seconds * 1000);
    return new Date(date.getTime() - date.getTimezoneOffset() * 60000).toISOString().slice(0, 19);
  }, time);
  await page.getByLabel('Date and time').fill(value);
  await page.getByRole('button', { name: 'Go' }).click();
}

async function hideH265(page: Page) {
  // Chrome supports H.265 on some hosts, so make the fixture independent of it.
  await page.addInitScript(() => {
    const supported = MediaSource.isTypeSupported.bind(MediaSource);
    MediaSource.isTypeSupported = type => !type.includes('hvc1') && supported(type);
  });
}

async function hourStart(page: Page, time: number) {
  return page.evaluate(seconds => {
    const local = seconds - new Date(seconds * 1000).getTimezoneOffset() * 60;
    return seconds - (((local % 3600) + 3600) % 3600);
  }, time);
}

async function rewriteCodec(route: Route, unsupported: (from: number) => boolean) {
  const response = await route.fetch();
  const body = Buffer.from(await response.body());
  const name = new URL(route.request().url()).pathname.split('/').pop()!;
  const from = Number(name.split('-')[0]);
  if (unsupported(from)) {
    const codec = body.indexOf(Buffer.from('avcC'));
    if (codec < 0) throw Error('The fixture has no H.264 codec box');
    body.write('hvcC', codec, 'latin1');
  }
  await route.fulfill({ response, body });
}

for (const mobile of [false, true]) {
  // @REQ-REC-008
  test(`recordings play, seek and cross gaps on ${mobile ? 'mobile' : 'desktop'}`, async ({}, info) => {
    test.setTimeout(90000);
    const fixture = await start('recordings_fixture');
    const browser = await launch(fixture.pin, mobile);
    try {
      const page = await browser.newPage();
      const errors: string[] = [];
      page.on('console', m => { if (m.type() === 'error') errors.push(m.text()); });
      page.on('pageerror', error => errors.push(error.message));
      await page.goto(fixture.origin);
      await signIn(page);
      await page.getByRole('button', { name: 'Recordings' }).click();

      // Opens at the newest footage.
      await expect.poll(() => width(page)).toBe(64);
      const rows: { start_time: number }[] = await page.evaluate(async () => (await fetch('/api/door/recordings')).json());
      const first = Math.min(...rows.map(row => row.start_time));
      await expect.poll(() => position(page)).toBeGreaterThanOrEqual(first + 81);
      expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
      await page.screenshot({ path: info.outputPath('recordings.png'), fullPage: true });

      // Across a segment boundary without a pause, then over the missing minute.
      await open(page, first + 8);
      await expect.poll(() => width(page)).toBe(32);
      await expect.poll(() => position(page), { timeout: 10000 }).toBeGreaterThanOrEqual(first + 12);
      expect(await video(page).evaluate((v: HTMLVideoElement) => v.buffered.length)).toBeLessThanOrEqual(2);
      await expect(page.getByRole('status')).toBeEmpty();
      await expect.poll(() => position(page), { timeout: 20000 }).toBeGreaterThanOrEqual(first + 80);
      await expect.poll(() => width(page)).toBe(64);
      await expect(page.getByRole('status')).toContainText('No footage for 60 s');
      await expect(page.getByRole('status')).toHaveText('No more footage in this hour.', { timeout: 20000 });

      // Seek back, pause, then seek into the gap.
      const slider = page.getByLabel('Time', { exact: true });
      await slider.fill(String(first + 3));
      await expect.poll(() => width(page)).toBe(32);
      await expect.poll(() => position(page)).toBeGreaterThanOrEqual(first + 4);
      await page.getByRole('button', { name: 'Pause' }).click();
      const resume = page.getByRole('button', { name: 'Play' });
      await expect(resume).toBeVisible();
      const current = () => video(page).evaluate((v: HTMLVideoElement) => v.currentTime);
      const held = await current();
      await page.waitForTimeout(1500);
      expect(await current()).toBe(held);
      await resume.click();
      await expect.poll(current).toBeGreaterThan(held);
      await slider.fill(String(first + 40));
      await expect(page.getByRole('status')).toContainText('No footage for 40 s');
      await expect.poll(() => width(page)).toBe(64);

      // An hour and a camera without footage are stated, not shown as failures.
      await page.getByRole('button', { name: 'Previous hour' }).click();
      await expect(page.getByText('No footage of door in this hour.')).toBeVisible();
      await page.getByLabel('Camera').selectOption('yard');
      await expect(page.getByText('No footage of yard in this hour.')).toBeVisible();
      await page.getByRole('button', { name: 'Latest' }).click();
      await expect(page.getByText('Nothing recorded on yard yet.')).toBeVisible();
      expect(errors).toEqual([]);
      expect(await page.evaluate(async () => [localStorage.length, sessionStorage.length, ...(await caches.keys())])).toEqual([0, 0]);

      // Footage that expires after listing is skipped like any other gap.
      await page.getByLabel('Camera').selectOption('door');
      await page.route(`**/recordings/${first}-*.mp4`, route => route.fulfill({ status: 404 }));
      await open(page, first + 2);
      await expect.poll(() => position(page), { timeout: 10000 }).toBeGreaterThanOrEqual(first + 11);
      await expect(page.getByRole('alert')).toHaveCount(0);

      // An ended session returns to sign in.
      await page.evaluate(() => fetch('/api/logout', { method: 'POST' }));
      await page.getByRole('button', { name: 'Previous hour' }).click();
      await expect(page.getByLabel('Username')).toBeVisible();
      await expect(page.locator('video')).toHaveCount(0);
    } finally {
      await browser.close();
      await fixture.stop();
    }
  });
}

// @REQ-REC-008 @REQ-REC-001
test('footage with a keyframe each minute plays, seeks and crosses the hour', async () => {
  test.setTimeout(120000);
  const fixture = await start('sparse_keyframes_fixture');
  const browser = await launch(fixture.pin, false);
  try {
    const page = await browser.newPage();
    await page.goto(fixture.origin);
    await signIn(page);
    await page.getByRole('button', { name: 'Recordings' }).click();
    await expect.poll(() => width(page)).toBe(32);
    const rows: { start_time: number }[] = await page.evaluate(async () => (await fetch('/api/door/recordings')).json());
    const first = Math.min(...rows.map(row => row.start_time));
    // The picture gets brighter with each frame after a keyframe, two a second.
    const error = () => video(page).evaluate((v: HTMLVideoElement, first) => {
      const canvas = new OffscreenCanvas(1, 1).getContext('2d')!;
      canvas.drawImage(v, 0, 0, 1, 1);
      const time = Number(document.querySelector<HTMLInputElement>('.strip input')!.value) - first;
      const expected = (40 + time % 60 * 2 - 16) * 255 / 219;
      return Math.abs(canvas.getImageData(0, 0, 1, 1).data[0] - expected);
    }, first);

    // The hour starts 50 seconds into the first minute, without a keyframe.
    await open(page, first + 52);
    // The newest footage may still be playing, so wait for the earlier time.
    await expect.poll(() => position(page), { timeout: 10000 }).toBeLessThan(first + 60);
    await expect.poll(() => position(page), { timeout: 10000 }).toBeGreaterThanOrEqual(first + 53);
    expect(await error()).toBeLessThan(12);
    await expect(page.getByRole('status')).toBeEmpty();

    // Fast enough to discard played footage while its successors still play.
    await open(page, first + 61);
    await expect.poll(() => position(page), { timeout: 10000 }).toBeGreaterThanOrEqual(first + 62);
    await video(page).evaluate((v: HTMLVideoElement) => { v.playbackRate = 8; });
    await expect.poll(() => position(page), { timeout: 40000 }).toBeGreaterThanOrEqual(first + 265);
    expect(await error()).toBeLessThan(25);
    // Over 200 seconds have played since the first loaded keyframe.
    expect(await video(page).evaluate((v: HTMLVideoElement) => v.currentTime - v.buffered.start(0))).toBeLessThan(150);
    await expect(page.getByRole('status')).toHaveText('No more footage in this hour.', { timeout: 20000 });
    await expect(page.getByRole('alert')).toHaveCount(0);

    // Without its keyframe, the rest of that minute is skipped, not shown broken.
    await page.route(`**/recordings/${first + 60}-*.mp4`, route => route.fulfill({ status: 404 }));
    await open(page, first + 85);
    await expect(page.getByRole('status')).toContainText('No footage for 35 s', { timeout: 10000 });
    await expect.poll(() => position(page), { timeout: 10000 }).toBeGreaterThanOrEqual(first + 121);
    expect(await error()).toBeLessThan(12);
  } finally {
    await browser.close();
    await fixture.stop();
  }
});

for (const mode of ['data', 'length'] as const) {
  // @REQ-REC-008
  test(`damaged ${mode} footage is skipped at the next keyframe`, async () => {
    test.setTimeout(90000);
    const fixture = await start('sparse_keyframes_fixture');
    const browser = await launch(fixture.pin, false, true);
    try {
      const page = await browser.newPage();
      // Media error events do not bubble, but they can be captured.
      await page.addInitScript(() => {
        const errors: number[] = [];
        (window as unknown as { errors: number[] }).errors = errors;
        document.addEventListener('error', event => {
          if (event.target instanceof HTMLVideoElement && event.target.error) errors.push(event.target.error.code);
        }, true);
      });
      await page.goto(fixture.origin);
      await signIn(page);
      await page.getByRole('button', { name: 'Recordings' }).click();
      await expect.poll(() => width(page)).toBe(32);
      const rows: { start_time: number }[] = await page.evaluate(async () => (await fetch('/api/door/recordings')).json());
      const first = Math.min(...rows.map(row => row.start_time));
      let requests = 0;
      await page.route(`**/recordings/${first}-*.mp4`, async route => {
        requests++;
        const response = await route.fetch();
        const body = Buffer.from(await response.body());
        const at = body.indexOf(Buffer.from('mdat'));
        if (at < 4) throw Error('The fixture has no media data box');
        if (mode === 'data') body.fill(0xff, at + 442, at + 442 + 42);
        else body.writeUInt32BE(0xffffffff, at + 438);
        await route.fulfill({ response, body });
      });
      await open(page, first + 52);
      await expect(page.getByRole('status')).toContainText('Some footage could not be played', { timeout: 15000 });
      await expect.poll(() => position(page), { timeout: 15000 }).toBeGreaterThanOrEqual(first + 61);
      await expect(page.getByRole('alert')).toHaveCount(0);
      expect(requests).toBe(1);
      if (mode === 'data') {
        await expect.poll(() => page.evaluate(() => (window as unknown as { errors: number[] }).errors[0] ?? 0), { timeout: 15000 }).toBeGreaterThan(0);
      }

      // A manual seek resets recovery and can revisit the damaged segment.
      await page.getByLabel('Time', { exact: true }).fill(String(first + 52));
      await expect(page.getByRole('status')).toContainText('Some footage could not be played', { timeout: 15000 });
      await expect.poll(() => position(page), { timeout: 15000 }).toBeGreaterThanOrEqual(first + 61);
      // Not at the keyframe after next, which is also healthy.
      expect(await position(page)).toBeLessThan(first + 120);
      expect(requests).toBe(2);

      // Seeking forward after recovery still loads healthy footage.
      await page.getByLabel('Time', { exact: true }).fill(String(first + 62));
      await expect.poll(() => position(page), { timeout: 15000 }).toBeGreaterThanOrEqual(first + 62);
      await expect(page.getByRole('alert')).toHaveCount(0);
    } finally {
      await browser.close();
      await fixture.stop();
    }
  });
}

// @REQ-REC-008
test('damage without a later keyframe stops and retry works', async () => {
  test.setTimeout(90000);
  const fixture = await start('sparse_keyframes_fixture');
  const browser = await launch(fixture.pin, false);
  try {
    const page = await browser.newPage();
    await page.goto(fixture.origin);
    await signIn(page);
    await page.getByRole('button', { name: 'Recordings' }).click();
    await expect.poll(() => width(page)).toBe(32);
    const rows: { start_time: number }[] = await page.evaluate(async () => (await fetch('/api/door/recordings')).json());
    const first = Math.min(...rows.map(row => row.start_time));
    let requests = 0;
    await page.route('**/api/door/recordings/*.mp4', route => {
      requests++;
      return route.fulfill({ status: 200, contentType: 'video/mp4', body: 'not a recording' });
    });
    await open(page, first + 52);
    await expect(page.getByRole('alert')).toBeVisible({ timeout: 30000 });
    await expect(page.getByRole('button', { name: 'Try again' })).toBeVisible();
    expect(requests).toBeLessThan(30);
    await page.unroute('**/api/door/recordings/*.mp4');
    await page.getByRole('button', { name: 'Try again' }).click();
    await expect.poll(() => width(page)).toBe(32);
    await expect(page.getByRole('alert')).toHaveCount(0);
  } finally {
    await browser.close();
    await fixture.stop();
  }
});

// @REQ-REC-008
test('an unsupported codec stops after a bounded probe', async () => {
  test.setTimeout(180000);
  const fixture = await start('sparse_keyframes_fixture');
  const browser = await launch(fixture.pin, false, true);
  try {
    const page = await browser.newPage();
    await hideH265(page);
    await page.goto(fixture.origin);
    await signIn(page);
    await page.getByRole('button', { name: 'Recordings' }).click();
    await expect.poll(() => width(page)).toBe(32);
    const rows: { start_time: number }[] = await page.evaluate(async () => (await fetch('/api/door/recordings')).json());
    const first = await hourStart(page, rows[0].start_time);
    let requests = 0;
    await page.route('**/api/door/recordings/*.mp4', async route => {
      requests++;
      await rewriteCodec(route, () => true);
    });
    await open(page, first + 52);
    await expect(page.getByRole('alert')).toContainText('This browser does not support this video format.', { timeout: 15000 });
    expect(requests).toBeGreaterThan(1);
    expect(requests).toBeLessThanOrEqual(4);
  } finally {
    await browser.close();
    await fixture.stop();
  }
});

// @REQ-REC-008
test('unsupported remainder stops after loaded footage', async () => {
  test.setTimeout(180000);
  const fixture = await start('sparse_keyframes_fixture');
  const browser = await launch(fixture.pin, false, true);
  try {
    const page = await browser.newPage();
    await hideH265(page);
    await page.goto(fixture.origin);
    await signIn(page);
    await page.getByRole('button', { name: 'Recordings' }).click();
    await expect.poll(() => width(page)).toBe(32);
    const rows: { start_time: number }[] = await page.evaluate(async () => (await fetch('/api/door/recordings')).json());
    const first = await hourStart(page, rows[0].start_time);
    let requests = 0;
    let probes = 0;
    await page.route('**/api/door/recordings/*.mp4', async route => {
      requests++;
      await rewriteCodec(route, from => {
        const unsupported = from >= first + 60;
        if (unsupported) probes++;
        return unsupported;
      });
    });
    await open(page, first + 52);
    await expect.poll(() => position(page), { timeout: 15000 }).toBeLessThan(first + 60);
    await video(page).evaluate((v: HTMLVideoElement) => { v.playbackRate = 8; });
    await expect(page.getByRole('alert')).toContainText('This browser does not support this video format.', { timeout: 30000 });
    expect(requests).toBeGreaterThan(0);
    expect(probes).toBeGreaterThan(0);
    expect(probes).toBeLessThanOrEqual(4);
  } finally {
    await browser.close();
    await fixture.stop();
  }
});

// @REQ-REC-008
test('an unsupported opening minute does not hide later supported footage', async () => {
  test.setTimeout(180000);
  const fixture = await start('sparse_keyframes_fixture');
  const browser = await launch(fixture.pin, false, true);
  try {
    const page = await browser.newPage();
    await hideH265(page);
    await page.goto(fixture.origin);
    await signIn(page);
    await page.getByRole('button', { name: 'Recordings' }).click();
    await expect.poll(() => width(page)).toBe(32);
    const rows: { start_time: number }[] = await page.evaluate(async () => (await fetch('/api/door/recordings')).json());
    const first = await hourStart(page, rows[0].start_time);
    let requests = 0;
    let probes = 0;
    await page.route('**/api/door/recordings/*.mp4', async route => {
      requests++;
      await rewriteCodec(route, from => {
        const unsupported = from >= first && from < first + 60;
        if (unsupported) probes++;
        return unsupported;
      });
    });
    await open(page, first + 52);
    await expect.poll(() => position(page), { timeout: 15000 }).toBeLessThan(first + 60);
    await video(page).evaluate((v: HTMLVideoElement) => { v.playbackRate = 8; });
    await expect.poll(() => requests).toBeGreaterThan(0);
    await expect.poll(() => probes).toBeGreaterThan(0);
    await expect.poll(() => position(page), { timeout: 30000 }).toBeGreaterThanOrEqual(first + 70);
    await expect(page.getByRole('alert')).toHaveCount(0);
    expect(requests).toBeGreaterThan(0);
    expect(probes).toBeGreaterThan(0);
    expect(probes).toBeLessThanOrEqual(4);
  } finally {
    await browser.close();
    await fixture.stop();
  }
});

// @REQ-REC-008
test('loaded footage finishes before a later unsupported minute is skipped', async () => {
  test.setTimeout(180000);
  const fixture = await start('sparse_keyframes_fixture');
  const browser = await launch(fixture.pin, false, true);
  try {
    const page = await browser.newPage();
    await hideH265(page);
    await page.goto(fixture.origin);
    await signIn(page);
    await page.getByRole('button', { name: 'Recordings' }).click();
    await expect.poll(() => width(page)).toBe(32);
    const rows: { start_time: number }[] = await page.evaluate(async () => (await fetch('/api/door/recordings')).json());
    const first = await hourStart(page, rows[0].start_time);
    let requests = 0;
    let probes = 0;
    await page.route('**/api/door/recordings/*.mp4', async route => {
      requests++;
      await rewriteCodec(route, from => {
        const unsupported = from >= first + 60 && from < first + 120;
        if (unsupported) probes++;
        return unsupported;
      });
    });
    await open(page, first + 52);
    await expect.poll(() => position(page), { timeout: 15000 }).toBeLessThan(first + 60);
    await video(page).evaluate((v: HTMLVideoElement) => { v.playbackRate = 8; });
    await expect.poll(() => requests).toBeGreaterThan(0);
    await expect.poll(() => probes).toBeGreaterThan(0);
    await expect.poll(() => position(page), { timeout: 30000 }).toBeGreaterThanOrEqual(first + 130);
    await expect(page.getByRole('status')).toContainText('for 60 s');
    await expect(page.getByRole('alert')).toHaveCount(0);
    expect(requests).toBeGreaterThan(0);
    expect(probes).toBeGreaterThan(0);
    expect(probes).toBeLessThanOrEqual(4);
  } finally {
    await browser.close();
    await fixture.stop();
  }
});

// @REQ-REC-008
test('a late listing does not overwrite an edited time', async () => {
  test.setTimeout(90000);
  const fixture = await start('recordings_fixture');
  const browser = await launch(fixture.pin, false);
  try {
    const page = await browser.newPage();
    let release!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    await page.route('**/api/door/recordings*', async route => {
      await gate;
      await route.continue();
    });
    await page.goto(fixture.origin);
    await signIn(page);
    await page.getByRole('button', { name: 'Recordings' }).click();
    const field = page.getByLabel('Date and time');
    await field.waitFor({ timeout: 15000 });
    const entered = '2026-01-02T03:04:05';
    await field.fill(entered);
    const loaded = page.waitForResponse(response => response.url().includes('/api/door/recordings?start='), { timeout: 15000 });
    release();
    await loaded;
    await expect(field).toHaveValue(entered);
  } finally {
    await browser.close();
    await fixture.stop();
  }
});
