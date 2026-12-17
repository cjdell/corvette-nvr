import { expect, test, chromium, type Page, type WebSocket } from '@playwright/test';
import { spawn } from 'node:child_process';
import { X509Certificate, createHash } from 'node:crypto';
import { createInterface } from 'node:readline';
import { once } from 'node:events';

// Test the installed Chrome decoder, pinning only this disposable fixture certificate.
async function start() {
  const child = spawn('cargo', ['test', '--release', '-p', 'corvette-nvr', '--test', 'serve',
    'browser_fixture', '--', '--ignored', '--nocapture'], { stdio: ['pipe', 'pipe', 'inherit'] });
  const closed = once(child, 'close');
  for await (const line of createInterface({ input: child.stdout })) {
    if (!line.startsWith('BROWSER ')) continue;
    const [, origin, pem] = line.split(' ');
    const key = new X509Certificate(Buffer.from(pem, 'base64')).publicKey;
    const pin = createHash('sha256').update(key.export({ type: 'spki', format: 'der' })).digest('base64');
    return { origin, pin, stop: async () => {
      child.stdin.end();
      expect((await closed)[0]).toBe(0);
    }};
  }
  throw Error('NVR fixture exited before startup');
}

async function signIn(page: Page) {
  await page.getByLabel('Username').fill('guest');
  await page.getByLabel('Password').fill('separate viewer password');
  await page.getByRole('button', { name: 'Sign in' }).click();
  await expect(page.getByRole('heading', { name: 'Live view' })).toBeVisible();
}

async function playing(page: Page, count: number) {
  const tiles = page.locator('video');
  await expect(tiles).toHaveCount(count);
  await expect.poll(() => tiles.evaluateAll(nodes => nodes.every(v =>
    v instanceof HTMLVideoElement && v.videoWidth === 32 && !v.paused && v.getVideoPlaybackQuality().totalVideoFrames >= 2
  )), { timeout: 10000 }).toBe(true);
}

function launch(pin: string, mobile: boolean) {
  return chromium.launchPersistentContext('', { channel: 'chrome', args: [`--ignore-certificate-errors-spki-list=${pin}`],
        isMobile: mobile, hasTouch: mobile,
        viewport: mobile ? { width: 390, height: 844 } : { width: 1440, height: 900 } });
}

