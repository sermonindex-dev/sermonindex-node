import React, { useEffect, useMemo, useState, useSyncExternalStore } from 'react';
import { open as pickFolder } from '@tauri-apps/plugin-dialog';
import logo from './assets/sermon-index-white.png';
import { sermons, preachers, byId, search, fmtBytes } from './catalog.js';
import * as dl from './downloader.js';
import * as pl from './player.js';

const PAGE = 60;

function useDownloads() {
  useSyncExternalStore(dl.subscribe, dl.snapshot);
  return dl.getState();
}

function usePlayer() {
  useSyncExternalStore(pl.subscribe, pl.snapshot);
  return pl.getState();
}

function Portrait({ name, image }) {
  // The catalogue holds a site path. Try the copy bundled with the app first
  // (instant, works offline), then the website, then fall back to the initial.
  const sources = image ? [image, `https://www.sermonindex.net${image}`] : [];
  const [tried, setTried] = useState(0);
  if (tried >= sources.length) return <span className="portrait fallback" aria-hidden="true">{name.slice(0, 1)}</span>;
  return <img className="portrait" src={sources[tried]} alt="" loading="lazy" onError={() => setTried(tried + 1)} />;
}

function SaveButton({ sermon }) {
  const st = useDownloads();
  const a = st.active.get(sermon.filename);
  if (st.saved.has(sermon.filename)) return <span className="saved">Saved</span>;
  if (a) {
    const pct = a.total ? Math.min(99, Math.round((a.received / a.total) * 100)) : 0;
    return <span className="busy">{pct}%</span>;
  }
  if (st.queue.includes(sermon)) return <span className="busy">Waiting</span>;
  const failed = st.failed.get(sermon.filename);
  return (
    <button className="btn small" title={failed || 'Download this sermon'} onClick={() => dl.download([sermon])}>
      {failed ? 'Try again' : 'Download'}
    </button>
  );
}

function Row({ sermon, children }) {
  return (
    <li className="row">
      <Portrait name={sermon.speaker} image={sermon.image} />
      <div className="row-main">
        <div className="row-title">{sermon.title}</div>
        <div className="row-sub">
          {sermon.speaker}
          {sermon.scripture ? ` · ${sermon.scripture}` : ''}
          {sermon.topic ? ` · ${sermon.topic}` : ''}
        </div>
      </div>
      <button className="playbtn" title="Play" aria-label={`Play ${sermon.title}`} onClick={() => pl.play(sermon)}>&#9654;</button>
      <div className="row-meta">{[sermon.duration, fmtBytes(sermon.bytes)].filter(Boolean).join(' · ')}</div>
      <div className="row-act">{children}</div>
    </li>
  );
}


function shuffled(list, n) {
  const a = list.slice();
  for (let i = a.length - 1; i > 0; i--) { const j = Math.floor(Math.random() * (i + 1)); [a[i], a[j]] = [a[j], a[i]]; }
  return a.slice(0, n);
}

const withPortrait = preachers.filter((p) => p.image && p.items.length >= 20);

function Home({ go }) {
  const [seed, setSeed] = useState(0);
  const faces = useMemo(() => shuffled(withPortrait, 14), [seed]);
  const picks = useMemo(() => shuffled(sermons.filter((s) => s.image), 8), [seed]);
  return (
    <section>
      <h1>Welcome</h1>
      <p className="lede">Keep the preaching on your own disk. Pick a preacher, or start with a few sermons chosen at random.</p>
      <h2 className="sub">Preachers</h2>
      <div className="faces">
        {faces.map((p) => (
          <button key={p.name} className="face" onClick={() => go('preachers', p.name)}>
            <Portrait name={p.name} image={p.image} />
            <span>{p.name}</span>
          </button>
        ))}
      </div>
      <div className="subrow">
        <h2 className="sub">Sermons to begin with</h2>
        <button className="btn small ghost" onClick={() => setSeed(seed + 1)}>Show others</button>
      </div>
      <ul className="list">
        {picks.map((s) => (<Row key={s.id} sermon={s}><SaveButton sermon={s} /></Row>))}
      </ul>
    </section>
  );
}

function Library({ initial = '' }) {
  const [query, setQuery] = useState(initial);
  const [shown, setShown] = useState(PAGE);
  const results = useMemo(() => search(query), [query]);
  useEffect(() => setShown(PAGE), [query]);
  return (
    <section>
      <h1>Library</h1>
      <p className="lede">{sermons.length.toLocaleString()} audio sermons. Search by preacher, title, topic or scripture.</p>
      <input className="search" type="search" placeholder="Search sermons" value={query} onChange={(e) => setQuery(e.target.value)} />
      <div className="count">{results.length.toLocaleString()} sermons</div>
      <ul className="list">
        {results.slice(0, shown).map((s) => (
          <Row key={s.id} sermon={s}><SaveButton sermon={s} /></Row>
        ))}
      </ul>
      {shown < results.length && (
        <button className="btn ghost more" onClick={() => setShown(shown + PAGE)}>Show more</button>
      )}
    </section>
  );
}

