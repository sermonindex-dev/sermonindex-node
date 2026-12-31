// The sermon catalogue, read from the compact list bundled with the app.
// Audio only, and only from the Internet Archive mirror.
import compact from './data/catalog.json';

const ARCHIVE_BASE = 'https://archive.org/download';

const speakerTable = compact.s || [];
const topicTable = compact.t || [];

function fmtDuration(secs) {
  if (!secs || secs <= 0) return '';
  const h = Math.floor(secs / 3600);
  const m = Math.floor((secs % 3600) / 60);
  const s = secs % 60;
  return h > 0
    ? `${h}:${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}`
    : `${m}:${String(s).padStart(2, '0')}`;
}

export function fmtBytes(bytes) {
  if (!bytes) return '0 MB';
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  const i = Math.min(units.length - 1, Math.floor(Math.log(bytes) / Math.log(1024)));
  const v = bytes / Math.pow(1024, i);
  return `${v >= 100 || i < 2 ? Math.round(v) : v.toFixed(1)} ${units[i]}`;
}

export const sermons = compact.c
  .filter((e) => e[9] !== 1)
  .map((e) => {
    const [id, title, spk, top, scripture, dur, sizeKB, archiveCode, cdnCode] = e;
    const sp = speakerTable[spk] || ['Unknown', ''];
    const urls = [];
    if (archiveCode) urls.push(`${ARCHIVE_BASE}/SERMONINDEX_${archiveCode}/${archiveCode}.mp3`);
    return {
      id,
      title,
      speaker: sp[0],
      image: sp[1] && !sp[1].includes('default-si-speaker') ? sp[1] : '',
      topic: topicTable[top] || '',
      scripture: scripture || '',
      duration: fmtDuration(dur),
      bytes: (sizeKB || 0) * 1024,
      urls,
      filename: `${id}.mp3`,
      _search: `${title} ${sp[0]} ${topicTable[top] || ''} ${scripture || ''}`.toLowerCase(),
    };
  });

export const byId = new Map(sermons.map((s) => [s.id, s]));

// One entry per preacher: how many sermons, and how much space they take.
export const preachers = (() => {
  const map = new Map();
  for (const s of sermons) {
    let p = map.get(s.speaker);
    if (!p) { p = { name: s.speaker, image: s.image, items: [], bytes: 0 }; map.set(s.speaker, p); }
    p.items.push(s);
    p.bytes += s.bytes;
    if (!p.image && s.image) p.image = s.image;
  }
  return [...map.values()].sort((a, b) => a.name.localeCompare(b.name));
})();

export function search(query) {
  const q = query.trim().toLowerCase();
  if (!q) return sermons;
  const words = q.split(/\s+/);
  return sermons.filter((s) => words.every((w) => s._search.includes(w)));
}
