#!/usr/bin/env node
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import zlib from 'node:zlib';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const pkgRoot = path.resolve(__dirname, '..');

function parseArgs(argv) {
  const pkgJson = JSON.parse(fs.readFileSync(path.join(pkgRoot, 'package.json'), 'utf8'));
  const opts = {
    artifactsDir: null,
    outDir: path.resolve(pkgRoot, '..', '..', 'npm-dist'),
    version: String(pkgJson.version || '0.3.9').replace(/^v/, ''),
    requireAll: false,
  };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === '--artifacts-dir' && argv[i + 1]) {
      opts.artifactsDir = path.resolve(argv[++i]);
    } else if (a === '--out-dir' && argv[i + 1]) {
      opts.outDir = path.resolve(argv[++i]);
    } else if (a === '--version' && argv[i + 1]) {
      opts.version = String(argv[++i]).replace(/^v/, '');
    } else if (a === '--require-all') {
      opts.requireAll = true;
    }
  }
  if (!opts.artifactsDir) {
    throw new Error('Missing required --artifacts-dir <dir> flag');
  }
  return opts;
}

const PLATFORMS = [
  {
    name: '@crewkit/playright-darwin-arm64',
    dirName: 'playright-darwin-arm64',
    target: 'aarch64-apple-darwin',
    os: ['darwin'],
    cpu: ['arm64'],
    hasWebkit: true,
  },
  {
    name: '@crewkit/playright-darwin-x64',
    dirName: 'playright-darwin-x64',
    target: 'x86_64-apple-darwin',
    os: ['darwin'],
    cpu: ['x64'],
    hasWebkit: true,
  },
  {
    name: '@crewkit/playright-linux-x64',
    dirName: 'playright-linux-x64',
    target: 'x86_64-unknown-linux-gnu',
    os: ['linux'],
    cpu: ['x64'],
    libc: ['glibc'],
    hasWebkit: false,
  },
  {
    name: '@crewkit/playright-linux-arm64',
    dirName: 'playright-linux-arm64',
    target: 'aarch64-unknown-linux-gnu',
    os: ['linux'],
    cpu: ['arm64'],
    libc: ['glibc'],
    hasWebkit: false,
  },
];

const TAR_BLOCK_SIZE = 512;
const CONTROL_CHAR_RE = /[\x00-\x1f\x7f]/;
const PAX_CRITICAL_KEYS = new Set(['path', 'linkpath', 'size']);

function isZeroBlock(buf, offset) {
  for (let i = 0; i < TAR_BLOCK_SIZE; i++) {
    if (buf[offset + i] !== 0) return false;
  }
  return true;
}

function readCStringField(header, start, length) {
  let end = start;
  const limit = start + length;
  while (end < limit && header[end] !== 0) end++;
  return header.subarray(start, end).toString('utf8');
}

function parseTarOctal(header, start, length, fieldName, tarballPath) {
  const raw = header
    .subarray(start, start + length)
    .toString('ascii')
    .replace(/\0.*$/, '')
    .trim();
  if (!raw) return 0;
  if (!/^[0-7]+$/.test(raw)) {
    throw new Error(`Invalid tar ${fieldName} field in ${tarballPath}: ${JSON.stringify(raw)}`);
  }
  const value = Number.parseInt(raw, 8);
  if (!Number.isSafeInteger(value) || value < 0) {
    throw new Error(`Out-of-range tar ${fieldName} field in ${tarballPath}: ${raw}`);
  }
  return value;
}

function parseTarSize(header, tarballPath) {
  const first = header[124];
  // GNU / POSIX base-256 binary size encoding (high bit set).
  if ((first & 0x80) !== 0) {
    if ((first & 0x40) !== 0) {
      throw new Error(`Negative base-256 tar member size rejected in ${tarballPath}`);
    }
    let val = BigInt(first & 0x7f);
    for (let i = 125; i < 136; i++) {
      val = (val << 8n) | BigInt(header[i]);
    }
    if (val > BigInt(Number.MAX_SAFE_INTEGER)) {
      throw new Error(`Oversized base-256 tar member size rejected in ${tarballPath}`);
    }
    return Number(val);
  }
  return parseTarOctal(header, 124, 12, 'size', tarballPath);
}

