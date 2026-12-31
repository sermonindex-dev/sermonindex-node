#!/usr/bin/env node
/**
 * SermonIndex Auto-Update Publisher (multi-platform)
 * ==================================================
 * Pushes the Tauri auto-update to existing installs. It DISCOVERS every SIGNED
 * updater artifact under a build/bundle directory, uploads each to the Bunny
 * `/app/` folder, and writes ONE `latest.json` covering ALL platforms it found —
 * the file the app's updater endpoint points at:
 *
 *     https://sermonindex4.b-cdn.net/app/latest.json
 *     https://sermonindex4.b-cdn.net/app/<artifact files…>
 *
 * This is the piece deploy-installers.mjs deliberately does NOT do (that one only
 * uploads the .dmg/.exe/.AppImage/etc. for brand-new downloads). See UPDATER-SETUP.md.
 *
 * DISCOVERY: recursively finds every `*.sig` under --dir. For each, the artifact
 * is that same path minus `.sig`, and the `.sig` file's CONTENTS are the
 * signature. The Tauri updater platform key is inferred from the artifact's
 * path + filename:
 *
 *     aarch64 / arm64  + .app.tar.gz     → darwin-aarch64
 *     x86_64  / x64    + .app.tar.gz     → darwin-x86_64
 *     .exe / .msi / .nsis.zip / .msi.zip → windows-x86_64   (NSIS preferred)
 *     .AppImage / .AppImage.tar.gz       → linux-x86_64
 *     (anything else is skipped)
 *
 * NOTE on Tauri v2: with `createUpdaterArtifacts: true` only macOS gets a
 * dedicated updater bundle (.app.tar.gz). Windows and Linux RE-USE the
 * installers themselves — the signed artifacts are `*-setup.exe` + `.sig`,
 * `*.msi` + `.sig` and `*.AppImage` + `.sig`. The `.nsis.zip` / `.msi.zip` /
 * `.AppImage.tar.gz` names only exist under `"v1Compatible"`; both layouts are
 * accepted here so the config can be switched either way.
 *
 * macOS updater tarballs are named just "<productName>.app.tar.gz" with NO arch
 * in the filename, so the arch is read from the enclosing path — e.g. the CI
 * artifact folder "SermonIndex-macOS-arm64" or the "aarch64-apple-darwin" target
 * dir. For a plain local single-arch build (no arch anywhere in the path) it
 * falls back to the host architecture this script runs on. The two mac tarballs
 * share the same arch-less basename, so when both are present they are uploaded
 * under app/<platform-key>/<name> to avoid clobbering each other; all other
 * artifacts keep their original (already-unique) filenames at app/<name>.
 *
 * Credentials (same storage zone as deploy-installers.mjs — the STORAGE ZONE
 * PASSWORD from Bunny → Storage → your zone → FTP & API Access):
 *     export BUNNY_STORAGE_ZONE=<storage zone name>
 *     export BUNNY_STORAGE_KEY=<storage zone password>
 *     # optional:
 *     export BUNNY_STORAGE_HOST=storage.bunnycdn.com
 *     export BUNNY_CDN_BASE=https://sermonindex4.b-cdn.net   # public pull-zone base
 *
 * Usage:
 *     # local mac build (default --dir is this Mac's bundle output):
 *     node scripts/publish-update.mjs --mode prompt --notes "What changed"
 *     # CI, pointed at the collected per-platform artifacts:
 *     node scripts/publish-update.mjs --version "$TAG" --dir dist-artifacts --mode prompt
 *     node scripts/publish-update.mjs --dry-run          # discover + show, upload nothing
 *
 *   --dir <path>       where to scan for *.sig updater artifacts
 *                        (default: src-tauri/target/release/bundle/)
 *   --version vX.Y.Z   override (default: read from package.json)
 *   --mode prompt|silent|force   how it reaches users (default: prompt).
 *                        "force" = BREAK-GLASS emergency lever: the update
 *                        auto-installs AND relaunches on every RUNNING node
 *                        (within ~6h of the next re-check), no user action.
 *                        Reserve it for critical/security pushes.
 *   --notes "..."      shown in the prompt card (default: version string)
 *   --public-base URL  public pull-zone base
 *                        (default: BUNNY_CDN_BASE or https://sermonindex4.b-cdn.net)
 *   --dry-run          discover + show, upload nothing
 *   --require-all      ABORT (exit 1, nothing uploaded) unless all four platform
 *                        keys have a signed artifact. Used by CI so a release
 *                        that silently lost the Windows/Linux .sig fails the
 *                        build instead of quietly overwriting latest.json with
 *                        a mac-only manifest.
 *
 * After it runs, PURGE the printed /app/ URLs in the Bunny dashboard (or CDN
 * Cache tool) or clients keep seeing the cached old version.
 */