for (const mobile of [false, true]) {
  // @REQ-UI-003 @REQ-STR-002 @REQ-SEC-006
  test(`embedded live dashboard on ${mobile ? 'mobile' : 'desktop'}`, async () => {
    test.setTimeout(60000);
    const fixture = await start();
    const browser = await launch(fixture.pin, mobile);
    try {
      const page = await browser.newPage();
      const errors: string[] = [];
      page.on('console', m => { if (m.type() === 'error') errors.push(m.text()); });
      page.on('pageerror', err => errors.push(err.message));
      // A reload discards the previous JS context. Count individual sockets even on the same URL.
      const streams = new Map<WebSocket, string>();
      page.on('framenavigated', frame => {
        if (frame === page.mainFrame()) streams.clear();
      });
      const onlyStream = (camera: string) =>
        expect.poll(() => [...streams.values()]).toEqual([`/api/live/${camera}/mse`]);
      const opened: string[] = [];
      page.on('websocket', ws => {
        const path = new URL(ws.url()).pathname;
        opened.push(path);
        streams.set(ws, path);
        ws.on('close', () => streams.delete(ws));
      });
      const cdp = await page.context().newCDPSession(page);
      await cdp.send('Emulation.setHardwareConcurrencyOverride', { hardwareConcurrency: 4 });
      const response = await page.goto(fixture.origin);
      expect(response?.status()).toBe(200);
      const headers = response!.headers();
      expect(headers['x-frame-options']).toBe('DENY');
      expect(headers['x-content-type-options']).toBe('nosniff');
      expect(headers['content-security-policy']).toContain("default-src 'none'");
      expect(headers['content-security-policy']).not.toContain('unsafe');
      await page.evaluate(() => navigator.serviceWorker.ready.then(() => true));
      await expect.poll(async () => (await cdp.send('Page.getInstallabilityErrors')).installabilityErrors).toEqual([]);
      await expect(page.locator('video')).toHaveCount(0);
      await signIn(page);
      await playing(page, 2);
      await expect(page.getByText('private', {exact:true})).toHaveCount(0);
      expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
      await page.getByRole('button', { name: 'Favorite door' }).click();
      await page.getByRole('button', { name: 'Favorites' }).click();
      await playing(page, 1);
      await onlyStream('door');
      await page.getByRole('button', { name: 'All cameras' }).click();
      await playing(page, 2);
      await page.getByRole('button', { name: 'Focus yard' }).click();
      await playing(page, 1);
      await onlyStream('yard');
      await page.getByRole('button', { name: 'Back to grid' }).click();
      await playing(page, 2);
      expect(opened.sort()).toEqual(['door','door','yard','yard'].map(id => `/api/live/${id}/mse`));
      await page.reload();
      await page.getByRole('button', { name: 'Favorites' }).click();
      await playing(page, 1);
      await onlyStream('door');
      await expect(page.getByRole('button', { name: 'Favorite door' })).toHaveAttribute('aria-pressed', 'true');
      if (!mobile) {
        await cdp.send('Emulation.setHardwareConcurrencyOverride', { hardwareConcurrency: 2 });
        await page.reload();
        await playing(page, 1);
        await onlyStream('door');
        await page.getByRole('button', {name:'Next cameras'}).click();
        await playing(page, 1);
        await onlyStream('yard');
        await page.getByRole('button', {name:'Previous cameras'}).click();
        await playing(page, 1);
        await onlyStream('door');
      }
      const requests: string[] = [];
      page.on('request', req => {
        const path = new URL(req.url()).pathname;
        if (path === '/session' || path.startsWith('/api/')) requests.push(`${req.method()} ${path}`);
      });
      await page.getByRole('button', { name: 'Sign out' }).click();
      await expect(page.getByLabel('Username')).toBeVisible();
      await expect.poll(() => streams.size).toBe(0);
      expect(requests).toEqual(['POST /api/logout']);
      await page.reload();
      await expect(page.getByLabel('Username')).toBeVisible();
      await expect(page.locator('video')).toHaveCount(0);
      expect(await page.evaluate(async () => [localStorage.length, sessionStorage.length, ...(await caches.keys())])).toEqual([0, 0]);
      expect(errors).toEqual([]);
    } finally {
      await browser.close();
      await fixture.stop();
    }
  });
}

// @REQ-STR-002
test('Live catches up forward and replaces only a silent socket', async () => {
  test.setTimeout(90000);
  const fixture = await start();
  const browser = await launch(fixture.pin, false);
  try {
    const page = await browser.newPage();
    let silent = false;
    let connections = 0;
    await page.routeWebSocket('**/door/mse', socket => {
      const server = socket.connectToServer();
      const first = ++connections === 1;
      server.onMessage(data => { if (!first || !silent) socket.send(data); });
    });
    await page.goto(fixture.origin);
    await signIn(page);
    await playing(page, 2);
    const door = page.locator('video').first();
    const yard = page.locator('video').last();
    const intact = await yard.getAttribute('src');
    const initial = await door.getAttribute('src');
    // Accumulate a real contiguous buffer, with older frames still retained.
    await expect.poll(() => door.evaluate((v: HTMLVideoElement) => v.currentTime - v.buffered.start(0))).toBeGreaterThan(1);
    const paused = await door.evaluate((v: HTMLVideoElement) => { v.pause(); return v.currentTime; });
    await expect.poll(() => door.evaluate((v: HTMLVideoElement) => v.currentTime), {timeout:10000}).not.toBe(paused);
    expect(await door.evaluate((v: HTMLVideoElement) => v.currentTime)).toBeGreaterThan(paused);
    await door.evaluate((v: HTMLVideoElement) => v.play());
    expect(await door.getAttribute('src')).toBe(initial);
    silent = true;
    await expect(page.locator('.badge').first()).toHaveText('Stream down', {timeout:22000});
    await expect(page.locator('article strong')).toHaveText(['door', 'yard']);
    await expect.poll(() => connections, {timeout:22000}).toBe(2);
    await playing(page, 2);
    const fresh = await door.evaluate((v: HTMLVideoElement) => v.currentTime);
    await expect.poll(() => door.evaluate((v: HTMLVideoElement) => v.currentTime)).toBeGreaterThan(fresh + 1);
    await expect(page.locator('.badge').first()).toHaveText('Live');
    expect(await door.getAttribute('src')).not.toBe(initial);
    expect(await yard.getAttribute('src')).toBe(intact);
    expect(connections).toBe(2);
  } finally {
    await browser.close();
    await fixture.stop();
  }
});
