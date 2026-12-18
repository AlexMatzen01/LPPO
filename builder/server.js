const http = require('http');
const { spawn } = require('child_process');
const fs = require('fs');
const path = require('path');
const os = require('os');

const BUILDER_DIR = path.resolve(__dirname);
const LPPO_BIN = process.env.LPPO_BIN || '/home/alex/.LPPO/bin/lppo';
const PORT = parseInt(process.env.PORT || '8765', 10);

let runningProc = null;

const MIME = {
  '.html': 'text/html',
  '.css': 'text/css',
  '.js': 'application/javascript',
  '.json': 'application/json',
  '.txt': 'text/plain',
  '.png': 'image/png',
  '.svg': 'image/svg+xml',
  '.ico': 'image/x-icon',
  '.woff2': 'font/woff2',
  '.woff': 'font/woff',
};

function killRunning() {
  if (runningProc) {
    try { runningProc.kill('SIGKILL'); } catch (e) {}
    runningProc = null;
  }
}

function runLppo(source, res) {
  killRunning();
  const tmp = path.join(os.tmpdir(), `lppo_builder_${Date.now()}_${Math.floor(Math.random() * 10000)}.lppo`);
  fs.writeFileSync(tmp, source);
  const child = spawn(LPPO_BIN, [tmp]);
  runningProc = child;
  let out = '';
  let err = '';
  child.stdout.on('data', (d) => { out += d.toString(); });
  child.stderr.on('data', (d) => { err += d.toString(); });
  child.on('close', (code) => {
    runningProc = null;
    try { fs.unlinkSync(tmp); } catch (e) {}
    res.writeHead(200, { 'Content-Type': 'application/json', 'Access-Control-Allow-Origin': '*' });
    res.end(JSON.stringify({
      code: code == null ? -1 : code,
      output: out,
      error: err
    }));
  });
  child.on('error', (e) => {
    runningProc = null;
    try { fs.unlinkSync(tmp); } catch (ee) {}
    res.writeHead(500, { 'Content-Type': 'application/json', 'Access-Control-Allow-Origin': '*' });
    res.end(JSON.stringify({ code: -1, output: '', error: e.message }));
  });
}

function serveFile(res, filePath) {
  fs.readFile(filePath, (err, data) => {
    if (err) {
      res.writeHead(404, { 'Content-Type': 'text/plain', 'Access-Control-Allow-Origin': '*' });
      res.end('not found\n');
      return;
    }
    const ext = path.extname(filePath).toLowerCase();
    res.writeHead(200, { 'Content-Type': MIME[ext] || 'application/octet-stream', 'Access-Control-Allow-Origin': '*' });
    res.end(data);
  });
}

const server = http.createServer((req, res) => {
  res.setHeader('Access-Control-Allow-Origin', '*');
  res.setHeader('Access-Control-Allow-Methods', 'GET, POST, OPTIONS');
  res.setHeader('Access-Control-Allow-Headers', 'Content-Type');

  if (req.method === 'OPTIONS') {
    res.writeHead(204);
    res.end();
    return;
  }

  const u = new URL(req.url, `http://127.0.0.1:${PORT}`);

  if (u.pathname === '/run' && req.method === 'POST') {
    let body = '';
    req.on('data', (c) => { body += c; });
    req.on('end', () => {
      try {
        const { source } = JSON.parse(body || '{}');
        if (typeof source !== 'string') throw new Error('missing source');
        runLppo(source, res);
      } catch (e) {
        res.writeHead(400, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ code: -1, output: '', error: e.message }));
      }
    });
    return;
  }

  if (u.pathname === '/stop' && req.method === 'POST') {
    const had = runningProc != null;
    killRunning();
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ stopped: had }));
    return;
  }

  if (req.method === 'GET') {
    let filePath = u.pathname === '/' ? path.join(BUILDER_DIR, 'index.html') : path.join(BUILDER_DIR, u.pathname);
    // prevent path traversal
    const normalized = path.normalize(filePath);
    if (!normalized.startsWith(BUILDER_DIR + path.sep) && normalized !== BUILDER_DIR) {
      res.writeHead(403, { 'Content-Type': 'text/plain', 'Access-Control-Allow-Origin': '*' });
      res.end('forbidden\n');
      return;
    }
    serveFile(res, normalized);
    return;
  }

  res.writeHead(404, { 'Content-Type': 'text/plain', 'Access-Control-Allow-Origin': '*' });
  res.end('not found\n');
});

server.listen(PORT, () => {
  console.log(`LPPO builder backend listening on http://127.0.0.1:${PORT}`);
  console.log(`LPPO binary: ${LPPO_BIN}`);
});

process.on('SIGINT', () => { killRunning(); server.close(); process.exit(0); });
process.on('SIGTERM', () => { killRunning(); server.close(); process.exit(0); });