function Preachers({ initial = '' }) {
  const st = useDownloads();
  const [query, setQuery] = useState(initial);
  const list = useMemo(() => {
    const q = query.trim().toLowerCase();
    return q ? preachers.filter((p) => p.name.toLowerCase().includes(q)) : preachers;
  }, [query]);
  const take = (p) => {
    const todo = p.items.filter((s) => !st.saved.has(s.filename));
    if (!todo.length) return;
    const size = fmtBytes(todo.reduce((n, s) => n + s.bytes, 0));
    if (window.confirm(`Download ${todo.length} sermons by ${p.name}? That is about ${size}.`)) dl.download(todo);
  };
  return (
    <section>
      <h1>Preachers</h1>
      <p className="lede">Take a preacher&rsquo;s whole catalogue. The sermons download one after another.</p>
      <input className="search" type="search" placeholder="Search preachers" value={query} onChange={(e) => setQuery(e.target.value)} />
      <ul className="list">
        {list.slice(0, 200).map((p) => {
          const have = p.items.filter((s) => st.saved.has(s.filename)).length;
          return (
            <li className="row" key={p.name}>
              <Portrait name={p.name} image={p.image} />
              <div className="row-main">
                <div className="row-title">{p.name}</div>
                <div className="row-sub">{p.items.length} sermons · {fmtBytes(p.bytes)}{have ? ` · ${have} saved` : ''}</div>
              </div>
              <div className="row-act">
                {have === p.items.length
                  ? <span className="saved">All saved</span>
                  : <button className="btn small" onClick={() => take(p)}>Download all</button>}
              </div>
            </li>
          );
        })}
      </ul>
      {list.length > 200 && <div className="count">Showing the first 200. Search to narrow the list.</div>}
    </section>
  );
}

function Downloads() {
  const st = useDownloads();
  const [folder, setFolder] = useState('');
  const [note, setNote] = useState('');
  useEffect(() => { dl.getFolder().then(setFolder).catch(() => {}); }, []);
  const mine = useMemo(
    () => [...st.saved].map((f) => byId.get(f.replace(/\.mp3$/, ''))).filter(Boolean)
      .sort((a, b) => a.speaker.localeCompare(b.speaker) || a.title.localeCompare(b.title)),
    [st.saved]
  );
  const change = async () => {
    const dir = await pickFolder({ directory: true, title: 'Choose where sermons are kept' });
    if (dir) { await dl.setFolder(dir); setFolder(dir); await dl.refreshSaved(); }
  };
  const exportOne = async (s) => {
    try { setNote(`Copied to ${await dl.exportOne(s)}`); } catch (e) { setNote(String(e)); }
  };
  return (
    <section>
      <h1>My Downloads</h1>
      <p className="lede">{mine.length.toLocaleString()} sermons are saved on this computer.</p>
      <div className="folder">
        <div><span className="label">Kept in</span> <code>{folder || '…'}</code></div>
        <div className="folder-btns">
          <button className="btn small ghost" onClick={dl.openFolder}>Open folder</button>
          <button className="btn small ghost" onClick={change}>Change folder</button>
        </div>
      </div>
      {note && <div className="note">{note}</div>}
      <ul className="list">
        {mine.slice(0, 300).map((s) => (
          <Row key={s.id} sermon={s}>
            <button className="btn small ghost" title="Copy to your Desktop, named by preacher and title" onClick={() => exportOne(s)}>Export</button>
            <button className="btn small ghost" onClick={() => window.confirm(`Delete “${s.title}” from this computer?`) && dl.remove(s)}>Delete</button>
          </Row>
        ))}
      </ul>
      {mine.length > 300 && <div className="count">Showing the first 300 of {mine.length.toLocaleString()}.</div>}
    </section>
  );
}

function Queue() {
  const st = useDownloads();
  const running = st.active.size + st.queue.length;
  if (!running) return null;
  return (
    <div className="queue">
      <span>Downloading {Math.min(st.done + 1, st.total)} of {st.total}</span>
      <button className="btn small ghost" onClick={dl.stopAll}>Stop</button>
    </div>
  );
}


const clock = (t) => { t = Math.floor(t || 0); const m = Math.floor(t / 60); return `${m}:${String(t % 60).padStart(2, '0')}`; };

function PlayerBar() {
  const p = usePlayer();
  if (!p.sermon) return null;
  return (
    <div className="playerbar">
      <Portrait name={p.sermon.speaker} image={p.sermon.image} />
      <div className="pb-title"><strong>{p.sermon.title}</strong><span>{p.sermon.speaker}{p.error ? ` · ${p.error}` : ''}</span></div>
      <button className="pb-btn" title="Back 15 seconds" onClick={() => pl.skip(-15)}>&#8630;</button>
      <button className="pb-btn main" title={p.playing ? 'Pause' : 'Play'} onClick={pl.toggle}>{p.playing ? '\u275A\u275A' : '\u25B6'}</button>
      <button className="pb-btn" title="Forward 30 seconds" onClick={() => pl.skip(30)}>&#8631;</button>
      <span className="pb-time">{clock(p.time)}</span>
      <input className="pb-seek" type="range" min="0" max={p.length || 0} step="1" value={p.time} onChange={(e) => pl.seek(Number(e.target.value))} aria-label="Position" />
      <span className="pb-time">{clock(p.length)}</span>
      <button className="pb-btn" title="Close player" onClick={pl.stop}>&times;</button>
    </div>
  );
}

const TABS = [['home', 'Home'], ['library', 'Library'], ['preachers', 'Preachers'], ['downloads', 'My Downloads']];

export default function App() {
  const [tab, setTab] = useState('home');
  const [arg, setArg] = useState('');
  const go = (t, a = '') => { setArg(a); setTab(t); window.scrollTo(0, 0); };
  useEffect(() => { dl.refreshSaved(); }, []);
  return (
    <div className="app">
      <header className="top">
        <img className="logo" src={logo} alt="SermonIndex" />
        <nav>
          {TABS.map(([key, label]) => (
            <button key={key} className={tab === key ? 'on' : ''} onClick={() => go(key)}>{label}</button>
          ))}
        </nav>
      </header>
      <Queue />
      <main>
        {tab === 'home' && <Home go={go} />}
        {tab === 'library' && <Library />}
        {tab === 'preachers' && <Preachers key={arg} initial={arg} />}
        {tab === 'downloads' && <Downloads />}
      </main>
      <PlayerBar />
    </div>
  );
}
