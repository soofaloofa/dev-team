'use strict';
const fs = require('fs');
const os = require('os');
const path = require('path');
const { execFileSync } = require('child_process');

const EXE = process.platform === 'win32' ? 'dev-team.exe' : 'dev-team';

function isExec(p) {
  try { fs.accessSync(p, fs.constants.X_OK); return fs.statSync(p).isFile(); } catch { return false; }
}

/** Locate the dev-team binary. Order: env, bundled, PATH, repo target dirs. */
function locateBinary(app) {
  const tried = [];
  const cands = [];
  if (process.env.DEV_TEAM_BIN) cands.push(['DEV_TEAM_BIN', process.env.DEV_TEAM_BIN]);
  if (process.resourcesPath) cands.push(['bundled', path.join(process.resourcesPath, 'bin', EXE)]);
  try {
    const w = execFileSync(process.platform === 'win32' ? 'where' : 'which', ['dev-team'], { encoding: 'utf8', timeout: 3000 });
    const first = w.split(/\r?\n/).find(Boolean);
    if (first) cands.push(['PATH', first.trim()]);
  } catch { /* not on PATH */ }
  const repo = path.resolve(__dirname, '..', '..', 'target');
  cands.push(['release', path.join(repo, 'release', EXE)]);
  cands.push(['debug', path.join(repo, 'debug', EXE)]);
  for (const [why, p] of cands) {
    tried.push(`${why}: ${p}`);
    if (isExec(p)) return { bin: p, source: why, tried };
  }
  const err = new Error('dev-team binary not found. Tried:\n' + tried.join('\n'));
  err.tried = tried;
  throw err;
}

function homeDir() {
  return process.env.DEV_TEAM_HOME || path.join(os.homedir(), '.dev-team');
}

module.exports = { locateBinary, homeDir };
