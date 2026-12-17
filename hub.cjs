'use strict';

// Node-only Cataly CLI adapter for the desktop app. No Electron imports.
// Upstream CLI contracts (vntrevx/Cataly):
// - `cataly status work --json` -> array of lane rows from src/lanes/status.rs
// - `cataly status workers --json` -> { workers: WorkerView[] } from src/proto.rs + src/worker/link.rs
// - `cataly chat events --json [--after <seq>]` -> { events: [[seq, SessionEvent]], missed }
//   where SessionEvent message is { kind: "message", role: "user"|"assistant", text, truncated }
// - `cataly chat send <text> --json` -> receipt JSON line; non-zero exit (5 = in_doubt, 1 = failed)

const { execFile } = require('node:child_process');

const STATUS_TIMEOUT_MS = 10000;
const SEND_TIMEOUT_MS = 35000;
const MAX_OUTPUT_BYTES = 4 * 1024 * 1024;
// Upstream keeps at most 256 session events in memory and pages `chat events` from `after`.
const MAX_EVENT_PAGES = 8;
// Upstream EVENT_PAGE in src/host/mod.rs.
const EVENT_PAGE_SIZE = 40;

function resolveBin() {
  const override = process.env.CATALY_BIN;
  return typeof override === 'string' && override.length > 0 ? override : 'cataly';
}

function firstLine(value) {
  if (typeof value !== 'string') return '';
  for (const line of value.split(/\r?\n/)) {
    const trimmed = line.trim();
    if (trimmed) return trimmed;
  }
  return '';
}

function oneLine(value) {
  return String(value).replace(/[\u0000-\u001f\u007f]+/g, ' ').trim();
}

function firstString(...values) {
  for (const value of values) {
    if (typeof value === 'string' && value.length > 0) return value;
  }
  return '';
}

function wrapExecError(error, args, stdout, stderr) {
  // Preserve the original spawn error (especially ENOENT) from execFile.
  if (error && error.code === 'ENOENT') return error;

  const exitCode = error && typeof error.code === 'number' ? error.code : null;
  const outText = typeof stdout === 'string' ? stdout.trim() : '';
  const errText = typeof stderr === 'string' ? stderr.trim() : '';
  const command = `cataly ${args.slice(0, 2).join(' ')}`;
  const detail =
    firstLine(errText) ||
    firstLine(outText) ||
    firstLine(error && error.message) ||
    'command failed';

  const wrapped = new Error(
    `${command} ${exitCode !== null ? `exited with code ${exitCode}` : 'failed'}: ${detail}`
  );

  if (exitCode !== null) {
    wrapped.code = exitCode;
    wrapped.exitCode = exitCode;
  } else if (error && error.code !== undefined && error.code !== null) {
    wrapped.code = error.code;
  } else if (error && error.killed) {
    wrapped.code = 'ETIMEDOUT';
  }

  if (error) {
    if (error.signal) wrapped.signal = error.signal;
    if (error.killed !== undefined) wrapped.killed = error.killed;
    if (error.errno !== undefined) wrapped.errno = error.errno;
    if (error.syscall !== undefined) wrapped.syscall = error.syscall;
    if (error.path !== undefined) wrapped.path = error.path;
    if (error.spawnargs !== undefined) wrapped.spawnargs = error.spawnargs;
  }
  wrapped.stdout = typeof stdout === 'string' ? stdout : '';
  wrapped.stderr = typeof stderr === 'string' ? stderr : '';
  return wrapped;
}

function runCataly(args, timeoutMs) {
  return new Promise((resolve, reject) => {
    execFile(
      resolveBin(),
      args,
      {
        encoding: 'utf8',
        timeout: timeoutMs,
        maxBuffer: MAX_OUTPUT_BYTES,
        killSignal: 'SIGKILL',
        shell: false,
        windowsHide: true,
      },
      (error, stdout, stderr) => {
        if (error) {
          reject(wrapExecError(error, args, stdout, stderr));
          return;
        }
        resolve({
          stdout: typeof stdout === 'string' ? stdout : '',
          stderr: typeof stderr === 'string' ? stderr : '',
        });
      }
    );
  });
}

