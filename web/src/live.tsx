import { useEffect, useRef, useState, type SubmitEvent } from 'react';
import { createRoot } from 'react-dom/client';
import { watch } from './player';

const icons = {
  expand: 'M4 9V4h5m6 0h5v5m0 6v5h-5M9 20H4v-5',
  logout: 'M10 4H4v16h6m-1-8h12m-5-5 5 5-5 5',
  star: 'M12 2.5l3 6.1 6.8 1-4.9 4.8 1.1 6.7-6-3.1-6 3.1 1.1-6.7-4.9-4.8 6.8-1Z',
  grid: 'M3 3h7v7H3ZM14 3h7v7h-7ZM3 14h7v7H3ZM14 14h7v7h-7Z',
  arrow: 'M4 12h16m-7-7 7 7-7 7',
  left: 'M20 12H4m7-7-7 7 7 7',
  lock: 'M5 10h14v11H5zM8 10V7a4 4 0 1 1 8 0v3m-4 5v2',
  audio: 'M4 10h4l5-5v14l-5-5H4zm13-2a6 6 0 0 1 0 8',
};
function Icon({ name }: { name: keyof typeof icons }) {
  return <svg width="20" height="20" viewBox="0 0 24 24" aria-hidden="true" fill="none"
    stroke="currentColor" strokeWidth="1.7" strokeLinejoin="round" strokeLinecap="round"><path d={icons[name]} /></svg>;
}
function Brand() {
  return <div className="brand"><img alt="" width="42" height="42" src="/icon-192.png"/>Corvette <span>NVR</span></div>;
}

async function request(path: string, body?: object) {
  return fetch(path, body ? {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body),
  } : {});
}
async function read<T>(path: string): Promise<T> {
  const response = await request(path);
  if (!response.ok) throw Error('Session unavailable');
  return response.json();
}

function Login({ refresh }: { refresh: () => void }) {
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  async function login(event: SubmitEvent<HTMLFormElement>) {
    event.preventDefault();
    const form = event.currentTarget;
    const data = new FormData(form);
    form.reset();
    setBusy(true);
    try {
      const response = await request('/api/login', Object.fromEntries(data));
      if (response.ok) return refresh();
      setError(response.status === 429 ? 'Too many attempts. Wait and try again.' : 'Check your username and password.');
    } catch { setError('Recorder unavailable. Try again.'); }
    finally { setBusy(false); }
  }
  return <section className="login">
    <div className="landscape" aria-hidden="true"><span>01 &nbsp; / &nbsp; LIVE VIEW</span><b>+</b></div>
    <form onSubmit={login}>
      <Brand/>
      <h1>Sign in</h1><p>Access your local camera system.</p>
      <label>Username<input required name="user" autoComplete="username" autoCapitalize="none" spellCheck="false"/></label>
      <label>Password<input required type="password" name="password" autoComplete="current-password"/></label>
      {error && <p role="alert">{error}</p>}
      <button className="primary" disabled={busy}>{busy ? 'Signing in…' : 'Sign in'}<Icon name="arrow"/></button>
      <small><Icon name="lock"/>Secure local connection</small>
    </form>
  </section>;
}

type Account = { username: string; role: string };
type Dashboard = Account & { ids: string[]; favorites: string[] };
type Config = { cameras: Record<string, {enabled: boolean}> };
async function dashboard(): Promise<Dashboard | null> {
  if (!await read<boolean>('/session')) return null;
  const account = await read<Account>('/api/profile');
  const config = await read<Config>('/api/config');
  const favorites = await read<string[]>('/api/favorites');
  const ids = Object.keys(config.cameras).filter(id => config.cameras[id].enabled).sort();
  return { ...account, ids, favorites };
}

interface TileProps {
  id: string;
  focused: boolean;
  favorite: boolean;
  busy: boolean;
  focus: () => void;
  toggle: () => void;
}
function Tile({id, focused, favorite, busy, focus, toggle}: TileProps) {
  const element = useRef<HTMLVideoElement>(null);
  const [status, setStatus] = useState('Connecting');
  const [sound, setSound] = useState(false);
  useEffect(() => watch(element.current!, id, setStatus), [id]);
  useEffect(() => { if (!focused) setSound(false); }, [focused]);
  return <article>
    <button className="frame" onClick={focus} aria-label={focused ? 'Exit focus' : `Focus ${id}`}>
      <video ref={element} muted={!focused || !sound} playsInline/>
      <span className="badge" data-live={status === 'Live'}>{status}</span>
      <span className="expand"><Icon name="expand"/></span>
    </button>
    <footer><strong>{id}</strong>
      {focused && <button aria-label="Audio" aria-pressed={sound} onClick={() => setSound(!sound)}><Icon name="audio"/></button>}
      <button aria-label={`Favorite ${id}`} aria-pressed={favorite} disabled={busy} onClick={toggle}><Icon name="star"/></button>
    </footer>
  </article>;
}