function verifyTarChecksum(header, tarballPath) {
  const rawChecksum = header
    .subarray(148, 156)
    .toString('ascii')
    .replace(/\0.*$/, '')
    .trim();
  if (!rawChecksum || !/^[0-7]+$/.test(rawChecksum)) {
    throw new Error(`Invalid tar header checksum field in ${tarballPath}`);
  }
  const expected = Number.parseInt(rawChecksum, 8);
  let unsignedSum = 0;
  for (let i = 0; i < TAR_BLOCK_SIZE; i++) {
    unsignedSum += i >= 148 && i < 156 ? 0x20 : header[i];
  }
  if (unsignedSum !== expected) {
    throw new Error(
      `Invalid tar header checksum in ${tarballPath}: expected ${expected}, got ${unsignedSum}`
    );
  }
}

function parsePaxRecords(payload, tarballPath) {
  const records = new Map();
  let pos = 0;
  while (pos < payload.length) {
    const spaceIdx = payload.indexOf(0x20, pos);
    if (spaceIdx === -1 || spaceIdx === pos) {
      throw new Error(`Malformed PAX header record (missing length delimiter) in ${tarballPath}`);
    }
    const lenStr = payload.subarray(pos, spaceIdx).toString('ascii');
    if (!/^[1-9]\d*$/.test(lenStr)) {
      throw new Error(`Malformed PAX record length in ${tarballPath}: ${JSON.stringify(lenStr)}`);
    }
    const recLen = Number.parseInt(lenStr, 10);
    const recEnd = pos + recLen;
    if (recLen <= spaceIdx - pos + 1 || recEnd > payload.length || payload[recEnd - 1] !== 0x0a) {
      throw new Error(`Truncated or unterminated PAX record in ${tarballPath}`);
    }
    const body = payload.subarray(spaceIdx + 1, recEnd - 1);
    const eqIdx = body.indexOf(0x3d);
    if (eqIdx <= 0) {
      throw new Error(`Malformed PAX key=value record in ${tarballPath}`);
    }
    const keyBuf = body.subarray(0, eqIdx);
    if (keyBuf.includes(0)) {
      throw new Error(`Unsafe NUL byte in PAX header key in ${tarballPath}`);
    }
    const key = keyBuf.toString('utf8');
    if (key.startsWith('GNU.sparse.')) {
      throw new Error(`Unsafe PAX sparse attribute '${key}' rejected in ${tarballPath}`);
    }
    const valBuf = body.subarray(eqIdx + 1);
    // Binary extended attributes (e.g. macOS SCHILY.xattr.com.apple.provenance) may carry raw bytes;
    // security-relevant path/linkpath/size metadata must never contain NUL bytes or duplicates.
    if (PAX_CRITICAL_KEYS.has(key)) {
      if (valBuf.includes(0)) {
        throw new Error(`Unsafe NUL byte in PAX '${key}' header in ${tarballPath}`);
      }
      if (records.has(key)) {
        throw new Error(`Duplicate PAX '${key}' attribute rejected in ${tarballPath}`);
      }
      records.set(key, valBuf.toString('utf8'));
    }
    pos = recEnd;
  }
  return records;
}

function formatTypeFlag(byte) {
  if (byte >= 0x20 && byte <= 0x7e) {
    return `'${String.fromCharCode(byte)}' (0x${byte.toString(16)})`;
  }
  return `0x${byte.toString(16)}`;
}

function assertSafeEntryPath(rawPath, isDirectory, tarballPath) {
  if (CONTROL_CHAR_RE.test(rawPath)) {
    throw new Error(`Unsafe control character in tar entry path in ${tarballPath}`);
  }
  if (rawPath.startsWith('/')) {
    throw new Error(`Unsafe absolute tar entry path rejected in ${tarballPath}: ${rawPath}`);
  }
  const normalized = rawPath.replace(/^(\.\/)+/, '');
  if (normalized.startsWith('/')) {
    throw new Error(`Unsafe absolute tar entry path rejected in ${tarballPath}: ${rawPath}`);
  }
  const segments = normalized.split('/');
  if (segments.includes('..')) {
    throw new Error(`Unsafe tar entry path traversal rejected in ${tarballPath}: ${rawPath}`);
  }
  if (!normalized || normalized === '.') {
    if (!isDirectory) {
      throw new Error(`Unsafe empty/dot regular file path rejected in ${tarballPath}: ${rawPath}`);
    }
  }
}

