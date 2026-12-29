#!/usr/bin/env node
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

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

function validateTarArchiveSafe(tarballPath) {
  const typeRes = spawnSync('tar', ['-tvzf', tarballPath], { encoding: 'utf8' });
  if (typeRes.status !== 0) {
    throw new Error(`tar -tvzf failed for ${tarballPath}: ${typeRes.stderr}`);
  }
  for (const rawLine of typeRes.stdout.split(/\r?\n/)) {
    const line = rawLine.trimStart();
    if (!line) continue;
    const typeChar = line[0];
    if (typeChar !== '-' && typeChar !== 'd') {
      throw new Error(`Unsafe tar member type rejected in ${tarballPath}: ${line}`);
    }
  }
  const pathRes = spawnSync('tar', ['-tzf', tarballPath], { encoding: 'utf8' });
  if (pathRes.status !== 0) {
    throw new Error(`tar -tzf failed for ${tarballPath}: ${pathRes.stderr}`);
  }
  for (const rawEntry of pathRes.stdout.split(/\r?\n/)) {
    const entryName = rawEntry.replace(/^(\.\/)+/, '');
    if (!entryName || entryName === '.') continue;
    if (entryName.startsWith('/') || entryName.split('/').includes('..')) {
      throw new Error(`Unsafe tar entry path rejected in ${tarballPath}: ${entryName}`);
    }
  }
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

main();
