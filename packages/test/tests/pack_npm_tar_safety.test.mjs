import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { describe, test } from 'node:test';
import zlib from 'node:zlib';

import { validateTarArchiveSafe, validateTarBufferSafe } from '../scripts/pack-npm.mjs';

const BLOCK = 512;

function writeOctal(buf, offset, length, value) {
  const str = value.toString(8).padStart(length - 1, '0');
  buf.write(str, offset, length - 1, 'ascii');
  buf[offset + length - 1] = 0;
}

function makeTarHeader({
  name = '',
  mode = 0o644,
  uid = 0,
  gid = 0,
  size = 0,
  mtime = 1_700_000_000,
  typeflag = '0',
  linkname = '',
  uname = 'root',
  gname = 'wheel',
  prefix = '',
  magic = 'ustar\0',
  version = '00',
}) {
  const header = Buffer.alloc(BLOCK, 0);
  header.write(name, 0, 100, 'utf8');
  writeOctal(header, 100, 8, mode);
  writeOctal(header, 108, 8, uid);
  writeOctal(header, 116, 8, gid);
  writeOctal(header, 124, 12, size);
  writeOctal(header, 136, 12, mtime);
  header.fill(0x20, 148, 156);
  header[156] = typeof typeflag === 'number' ? typeflag : typeflag.charCodeAt(0);
  header.write(linkname, 157, 100, 'utf8');
  header.write(magic, 257, 6, 'ascii');
  header.write(version, 263, 2, 'ascii');
  header.write(uname, 265, 32, 'utf8');
  header.write(gname, 297, 32, 'utf8');
  header.write(prefix, 345, 155, 'utf8');

  let sum = 0;
  for (let i = 0; i < BLOCK; i++) sum += header[i];
  const sumStr = sum.toString(8).padStart(6, '0');
  header.write(sumStr, 148, 6, 'ascii');
  header[154] = 0;
  header[155] = 0x20;
  return header;
}

function padData(data) {
  const buf = Buffer.isBuffer(data) ? data : Buffer.from(data, 'utf8');
  const rem = buf.length % BLOCK;
  if (rem === 0) return buf;
  return Buffer.concat([buf, Buffer.alloc(BLOCK - rem, 0)]);
}

function buildTar(entries, { eofBlocks = 2 } = {}) {
  const chunks = [];
  for (const entry of entries) {
    const data = entry.data ? (Buffer.isBuffer(entry.data) ? entry.data : Buffer.from(entry.data, 'utf8')) : Buffer.alloc(0);
    const header = makeTarHeader({
      ...entry,
      size: entry.size ?? data.length,
    });
    chunks.push(header);
    if (data.length > 0) {
      chunks.push(padData(data));
    }
  }
  if (eofBlocks > 0) {
    chunks.push(Buffer.alloc(BLOCK * eofBlocks, 0));
  }
  return Buffer.concat(chunks);
}

function makeRawPaxPayload(pairs) {
  const parts = [];
  for (const [k, v] of pairs) {
    const body = Buffer.from(` ${k}=${v}\n`, 'utf8');
    let len = body.length + 1;
    while (String(len).length + body.length !== len) {
      len = String(len).length + body.length;
    }
    parts.push(Buffer.from(String(len), 'ascii'), body);
  }
  return Buffer.concat(parts);
}

function makePaxPayload(recordMap) {
  return makeRawPaxPayload(Object.entries(recordMap));
}

