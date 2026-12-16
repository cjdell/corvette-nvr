export type Admissions = Record<string, number>;
type Snapshot = { username: string; cameras: Admissions };

// A single in-flight request for this dashboard. Never resurrect tiles from a
// delayed reply after a visibility change, network failure or account switch.
export function followAdmissions(username: string, apply: (cameras?: Admissions) => void, expired: () => void) {
  let pending: AbortController | undefined;
  let timer: number | undefined;
  function stop() {
    clearTimeout(timer);
    pending?.abort();
    pending = undefined;
  }
  async function refresh() {
    stop();
    if (document.hidden || !navigator.onLine) return apply();
    const controller = new AbortController();
    pending = controller;
    const deadline = window.setTimeout(() => controller.abort(), 3000);
    try {
      const response = await fetch('/api/live-view', {cache:'no-store', signal:controller.signal});
      if (controller !== pending) return;
      if (response.status === 401 || response.status === 403) return expired();
      if (!response.ok) throw Error();
      const snapshot: Snapshot = await response.json();
      if (controller !== pending) return;
      if (snapshot.username !== username) return expired();
      apply(snapshot.cameras);
    } catch {
      if (controller !== pending) return;
      apply();
    } finally { clearTimeout(deadline); }
    timer = window.setTimeout(refresh, 1000);
  }
  function suspend() {
    stop();
    apply();
  }
  document.addEventListener('visibilitychange', refresh);
  window.addEventListener('pagehide', suspend);
  window.addEventListener('offline', suspend);
  window.addEventListener('pageshow', refresh);
  window.addEventListener('online', refresh);
  void refresh();
  return () => {
    stop();
    document.removeEventListener('visibilitychange', refresh);
    window.removeEventListener('pagehide', suspend);
    window.removeEventListener('offline', suspend);
    window.removeEventListener('pageshow', refresh);
    window.removeEventListener('online', refresh);
  };
}