import { readFileSync, readdirSync, statSync, existsSync } from 'node:fs';
import { dirname, join, basename } from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = dirname(fileURLToPath(import.meta.url));
const REPO = join(__dirname, '..');
const args = process.argv.slice(2);
const getArg = (n, d) => { const i = args.indexOf(`--${n}`); return i >= 0 ? args[i + 1] : d; };
const DRY = args.includes('--dry-run');
// --require-all: refuse to publish a PARTIAL latest.json. Without it a release
// that silently lost (say) the Windows .sig still overwrites latest.json with a
// mac-only manifest and nobody notices. CI passes this flag.
const REQUIRE_ALL = args.includes('--require-all');

const ZONE = process.env.BUNNY_STORAGE_ZONE;
const KEY = process.env.BUNNY_STORAGE_KEY;
const HOST = process.env.BUNNY_STORAGE_HOST || 'storage.bunnycdn.com';

// Public CDN base (the PULL ZONE serving the storage zone). Override with
// --public-base or BUNNY_CDN_BASE (e.g. to re-publish on the legacy zone once
// during the endpoint migration — see UPDATER-SETUP.md).
function normalizeBase(b) {
  b = String(b || '').trim().replace(/\/+$/, '');
  if (!b) return 'https://sermonindex4.b-cdn.net';
  if (!/^https?:\/\//i.test(b)) b = `https://${b}`;
  return b;
}
const PUBLIC_BASE = normalizeBase(getArg('public-base', '') || process.env.BUNNY_CDN_BASE);

const version = String(getArg('version', '') || JSON.parse(readFileSync(join(REPO, 'package.json'), 'utf8')).version).replace(/^v/, '');
const mode = getArg('mode', 'prompt');
const notes = getArg('notes', `Sermon Downloader v${version}`);
const SCAN_DIR = getArg('dir', join(REPO, 'src-tauri', 'target', 'release', 'bundle'));

if (!/^\d+\.\d+\.\d+/.test(version)) { console.error(`Bad version "${version}". Pass --version x.y.z`); process.exit(1); }
if (mode !== 'prompt' && mode !== 'silent' && mode !== 'force') { console.error(`--mode must be "prompt", "silent", or "force"`); process.exit(1); }
if (!ZONE || !KEY) { console.error('Missing credentials. Set BUNNY_STORAGE_ZONE and BUNNY_STORAGE_KEY (storage-zone password).'); process.exit(1); }
if (!existsSync(SCAN_DIR)) { console.error(`Scan dir not found: ${SCAN_DIR}`); process.exit(1); }

// ── Discover *.sig updater artifacts ─────────────────────────────────────────
function walkSigs(dir, out = []) {
  let entries;
  try { entries = readdirSync(dir, { withFileTypes: true }); } catch { return out; }
  for (const e of entries) {
    const full = join(dir, e.name);
    if (e.isDirectory()) {
      if (e.name.endsWith('.app')) continue; // don't descend into macOS .app bundles
      walkSigs(full, out);
    } else if (e.name.endsWith('.sig')) {
      out.push(full);
    }
  }
  return out;
}

// Map the host arch to a darwin key — used only as a fallback for a local mac
// build whose arch-less "<productName>.app.tar.gz" sits in a path with no arch.
const HOST_ARCH = process.arch === 'arm64' ? 'darwin-aarch64'
  : (process.arch === 'x64' ? 'darwin-x86_64' : null);

// Infer the Tauri updater platform key. `name` is the artifact basename; `rel`
// is its path relative to the scan dir (so the mac arch can be read from the
// enclosing folder when the tarball name itself carries none).
function inferPlatformKey(name, rel) {
  const n = name.toLowerCase();
  const r = rel.toLowerCase();
  if (n.endsWith('.app.tar.gz')) {
    if (/aarch64|arm64/.test(r)) return 'darwin-aarch64';
    if (/x86_64|x64/.test(r)) return 'darwin-x86_64';
    return HOST_ARCH; // plain local build: no arch in path → use host arch
  }
  // Windows. v1Compatible → .nsis.zip / .msi.zip; v2 (`createUpdaterArtifacts:
  // true`) re-uses the installers themselves → *-setup.exe / *.msi with a bare
  // .sig beside them. Longest suffixes are tested first.
  if (n.endsWith('.nsis.zip') || n.endsWith('.msi.zip')) return 'windows-x86_64';
  if (n.endsWith('.exe') || n.endsWith('.msi')) return 'windows-x86_64';
  // Linux. v1Compatible → .AppImage.tar.gz; v2 → the .AppImage itself.
  if (n.endsWith('.appimage.tar.gz') || n.endsWith('.appimage')) return 'linux-x86_64';
  // Debian/Ubuntu installs under a KEY OF THEIR OWN.
  //
  // tauri-plugin-updater decides how to install from how the RUNNING binary was
  // installed — `is_deb_package()` checks the path is under /usr, that dpkg and
  // apt exist, and that `dpkg -S` knows the binary — never from the payload. A
  // deb install therefore rejects an AppImage ("update is not a valid deb
  // package") and an AppImage install would have a .deb written straight over
  // it, which does not merely fail, it bricks the app.
  //
  // One artifact cannot serve both. But `UpdaterBuilder::target()` uses a
  // supplied target VERBATIM as the manifest key, and the JS `check()` exposes
  // it as `CheckOptions.target`, so a second key costs nothing: the app detects
  // its own install kind and asks for the right one. See linuxInstallKind() in
  // services/updater.js.
  if (n.endsWith('.deb')) return 'linux-deb-x86_64';
  return null;
}

// When several artifacts map to the same platform key (Windows always yields
// both an NSIS and an MSI updater bundle), keep the highest-ranked one. NSIS is
// Tauri's recommended Windows updater target, so it outranks MSI.
function preference(name) {
  const n = name.toLowerCase();
  if (n.endsWith('.nsis.zip')) return 3;
  if (n.endsWith('.exe')) return 3;      // *-setup.exe (NSIS, v2 layout)
  if (n.endsWith('.msi.zip')) return 2;
  if (n.endsWith('.msi')) return 2;
  return 1;
}

const KEY_LABEL = {
  'darwin-aarch64': 'macOS (Apple Silicon)',
  'darwin-x86_64': 'macOS (Intel)',
  'windows-x86_64': 'Windows',
  'linux-x86_64': 'Linux (AppImage)',
  'linux-deb-x86_64': 'Linux (deb)',
};
// The four every release must carry. A missing one means a whole platform is
// silently never offered the update, which is what --require-all exists to stop.
const REQUIRED = ['darwin-aarch64', 'darwin-x86_64', 'windows-x86_64', 'linux-x86_64'];
// Published when present, never required: the .deb is signed by an extra CI
// step rather than the bundler (which signs only the AppImage), so its absence
// should not hold back a release that is otherwise complete.
const OPTIONAL = ['linux-deb-x86_64'];
const ORDER = [...REQUIRED, ...OPTIONAL];

const sigFiles = walkSigs(SCAN_DIR).sort();
const chosen = new Map(); // key → { name, artifactPath, signature, remotePath }
const skipped = [];       // { name, reason }

for (const sigPath of sigFiles) {
  const artifactPath = sigPath.slice(0, -'.sig'.length);
  const name = basename(artifactPath);
  const rel = artifactPath.slice(SCAN_DIR.length); // includes the filename
  const key = inferPlatformKey(name, rel);
  if (!key) { skipped.push({ name, reason: 'not a recognized updater artifact' }); continue; }
  if (!existsSync(artifactPath)) { skipped.push({ name, reason: 'artifact file missing next to .sig' }); continue; }
  const signature = readFileSync(sigPath, 'utf8').trim();
  if (!signature) { skipped.push({ name, reason: 'empty .sig file' }); continue; }

  if (chosen.has(key)) {
    // Two artifacts map to one platform (e.g. Windows NSIS + MSI). Keep the
    // higher-ranked one; on a tie keep the first seen.
    const prev = chosen.get(key);
    if (preference(name) > preference(prev.name)) {
      skipped.push({ name: prev.name, reason: `duplicate ${key} (superseded by ${name})` });
    } else {
      skipped.push({ name, reason: `duplicate ${key} (keeping ${prev.name})` });
      continue;
    }
  }
  chosen.set(key, { name, artifactPath, signature });
}

// Resolve remote paths, disambiguating basename collisions (the mac tarballs
// share the arch-less name "<productName>.app.tar.gz"). Colliding names go under
// app/<key>/<name>; unique names stay flat at app/<name>.
// IMPORTANT: strip spaces/odd chars from the remote key. A space in the object
// name ("Sermon Downloader.app.tar.gz") gets percent-encoded, and Bunny
// Storage PUT vs the pull zone resolve that encoding inconsistently → the public
// URL 404s and the updater's download fails. A space-free key resolves identically
// both ways. (The reliable older releases used a space-free "SermonIndex.app.tar.gz".)
const safeName = (s) => s.replace(/\s+/g, '-').replace(/[^A-Za-z0-9._-]/g, '');
for (const [key, a] of chosen) {
  const fname = safeName(a.name);
  // EVERY artifact goes under a VERSIONED path.
  //
  // Windows and Linux artifacts already carry the version in their filename, so
  // each release was always a fresh URL for them. The macOS updater tarball does
  // not — Tauri names it "<productName>.app.tar.gz" with no version and no arch —
  // so every release reused ONE cache key, served with a 30-day max-age.
  //
  // That single reused key has caused four separate incidents: 0.0.328 and
  // 0.0.329 (stale tarball served against a fresh signature), 0.0.335, and a
  // corrupted edge/shield fill on 0.0.336 that survived repeated purges because
  // a pull-zone purge does not evict an origin shield. Nothing downstream can
  // work around a poisoned cache entry on a key that never changes.
  //
  // A version in the path makes every release a key that has never been fetched
  // before, at the edge AND at the shield. A stale or corrupt entry for one
  // version is then simply unreachable from the next. latest.json is written in
  // the same run and carries these URLs, so clients need no change and nothing
  // has to be migrated.
  a.remotePath = `app/${key}/${version}/${fname}`;
}

// Percent-encode each path segment (filenames contain spaces) while keeping the
// slashes as separators — so the PUT target and the public URL agree.
const encPath = (p) => p.split('/').map(encodeURIComponent).join('/');

// ── Bunny PUT ────────────────────────────────────────────────────────────────
async function put(remotePath, bytes, contentType = 'application/octet-stream') {
  const url = `https://${HOST}/${ZONE}/${encPath(remotePath)}`;
  if (DRY) { console.log(`[dry-run] PUT ${url} (${bytes.length} bytes)`); return; }
  const res = await fetch(url, { method: 'PUT', headers: { AccessKey: KEY, 'Content-Type': contentType }, body: new Blob([bytes]) });
  if (res.status !== 201) {
    const body = await res.text().catch(() => '');
    throw new Error(`PUT ${remotePath} → HTTP ${res.status} ${body.slice(0, 200)}`);
  }
}

async function main() {
  const keys = [...chosen.keys()].sort((a, b) => ORDER.indexOf(a) - ORDER.indexOf(b));

  console.log(`Publishing auto-update  v${version}  (mode=${mode})`);
  console.log(`  scan dir: ${SCAN_DIR}`);
  console.log(`  target:   ${PUBLIC_BASE}/app/`);
  if (skipped.length) {
    console.log(`  skipped ${skipped.length} file(s):`);
    for (const s of skipped) console.log(`     · ${s.name} — ${s.reason}`);
  }

  if (keys.length === 0) {
    console.error(`\n⚠  No signed updater artifacts found under ${SCAN_DIR}.`);
    console.error(`   Build a SIGNED release first (see UPDATER-SETUP.md), or point --dir at the`);
    console.error(`   collected build artifacts. Nothing was published (latest.json left as-is).`);
    process.exit(1);
  }

  console.log(`  platforms (${keys.length}):`);
  for (const k of keys) {
    const a = chosen.get(k);
    console.log(`     · ${k.padEnd(15)} ${(KEY_LABEL[k] || '').padEnd(22)} ←  ${a.name} (${(statSync(a.artifactPath).size / 1e6).toFixed(1)} MB)`);
  }
  console.log('');

  // ── Completeness gate ──────────────────────────────────────────────────────
  // Refuse to overwrite a good multi-platform latest.json with a partial one.
  // Checked BEFORE any upload so a bad run leaves the previous manifest intact.
  const missingUp = REQUIRED.filter((k) => !keys.includes(k));
  if (missingUp.length) {
    const lines = [
      '',
      '════════════════════════════════════════════════════════════════════',
      `  INCOMPLETE UPDATE: ${missingUp.length} of ${REQUIRED.length} required platforms have NO signed artifact`,
      '════════════════════════════════════════════════════════════════════',
      ...missingUp.map((k) => `    MISSING  ${k.padEnd(15)} ${KEY_LABEL[k] || ''}`),
      '',
      '  Those users will NEVER be offered this update.',
      '  Expected updater artifacts (createUpdaterArtifacts: true, Tauri v2):',
      '    darwin-*         bundle/macos/*.app.tar.gz      + .sig',
      '    windows-x86_64   bundle/nsis/*-setup.exe        + .sig   (or bundle/msi/*.msi + .sig)',
      '    linux-x86_64     bundle/appimage/*.AppImage     + .sig',
      '  Check the "Upload artifacts" step in build.yml actually collects the',
      '  .sig files (if-no-files-found: ignore hides a wrong glob), and that',
      '  TAURI_SIGNING_PRIVATE_KEY was set for every matrix job.',
      '════════════════════════════════════════════════════════════════════',
      '',
    ];
    if (REQUIRE_ALL) {
      for (const l of lines) console.error(l);
      console.error('  --require-all was set → ABORTING. Nothing uploaded; latest.json unchanged.');
      process.exit(1);
    }
    for (const l of lines) console.warn(l);
    console.warn('  Continuing (no --require-all). latest.json will be PARTIAL.\n');
  }

  // ── Version-truth gate ─────────────────────────────────────────────────────
  // `version` above comes from --version, which CI fills with the TAG NAME. The
  // binaries, however, are built from whatever the tagged COMMIT contains. If a
  // tag is pushed without the version-bump commit, those two disagree and this
  // script will happily publish a manifest announcing a version the binaries are
  // not — every installed app then sees a new version, downloads the OLD build,
  // and "nothing happens" when the user presses Update, for ever.
  //
  // That is exactly what shipped as 0.0.335: the tag said 0.0.335, the commit
  // said 0.0.333, and latest.json promised an upgrade that could never arrive.
  //
  // package.json at the built commit is the honest answer to "what version is
  // this actually?", so it must agree with the tag.
  const builtVersion = JSON.parse(readFileSync(join(REPO, 'package.json'), 'utf8')).version;
  if (builtVersion !== version) {
    console.error('');
    console.error('════════════════════════════════════════════════════════════════════');
    console.error('  VERSION MISMATCH — refusing to publish');
    console.error('════════════════════════════════════════════════════════════════════');
    console.error(`    tag / --version   ${version}`);
    console.error(`    package.json      ${builtVersion}   <- what was actually built`);
    console.error('');
    console.error('  The tag does not point at the version-bump commit. Publishing');
    console.error('  would advertise an update that installs the OLD build.');
    console.error('');
    console.error('  Fix: commit the bump, delete the tag, re-tag the new commit:');
    console.error(`    git tag -d v${version} && git push origin :refs/tags/v${version}`);
    console.error('    git add -A && git commit -m "..." && git push');
    console.error(`    git tag v${builtVersion} && git push origin v${builtVersion}`);
    console.error('════════════════════════════════════════════════════════════════════');
    console.error('');
    process.exit(1);
  }

  // Second, independent check: Windows and Linux artifacts carry the version in
  // their FILENAME, so they can be verified against the binary itself rather
  // than against a file next to it. macOS updater tarballs are arch- and
  // version-less by design and cannot be checked this way.
  for (const k of keys) {
    const m = /_(\d+\.\d+\.\d+)_/.exec(chosen.get(k).name);
    if (m && m[1] !== version) {
      console.error('');
      console.error(`  ARTIFACT VERSION MISMATCH: ${k} is "${chosen.get(k).name}"`);
      console.error(`  but this release claims ${version}. Refusing to publish.`);
      console.error('');
      process.exit(1);
    }
  }

  // Upload each artifact and build the platforms map.
  const platforms = {};
  for (const k of keys) {
    const a = chosen.get(k);
    await put(a.remotePath, readFileSync(a.artifactPath));
    console.log(`  ✓ ${a.remotePath}`);
    platforms[k] = { signature: a.signature, url: `${PUBLIC_BASE}/${encPath(a.remotePath)}` };
  }

  const latest = { version, mode, notes, pub_date: new Date().toISOString(), platforms };
  if (DRY) { console.log('\n[dry-run] latest.json:\n' + JSON.stringify(latest, null, 2)); }
  await put('app/latest.json', Buffer.from(JSON.stringify(latest, null, 2)), 'application/json');
  console.log(`  ✓ app/latest.json`);

  // Self-purge the CDN so clients never hit a stale copy — CRITICALLY the tarball
  // URLs, not just latest.json (a cached 404 on the artifact is what fails a
  // download even when latest.json is fresh). Runs when BUNNY_API_KEY is set.
  const apiKey = process.env.BUNNY_API_KEY;
  if (apiKey && !DRY) {
    const toPurge = [`${PUBLIC_BASE}/app/latest.json`, ...keys.map((k) => platforms[k].url)];
    console.log('  purging CDN:');
    for (const u of toPurge) {
      try {
        const r = await fetch(`https://api.bunny.net/purge?url=${encodeURIComponent(u)}&async=false`, { method: 'POST', headers: { AccessKey: apiKey } });
        console.log(`     ${r.ok ? '✓' : '✗ HTTP ' + r.status} ${u}`);
      } catch (e) { console.log(`     ✗ ${u}: ${e.message}`); }
    }
  }

  console.log(`\nIncluded platforms: ${keys.join(', ')}`);
  console.log(`\n⚠  If BUNNY_API_KEY was not set, PURGE these manually or clients keep the old version:`);
  console.log(`     ${PUBLIC_BASE}/app/latest.json`);
  for (const k of keys) console.log(`     ${platforms[k].url}`);

  // ── Final sanity check: what actually landed in latest.json ────────────────
  console.log(`\n──────────────────────────────────────────────────────────────`);
  console.log(`  latest.json platform keys written (${keys.length}/${ORDER.length}):`);
  for (const k of ORDER) {
    const has = keys.includes(k);
    console.log(`    ${has ? 'OK     ' : 'MISSING'}  ${k.padEnd(15)} ${KEY_LABEL[k] || ''}`);
  }
  console.log(`──────────────────────────────────────────────────────────────`);
  if (keys.length < ORDER.length) {
    const missing = ORDER.filter((k) => !keys.includes(k));
    console.warn(`\n⚠  PARTIAL MANIFEST — ${missing.join(', ')} will NOT auto-update.`);
    console.warn(`   Re-run with the missing signed artifacts under --dir.`);
    // A Mac-only local release is partial on purpose; release.mjs sets ALLOW_PARTIAL.
    process.exitCode = process.env.ALLOW_PARTIAL ? 0 : 1;
  } else {
    console.log(`\nAll ${ORDER.length} platforms covered.`);
  }
}

main().catch((e) => { console.error(e); process.exit(1); });
