#!/usr/bin/env node
// Builds one self-contained HTML file from BubblePaw provider request dumps.
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { buildTimeline } from './timeline.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const PLACEHOLDER = '__CONTEXT_VIEW_JSON__';

function usage() {
  return `Usage: node context-view.mjs <log-folder> [-o out.html] [--title "..."]\n\n`
    + `  <log-folder>      BubblePaw log folder (with requests/) or a requests/ folder directly\n`
    + `  -o, --output      output HTML file (default: context-view.html in the current folder)\n`
    + `  --title           page title\n`;
}

function parseArgs(argv) {
  const opts = { input: null, output: 'context-view.html', title: null, help: false };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === '-h' || arg === '--help') {
      opts.help = true;
    } else if (arg === '-o' || arg === '--output') {
      const value = argv[++i];
      if (!value) throw new Error(`${arg} needs a file path`);
      opts.output = value;
    } else if (arg.startsWith('--output=')) {
      opts.output = arg.slice('--output='.length);
    } else if (arg === '--title') {
      const value = argv[++i];
      if (value === undefined) throw new Error('--title needs a string');
      opts.title = value;
    } else if (arg.startsWith('--title=')) {
      opts.title = arg.slice('--title='.length);
    } else if (arg.startsWith('-')) {
      throw new Error(`Unknown option: ${arg}`);
    } else if (!opts.input) {
      opts.input = arg;
    } else {
      throw new Error(`Unexpected argument: ${arg}`);
    }
  }
  return opts;
}

function findRequestsDir(inputPath) {
  const resolved = path.resolve(inputPath);
  if (!fs.existsSync(resolved)) throw new Error(`Folder not found: ${resolved}`);
  const sub = path.join(resolved, 'requests');
  const has = (dir) => {
    try {
      return fs.statSync(dir).isDirectory() && fs.readdirSync(dir).some((name) => name.endsWith('.request.json'));
    } catch {
      return false;
    }
  };
  if (has(resolved)) return { requestsDir: resolved, logRoot: path.basename(resolved).toLowerCase() === 'requests' ? path.dirname(resolved) : resolved };
  if (has(sub)) return { requestsDir: sub, logRoot: resolved };
  return { requestsDir: resolved, logRoot: resolved };
}

function readOptional(file) {
  try {
    return fs.readFileSync(file, 'utf8');
  } catch {
    return '';
  }
}

function readJsonLinesFile(file) {
  const text = readOptional(file);
  const out = [];
  for (const line of text.split(/\r?\n/)) {
    if (!line.trim()) continue;
    try {
      out.push(JSON.parse(line));
    } catch {
      // Ignore an incomplete or malformed event line.
    }
  }
  return out;
}

function main() {
  let opts;
  try {
    opts = parseArgs(process.argv.slice(2));
  } catch (error) {
    process.stderr.write(`${error.message}\n\n${usage()}`);
    process.exitCode = 1;
    return;
  }
  if (opts.help || !opts.input) {
    process.stdout.write(usage());
    if (!opts.help) process.exitCode = 1;
    return;
  }

  let dirs;
  try {
    dirs = findRequestsDir(opts.input);
  } catch (error) {
    process.stderr.write(`${error.message}\n`);
    process.exitCode = 1;
    return;
  }
  const { requestsDir, logRoot } = dirs;
  const names = fs
    .readdirSync(requestsDir)
    .filter((name) => name.endsWith('.request.json'))
    .sort();
  if (!names.length) {
    process.stderr.write(`No .request.json files found in ${requestsDir}\n`);
    process.exitCode = 1;
    return;
  }

  const requests = names.map((name) => {
    const requestPath = path.join(requestsDir, name);
    const responsePath = requestPath.replace(/\.request\.json$/, '.response.txt');
    return {
      name,
      request: readOptional(requestPath),
      response: readOptional(responsePath),
    };
  });

  const usage = readJsonLinesFile(path.join(logRoot, 'usage.jsonl'));
  const events = [];
  let entries = [];
  try {
    entries = fs.readdirSync(logRoot);
  } catch {
    entries = [];
  }
  for (const name of entries.filter((n) => /^\d+\.jsonl$/i.test(n)).sort()) {
    events.push(...readJsonLinesFile(path.join(logRoot, name)));
  }

  const title = opts.title || 'Context view';
  const data = buildTimeline({ requests, usage, events, title });
  const templatePath = path.join(HERE, 'viewer.html');
  let template;
  try {
    template = fs.readFileSync(templatePath, 'utf8');
  } catch (error) {
    process.stderr.write(`Could not read viewer template: ${error.message}\n`);
    process.exitCode = 1;
    return;
  }
  if (!template.includes(PLACEHOLDER)) {
    process.stderr.write('viewer.html is missing its JSON placeholder\n');
    process.exitCode = 1;
    return;
  }
  const json = JSON.stringify(data)
    .replace(/</g, '\\u003c')
    .replace(/\u2028/g, '\\u2028')
    .replace(/\u2029/g, '\\u2029');
  const html = template.split(PLACEHOLDER).join(json);
  const outPath = path.resolve(opts.output);
  fs.mkdirSync(path.dirname(outPath), { recursive: true });
  fs.writeFileSync(outPath, html, 'utf8');
  process.stdout.write(`Wrote ${outPath} (${data.steps.length} requests, ${Object.keys(data.parts).length} parts)\n`);
}

main();
