#!/usr/bin/env node
import { spawn, spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import { createRequire } from 'node:module';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const pkgRoot = path.resolve(__dirname, '..');
const pkgMeta = JSON.parse(fs.readFileSync(path.join(pkgRoot, 'package.json'), 'utf8'));
const version = String(pkgMeta.version || '0.3.1').replace(/^v/, '');

const PLATFORM_MAP = {
  'darwin:arm64': { pkg: '@playright/cli-darwin-arm64', target: 'aarch64-apple-darwin' },
  'darwin:x64': { pkg: '@playright/cli-darwin-x64', target: 'x86_64-apple-darwin' },
  'linux:x64': { pkg: '@playright/cli-linux-x64', target: 'x86_64-unknown-linux-gnu' },
  'linux:arm64': { pkg: '@playright/cli-linux-arm64', target: 'aarch64-unknown-linux-gnu' },
};

function getPlatformInfo() {
  const key = `${process.platform}:${process.arch}`;
  const info = PLATFORM_MAP[key];
  if (!info) {
    throw new Error(
      `Unsupported platform for @playright/test native binary: ${process.platform}/${process.arch}`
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

function tryResolveOptionalPkg(pkgName) {
  try {
    const req = createRequire(import.meta.url);
    const pkgJsonPath = req.resolve(`${pkgName}/package.json`);
    const candidate = path.join(path.dirname(pkgJsonPath), 'bin', 'playright');
    if (isRegularFile(candidate)) {
      return candidate;
    }
  } catch {
    // Optional native binary package not installed
  }
  return null;
}

function tryResolveSystemBinary() {
  if (process.env.PLAYRIGHT_FORCE_VENDOR_DOWNLOAD === '1') {
    return null;
  }
  const candidates = [];
  const homeLocal = path.join(os.homedir(), '.local', 'bin', 'playright');
  if (fs.existsSync(homeLocal)) {
    candidates.push(homeLocal);
  }
  const whichOut = spawnSync('which', ['playright'], { encoding: 'utf8' });
  if (whichOut.status === 0) {
    const resolved = whichOut.stdout.trim();
    if (resolved && !candidates.includes(resolved)) {
      candidates.push(resolved);
    }
  }
  const selfReal = fs.realpathSync(fileURLToPath(import.meta.url));
  for (const cand of candidates) {
    try {
      const real = fs.realpathSync(cand);
      if (real === selfReal) continue;
      const verOut = spawnSync(cand, ['--version'], { encoding: 'utf8', timeout: 3000 });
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
  if (rawUrl.startsWith('https://')) {
    return;
  }
  if (
    allowLocalHttp &&
    (rawUrl.startsWith('http://127.0.0.1:') ||
      rawUrl.startsWith('http://localhost:') ||
      rawUrl.startsWith('http://[::1]:'))
  ) {
    return;
  }
  throw new Error(`Refusing insecure PlayRight download URL: ${rawUrl}`);
}

async function fetchBytes(url) {
  const res = await fetch(url, { redirect: 'follow' });
  if (!res.ok) {
    throw new Error(`Failed downloading ${url}: HTTP ${res.status} ${res.statusText}`);
  }
  return Buffer.from(await res.arrayBuffer());
}

function parseSha256Sums(text, archiveName) {
  for (const line of text.split(/\r?\n/)) {
    const trimmed = line.trim();
    if (!trimmed) continue;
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

async function ensureVendorBinary(info) {
  const vendorRoot = path.join(pkgRoot, '.vendor');
  const installDir = path.join(vendorRoot, `v${version}-${info.target}`);
  const binPath = path.join(installDir, 'bin', 'playright');
  if (isRegularFile(binPath)) {
    return binPath;
  }

  const customBase = process.env.PLAYRIGHT_RELEASE_BASE_URL?.trim();
  const allowLocalHttp = Boolean(customBase);
  const rawBase = (customBase || 'https://github.com/karibew/PlayRight/releases/download').replace(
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

  fs.mkdirSync(vendorRoot, { recursive: true, mode: 0o700 });
  const stageDir = path.join(vendorRoot, `.staging-${process.pid}-${Date.now()}`);
  fs.mkdirSync(stageDir, { recursive: true, mode: 0o700 });
  const archivePath = path.join(stageDir, archiveName);

  try {
    const sumsBuf = await fetchBytes(sumsUrl);
    const expectedSha = parseSha256Sums(sumsBuf.toString('utf8'), archiveName);
    const archiveBuf = await fetchBytes(archiveUrl);
    const actualSha = crypto.createHash('sha256').update(archiveBuf).digest('hex');
    if (actualSha !== expectedSha) {
      throw new Error(
        `SHA-256 mismatch for ${archiveUrl}: expected ${expectedSha}, got ${actualSha}`
      );
    }
    fs.writeFileSync(archivePath, archiveBuf);

    const listRes = spawnSync('tar', ['-tzf', archivePath], { encoding: 'utf8' });
    if (listRes.status !== 0) {
      throw new Error(`tar -tzf failed for ${archiveName}: ${listRes.stderr}`);
    }
    for (const entry of listRes.stdout.split(/\r?\n/)) {
      const cleaned = entry.trim().replace(/^\.\//, '');
      if (!cleaned) continue;
      if (cleaned.startsWith('/') || cleaned.split('/').includes('..')) {
        throw new Error(`Unsafe tar entry rejected: ${entry}`);
      }
    }

    const extractDir = path.join(stageDir, 'out');
    fs.mkdirSync(extractDir, { recursive: true });
    const extractRes = spawnSync('tar', ['-xzf', archivePath, '-C', extractDir], {
      encoding: 'utf8',
    });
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
    }
    if (process.platform === 'darwin') {
      spawnSync('xattr', ['-cr', extractDir], { stdio: 'ignore' });
    }

    try {
      fs.renameSync(extractDir, installDir);
    } catch (renameErr) {
      if (!isRegularFile(binPath)) {
        throw renameErr;
      }
    }
    return binPath;
  } finally {
    fs.rmSync(stageDir, { recursive: true, force: true });
  }
}

async function resolveBinaryPath() {
  const overridePath = process.env.PLAYRIGHT_BINARY_PATH?.trim();
  if (overridePath) {
    if (!fs.existsSync(overridePath)) {
      throw new Error(`PLAYRIGHT_BINARY_PATH does not exist: ${overridePath}`);
    }
    return overridePath;
  }

  const info = getPlatformInfo();
  const optBin = tryResolveOptionalPkg(info.pkg);
  if (optBin) {
    return optBin;
  }

  const vendorBin = path.join(pkgRoot, '.vendor', `v${version}-${info.target}`, 'bin', 'playright');
  if (isRegularFile(vendorBin)) {
    return vendorBin;
  }

  const sysBin = tryResolveSystemBinary();
  if (sysBin) {
    return sysBin;
  }

  return await ensureVendorBinary(info);
}

async function main() {
  const binPath = await resolveBinaryPath();
  const child = spawn(binPath, process.argv.slice(2), {
    stdio: 'inherit',
    env: {
      ...process.env,
      PLAYRIGHT_TEST_PKG_DIR: process.env.PLAYRIGHT_TEST_PKG_DIR || pkgRoot,
    },
  });

  child.on('error', (err) => {
    console.error(`[playright] Failed launching ${binPath}: ${err.message}`);
    process.exit(1);
  });

  child.on('exit', (code, signal) => {
    if (signal) {
      process.kill(process.pid, signal);
      return;
    }
    process.exit(code ?? 1);
  });
}

main().catch((err) => {
  console.error(`[playright] ${err instanceof Error ? err.message : String(err)}`);
  process.exit(1);
});
