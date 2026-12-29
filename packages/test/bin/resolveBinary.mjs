import { spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import { createRequire } from 'node:module';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

function findPackageRoot(startDir) {
  let dir = startDir;
  for (let i = 0; i < 6; i++) {
    const candidate = path.join(dir, 'package.json');
    try {
      if (fs.existsSync(candidate)) {
        const meta = JSON.parse(fs.readFileSync(candidate, 'utf8'));
        if (meta && meta.name === '@crewkit/playright') {
          return dir;
        }
      }
    } catch {
      // keep walking up
    }
    const parent = path.dirname(dir);
    if (parent === dir) break;
    dir = parent;
  }
  return path.resolve(startDir, '..');
}

const __dirname = path.dirname(fileURLToPath(import.meta.url));
export const pkgRoot = findPackageRoot(__dirname);
const pkgMeta = JSON.parse(fs.readFileSync(path.join(pkgRoot, 'package.json'), 'utf8'));
const version = String(pkgMeta.version || '0.3.9').replace(/^v/, '');

const PLATFORM_MAP = {
  'darwin:arm64': { pkg: '@crewkit/playright-darwin-arm64', target: 'aarch64-apple-darwin' },
  'darwin:x64': { pkg: '@crewkit/playright-darwin-x64', target: 'x86_64-apple-darwin' },
  'linux:x64': { pkg: '@crewkit/playright-linux-x64', target: 'x86_64-unknown-linux-gnu' },
  'linux:arm64': { pkg: '@crewkit/playright-linux-arm64', target: 'aarch64-unknown-linux-gnu' },
};

function getPlatformInfo() {
  const key = `${process.platform}:${process.arch}`;
  const info = PLATFORM_MAP[key];
  if (!info) {
    throw new Error(
      `Unsupported platform for @crewkit/playright native binary: ${process.platform}/${process.arch}`
    );
  }
  return info;
}

function isRegularFile(filePath) {
  try {
    const st = fs.lstatSync(filePath);
    return st.isFile() && !st.isSymbolicLink();
  } catch {
    return false;
  }
}

function ensureExecutable(filePath) {
  try {
    fs.accessSync(filePath, fs.constants.X_OK);
  } catch {
    try {
      fs.chmodSync(filePath, 0o755);
    } catch {
      // Ignore read-only filesystem errors; spawn will report clearly if non-executable
    }
  }
}

function resolveMatchingOptBinary(modDir) {
  try {
    const meta = JSON.parse(fs.readFileSync(path.join(modDir, 'package.json'), 'utf8'));
    if (String(meta.version || '').replace(/^v/, '') !== version) {
      return null;
    }
  } catch {
    return null;
  }
  const candidate = path.join(modDir, 'bin', 'playright');
  if (!isRegularFile(candidate)) {
    return null;
  }
  ensureExecutable(candidate);
  const webkitCandidate = path.join(modDir, 'bin', 'playright-webkit');
  if (isRegularFile(webkitCandidate)) {
    ensureExecutable(webkitCandidate);
  }
  return candidate;
}

function tryResolveOptionalPkg(pkgName) {
  try {
    const req = createRequire(path.join(pkgRoot, 'package.json'));
    const pkgJsonPath = req.resolve(`${pkgName}/package.json`);
    const resolved = resolveMatchingOptBinary(path.dirname(pkgJsonPath));
    if (resolved) {
      return resolved;
    }
  } catch {
    // Package not found via require.resolve; try direct node_modules hoisting paths
  }

  const shortName = pkgName.replace(/^@crewkit\//, '');
  const lookupPaths = [
    path.join(pkgRoot, 'node_modules', '@crewkit', shortName),
    path.join(pkgRoot, '..', shortName),
    path.join(pkgRoot, '..', '@crewkit', shortName),
    path.join(pkgRoot, '..', '..', shortName),
    path.join(pkgRoot, '..', '..', '@crewkit', shortName),
  ];
  for (const modDir of lookupPaths) {
    const resolved = resolveMatchingOptBinary(modDir);
    if (resolved) {
      return resolved;
    }
  }
  return null;
}

function tryResolveSystemBinary() {
  if (
    process.env.PLAYRIGHT_FORCE_VENDOR_DOWNLOAD === '1' ||
    process.env.PLAYRIGHT_RESOLVING_SYSTEM_BIN === '1'
  ) {
    return null;
  }

  const candidates = [];
  const homeLocal = path.join(os.homedir(), '.local', 'bin', 'playright');
  if (fs.existsSync(homeLocal)) {
    candidates.push(homeLocal);
  }

  const rawPath = process.env.PATH || '';
  for (const dirEntry of rawPath.split(path.delimiter)) {
    if (!dirEntry) continue;
    const norm = dirEntry.replace(/\\/g, '/');
    if (
      norm === 'node_modules' ||
      norm.startsWith('node_modules/') ||
      norm.includes('/node_modules/') ||
      norm.endsWith('/node_modules')
    ) {
      continue;
    }
    const cand = path.join(dirEntry, 'playright');
    if (fs.existsSync(cand) && !candidates.includes(cand)) {
      candidates.push(cand);
    }
  }

  let selfReal = '';
  try {
    selfReal = fs.realpathSync(path.join(pkgRoot, 'bin', 'playright.mjs'));
  } catch {
    // Ignore when bin/playright.mjs is absent
  }
  const probeEnv = { ...process.env, PLAYRIGHT_RESOLVING_SYSTEM_BIN: '1' };
  for (const cand of candidates) {
    try {
      const real = fs.realpathSync(cand);
      if (selfReal && real === selfReal) continue;
      if (real.replace(/\\/g, '/').includes('/node_modules/')) continue;
      const verOut = spawnSync(cand, ['--version'], {
        encoding: 'utf8',
        timeout: 3000,
        env: probeEnv,
      });
      if (verOut.status === 0 && verOut.stdout.trim() === `playright ${version}`) {
        return cand;
      }
    } catch {
      // Ignore invalid or mismatched system binary
    }
  }
  return null;
}

function validateDownloadUrl(rawUrl, allowLocalHttp) {
  let u;
  try {
    u = new URL(rawUrl);
  } catch {
    throw new Error(`Refusing malformed PlayRight download URL: ${rawUrl}`);
  }
  if (u.username !== '' || u.password !== '') {
    throw new Error(`Refusing PlayRight download URL with embedded credentials: ${rawUrl}`);
  }
  if (u.protocol === 'https:') {
    return u;
  }
  if (
    allowLocalHttp &&
    u.protocol === 'http:' &&
    ['127.0.0.1', 'localhost', '[::1]'].includes(u.hostname)
  ) {
    return u;
  }
  throw new Error(`Refusing insecure PlayRight download URL: ${rawUrl}`);
}

function isLocalHttpUrl(rawUrl) {
  try {
    const u = new URL(rawUrl);
    return (
      u.protocol === 'http:' &&
      u.username === '' &&
      u.password === '' &&
      ['127.0.0.1', 'localhost', '[::1]'].includes(u.hostname)
    );
  } catch {
    return false;
  }
}

async function fetchBytes(url, allowLocalHttp, extraHeaders = undefined) {
  validateDownloadUrl(url, allowLocalHttp);
  const res = await fetch(url, {
    redirect: 'follow',
    headers: extraHeaders,
  });
  if (res.url) {
    validateDownloadUrl(res.url, allowLocalHttp);
  }
  if (!res.ok) {
    const err = new Error(`Failed downloading ${url}: HTTP ${res.status} ${res.statusText}`);
    err.status = res.status;
    throw err;
  }
  return Buffer.from(await res.arrayBuffer());
}

async function fetchReleaseAssetViaGithubApi(tag, assetName) {
  const token = (process.env.GITHUB_TOKEN || process.env.GH_TOKEN || '').trim();
  if (!token) {
    return null;
  }
  const metaBuf = await fetchBytes(
    `https://api.github.com/repos/karibew/Playright/releases/tags/${encodeURIComponent(tag)}`,
    false,
    {
      Authorization: `Bearer ${token}`,
      Accept: 'application/vnd.github+json',
      'User-Agent': 'playright-npm-wrapper',
    }
  );
  const meta = JSON.parse(metaBuf.toString('utf8'));
  const asset = (meta.assets || []).find((a) => a && a.name === assetName);
  if (!asset || !asset.url) {
    throw new Error(`GitHub Release ${tag} does not contain asset ${assetName}`);
  }
  const assetUrl = String(asset.url);
  validateDownloadUrl(assetUrl, false);
  // Follow redirects manually so Authorization header is NOT forwarded to S3 presigned URLs.
  const firstRes = await fetch(assetUrl, {
    redirect: 'manual',
    headers: {
      Authorization: `Bearer ${token}`,
      Accept: 'application/octet-stream',
      'User-Agent': 'playright-npm-wrapper',
    },
  });
  if (firstRes.status >= 300 && firstRes.status < 400) {
    const loc = firstRes.headers.get('location');
    if (!loc) {
      throw new Error(`GitHub asset redirect missing Location header for ${assetName}`);
    }
    return await fetchBytes(loc, false);
  }
  if (!firstRes.ok) {
    throw new Error(
      `Failed downloading ${assetName} via GitHub API: HTTP ${firstRes.status} ${firstRes.statusText}`
    );
  }
  return Buffer.from(await firstRes.arrayBuffer());
}

function parseSha256Sums(text, archiveName) {
  for (const line of text.split(/\r?\n/)) {
    const trimmed = line.trim();
    if (!trimmed || trimmed.startsWith('#')) continue;
    const parts = trimmed.split(/\s+/);
    if (parts.length < 2) continue;
    const digest = parts[0].toLowerCase();
    const file = parts[1].replace(/^\*/, '');
    if (file === archiveName) {
      if (!/^[a-f0-9]{64}$/.test(digest)) {
        throw new Error(`Invalid SHA-256 checksum format in SHA256SUMS for ${archiveName}`);
      }
      return digest;
    }
  }
  throw new Error(`Missing SHA256SUMS entry for ${archiveName}`);
}

function resolveWritableVendorRoot() {
  const pkgVendor = path.join(pkgRoot, '.vendor');
  try {
    fs.mkdirSync(pkgVendor, { recursive: true, mode: 0o755 });
    fs.accessSync(pkgVendor, fs.constants.W_OK | fs.constants.X_OK);
    return pkgVendor;
  } catch {
    const runtimeRoot =
      process.env.PLAYRIGHT_RUNTIME_DIR?.trim() || path.join(os.homedir(), '.playright');
    const fallbackVendor = path.join(runtimeRoot, 'vendor');
    fs.mkdirSync(fallbackVendor, { recursive: true, mode: 0o700 });
    return fallbackVendor;
  }
}

function validateTarEntries(archivePath, archiveName) {
  const typeRes = spawnSync('tar', ['-tvzf', archivePath], { encoding: 'utf8' });
  if (typeRes.status !== 0) {
    throw new Error(`tar -tvzf failed for ${archiveName}: ${typeRes.stderr}`);
  }
  for (const rawLine of typeRes.stdout.split(/\r?\n/)) {
    const line = rawLine.trimStart();
    if (!line) continue;
    const typeChar = line[0];
    if (typeChar !== '-' && typeChar !== 'd') {
      throw new Error(`Unsafe tar member type rejected: ${line}`);
    }
  }
  const pathRes = spawnSync('tar', ['-tzf', archivePath], { encoding: 'utf8' });
  if (pathRes.status !== 0) {
    throw new Error(`tar -tzf failed for ${archiveName}: ${pathRes.stderr}`);
  }
  for (const rawEntry of pathRes.stdout.split(/\r?\n/)) {
    const cleaned = rawEntry.replace(/^(\.\/)+/, '');
    if (!cleaned || cleaned === '.') continue;
    if (cleaned.startsWith('/') || cleaned.split('/').includes('..')) {
      throw new Error(`Unsafe tar entry rejected: ${cleaned}`);
    }
  }
}

function removeIfBrokenInstallDir(dirPath, expectedBinPath) {
  if (fs.existsSync(dirPath) && !isRegularFile(expectedBinPath)) {
    fs.rmSync(dirPath, { recursive: true, force: true });
  }
}

async function ensureVendorBinary(info) {
  const primaryVendor = path.join(pkgRoot, '.vendor');
  const runtimeVendor = path.join(
    process.env.PLAYRIGHT_RUNTIME_DIR?.trim() || path.join(os.homedir(), '.playright'),
    'vendor'
  );
  const subDir = `v${version}-${info.target}`;
  for (const base of [primaryVendor, runtimeVendor]) {
    const existing = path.join(base, subDir, 'bin', 'playright');
    if (isRegularFile(existing)) {
      return existing;
    }
  }

  const vendorRoot = resolveWritableVendorRoot();
  const installDir = path.join(vendorRoot, subDir);
  const binPath = path.join(installDir, 'bin', 'playright');
  if (isRegularFile(binPath)) {
    return binPath;
  }

  const customBase = process.env.PLAYRIGHT_RELEASE_BASE_URL?.trim();
  const allowLocalHttp = customBase ? isLocalHttpUrl(customBase) : false;
  const rawBase = (customBase || 'https://github.com/karibew/Playright/releases/download').replace(
    /\/+$/,
    ''
  );
  const tag = `v${version}`;
  const baseUrl = rawBase.endsWith(`/${tag}`) ? rawBase : `${rawBase}/${tag}`;
  const archiveName = `playright-${info.target}.tar.gz`;
  const sumsUrl = `${baseUrl}/SHA256SUMS`;
  const archiveUrl = `${baseUrl}/${archiveName}`;
  validateDownloadUrl(sumsUrl, allowLocalHttp);
  validateDownloadUrl(archiveUrl, allowLocalHttp);

  const stageDir = path.join(
    vendorRoot,
    `.staging-${process.pid}-${Date.now()}-${crypto.randomBytes(6).toString('hex')}`
  );
  fs.mkdirSync(stageDir, { recursive: true, mode: 0o700 });
  const archivePath = path.join(stageDir, archiveName);

  try {
    let sumsBuf;
    try {
      sumsBuf = await fetchBytes(sumsUrl, allowLocalHttp);
    } catch (err) {
      if (!customBase && err?.status === 404) {
        sumsBuf = await fetchReleaseAssetViaGithubApi(tag, 'SHA256SUMS');
      }
      if (!sumsBuf) throw err;
    }
    const expectedSha = parseSha256Sums(sumsBuf.toString('utf8'), archiveName);

    let archiveBuf;
    try {
      archiveBuf = await fetchBytes(archiveUrl, allowLocalHttp);
    } catch (err) {
      if (!customBase && err?.status === 404) {
        archiveBuf = await fetchReleaseAssetViaGithubApi(tag, archiveName);
      }
      if (!archiveBuf) throw err;
    }
    const actualSha = crypto.createHash('sha256').update(archiveBuf).digest('hex');
    if (actualSha !== expectedSha) {
      throw new Error(
        `SHA-256 mismatch for ${archiveUrl}: expected ${expectedSha}, got ${actualSha}`
      );
    }
    fs.writeFileSync(archivePath, archiveBuf);
    validateTarEntries(archivePath, archiveName);

    const extractDir = path.join(stageDir, 'out');
    fs.mkdirSync(extractDir, { recursive: true });
    const extractRes = spawnSync(
      'tar',
      ['-xzf', archivePath, '-C', extractDir, '--no-same-owner', '--no-same-permissions'],
      { encoding: 'utf8' }
    );
    if (extractRes.status !== 0) {
      throw new Error(`tar -xzf failed for ${archiveName}: ${extractRes.stderr}`);
    }

    const stagedBin = path.join(extractDir, 'bin', 'playright');
    if (!isRegularFile(stagedBin)) {
      throw new Error(`Downloaded ${archiveName} is missing bin/playright`);
    }
    fs.chmodSync(stagedBin, 0o755);
    const stagedWebkit = path.join(extractDir, 'bin', 'playright-webkit');
    if (isRegularFile(stagedWebkit)) {
      fs.chmodSync(stagedWebkit, 0o755);
    } else if (fs.existsSync(stagedWebkit)) {
      fs.rmSync(stagedWebkit, { force: true });
    }
    if (process.platform === 'darwin') {
      spawnSync('xattr', ['-cr', extractDir], { stdio: 'ignore' });
    }

    removeIfBrokenInstallDir(installDir, binPath);
    try {
      fs.renameSync(extractDir, installDir);
    } catch (renameErr) {
      if (!isRegularFile(binPath)) {
        removeIfBrokenInstallDir(installDir, binPath);
        try {
          fs.renameSync(extractDir, installDir);
        } catch {
          throw renameErr;
        }
      }
    }
    return binPath;
  } finally {
    fs.rmSync(stageDir, { recursive: true, force: true });
  }
}

const inFlightResolutions = new Map();

export async function resolveBinaryPath() {
  if (process.env.PLAYRIGHT_RESOLVING_SYSTEM_BIN === '1') {
    throw new Error('Recursive PLAYRIGHT_RESOLVING_SYSTEM_BIN invocation prevented');
  }

  const overridePath = process.env.PLAYRIGHT_BINARY_PATH?.trim();
  if (overridePath) {
    if (!fs.existsSync(overridePath)) {
      throw new Error(`PLAYRIGHT_BINARY_PATH does not exist: ${overridePath}`);
    }
    return overridePath;
  }

  const cacheKey = `${process.env.PLAYRIGHT_RELEASE_BASE_URL ?? ''}|${process.env.PLAYRIGHT_RUNTIME_DIR ?? ''}|${process.env.PLAYRIGHT_FORCE_VENDOR_DOWNLOAD ?? ''}`;
  const existing = inFlightResolutions.get(cacheKey);
  if (existing) {
    return await existing;
  }

  const promise = (async () => {
    const info = getPlatformInfo();
    const optBin = tryResolveOptionalPkg(info.pkg);
    if (optBin) {
      return optBin;
    }

    const sysBin = tryResolveSystemBinary();
    if (sysBin) {
      return sysBin;
    }

    return await ensureVendorBinary(info);
  })().finally(() => {
    inFlightResolutions.delete(cacheKey);
  });
  inFlightResolutions.set(cacheKey, promise);
  return await promise;
}