/**
 * Validates an uncompressed USTAR/PAX/GNU tar buffer directly from 512-byte binary headers
 * without invoking any external `tar` process or parsing human-readable text output.
 * Allows only regular files ('0' / '\0'), directories ('5'), PAX metadata ('x' / 'g'),
 * and GNU longname ('L'). Rejects symlinks, hardlinks, devices, FIFOs, unknown types,
 * NUL/control characters, absolute paths, `..` traversal segments, and truncated archives.
 */
export function validateTarBufferSafe(tarBuf, tarballPath = '<tarball>') {
  if (!Buffer.isBuffer(tarBuf) || tarBuf.length === 0) {
    throw new Error(`Empty tar archive rejected: ${tarballPath}`);
  }
  if (tarBuf.length % TAR_BLOCK_SIZE !== 0) {
    throw new Error(
      `Truncated or misaligned tar archive in ${tarballPath} (${tarBuf.length} bytes)`
    );
  }

  let offset = 0;
  let sawEntry = false;
  let sawEndOfArchive = false;
  let sawPaxLocal = false;
  let nextPaxPath = null;
  let nextPaxSize = null;
  let nextGnuLongName = null;

  while (offset < tarBuf.length) {
    if (isZeroBlock(tarBuf, offset)) {
      // Standard tar terminates with two 512-byte zero blocks (plus optional zero padding).
      // Reject any non-zero trailing data after an EOF marker to prevent archive smuggling.
      for (let tail = offset + TAR_BLOCK_SIZE; tail < tarBuf.length; tail += TAR_BLOCK_SIZE) {
        if (!isZeroBlock(tarBuf, tail)) {
          throw new Error(`Unexpected non-zero tar block after EOF marker in ${tarballPath}`);
        }
      }
      sawEndOfArchive = true;
      break;
    }

    const header = tarBuf.subarray(offset, offset + TAR_BLOCK_SIZE);
    verifyTarChecksum(header, tarballPath);

    const headerSize = parseTarSize(header, tarballPath);
    const typeflag = header[156];

    const isPaxLocal = typeflag === 0x78; // 'x'
    const isPaxGlobal = typeflag === 0x67; // 'g'
    const isGnuLongName = typeflag === 0x4c; // 'L'
    const isRegularFile = typeflag === 0x30 || typeflag === 0x00; // '0' or '\0'
    const isDirectory = typeflag === 0x35; // '5'

    if (!isPaxLocal && !isPaxGlobal && !isGnuLongName && !isRegularFile && !isDirectory) {
      throw new Error(
        `Unsafe tar member type ${formatTypeFlag(typeflag)} rejected in ${tarballPath}`
      );
    }

    if (isDirectory && (headerSize !== 0 || (nextPaxSize !== null && nextPaxSize !== 0))) {
      throw new Error(
        `Unsafe non-zero size on tar directory entry rejected in ${tarballPath}`
      );
    }
    if (
      (isRegularFile || isDirectory) &&
      nextPaxSize !== null &&
      headerSize !== 0 &&
      nextPaxSize !== headerSize
    ) {
      throw new Error(
        `Mismatched PAX size (${nextPaxSize}) and USTAR header size (${headerSize}) rejected in ${tarballPath}`
      );
    }

    const effectiveSize =
      !isPaxLocal && !isPaxGlobal && !isGnuLongName
        ? (nextPaxSize ?? headerSize)
        : headerSize;
    const dataStart = offset + TAR_BLOCK_SIZE;
    const paddedSize = Math.ceil(effectiveSize / TAR_BLOCK_SIZE) * TAR_BLOCK_SIZE;
    const nextOffset = dataStart + paddedSize;
    if (nextOffset > tarBuf.length) {
      throw new Error(`Truncated tar member data in ${tarballPath}`);
    }

    if (isPaxLocal || isPaxGlobal) {
      if (isPaxGlobal && (sawPaxLocal || nextGnuLongName !== null)) {
        throw new Error(
          `Unexpected PAX global header after pending extended header in ${tarballPath}`
        );
      }
      if (isPaxLocal && sawPaxLocal) {
        throw new Error(
          `Multiple consecutive PAX extended headers rejected in ${tarballPath}`
        );
      }
      const records = parsePaxRecords(
        tarBuf.subarray(dataStart, dataStart + effectiveSize),
        tarballPath
      );
      if (records.has('linkpath')) {
        throw new Error(`Unsafe PAX linkpath attribute rejected in ${tarballPath}`);
      }
      if (isPaxGlobal) {
        if (records.has('path')) {
          throw new Error(`Unsafe PAX global 'path' attribute rejected in ${tarballPath}`);
        }
        if (records.has('size')) {
          throw new Error(`Unsafe PAX global 'size' attribute rejected in ${tarballPath}`);
        }
        offset = nextOffset;
        continue;
      }
      sawPaxLocal = true;
      if (records.has('size')) {
        const rawSize = records.get('size');
        if (!/^(?:0|[1-9]\d*)$/.test(rawSize)) {
          throw new Error(`Invalid PAX size attribute in ${tarballPath}: ${rawSize}`);
        }
        const parsedSize = Number(rawSize);
        if (!Number.isSafeInteger(parsedSize) || parsedSize < 0) {
          throw new Error(`Out-of-range PAX size attribute in ${tarballPath}: ${rawSize}`);
        }
        nextPaxSize = parsedSize;
      }
      if (records.has('path')) {
        const rawPath = records.get('path');
        if (rawPath.length === 0) {
          throw new Error(`Unsafe empty PAX 'path' attribute rejected in ${tarballPath}`);
        }
        nextPaxPath = rawPath;
      }
      offset = nextOffset;
      continue;
    }

    if (isGnuLongName) {
      if (nextGnuLongName !== null) {
        throw new Error(`Duplicate GNU longname header rejected in ${tarballPath}`);
      }
      const rawLong = tarBuf.subarray(dataStart, dataStart + effectiveSize);
      // GNU tar terminates longname data with a trailing NUL byte (and optional padding NULs).
      let trimmedEnd = rawLong.length;
      while (trimmedEnd > 0 && rawLong[trimmedEnd - 1] === 0) {
        trimmedEnd--;
      }
      const nameSlice = rawLong.subarray(0, trimmedEnd);
      if (nameSlice.length === 0) {
        throw new Error(`Unsafe empty GNU longname in ${tarballPath}`);
      }
      if (nameSlice.includes(0)) {
        throw new Error(`Unsafe embedded NUL in GNU longname in ${tarballPath}`);
      }
      nextGnuLongName = nameSlice.toString('utf8');
      offset = nextOffset;
      continue;
    }

    if (nextPaxPath !== null && nextGnuLongName !== null) {
      throw new Error(
        `Ambiguous tar entry combining PAX 'x' path and GNU 'L' longname rejected in ${tarballPath}`
      );
    }
    if (nextPaxSize !== null && nextGnuLongName !== null) {
      throw new Error(
        `Ambiguous tar entry combining PAX 'x' size and GNU 'L' longname rejected in ${tarballPath}`
      );
    }

    const linkname = readCStringField(header, 157, 100);
    if (linkname.length > 0) {
      throw new Error(
        `Unsafe non-empty linkname field on tar entry rejected in ${tarballPath}: ${linkname}`
      );
    }

    const ustarName = readCStringField(header, 0, 100);
    const magic = header.subarray(257, 263).toString('ascii');
    // Only POSIX USTAR ('ustar\0') uses bytes 345..500 as a path prefix; OldGNU ('ustar ')
    // stores atime/ctime/sparse metadata there and tar ignores it as a path prefix.
    const ustarPrefix = magic === 'ustar\0' ? readCStringField(header, 345, 155) : '';
    const ustarPath = ustarPrefix ? `${ustarPrefix}/${ustarName}` : ustarName;

    // Legacy V7/BSD/GNU tar treats a regular-file header ('0'/'\0') whose path ends with '/'
    // as a directory with 0 data blocks; reject non-zero size to prevent header smuggling.
    const hasTrailingSlash =
      (nextPaxPath?.endsWith('/') ?? false) ||
      (nextGnuLongName?.endsWith('/') ?? false) ||
      ustarName.endsWith('/') ||
      ustarPath.endsWith('/');
    if (hasTrailingSlash && (headerSize !== 0 || (nextPaxSize !== null && nextPaxSize !== 0))) {
      throw new Error(
        `Unsafe non-zero size on trailing-slash tar entry rejected in ${tarballPath}`
      );
    }

    const effectivePath = nextPaxPath ?? nextGnuLongName ?? ustarPath;
    assertSafeEntryPath(effectivePath, isDirectory, tarballPath);

    // Validate every non-null path candidate independently so no tar implementation
    // (POSIX USTAR, OldGNU, GNU longname, or PAX) can resolve an unsafe fallback path.
    if (nextPaxPath !== null) {
      assertSafeEntryPath(nextPaxPath, isDirectory, tarballPath);
    }
    if (nextGnuLongName !== null) {
      assertSafeEntryPath(nextGnuLongName, isDirectory, tarballPath);
    }
    if (ustarName.length > 0 || (nextPaxPath === null && nextGnuLongName === null)) {
      assertSafeEntryPath(ustarName, isDirectory, tarballPath);
    }
    if (ustarPath.length > 0 && ustarPath !== ustarName) {
      assertSafeEntryPath(ustarPath, isDirectory, tarballPath);
    }

    sawPaxLocal = false;
    nextPaxPath = null;
    nextPaxSize = null;
    nextGnuLongName = null;
    sawEntry = true;
    offset = nextOffset;
  }

  if (sawPaxLocal || nextPaxPath !== null || nextPaxSize !== null || nextGnuLongName !== null) {
    throw new Error(`Truncated tar archive (dangling extended header) in ${tarballPath}`);
  }
  if (!sawEntry) {
    throw new Error(`Empty tar archive (no file or directory entries) in ${tarballPath}`);
  }
  if (!sawEndOfArchive) {
    throw new Error(`Truncated tar archive (missing EOF zero block) in ${tarballPath}`);
  }
}