function pageSize() {
  const hints = navigator as Navigator & {connection?: {saveData: boolean}};
  if (hints.connection?.saveData || navigator.hardwareConcurrency <= 2) return 1;
  return matchMedia('(max-width: 720px)').matches ? 2 : 4;
}
function Live({ data, signOut }: {data: Dashboard; signOut: () => void}) {
  const [favorites, setFavorites] = useState(data.favorites);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');
  const [filtered, setFiltered] = useState(false);
  const [focus, setFocus] = useState('');
  const [offset, setOffset] = useState(0);
  const [size, setSize] = useState(pageSize);
  const group = filtered ? data.ids.filter(id => favorites.includes(id)) : data.ids;
  const start = offset < group.length ? offset : 0;
  const visible = focus ? [focus] : group.slice(start, start + size);
  function select(starred: boolean) {
    setFocus(''); setFiltered(starred); setOffset(0);
  }
  useEffect(() => {
    const resize = () => { setSize(pageSize()); setOffset(0); };
    const key = (e: KeyboardEvent) => { if (e.key === 'Escape') setFocus(''); };
    window.addEventListener('resize', resize);
    window.addEventListener('keydown', key);
    return () => { window.removeEventListener('resize', resize); window.removeEventListener('keydown', key); };
  }, []);
  async function toggle(id: string) {
    const cameras = favorites.includes(id) ? favorites.filter(x => x !== id) : [...favorites, id];
    setSaving(true); setError('');
    try {
      const result = await request('/api/favorites', { username: data.username, cameras });
      if (!result.ok) throw Error();
      setFavorites(cameras);
      if (filtered) setFocus('');
    } catch { setError('Could not save favorites. Try again.'); }
    finally { setSaving(false); }
  }
  return <>
    <header><Brand/><span className="user">{data.username}</span>
      <button aria-label="Sign out" title="Sign out" onClick={signOut}><Icon name="logout"/></button></header>
    <section className="live">
      <div className="toolbar">
        <h1>Live view</h1>
        {focus ? <button onClick={() => setFocus('')}><Icon name="left"/>Back to grid</button> :
          <nav aria-label="Camera groups">
            <button aria-pressed={!filtered} onClick={() => select(false)}><Icon name="grid"/>All cameras</button>
            <button aria-pressed={filtered} disabled={saving} onClick={() => select(true)}><Icon name="star"/>Favorites</button>
          </nav>}
      </div>
      {error && <p role="alert">{error}</p>}
      {!visible.length && <p className="empty">{filtered ? 'Star a camera in All cameras to add it here.' : 'No enabled cameras are available for this account.'}</p>}
      <div className="grid">{visible.map(id => <Tile key={id} id={id} focused={!!focus}
        favorite={favorites.includes(id)} busy={saving} toggle={() => toggle(id)} focus={() => setFocus(focus ? '' : id)}/>)}</div>
      {!focus && group.length > size && <div className="pager">
        <button aria-label="Previous cameras" disabled={!start} onClick={() => setOffset(start - size)}><Icon name="left"/></button>
        {start+1}–{start+visible.length} of {group.length}
        <button aria-label="Next cameras" disabled={start+size >= group.length} onClick={() => setOffset(start+size)}><Icon name="arrow"/></button>
      </div>}
    </section>
  </>;
}

function App() {
  const [data, setData] = useState<Dashboard | null>();
  const [failure, setFailure] = useState('');
  async function refresh() {
    setFailure('');
    try { setData(await dashboard()); }
    catch { setFailure('Cannot reach the recorder.'); }
  }
  useEffect(() => { void refresh(); }, []);
  useEffect(() => {
    if (!data) return;
    let disposed = false;
    async function verify() {
      const current = await dashboard().catch(() => null);
      if (!disposed && current?.username !== data?.username) setData(current);
    }
    const timer = setInterval(verify, 15000);
    window.addEventListener('pageshow', verify);
    return () => { disposed = true; clearInterval(timer); window.removeEventListener('pageshow', verify); };
  }, [data]);
  async function signOut() {
    setData(undefined);
    try {
      const response = await request('/api/logout', {});
      if (!response.ok && response.status !== 401) throw Error();
      setData(null);
    } catch { setFailure('Sign out failed. Check your connection and retry.'); }
  }
  if (failure) return <div className="empty" role="alert">{failure}<button onClick={refresh}>Retry</button></div>;
  if (data === undefined) return <div className="empty">Connecting…</div>;
  return data ? <Live key={data.username} data={data} signOut={signOut}/> : <Login refresh={refresh}/>;
}
if ('serviceWorker' in navigator) void navigator.serviceWorker.register('/sw.js').catch(() => {});
createRoot(document.getElementById('app')!).render(<App/>);
