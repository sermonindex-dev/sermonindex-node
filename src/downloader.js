// The whole download engine: a queue, two at a time, from the Internet Archive. The native side streams each file to disk and
// reports progress; everything else lives here.
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';

const CONCURRENCY = 2;

const state = {
  saved: new Set(),        // filenames on disk
  queue: [],               // sermons waiting
  active: new Map(),       // filename -> { sermon, received, total }
  failed: new Map(),       // filename -> message
  total: 0,                // size of the current batch, for "3 of 40"
  done: 0,
};
const listeners = new Set();
let version = 0;
const notify = () => { version += 1; listeners.forEach((fn) => fn()); };

export const subscribe = (fn) => { listeners.add(fn); return () => listeners.delete(fn); };
export const snapshot = () => version;
export const getState = () => state;

export async function refreshSaved() {
  try {
    const files = await invoke('list_downloaded_files');
    state.saved = new Set(files.map((f) => f.split('/').pop()));
  } catch { /* leave as is */ }
  notify();
}

export const isSaved = (s) => state.saved.has(s.filename);

listen('sermon-download-progress', (ev) => {
  const p = ev.payload;
  const a = state.active.get(p.filename);
  if (a) { a.received = p.received; a.total = p.total; notify(); }
}).catch(() => {});

async function fetchOne(sermon) {
  let lastError = 'No source available';
  for (const url of sermon.urls) {
    try {
      const out = await invoke('stream_sermon_file', {
        url, filename: sermon.filename, resume: true, limitBps: 0,
      });
      if (out && out.ok) return null;
      lastError = (out && (out.error || out.message)) || 'The source did not have this file';
    } catch (e) {
      lastError = e?.message || String(e);
    }
  }
  return lastError;
}

function pump() {
  while (state.active.size < CONCURRENCY && state.queue.length) {
    const sermon = state.queue.shift();
    if (state.saved.has(sermon.filename) || state.active.has(sermon.filename)) { state.done += 1; continue; }
    state.active.set(sermon.filename, { sermon, received: 0, total: sermon.bytes });
    state.failed.delete(sermon.filename);
    fetchOne(sermon).then((err) => {
      state.active.delete(sermon.filename);
      state.done += 1;
      if (err) state.failed.set(sermon.filename, err); else state.saved.add(sermon.filename);
      if (!state.active.size && !state.queue.length) { state.total = 0; state.done = 0; }
      notify();
      pump();
    });
  }
  notify();
}

export function download(list) {
  const queued = new Set(state.queue.map((s) => s.filename));
  const fresh = list.filter((s) => !state.saved.has(s.filename) && !state.active.has(s.filename) && !queued.has(s.filename));
  state.queue.push(...fresh);
  state.total += fresh.length;
  pump();
}

export async function stopAll() {
  state.total = 0; state.done = 0; state.queue = [];
  for (const name of [...state.active.keys()]) {
    try { await invoke('cancel_sermon_download', { filename: name }); } catch { /* already finished */ }
  }
  notify();
}

export async function remove(sermon) {
  await invoke('delete_sermon_file', { filename: sermon.filename });
  state.saved.delete(sermon.filename);
  notify();
}

export const getFolder = () => invoke('get_storage_dir');
export const openFolder = async () => invoke('open_folder', { path: await getFolder() });
export const setFolder = (path) => invoke('set_storage_dir', { path });
export const exportOne = (s) => invoke('export_sermon', { filename: s.filename, speaker: s.speaker, title: s.title });