export function validateTarArchiveSafe(tarballPath) {
  let tarBuf;
  try {
    tarBuf = zlib.gunzipSync(fs.readFileSync(tarballPath));
  } catch (err) {
    throw new Error(`Failed to gunzip ${tarballPath}: ${err.message}`);
  }
  validateTarBufferSafe(tarBuf, tarballPath);
}

function isRegularFile(filePath) {
  try {
    const st = fs.lstatSync(filePath);
    return st.isFile() && !st.isSymbolicLink();
  } catch {
    return false;
  }
}

function npmPackDir(dir, outDir) {
  const res = spawnSync('npm', ['pack', '--pack-destination', outDir, '--json'], {
    cwd: dir,
    encoding: 'utf8',
  });
  if (res.status !== 0) {
    throw new Error(`npm pack failed in ${dir}:\n${res.stdout}\n${res.stderr}`);
  }
  const parsed = JSON.parse(res.stdout.trim());
  const item = Array.isArray(parsed) ? parsed[0] : parsed;
  if (!item?.filename) {
    throw new Error(`npm pack JSON missing filename in ${dir}: ${res.stdout}`);
  }
  return path.join(outDir, item.filename);
}

function main() {
  const opts = parseArgs(process.argv.slice(2));
  fs.mkdirSync(opts.outDir, { recursive: true });
  const stageRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'playright-npm-pack-'));
  const packedFiles = [];

  try {
    const optionalDeps = {};
    for (const p of PLATFORMS) {
      const tarball = path.join(opts.artifactsDir, `playright-${p.target}.tar.gz`);
      if (!fs.existsSync(tarball)) {
        if (opts.requireAll) {
          throw new Error(`Missing required platform release tarball: ${tarball}`);
        }
        continue;
      }

      validateTarArchiveSafe(tarball);

      const pkgStage = path.join(stageRoot, p.dirName);
      const extractDir = path.join(stageRoot, `extract-${p.dirName}`);
      fs.mkdirSync(pkgStage, { recursive: true });
      fs.mkdirSync(extractDir, { recursive: true });

      const untar = spawnSync(
        'tar',
        ['-xzf', tarball, '-C', extractDir, '--no-same-owner', '--no-same-permissions'],
        { encoding: 'utf8' }
      );
      if (untar.status !== 0) {
        throw new Error(`tar extract failed for ${tarball}: ${untar.stderr}`);
      }

      const binDest = path.join(pkgStage, 'bin');
      fs.mkdirSync(binDest, { recursive: true });
      const playrightSrc = path.join(extractDir, 'bin', 'playright');
      if (!isRegularFile(playrightSrc)) {
        throw new Error(`Tarball ${tarball} missing regular file bin/playright`);
      }
      const playrightDst = path.join(binDest, 'playright');
      fs.copyFileSync(playrightSrc, playrightDst);
      fs.chmodSync(playrightDst, 0o755);

      if (p.hasWebkit) {
        const wkSrc = path.join(extractDir, 'bin', 'playright-webkit');
        if (!isRegularFile(wkSrc)) {
          throw new Error(`macOS tarball ${tarball} missing regular file bin/playright-webkit`);
        }
        const wkDst = path.join(binDest, 'playright-webkit');
        fs.copyFileSync(wkSrc, wkDst);
        fs.chmodSync(wkDst, 0o755);
      }

      const repoRoot = path.resolve(pkgRoot, '..', '..');
      const rootLicense = path.join(repoRoot, 'LICENSE');
      const platFiles = ['bin'];
      if (fs.existsSync(rootLicense)) {
        fs.copyFileSync(rootLicense, path.join(pkgStage, 'LICENSE'));
        platFiles.push('LICENSE');
      }

      fs.writeFileSync(
        path.join(pkgStage, 'package.json'),
        JSON.stringify(
          {
            name: p.name,
            version: opts.version,
            description: `Native PlayRight binary package for ${p.target}`,
            license: 'MIT',
            publishConfig: {
              access: 'public',
            },
            repository: {
              type: 'git',
              url: 'git+https://github.com/karibew/Playright.git',
            },
            os: p.os,
            cpu: p.cpu,
            ...(p.libc ? { libc: p.libc } : {}),
            files: platFiles,
          },
          null,
          2
        ) + '\n',
        'utf8'
      );

      optionalDeps[p.name] = opts.version;
      const tgzPath = npmPackDir(pkgStage, opts.outDir);
      packedFiles.push(tgzPath);
    }

    const repoRoot = path.resolve(pkgRoot, '..', '..');
    const testStage = path.join(stageRoot, 'playright-main');
    fs.mkdirSync(testStage, { recursive: true });
    for (const sub of ['bin', 'dist', 'src']) {
      fs.cpSync(path.join(pkgRoot, sub), path.join(testStage, sub), { recursive: true });
    }
    for (const extraFile of ['test.js', 'test.d.ts', 'reporter.js', 'reporter.d.ts']) {
      const p = path.join(pkgRoot, extraFile);
      if (fs.existsSync(p)) {
        fs.copyFileSync(p, path.join(testStage, extraFile));
      }
    }
    for (const rootDoc of ['README.md', 'LICENSE']) {
      const p = path.join(repoRoot, rootDoc);
      if (fs.existsSync(p)) {
        fs.copyFileSync(p, path.join(testStage, rootDoc));
      }
    }
    const basePkg = JSON.parse(fs.readFileSync(path.join(pkgRoot, 'package.json'), 'utf8'));
    basePkg.version = opts.version;
    basePkg.publishConfig = basePkg.publishConfig || { access: 'public' };
    basePkg.optionalDependencies = optionalDeps;
    fs.writeFileSync(
      path.join(testStage, 'package.json'),
      JSON.stringify(basePkg, null, 2) + '\n',
      'utf8'
    );

    const testTgz = npmPackDir(testStage, opts.outDir);
    packedFiles.push(testTgz);

    const manifest = {
      version: opts.version,
      packages: packedFiles.map((f) => path.basename(f)),
    };
    fs.writeFileSync(
      path.join(opts.outDir, 'manifest.json'),
      JSON.stringify(manifest, null, 2) + '\n',
      'utf8'
    );
    console.log(JSON.stringify(manifest, null, 2));
  } finally {
    fs.rmSync(stageRoot, { recursive: true, force: true });
  }
}

function isDirectExecution() {
  if (!process.argv[1]) return false;
  try {
    return (
      pathToFileURL(fs.realpathSync(process.argv[1])).href ===
      pathToFileURL(fs.realpathSync(fileURLToPath(import.meta.url))).href
    );
  } catch {
    return pathToFileURL(path.resolve(process.argv[1])).href === import.meta.url;
  }
}

if (isDirectExecution()) {
  main();
}