async function runCatalyJson(args, timeoutMs) {
  const { stdout, stderr } = await runCataly(args, timeoutMs);
  const text = stdout.trim();
  const command = `cataly ${args.slice(0, 2).join(' ')}`;
  if (!text) {
    const error = new Error(`${command} returned no JSON`);
    error.stdout = stdout;
    error.stderr = stderr;
    throw error;
  }
  try {
    return JSON.parse(text);
  } catch (cause) {
    const error = new Error(`${command} returned invalid JSON: ${firstLine(cause.message)}`);
    error.stdout = stdout;
    error.stderr = stderr;
    error.cause = cause;
    throw error;
  }
}

function optionalWarning(label, error) {
  if (!error) return null;
  if (error.code === 'ENOENT') return null;

  const exitCode =
    typeof error.exitCode === 'number'
      ? error.exitCode
      : typeof error.code === 'number'
        ? error.code
        : null;
  // Exit 3 is "the hub is not running": fatal, not an unsupported optional dataset.
  if (exitCode === 3) return null;

  const text = `${error.message || ''}\n${typeof error.stderr === 'string' ? error.stderr : ''}`;
  const unsupported =
    exitCode === 2 ||
    /unknown (?:status area|command|flag|method)|not handled here|unknown_method|no (?:live )?Cataly session|no live session/i.test(
      text
    );

  if (!unsupported) return null;

  const detail =
    firstLine(typeof error.stderr === 'string' ? error.stderr : '') ||
    firstLine(error.message) ||
    'unsupported by installed cataly';
  return `${label} unavailable: ${detail}`;
}

function mapTasks(rows) {
  if (!Array.isArray(rows)) return null;
  const tasks = [];
  for (const row of rows) {
    const id = firstString(row?.key);
    if (!id) return null;

    const name = firstString(row.title, row.summary, id);
    // Upstream lane `worker: Option<String>`; None means the session runs on the local hub.
    const machine = firstString(row.worker, 'hub');
    const status = firstString(row.state, row.status, '');

    const detailParts = [];
    const humanStatus = firstString(row.status);
    if (humanStatus && humanStatus !== status) detailParts.push(humanStatus);
    const thread = firstString(row.thread);
    if (thread) detailParts.push(thread);
    const agent = firstString(row.agent);
    if (agent) detailParts.push(`agent ${agent}`);
    const goal = firstString(row.goal);
    if (goal) detailParts.push(`goal ${goal}`);
    if (row.last_report && typeof row.last_report === 'object') {
      const reportText = firstString(row.last_report.text);
      if (reportText) detailParts.push(reportText);
    }
    const reportError = firstString(row.report_error);
    if (reportError) detailParts.push(`report error: ${reportError}`);
    const reason = firstString(row.reason);
    if (reason) detailParts.push(reason);
    const doubt = firstString(row.delivery_doubt);
    if (doubt) detailParts.push(doubt);

    tasks.push({
      id,
      name: oneLine(name),
      machine: oneLine(machine),
      status: oneLine(status),
      detail: oneLine(detailParts.join(' · ')),
    });
  }
  return tasks;
}

function mapMachines(reply) {
  if (!reply || typeof reply !== 'object' || !Array.isArray(reply.workers)) return null;
  const machines = [];
  for (const worker of reply.workers) {
    const name = firstString(worker?.name, worker?.display, worker?.destination);
    const status = firstString(worker?.state);
    if (!name || !status) return null;
    const detailParts = [];

    const display = firstString(worker.display);
    if (display && display !== name) detailParts.push(display);
    const destination = firstString(worker.destination);
    if (destination) {
      const port =
        typeof worker.port === 'number' && Number.isFinite(worker.port) && worker.port !== 22
          ? `:${worker.port}`
          : '';
      detailParts.push(`${destination}${port}`);
    }
    if (
      typeof worker.lanes === 'number' &&
      Number.isFinite(worker.lanes) &&
      typeof worker.lanes_max === 'number' &&
      Number.isFinite(worker.lanes_max)
    ) {
      detailParts.push(`work sessions ${worker.lanes}/${worker.lanes_max}`);
    }
    const version = firstString(worker.version);
    if (version) detailParts.push(`cataly ${version}`);
    const platform = [firstString(worker.os), firstString(worker.arch)].filter(Boolean).join(' ');
    if (platform) detailParts.push(platform);
    const reason = firstString(worker.reason);
    if (reason) detailParts.push(reason);

    machines.push({
      name: oneLine(name),
      status: oneLine(status),
      detail: oneLine(detailParts.join(' · ')),
    });
  }
  return machines;
}