function withGzipTarball(tarBuf, fn) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-tar-safety-'));
  const tgz = path.join(dir, 'test.tar.gz');
  try {
    fs.writeFileSync(tgz, zlib.gzipSync(tarBuf));
    return fn(tgz);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

describe('pack-npm validateTarArchiveSafe (direct binary USTAR/PAX/GNU parser)', () => {
  test('accepts normal tarballs with directories, regular files, spaces in paths, USTAR prefix, PAX and GNU longnames', () => {
    const paxLongPath = `sdk/test/${'nested-dir/'.repeat(12)}file with spaces.mjs`;
    const paxData = makePaxPayload({ path: paxLongPath });
    const gnuLongPath = `skills/${'deep-segment/'.repeat(10)}SKILL with spaces.md`;
    const gnuData = Buffer.concat([Buffer.from(gnuLongPath, 'utf8'), Buffer.from([0])]);

    const tarBuf = buildTar([
      { name: './', typeflag: '5', mode: 0o755 },
      { name: './bin/', typeflag: '5', mode: 0o755 },
      {
        name: './bin/playright',
        typeflag: '0',
        mode: 0o755,
        uname: 'user with spaces',
        gname: 'Domain Users 2025',
        data: '#!/bin/sh\necho ok\n',
      },
      {
        name: 'my file with spaces.txt',
        prefix: 'sdk/test/sub dir',
        typeflag: 0, // legacy NUL regular-file typeflag
        data: 'hello',
      },
      { name: 'PaxHeader/longfile', typeflag: 'x', data: paxData },
      { name: 'sdk/test/truncated.mjs', typeflag: '0', data: 'export const x = 1;\n' },
      { name: '././@LongLink', typeflag: 'L', data: gnuData },
      { name: 'skills/truncated.md', typeflag: '0', data: '# Skill\n' },
    ]);

    withGzipTarball(tarBuf, (tgz) => {
      assert.doesNotThrow(() => validateTarArchiveSafe(tgz));
    });
  });

  test('rejects crafted BSD and GNU gname spoofing with absolute or ../ paths', () => {
    const spoofs = [
      { uname: 'u', gname: 'g 0 Jan 1 2025', name: '/tmp/playright_tar_bypass_poc' },
      { uname: 'u', gname: 'g 0 Jan 1 2025', name: '../escaped_from_extract_dir' },
      { uname: 'u', gname: 'g 0 2025-01-01 00:00', name: '/tmp/playright_tar_bypass_poc' },
      { uname: 'u', gname: 'g 0 2025-01-01 00:00', name: '../escaped_from_extract_dir' },
      { uname: 'u', gname: 'g 0 2025-01-01 00:00', name: './../escaped_from_extract_dir' },
      { uname: 'u', gname: 'g 0 Jan 1 2025', name: './/etc/passwd' },
    ];

    for (const s of spoofs) {
      const tarBuf = buildTar([{ ...s, typeflag: '0', data: 'pwned' }]);
      withGzipTarball(tarBuf, (tgz) => {
        assert.throws(
          () => validateTarArchiveSafe(tgz),
          /Unsafe (absolute tar entry path|tar entry path traversal)/,
          `Expected crafted gname spoof to be rejected: ${JSON.stringify(s)}`
        );
      });
    }
  });

  test('rejects symlinks, hardlinks, FIFOs, devices, GNU longlink, and unknown types', () => {
    const unsafeTypes = [
      { label: 'hardlink', typeflag: '1', linkname: 'bin/playright' },
      { label: 'symlink', typeflag: '2', linkname: '/etc/passwd' },
      { label: 'char device', typeflag: '3' },
      { label: 'block device', typeflag: '4' },
      { label: 'FIFO', typeflag: '6' },
      { label: 'GNU longlink', typeflag: 'K', data: '/etc/passwd\0' },
      { label: 'unknown typeflag', typeflag: 'Z' },
    ];

    for (const u of unsafeTypes) {
      const tarBuf = buildTar([
        { name: 'bin/evil', typeflag: u.typeflag, linkname: u.linkname ?? '', data: u.data },
      ]);
      withGzipTarball(tarBuf, (tgz) => {
        assert.throws(
          () => validateTarArchiveSafe(tgz),
          /Unsafe tar member type/,
          `Expected ${u.label} to be rejected`
        );
      });
    }
  });

  test('rejects absolute paths, .. traversal, and control chars in USTAR, PAX, and GNU longname headers', () => {
    const badPaths = [
      '/abs/path',
      './/abs/path',
      '../escape',
      './../escape',
      'bin/../../escape',
      'bin/evil\nnewline',
      'bin/evil\rreturn',
      'bin/evil\x1besc',
    ];

    for (const badPath of badPaths) {
      const ustarTar = buildTar([{ name: badPath, typeflag: '0', data: 'x' }]);
      assert.throws(() => validateTarBufferSafe(ustarTar), /Unsafe/, `USTAR path ${JSON.stringify(badPath)}`);

      const paxTar = buildTar([
        { name: 'PaxHeader/p', typeflag: 'x', data: makePaxPayload({ path: badPath }) },
        { name: 'bin/safe', typeflag: '0', data: 'x' },
      ]);
      assert.throws(() => validateTarBufferSafe(paxTar), /Unsafe/, `PAX path ${JSON.stringify(badPath)}`);

      const gnuTar = buildTar([
        { name: '././@LongLink', typeflag: 'L', data: Buffer.concat([Buffer.from(badPath, 'utf8'), Buffer.from([0])]) },
        { name: 'bin/safe', typeflag: '0', data: 'x' },
      ]);
      assert.throws(() => validateTarBufferSafe(gnuTar), /Unsafe/, `GNU longname ${JSON.stringify(badPath)}`);
    }

    // Embedded NUL inside GNU longname payload
    const nulGnu = buildTar([
      { name: '././@LongLink', typeflag: 'L', data: Buffer.from('bin/ok\0../bad\0', 'utf8') },
      { name: 'bin/safe', typeflag: '0', data: 'x' },
    ]);
    assert.throws(() => validateTarBufferSafe(nulGnu), /Unsafe embedded NUL/);

    // PAX linkpath attribute rejected even on regular file
    const paxLink = buildTar([
      { name: 'PaxHeader/l', typeflag: 'x', data: makePaxPayload({ path: 'bin/ok', linkpath: '/etc/passwd' }) },
      { name: 'bin/ok', typeflag: '0', data: 'x' },
    ]);
    assert.throws(() => validateTarBufferSafe(paxLink), /Unsafe PAX linkpath/);
  });

  test('rejects truncated, misaligned, empty, corrupt-checksum, and EOF-smuggled archives', () => {
    const valid = buildTar([{ name: 'bin/playright', typeflag: '0', data: 'hello world' }]);

    // Misaligned / truncated bytes
    assert.throws(() => validateTarBufferSafe(valid.subarray(0, valid.length - 17)), /Truncated or misaligned/);

    // Missing EOF zero block
    const noEof = buildTar([{ name: 'bin/playright', typeflag: '0', data: 'hello' }], { eofBlocks: 0 });
    assert.throws(() => validateTarBufferSafe(noEof), /missing EOF zero block/);

    // Truncated member data
    const truncData = buildTar([{ name: 'bin/playright', typeflag: '0', size: 4096, data: 'short' }], { eofBlocks: 0 });
    assert.throws(() => validateTarBufferSafe(truncData), /Truncated tar member data/);

    // Empty archive (only zero blocks)
    assert.throws(() => validateTarBufferSafe(Buffer.alloc(BLOCK * 2, 0)), /Empty tar archive/);

    // Corrupt checksum
    const badCsum = Buffer.from(valid);
    badCsum[0] ^= 0xff;
    assert.throws(() => validateTarBufferSafe(badCsum), /Invalid tar header checksum/);

    // Trailing smuggled entry after EOF zero block
    const smuggled = Buffer.concat([valid, makeTarHeader({ name: '/etc/pwn', typeflag: '0', size: 0 })]);
    assert.throws(() => validateTarBufferSafe(smuggled), /non-zero tar block after EOF/);
  });

  test('rejects PAX global (g) path/size/linkpath and GNU.sparse.* smuggling (#164 bypasses 1 & 2)', () => {
    // Bypass #1: PAX 'g' size=512 + decoy regular file (headerSize=0) + smuggled 512B symlink header
    const smuggledSymlink = makeTarHeader({
      name: 'bin/pwn',
      typeflag: '2',
      linkname: '/etc/passwd',
      size: 0,
    });
    const paxGlobalSizeSmuggle = Buffer.concat([
      makeTarHeader({ name: 'pax_global_header', typeflag: 'g', size: makePaxPayload({ size: '512' }).length }),
      padData(makePaxPayload({ size: '512' })),
      makeTarHeader({ name: 'bin/decoy', typeflag: '0', size: 0 }),
      smuggledSymlink,
      Buffer.alloc(BLOCK * 2, 0),
    ]);
    withGzipTarball(paxGlobalSizeSmuggle, (tgz) => {
      assert.throws(() => validateTarArchiveSafe(tgz), /Unsafe PAX global 'size'/);
    });

    // Bypass #2: PAX 'g' path=bin/safe + USTAR ../evil fallback
    const paxGlobalPathBypass = buildTar([
      { name: 'pax_global_header', typeflag: 'g', data: makePaxPayload({ path: 'bin/safe' }) },
      { name: '../evil', typeflag: '0', data: 'pwned' },
    ]);
    withGzipTarball(paxGlobalPathBypass, (tgz) => {
      assert.throws(() => validateTarArchiveSafe(tgz), /Unsafe PAX global 'path'/);
    });

    // PAX 'g' with linkpath rejected
    const paxGlobalLinkpath = buildTar([
      { name: 'pax_global_header', typeflag: 'g', data: makePaxPayload({ linkpath: '/etc/passwd' }) },
      { name: 'bin/safe', typeflag: '0', data: 'ok' },
    ]);
    assert.throws(() => validateTarBufferSafe(paxGlobalLinkpath), /Unsafe PAX linkpath/);

    // GNU.sparse.* rejected in both PAX 'g' and PAX 'x'
    for (const typeflag of ['g', 'x']) {
      const sparseTar = buildTar([
        {
          name: 'PaxHeader/sparse',
          typeflag,
          data: makePaxPayload({ 'GNU.sparse.major': '1', 'GNU.sparse.name': '../evil' }),
        },
        { name: 'bin/safe', typeflag: '0', data: 'ok' },
      ]);
      assert.throws(() => validateTarBufferSafe(sparseTar), /Unsafe PAX sparse/);
    }

    // Benign PAX 'g' metadata (e.g. git archive comment / mtime) remains allowed
    const benignGlobal = buildTar([
      { name: 'pax_global_header', typeflag: 'g', data: makePaxPayload({ comment: 'abc123', mtime: '1700000000' }) },
      { name: 'bin/playright', typeflag: '0', data: 'ok' },
    ]);
    assert.doesNotThrow(() => validateTarBufferSafe(benignGlobal));
  });

  test('rejects OldGNU magic="ustar " prefix spoofing, POSIX USTAR unsafe raw name, and non-empty linkname (#164 bypass 3)', () => {
    // Bypass #3: OldGNU magic="ustar " ignores bytes 345..500 as prefix; real tar extracts "/tmp/pwn"
    const oldGnuSpoof = buildTar([
      {
        name: '/tmp/pwn',
        prefix: 'safe',
        magic: 'ustar ',
        version: ' \0',
        typeflag: '0',
        data: 'pwned',
      },
    ]);
    withGzipTarball(oldGnuSpoof, (tgz) => {
      assert.throws(() => validateTarArchiveSafe(tgz), /Unsafe absolute tar entry path/);
    });

    // POSIX USTAR magic="ustar\0" with safe prefix + absolute or traversing raw name must also fail
    const posixAbsName = buildTar([
      { name: '/tmp/pwn', prefix: 'safe', magic: 'ustar\0', version: '00', typeflag: '0', data: 'pwned' },
    ]);
    assert.throws(() => validateTarBufferSafe(posixAbsName), /Unsafe absolute tar entry path/);

    const posixRelTraversalName = buildTar([
      { name: '../evil', prefix: 'safe', magic: 'ustar\0', version: '00', typeflag: '0', data: 'pwned' },
    ]);
    assert.throws(() => validateTarBufferSafe(posixRelTraversalName), /Unsafe tar entry path traversal/);

    // Non-empty linkname field rejected on regular files ('0', '\0') and directories ('5')
    for (const typeflag of ['0', 0, '5']) {
      const linknameTar = buildTar([
        { name: 'bin/safe', typeflag, linkname: '/etc/passwd', data: typeflag === '5' ? '' : 'ok' },
      ]);
      assert.throws(() => validateTarBufferSafe(linknameTar), /Unsafe non-empty linkname/);
    }
  });

  test('rejects combined GNU L + PAX x path headers and unsafe fallback candidates (#164 bypass 4)', () => {
    // Bypass #4: GNU 'L' ("../evil") + PAX 'x' ("bin/safe") before regular file
    const gnuThenPax = buildTar([
      { name: '././@LongLink', typeflag: 'L', data: Buffer.from('../evil\0', 'utf8') },
      { name: 'PaxHeader/p', typeflag: 'x', data: makePaxPayload({ path: 'bin/safe' }) },
      { name: 'bin/safe', typeflag: '0', data: 'pwned' },
    ]);
    withGzipTarball(gnuThenPax, (tgz) => {
      assert.throws(() => validateTarArchiveSafe(tgz), /combining PAX 'x' path and GNU 'L' longname/);
    });

    // Reverse order: PAX 'x' ("bin/safe") + GNU 'L' ("../evil")
    const paxThenGnu = buildTar([
      { name: 'PaxHeader/p', typeflag: 'x', data: makePaxPayload({ path: 'bin/safe' }) },
      { name: '././@LongLink', typeflag: 'L', data: Buffer.from('../evil\0', 'utf8') },
      { name: 'bin/safe', typeflag: '0', data: 'pwned' },
    ]);
    assert.throws(() => validateTarBufferSafe(paxThenGnu), /combining PAX 'x' path and GNU 'L' longname/);

    // Combining PAX 'x' path + GNU 'L' rejected even if both paths look safe
    const bothSafe = buildTar([
      { name: '././@LongLink', typeflag: 'L', data: Buffer.from('bin/a\0', 'utf8') },
      { name: 'PaxHeader/p', typeflag: 'x', data: makePaxPayload({ path: 'bin/b' }) },
      { name: 'bin/c', typeflag: '0', data: 'ok' },
    ]);
    assert.throws(() => validateTarBufferSafe(bothSafe), /combining PAX 'x' path and GNU 'L' longname/);

    // Duplicate GNU 'L' headers before one entry rejected
    const dupGnuL = buildTar([
      { name: '././@LongLink', typeflag: 'L', data: Buffer.from('../evil\0', 'utf8') },
      { name: '././@LongLink', typeflag: 'L', data: Buffer.from('bin/safe\0', 'utf8') },
      { name: 'bin/safe', typeflag: '0', data: 'pwned' },
    ]);
    assert.throws(() => validateTarBufferSafe(dupGnuL), /Duplicate GNU longname/);

    // PAX 'x' safe path cannot mask an unsafe USTAR fallback name or prefix/name combo
    const paxSafeUstarEvil = buildTar([
      { name: 'PaxHeader/p', typeflag: 'x', data: makePaxPayload({ path: 'bin/safe' }) },
      { name: '/tmp/pwn', prefix: 'safe', magic: 'ustar\0', typeflag: '0', data: 'pwned' },
    ]);
    assert.throws(() => validateTarBufferSafe(paxSafeUstarEvil), /Unsafe absolute tar entry path/);
  });

  test('rejects duplicate PAX keys, PAX x size mismatches, and non-zero directory sizes', () => {
    // Duplicate path, size, and linkpath inside a single PAX 'x' block
    const dupPathSingle = buildTar([
      {
        name: 'PaxHeader/dup',
        typeflag: 'x',
        data: makeRawPaxPayload([
          ['path', '../evil'],
          ['path', 'bin/safe'],
        ]),
      },
      { name: 'bin/safe', typeflag: '0', data: 'pwned' },
    ]);
    assert.throws(() => validateTarBufferSafe(dupPathSingle), /Duplicate PAX 'path'/);

    const dupSizeSingle = buildTar([
      {
        name: 'PaxHeader/dup',
        typeflag: 'x',
        data: makeRawPaxPayload([
          ['size', '512'],
          ['size', '2'],
        ]),
      },
      { name: 'bin/safe', typeflag: '0', data: 'ok' },
    ]);
    assert.throws(() => validateTarBufferSafe(dupSizeSingle), /Duplicate PAX 'size'/);

    const dupLinkpathSingle = buildTar([
      {
        name: 'PaxHeader/dup',
        typeflag: 'x',
        data: makeRawPaxPayload([
          ['linkpath', 'a'],
          ['linkpath', 'b'],
        ]),
      },
      { name: 'bin/safe', typeflag: '0', data: 'ok' },
    ]);
    assert.throws(() => validateTarBufferSafe(dupLinkpathSingle), /Duplicate PAX 'linkpath'/);

    // Multiple consecutive PAX 'x' headers before one entry (duplicate keys OR non-overlapping size+mtime symlink smuggling)
    const dupPathMulti = buildTar([
      { name: 'PaxHeader/p1', typeflag: 'x', data: makePaxPayload({ path: '../evil' }) },
      { name: 'PaxHeader/p2', typeflag: 'x', data: makePaxPayload({ path: 'bin/safe' }) },
      { name: 'bin/safe', typeflag: '0', data: 'pwned' },
    ]);
    assert.throws(() => validateTarBufferSafe(dupPathMulti), /Multiple consecutive PAX extended headers/);

    const dupSizeMulti = buildTar([
      { name: 'PaxHeader/s1', typeflag: 'x', data: makePaxPayload({ size: '2' }) },
      { name: 'PaxHeader/s2', typeflag: 'x', data: makePaxPayload({ size: '2' }) },
      { name: 'bin/safe', typeflag: '0', data: 'ok' },
    ]);
    assert.throws(() => validateTarBufferSafe(dupSizeMulti), /Multiple consecutive PAX extended headers/);

    const doublePaxSizeDropSmuggle = Buffer.concat([
      makeTarHeader({ name: 'PaxHeader/s1', typeflag: 'x', size: makePaxPayload({ size: '512' }).length }),
      padData(makePaxPayload({ size: '512' })),
      makeTarHeader({ name: 'PaxHeader/s2', typeflag: 'x', size: makePaxPayload({ mtime: '1700000000' }).length }),
      padData(makePaxPayload({ mtime: '1700000000' })),
      makeTarHeader({ name: 'bin/decoy', typeflag: '0', size: 0 }),
      makeTarHeader({ name: 'bin/pwn', typeflag: '2', linkname: '/etc/passwd', size: 0 }),
      Buffer.alloc(BLOCK * 2, 0),
    ]);
    assert.throws(() => validateTarBufferSafe(doublePaxSizeDropSmuggle), /Multiple consecutive PAX extended headers/);

    // PAX 'x' size mismatch when USTAR headerSize is non-zero
    const sizeMismatchLarger = buildTar([
      { name: 'PaxHeader/sz', typeflag: 'x', data: makePaxPayload({ size: '512' }) },
      { name: 'bin/safe', typeflag: '0', size: 10, data: Buffer.alloc(512, 0x41) },
    ]);
    assert.throws(() => validateTarBufferSafe(sizeMismatchLarger), /Mismatched PAX size/);

    const sizeMismatchZeroPax = buildTar([
      { name: 'PaxHeader/sz', typeflag: 'x', data: makePaxPayload({ size: '0' }) },
      { name: 'bin/safe', typeflag: '0', size: 10, data: '0123456789' },
    ]);
    assert.throws(() => validateTarBufferSafe(sizeMismatchZeroPax), /Mismatched PAX size/);

    // Valid PAX 'x' size matching USTAR headerSize or with headerSize === 0 remains allowed
    const validPaxSizeMatch = buildTar([
      { name: 'PaxHeader/sz', typeflag: 'x', data: makePaxPayload({ size: '5' }) },
      { name: 'bin/safe', typeflag: '0', size: 5, data: 'hello' },
    ]);
    assert.doesNotThrow(() => validateTarBufferSafe(validPaxSizeMatch));

    const validPaxSizeZeroHeader = buildTar([
      { name: 'PaxHeader/sz', typeflag: 'x', data: makePaxPayload({ size: '5' }) },
      { name: 'bin/safe', typeflag: '0', size: 0, data: 'hello' },
    ]);
    assert.doesNotThrow(() => validateTarBufferSafe(validPaxSizeZeroHeader));

    // Directory with non-zero size (USTAR or PAX) rejected to prevent header-skipping smuggling
    const dirNonZeroSize = Buffer.concat([
      makeTarHeader({ name: 'bin/', typeflag: '5', size: 512 }),
      makeTarHeader({ name: 'bin/pwn', typeflag: '2', linkname: '/etc/passwd', size: 0 }),
      Buffer.alloc(BLOCK * 2, 0),
    ]);
    assert.throws(() => validateTarBufferSafe(dirNonZeroSize), /Unsafe non-zero size on tar directory/);

    // Regular file ('0'/'\0') with trailing '/' and non-zero size (treated as 0-byte dir by bsdtar) rejected
    const trailingSlashRegSmuggle = Buffer.concat([
      makeTarHeader({ name: 'bin/dir/', typeflag: '0', size: 512 }),
      makeTarHeader({ name: 'bin/pwn', typeflag: '2', linkname: '/etc/passwd', size: 0 }),
      Buffer.alloc(BLOCK * 2, 0),
    ]);
    assert.throws(
      () => validateTarBufferSafe(trailingSlashRegSmuggle),
      /Unsafe non-zero size on trailing-slash tar entry/
    );
  });

  test('accepts real tar -czf archives produced by system tar and rejects tar -czf containing a symlink', () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-tar-real-'));
    try {
      const stageGood = path.join(dir, 'good');
      fs.mkdirSync(path.join(stageGood, 'bin'), { recursive: true });
      fs.mkdirSync(path.join(stageGood, 'sdk', 'dir with spaces'), { recursive: true });
      fs.writeFileSync(path.join(stageGood, 'bin', 'playright'), '#!/bin/sh\necho ok\n', { mode: 0o755 });
      fs.writeFileSync(path.join(stageGood, 'sdk', 'dir with spaces', 'hello world.txt'), 'ok\n');

      const goodTgz = path.join(dir, 'good.tar.gz');
      const rGood = spawnSync('tar', ['-C', stageGood, '-czf', goodTgz, '.'], {
        env: { ...process.env, COPYFILE_DISABLE: '1' },
        encoding: 'utf8',
      });
      assert.equal(rGood.status, 0, rGood.stderr);
      assert.doesNotThrow(() => validateTarArchiveSafe(goodTgz));

      // Also verify default macOS tar -czf (which may emit PAX xattr headers without COPYFILE_DISABLE)
      const goodDefaultEnvTgz = path.join(dir, 'good-default-env.tar.gz');
      const envWithoutCopyfileDisable = { ...process.env };
      delete envWithoutCopyfileDisable.COPYFILE_DISABLE;
      const rGoodDefault = spawnSync('tar', ['-C', stageGood, '-czf', goodDefaultEnvTgz, '.'], {
        env: envWithoutCopyfileDisable,
        encoding: 'utf8',
      });
      assert.equal(rGoodDefault.status, 0, rGoodDefault.stderr);
      assert.doesNotThrow(() => validateTarArchiveSafe(goodDefaultEnvTgz));

      const stageBad = path.join(dir, 'bad');
      fs.mkdirSync(path.join(stageBad, 'bin'), { recursive: true });
      fs.symlinkSync('/etc/passwd', path.join(stageBad, 'bin', 'escape'));
      const badTgz = path.join(dir, 'bad.tar.gz');
      const rBad = spawnSync('tar', ['-C', stageBad, '-czf', badTgz, '.'], {
        env: { ...process.env, COPYFILE_DISABLE: '1' },
        encoding: 'utf8',
      });
      assert.equal(rBad.status, 0, rBad.stderr);
      assert.throws(() => validateTarArchiveSafe(badTgz), /Unsafe tar member type/);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });
});
