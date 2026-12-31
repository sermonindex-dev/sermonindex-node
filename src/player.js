// One audio element for the whole app. A sermon that is already saved plays
// from the file on disk; anything else streams from the Internet Archive.
import { invoke, convertFileSrc } from '@tauri-apps/api/core';
import * as dl from './downloader.js';

const audio = new Audio();
audio.preload = 'none';
const listeners = new Set();
let version = 0;
const st = { sermon: null, playing: false, time: 0, length: 0, error: '' };
const notify = () => { version += 1; listeners.forEach((f) => f()); };

export const subscribe = (f) => { listeners.add(f); return () => listeners.delete(f); };
export const snapshot = () => version;
export const getState = () => st;

audio.addEventListener('timeupdate', () => { st.time = audio.currentTime; st.length = audio.duration || 0; notify(); });
audio.addEventListener('play', () => { st.playing = true; notify(); });
audio.addEventListener('pause', () => { st.playing = false; notify(); });
audio.addEventListener('ended', () => { st.playing = false; notify(); });
audio.addEventListener('error', () => { st.playing = false; st.error = 'This sermon could not be played. Check your connection.'; notify(); });

async function sourceFor(sermon) {
  if (dl.isSaved(sermon)) {
    try { return convertFileSrc(await invoke('get_sermon_file_path', { filename: sermon.filename })); } catch { /* stream instead */ }
  }
  return sermon.urls[0] || '';
}

export async function play(sermon) {
  if (st.sermon && st.sermon.id === sermon.id) { if (audio.paused) audio.play().catch(() => {}); return; }
  st.sermon = sermon; st.error = ''; st.time = 0; st.length = 0;
  const src = await sourceFor(sermon);
  if (!src) { st.error = 'No source for this sermon.'; notify(); return; }
  audio.src = src;
  notify();
  audio.play().catch(() => {});
}
export const toggle = () => { if (audio.paused) audio.play().catch(() => {}); else audio.pause(); };
export const seek = (t) => { audio.currentTime = t; };
export const skip = (d) => { audio.currentTime = Math.max(0, Math.min(audio.duration || 0, audio.currentTime + d)); };
export const stop = () => { audio.pause(); audio.removeAttribute('src'); audio.load(); st.sermon = null; st.playing = false; notify(); };