function appendMessageEvents(events, messages) {
  let lastSeq = null;
  for (const entry of events) {
    const [seq, event] = entry;
    if (lastSeq === null || seq > lastSeq) lastSeq = seq;
    if (event.kind !== 'message') continue;
    if (!event.text.trim()) continue;
    if (event.role === 'user') messages.push({ role: 'me', text: event.text });
    else if (event.role === 'assistant') messages.push({ role: 'agent', text: event.text });
  }
  return lastSeq;
}

async function collectMessages(firstPage, warnings) {
  const messages = [];
  let page = firstPage;
  let after = 0;
  let missedWarned = false;

  for (let pageNo = 0; pageNo < MAX_EVENT_PAGES; pageNo++) {
    if (!Array.isArray(page?.events) || !page.events.every(entry =>
      Array.isArray(entry) && Number.isSafeInteger(entry[0]) &&
      typeof entry[1]?.kind === 'string' && (entry[1].kind !== 'message' ||
        (typeof entry[1].role === 'string' && typeof entry[1].text === 'string'))
    )) {
      if (pageNo === 0) return null;
      warnings.push('messages may be incomplete: unexpected chat events reply');
      break;
    }

    if (page.missed === true && !missedWarned) {
      warnings.push('messages may be incomplete: older chat events were missed');
      missedWarned = true;
    }

    const lastSeq = appendMessageEvents(page.events, messages);
    if (page.events.length < EVENT_PAGE_SIZE || lastSeq === null || lastSeq <= after) break;

    if (pageNo === MAX_EVENT_PAGES - 1) {
      warnings.push('messages may be incomplete: chat event pagination limit reached');
      break;
    }

    after = lastSeq;
    try {
      page = await runCatalyJson(
        ['chat', 'events', '--json', '--after', String(after)],
        STATUS_TIMEOUT_MS
      );
    } catch (error) {
      const warning = optionalWarning('messages', error);
      if (warning) {
        warnings.push(warning);
        break;
      }
      throw error;
    }
  }

  return messages;
}

async function snapshot() {
  const warnings = [];
  const labels = ['tasks', 'machines', 'messages'];
  const settled = await Promise.allSettled([
    runCatalyJson(['status', 'work', '--json'], STATUS_TIMEOUT_MS),
    runCatalyJson(['status', 'workers', '--json'], STATUS_TIMEOUT_MS),
    runCatalyJson(['chat', 'events', '--json'], STATUS_TIMEOUT_MS),
  ]);

  const readers = [mapTasks, mapMachines, page => collectMessages(page, warnings)];
  const result = { tasks: [], machines: [], messages: [] };
  let confirmed = false;
  for (const [index, reply] of settled.entries()) {
    const label = labels[index];
    if (reply.status === 'rejected') {
      const warning = optionalWarning(label, reply.reason);
      if (!warning) throw reply.reason;
      warnings.push(warning);
      continue;
    }
    const rows = await readers[index](reply.value);
    if (rows === null) {
      warnings.push(`${label} unavailable: unexpected reply`);
      continue;
    }
    // An empty dataset still confirms that the hub understood this request.
    confirmed = true;
    result[label] = rows;
  }
  if (!confirmed) throw new Error('허브에서 유효한 응답을 받지 못했어요. Cataly CLI 버전과 허브 상태를 확인하세요.');
  const uniqueWarnings = Array.from(new Set(warnings.filter(Boolean)));
  if (uniqueWarnings.length > 0) result.warning = uniqueWarnings.join(' ');
  return result;
}

async function send(text) {
  if (typeof text !== 'string') {
    throw new TypeError('send(text) requires a string');
  }
  if (text.trim().length === 0) {
    throw new Error('send(text) refused: message text is empty');
  }
  if (text.includes('\u0000')) {
    throw new Error('send(text) refused: message text contains a NUL byte');
  }
  // Cataly's in-house CLI parser has no `--` separator and treats leading `-` words as flags/help.
  if (text.startsWith('-')) {
    throw new Error(
      'send(text) refused: message text cannot start with "-" because cataly chat send parses it as a flag'
    );
  }
  return runCatalyJson(['chat', 'send', text, '--json'], SEND_TIMEOUT_MS);
}

module.exports = { snapshot, send };
