// The manager's conversation on a phone. The page holds two things of its own,
// both in localStorage: the draft, and the outbox of messages wt has not said
// it has. Everything else is what `/api/stream` last said.
//
// A message gets its id here, once. It leaves the outbox only when wt answers
// with its stored row, so it can be sent again with the same id after a lost
// reply, and wt still has it once. An entry marked `back` is a message being
// taken back: it stays until wt has answered that, with the text.

import { el, inline, markdown } from '/md.js?v=__BUILD__';

const BUILD = '__BUILD__';

// The address names the build, since a proxy that caches scripts would answer
// with the old worker.
const worker = { createScriptURL: (build) => `/sw.js?v=${encodeURIComponent(build)}` };
const workers = window.trustedTypes?.createPolicy('wt', worker) ?? worker;

/** Have the service worker keep the files of `build`. */
function keepFiles(build) {
  // Refused where the certificate is not trusted; the page works without it.
  navigator.serviceWorker?.register(workers.createScriptURL(build)).catch(() => {});
}

const $ = (id) => document.getElementById(id);
const app = $('app');
const scroll = $('scroll');
const log = $('log');
const text = $('text');

// ---- What is kept on the phone ----

const store = {
  read(key, otherwise) {
    try {
      return JSON.parse(localStorage.getItem(key)) ?? otherwise;
    } catch {
      return otherwise;
    }
  },
  /** False when the phone could not keep it: storage is full or switched off. */
  write(key, value) {
    try {
      localStorage.setItem(key, JSON.stringify(value));
      return true;
    } catch {
      return false;
    }
  },
};

/** Read again for each change: another tab may have changed it. */
const outbox = () => store.read('wt.outbox', []);

function changeOutbox(change) {
  const list = outbox();
  change(list);
  return store.write('wt.outbox', list);
}

const patchOutbox = (id, fields) =>
  changeOutbox((list) => Object.assign(list.find((message) => message.id === id) ?? {}, fields));

const dropFromOutbox = (id) =>
  changeOutbox((list) => {
    const at = list.findIndex((message) => message.id === id);
    if (at >= 0) list.splice(at, 1);
  });

function newId() {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  bytes[6] = (bytes[6] & 0x0f) | 0x40;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = [...bytes].map((byte) => byte.toString(16).padStart(2, '0')).join('');
  return hex.replace(/^(.{8})(.{4})(.{4})(.{4})(.{12})$/, '$1-$2-$3-$4-$5');
}

// ---- What wt says ----

const live = {
  /** `null` until the first answer, then whether the stream is open. */
  connected: null,
  epoch: '',
  rev: 0,
  more: false,
  truncated: false,
  session: { state: 'unknown', background: 0 },
  items: new Map(),
  /** Messages wt has, and rows it answered a send with before they were listed. */
  messages: [],
  answered: new Map(),
  /** The messages each conversation item was, by item. */
  marks: {},
};

let signedIn = true;

function request(path, options = {}) {
  return fetch(path, {
    credentials: 'same-origin',
    cache: 'no-store',
    ...options,
    headers: { 'x-wt': '1', ...(options.body ? { 'content-type': 'application/json' } : {}) },
  });
}

/** One POST with a time limit: a phone's request can hang on a dead network. */
async function post(path, body) {
  const limit = new AbortController();
  const sent = JSON.stringify(body ?? {});
  // A long message on a weak line needs longer, at 2 kB/s here: cut short it
  // would start over each time and hold up those behind it.
  const timer = setTimeout(() => limit.abort(), 15000 + sent.length / 2);
  try {
    const response = await request(path, {
      method: 'POST',
      body: sent,
      signal: limit.signal,
    });
    if (response.status === 401) signOutHere();
    const value = response.headers.get('content-type')?.includes('json') ? await response.json() : null;
    return { status: response.status, value };
  } catch {
    return { status: 0, value: null };
  } finally {
    clearTimeout(timer);
  }
}

// ---- The live stream ----

/** wt writes a line every 15 s at least; silence for longer is a dead line. */
const SILENCE = 35000;
/** wt answers a new line at once. A phone away from the network can wait a
 * minute or more to be told there is none. */
const ANSWER = 10000;
/** How long a new line may take before the page stops showing the last state
 * it heard as the present one: waking on a dead network looks the same. */
const LATE = 2000;
let line = null;
let failures = 0;
let retry = 0;

function connect() {
  clearTimeout(retry);
  line?.abort();
  if (!signedIn) return;
  const mine = new AbortController();
  line = mine;
  read(mine)
    .catch(() => {})
    .then(() => {
      if (line !== mine) return;
      line = null;
      setConnected(false);
      if (!signedIn) return;
      failures += 1;
      retry = setTimeout(connect, Math.min(10000, 400 * 2 ** Math.min(failures, 5)));
    });
}

async function read(mine) {
  let silence = setTimeout(() => mine.abort(), ANSWER);
  const late = setTimeout(() => line === mine && live.connected && setConnected(false), LATE);
  const heard = () => {
    clearTimeout(late);
    clearTimeout(silence);
    silence = setTimeout(() => mine.abort(), SILENCE);
  };
  try {
    const at = `epoch=${encodeURIComponent(live.epoch)}&rev=${live.rev}`;
    const response = await request(`/api/stream?${at}`, { signal: mine.signal });
    if (response.status === 401) return signOutHere();
    if (!response.ok) return;
    heard();
    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let rest = '';
    for (;;) {
      const { done, value } = await reader.read();
      if (done || line !== mine) return;
      heard();
      const lines = (rest + decoder.decode(value, { stream: true })).split('\n');
      rest = lines.pop();
      for (const part of lines) if (part) take(JSON.parse(part));
    }
  } finally {
    clearTimeout(silence);
    clearTimeout(late);
  }
}

function take(frame) {
  if (frame.reset) {
    live.items.clear();
    live.more = frame.more;
    live.truncated = frame.truncated;
    // Another wt answers, with other files. An installed app can stay open for
    // weeks, and a browser looks for them only when a page loads.
    if (frame.build && frame.build !== BUILD) keepFiles(frame.build);
  }
  live.epoch = frame.epoch;
  live.rev = frame.rev;
  const oldest = live.items.values().next().value?.n ?? 0;
  for (const item of frame.items ?? []) {
    // A change to an item from before what this page holds comes with it
    // when it is asked for.
    if (frame.reset || item.n >= oldest) live.items.set(item.id, item);
  }
  if (frame.session) live.session = frame.session;
  if (frame.messages) {
    live.messages = frame.messages;
    live.marks = frame.marks;
    for (const { id } of frame.messages) live.answered.delete(id);
  }
  failures = 0;
  setConnected(true);
  render();
}

function setConnected(connected) {
  const changed = live.connected !== connected;
  live.connected = connected;
  if (!changed) return;
  renderState();
  render();
  if (connected) drain();
}

// ---- The last look ----

// iOS ends an app it needs the memory of. What was on the page when the phone
// left it is shown until wt answers, and stays readable without the laptop.
const SEEN_MOST = 400_000;

function keepSeen() {
  if (!signedIn || !live.items.size) return;
  const { session, messages, marks } = live;
  for (let count = 60; count > 0; count = Math.floor(count / 2)) {
    const seen = { items: [...live.items.values()].slice(-count), session, messages, marks };
    // The rest of the phone's storage is for messages not sent yet.
    if (JSON.stringify(seen).length <= SEEN_MOST) return store.write('wt.seen', seen);
  }
}

function showSeen() {
  const seen = store.read('wt.seen', null);
  if (!seen) return;
  live.items = new Map(seen.items.map((item) => [item.id, item]));
  live.session = seen.session;
  live.messages = seen.messages;
  live.marks = seen.marks;
}

// ---- Sending ----

let draining = false;

/** Take the row wt answered with, unless the stream was faster: what it says
 * of a message is newer, and says it once. */
function answer(message) {
  if (message.state === 'cancelled' || !live.messages.some(({ id }) => id === message.id)) live.answered.set(message.id, message);
}

/** Give wt the outbox, oldest first, one at a time so the order holds. */
async function drain() {
  if (draining || !signedIn) return;
  draining = true;
  try {
    for (;;) {
      const next = outbox().find((message) => !message.refused);
      if (!next) return;
      if (next.back) {
        const { status, value } = await post(`/api/messages/${next.id}/cancel`);
        if (status !== 200) {
          setTimeout(drain, live.connected ? 3000 : 8000);
          return;
        }
        answer(value.message);
        if (value.message.state === 'cancelled') toDraft(next.text);
        else problem('Too late to take back: the manager has it.');
        dropFromOutbox(next.id);
        render();
        continue;
      }
      // Written before it leaves: from here on wt may have it.
      if (!next.tried) patchOutbox(next.id, { tried: true });
      const { status, value } = await post('/api/messages', {
        id: next.id,
        text: next.text,
        steer: next.steer,
        replaces: next.replaces,
      });
      // Taken back while it was on its way.
      if (outbox().some(({ id, back }) => id === next.id && back)) continue;
      if (status === 200 && value.message.state === 'cancelled' && !value.message.detail) {
        // wt had it and this phone was signed out before it went on.
        patchOutbox(next.id, { refused: 'Not sent: this phone was signed out' });
      } else if (status === 200) {
        answer(value.message);
        if (value.message.state === 'cancelled') problem(value.message.detail);
        else if (next.replaces) live.answered.set(next.replaces, { id: next.replaces, state: 'dismissed' });
        dropFromOutbox(next.id);
      } else if (status === 400 || status === 409 || status === 413) {
        const why = status === 413 ? 'Too long to send' : 'wt refused it';
        patchOutbox(next.id, { refused: why });
      } else {
        // Not known to have arrived: the next connection sends it again.
        setTimeout(drain, live.connected ? 3000 : 8000);
        return;
      }
      render();
    }
  } finally {
    draining = false;
  }
}

/** The longest message wt takes, in characters (`TEXT_MAX` in http.rs). A far
 * longer one may never get its refusal back through a proxy, and would hold up
 * every message behind it. */
const TEXT_MOST = 100_000;

/** Sent this moment: most go on in a blink, and a label that long says nothing. */
const fresh = new Set();

function send(words, steer, replaces) {
  const message = { id: newId(), text: words, steer, replaces, at: Date.now() };
  const kept = changeOutbox((list) => list.push(message));
  problem(kept ? '' : 'This phone has no room to keep the message, so it was not sent. The text is still here.');
  if (!kept) return false;
  fresh.add(message.id);
  setTimeout(() => {
    fresh.delete(message.id);
    render();
  }, 600);
  render();
  toEnd();
  drain();
  return true;
}

function submit() {
  const words = text.value.trim();
  if (!words) return;
  const length = words.length > TEXT_MOST ? [...words].length : 0;
  if (length > TEXT_MOST) return problem(`Too long to send: ${length.toLocaleString()} characters, and wt takes ${TEXT_MOST.toLocaleString()}.`);
  if (!send(words, live.session.state === 'working' && steering)) return;
  setDraft('');
  // The next message starts from the safe choice again.
  setSteering(false);
}

/** Take a message back into the composer, if it has not gone on. */
async function takeBack(message) {
  const local = outbox().find(({ id }) => id === message.id);
  if (local && (!local.tried || local.refused)) {
    toDraft(message.text);
    dropFromOutbox(message.id);
    return render();
  }
  const kept = changeOutbox((list) => {
    const entry = list.find(({ id }) => id === message.id);
    if (entry) entry.back = true;
    else list.push({ id: message.id, text: message.text, back: true });
  });
  if (!kept) return problem('This phone has no room to keep the message, so it was not taken back.');
  render();
  drain();
}

function toDraft(words) {
  setDraft([words, text.value.trim()].filter(Boolean).join('\n\n'));
}

/** The new copy names the one it replaces: wt takes only one such copy, and
 * none once the first turns out to have arrived. */
function sendAgain(message) {
  if (!outbox().some(({ replaces }) => replaces === message.id)) send(message.text, false, message.id);
}

async function dismiss(message) {
  const { status } = await post(`/api/messages/${message.id}/dismiss`);
  if (status !== 204) problem('The laptop did not answer. Try again.');
}

// ---- The composer ----

let steering = false;

function setDraft(value) {
  text.value = value;
  draftChanged();
}

function draftChanged() {
  store.write('wt.draft', text.value);
  $('send').disabled = !text.value.trim();
  renderState();
  // Grow with the text, to the limit the style sets.
  text.style.height = 'auto';
  text.style.height = `${text.scrollHeight}px`;
}

function setSteering(value) {
  steering = value;
  for (const button of $('mode').children) {
    button.setAttribute('aria-checked', String((button.dataset.steer === '1') === value));
  }
}

let problemTimer = 0;
function problem(message) {
  clearTimeout(problemTimer);
  $('problem').textContent = message;
  $('problem').hidden = !message;
  if (message) problemTimer = setTimeout(() => problem(''), 6000);
}

// ---- Drawing ----

const STATE = {
  unknown: 'Looking for the session',
  starting: 'Starting',
  working: 'Working',
  compacting: 'Compacting',
  idle: 'Ready',
  stopped: 'Not running. A message starts it.',
  unsupported: 'Not running on Claude Code',
};

function stateText() {
  if (live.connected === null) return 'Connecting';
  if (!live.connected) return failures > 2 ? 'The laptop does not answer' : 'Reconnecting';
  const { state, detail, background } = live.session;
  if (state === 'asking') return `Waiting for ${detail}`;
  if (state === 'failed') return detail;
  if (state === 'idle' && background) {
    return `Ready, ${background} background ${background === 1 ? 'task' : 'tasks'} running`;
  }
  return STATE[state];
}

function renderState() {
  const shown = live.connected ? live.session.state : 'away';
  if (app.dataset.state !== shown) app.dataset.state = shown;
  const words = stateText();
  if ($('state').textContent !== words) $('state').textContent = words;
  $('mode').hidden = !(live.connected && live.session.state === 'working' && text.value.trim());
  text.placeholder = live.connected === false && failures > 2 ? 'Sent when the laptop answers' : 'Message the manager';
  const { context, window: size } = live.session;
  $('usage-share').textContent = context == null ? 'Context not known yet' : `${context}% of context used`;
  $('usage-of').textContent = context == null || !size ? '' : `, ${tokens(size)} tokens in all`;
  $('usage-bar').style.width = `${context ?? 0}%`;
  $('usage-bar').classList.toggle('high', (context ?? 0) >= 80);
  $('compact').disabled = !['idle', 'working', 'failed'].includes(live.session.state) || !live.connected;
}

const tokens = (count) => (count >= 1e6 ? `${+(count / 1e6).toFixed(1)}M` : `${Math.round(count / 1000)}k`);

const clock = (at) => new Date(at).toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' });

function moment(at) {
  const day = new Date(at).toDateString();
  if (day === new Date().toDateString()) return clock(at);
  if (day === new Date(Date.now() - 864e5).toDateString()) return `Yesterday ${clock(at)}`;
  return `${new Date(at).toLocaleDateString([], { weekday: 'short', day: 'numeric', month: 'short' })} ${clock(at)}`;
}

/** Text with its links, kept as written. */
const plain = (value) => value.split(/(https?:\/\/\S+)/).flatMap((part, index) => (index % 2 ? inline(part) : [part]));

/** What the person opened, by block. */
const opened = new Set();

/** A long text folds to its first lines until it is opened. */
function folded(key, node, value) {
  const long = value.length > 700 || value.split('\n').length > 12;
  if (!long) return [node];
  const more = el('button', { class: 'more', type: 'button' });
  const show = () => {
    node.classList.toggle('folded', !opened.has(key));
    more.textContent = opened.has(key) ? 'Show less' : 'Show all';
    more.setAttribute('aria-expanded', String(opened.has(key)));
  };
  more.addEventListener('click', () => {
    if (!opened.delete(key)) opened.add(key);
    show();
  });
  show();
  return [node, more];
}

function button(label, act, name = '') {
  const node = el('button', { type: 'button', class: name }, label);
  node.addEventListener('click', async () => {
    node.disabled = true;
    await act();
    node.disabled = false;
  });
  return node;
}

/** Where a message of the person's is, and what they can do about it. */
function fate(message) {
  const back = () => button('Take back', () => takeBack(message));
  if (message.back) return ['wait', live.connected ? 'Taking it back' : 'Taken back when the laptop answers', []];
  if (fresh.has(message.id) && live.connected && !message.detail && ['phone', 'accepted', 'delivering', 'submitted'].includes(message.state)) return null;
  if (message.refused) return ['bad', message.refused, [button('Edit', () => takeBack(message))]];
  switch (message.state) {
    case 'phone':
      return ['wait', live.connected ? 'Sending' : 'Kept on this phone until the laptop answers', [back()]];
    case 'accepted':
      return ['wait', message.detail ? `wt has it. ${message.detail}` : 'wt has it', [back()]];
    case 'delivering':
      return ['wait', 'Handing it to the manager', []];
    case 'submitted':
      return ['wait', message.steer ? 'Joins at the next step' : 'The manager has it', []];
    case 'queued':
      if (live.session.state === 'compacting') return ['wait', message.text.startsWith('/compact') ? 'Running' : 'Queued until it has compacted', []];
      return ['wait', message.steer ? 'Joins at the next step' : 'Queued until it is done', []];
    case 'uncertain':
      return [
        'bad',
        `It may not have arrived.${message.detail ? ` ${message.detail.replace(/\.$/, '')}.` : ''}`,
        [
          button('Send again', () => sendAgain(message)),
          button('Dismiss', () => dismiss(message)),
        ],
      ];
    default:
      return null;
  }
}

function mine(key, value, images, message) {
  const bubble = el('div', { class: 'bubble' }, ...plain(value));
  const parts = value ? folded(key, bubble, value) : [];
  if (images) parts.push(el('p', { class: 'aside' }, images === 1 ? 'One picture' : `${images} pictures`));
  const standing = message && fate(message);
  if (standing) {
    const [kind, words, actions] = standing;
    parts.push(el('footer', { class: `fate ${kind}` }, el('span', {}, words), ...actions));
  }
  return parts;
}

function asked(item) {
  const open = item.state === 'running';
  const parts = [];
  for (const question of item.questions) {
    parts.push(el('p', { class: 'question' }, ...inline(question.text)));
    parts.push(
      el(
        'ul',
        {},
        ...question.options.map(([label, about]) => el('li', {}, el('b', {}, label), about ? el('span', {}, about) : '')),
      ),
    );
  }
  if (item.plan) parts.push(...folded(item.id, el('div', { class: 'prose' }, ...markdown(item.plan)), item.plan));
  if (open) parts.push(el('p', { class: 'where' }, 'Answer this in the terminal.'));
  else if (item.answer) parts.push(el('p', { class: 'answer' }, item.answer));
  else if (item.state === 'failed') parts.push(el('p', { class: 'where' }, 'Not answered'));
  return el('div', { class: `ask ${open ? 'open' : ''}` }, ...parts);
}

function toolLine(tool) {
  return el(
    'li',
    { class: tool.state },
    el('b', {}, tool.name),
    el('span', {}, tool.summary ?? ''),
    tool.state === 'failed' ? el('i', {}, 'failed') : '',
  );
}

function tools(key, list) {
  const running = list.filter((tool) => tool.state === 'running').at(-1);
  const last = running ?? list.at(-1);
  if (list.length === 1) return [el('ul', { class: 'steps' }, toolLine(last))];
  const failed = list.filter((tool) => tool.state === 'failed').length;
  const count = `${list.length} steps${failed ? `, ${failed} failed` : ''}`;
  const details = el(
    'details',
    { open: opened.has(key) },
    el('summary', {}, el('span', { class: 'count' }, count), running ? el('span', { class: 'now' }, running.summary || running.name) : ''),
    el('ul', { class: 'steps' }, ...list.map(toolLine)),
  );
  details.addEventListener('toggle', () => (details.open ? opened.add(key) : opened.delete(key)));
  return [details];
}

const compacts = (item) => item.kind === 'command' && /^\/compact\b/.test(item.text);

function draw(block) {
  const { key, kind, item } = block;
  switch (kind) {
    case 'time':
      return ['time', [moment(block.at)]];
    case 'tools':
      return ['tools', tools(key, block.items)];
    case 'me':
      return ['me', mine(key, block.text, block.images, block.message)];
    case 'tail':
      return ['tail', [el('span', { class: 'cursor' }), el('span', {}, block.text)]];
    case 'held':
      return ['note', [el('div', { class: 'ask open' }, el('p', { class: 'question' }, block.text), el('p', { class: 'where' }, 'Answer this in the terminal.'))]];
    case 'reply':
      return ['reply prose', markdown(item.text)];
    case 'prompt':
      if (item.from === 'task') return ['aside', [item.text]];
      return [
        'note',
        [el('p', { class: 'from' }, item.label ?? 'another session'), ...folded(key, el('div', { class: 'prose' }, ...markdown(item.text)), item.text)],
      ];
    case 'ask':
      return ['note', [asked(item)]];
    case 'command': {
      // Of a compaction the divider says all; the terminal's words add keys to
      // press there.
      const output = item.output && !compacts(item) ? folded(key, el('pre', { class: 'output' }, item.output), item.output) : [];
      return ['command', [el('code', {}, item.text), ...output]];
    }
    case 'compacted': {
      const size = item.before && item.after ? `, ${tokens(item.before)} to ${tokens(item.after)} tokens` : '';
      return ['divider', [el('span', {}, `Compacted${size}`)]];
    }
    case 'error':
      return ['error', [item.text]];
    default:
      return ['aside', ['Stopped']];
  }
}

/** The page as a list of blocks, each with what it is drawn from. */
function layOut() {
  const list = [];
  let before = 0;
  let group = null;
  const states = new Map(live.messages.map((message) => [message.id, message]));
  for (const [id, message] of live.answered) states.set(id, message);
  const shown = new Set();

  for (const item of live.items.values()) {
    if (item.at && item.at - before > 30 * 60 * 1000) {
      group = null;
      list.push({ key: `t:${item.id}`, kind: 'time', at: item.at, from: [new Date().toDateString()] });
    }
    before = item.at ?? before;
    if (item.kind === 'tool') {
      if (!group) list.push((group = { key: item.id, kind: 'tools', items: [], from: [] }));
      group.items.push(item);
      group.from.push(item);
      continue;
    }
    group = null;
    const [sent, ...joined] = live.marks[item.id] ?? [];
    for (const id of joined) shown.add(id);
    if (item.kind === 'prompt' && (sent || item.from === 'person')) {
      if (sent) shown.add(sent);
      list.push({ key: sent ? `m:${sent}` : item.id, kind: 'me', text: item.text, images: item.images, item, from: [item] });
    } else {
      // A command sent from here is drawn as the command it ran.
      if (sent) shown.add(sent);
      const block = { key: item.id, kind: item.kind, item, from: [item] };
      // Claude Code records the command after the compaction it asked for.
      if (compacts(item) && list.at(-1)?.kind === 'compacted') list.splice(-1, 0, block);
      else list.push(block);
    }
  }

  const { state, detail } = live.session;
  const running = [...live.items.values()].some((item) => item.state === 'running');
  if (live.connected && state === 'compacting') {
    list.push({ key: 'tail', kind: 'tail', text: 'Compacting the conversation', from: ['compacting'] });
  } else if (live.connected && state === 'working' && !running) {
    list.push({ key: 'tail', kind: 'tail', text: 'Thinking', from: ['working'] });
  } else if (live.connected && state === 'asking' && ![...live.items.values()].slice(-3).some((item) => item.kind === 'ask')) {
    // The question itself is the last thing said, or was just answered.
    list.push({ key: 'held', kind: 'held', text: `The manager is waiting for ${detail}`, from: [detail] });
  }

  const local = outbox();
  for (const { replaces } of local) if (replaces) shown.add(replaces);
  const waiting = [
    ...[...states.values()].filter((message) => message.text != null && !local.some(({ id }) => id === message.id)),
    ...local.map((message) => ({ state: 'phone', ...message })),
  ];
  for (const message of waiting) {
    if (shown.has(message.id) || message.state === 'cancelled' || message.state === 'dismissed') continue;
    const block = {
      key: `m:${message.id}`,
      kind: 'me',
      text: message.text,
      images: 0,
      message,
      from: [message.state, message.detail, message.refused, message.back, fresh.has(message.id), message.state === 'phone' && live.connected, state === 'compacting'],
    };
    // One that may be lost stays where that was found out, and the
    // conversation goes on below it.
    const later = message.state === 'uncertain' ? list.findIndex(({ item, items }) => (item ?? items?.[0])?.at > message.updatedAt) : -1;
    if (later < 0) list.push(block);
    else list.splice(later, 0, block);
  }
  return list;
}

const drawn = new Map();
let ready = false;
const calm = matchMedia('(prefers-reduced-motion: reduce)');

function render() {
  renderState();
  const stick = pinned;
  const list = layOut();
  const keys = new Set(list.map((block) => block.key));
  // Where the person's own messages are, to move them rather than jump.
  const places = new Map();
  for (const [key, { node }] of drawn) {
    if (!keys.has(key)) {
      node.remove();
      drawn.delete(key);
    } else if (key.startsWith('m:') && stick) places.set(key, node.getBoundingClientRect().top);
  }
  let place = log.firstChild;
  let added = 0;
  for (const block of list) {
    let held = drawn.get(block.key);
    const same = held && held.from.length === block.from.length && held.from.every((part, index) => part === block.from[index]);
    if (!same) {
      const [name, children] = draw(block);
      if (!held) {
        held = { node: el('article') };
        drawn.set(block.key, held);
        added += 1;
        if (ready && stick) {
          held.node.classList.add('new');
          // Moving a node in the page would play it again.
          held.node.addEventListener('animationend', ({ target }) => target.classList.remove('new'), { once: true });
        }
      }
      held.from = block.from;
      held.node.className = `${name}${held.node.classList.contains('new') ? ' new' : ''}`;
      held.node.replaceChildren(...children);
    }
    if (held.node === place) place = place.nextSibling;
    else log.insertBefore(held.node, place);
  }
  $('older').hidden = !live.more;
  $('older-end').hidden = live.more || !live.truncated || !live.items.size;
  app.classList.toggle('empty', !list.length);
  if (stick) toEnd();
  else if (added) showJump(true);
  if (stick && ready && !calm.matches) {
    for (const [key, top] of places) {
      const { node } = drawn.get(key);
      const moved = top - node.getBoundingClientRect().top;
      if (Math.abs(moved) > 4 && Math.abs(moved) < 600) {
        node.animate([{ transform: `translateY(${moved}px)` }, { transform: 'none' }], { duration: 260, easing: 'cubic-bezier(.2,.8,.2,1)' });
      }
    }
  }
  if (live.connected) ready = true;
}

// ---- Scrolling ----

const atEnd = () => scroll.scrollHeight - scroll.scrollTop - scroll.clientHeight < 90;

/** The person is at the newest message, and stays there while the keyboard,
 * the draft or the conversation changes size. */
let pinned = true;

function toEnd() {
  pinned = true;
  scroll.scrollTop = scroll.scrollHeight;
  showJump(false);
}

function showJump(fresh) {
  const away = !atEnd();
  $('jump').hidden = !away;
  if (!away) $('jump-text').textContent = '';
  else if (fresh) $('jump-text').textContent = 'New';
}

scroll.addEventListener(
  'scroll',
  () => {
    pinned = atEnd();
    showJump(false);
  },
  { passive: true },
);
new ResizeObserver(() => (pinned ? toEnd() : showJump(false))).observe(scroll);
$('jump').addEventListener('click', () => {
  scroll.scrollTo({ top: scroll.scrollHeight, behavior: calm.matches ? 'auto' : 'smooth' });
});

$('older').addEventListener('click', async () => {
  const first = live.items.values().next().value;
  if (!first) return;
  $('older').disabled = true;
  try {
    const response = await request(`/api/older?epoch=${encodeURIComponent(live.epoch)}&before=${encodeURIComponent(first.id)}`);
    // The page started over meanwhile: these no longer join what it holds.
    if (live.items.keys().next().value !== first.id) return;
    if (response.status === 409) {
      // wt keeps the newest items only, and this page holds older ones.
      live.more = false;
      live.truncated = true;
      return render();
    }
    if (!response.ok) throw new Error();
    const { items, more } = await response.json();
    if (live.items.keys().next().value !== first.id) return;
    live.items = new Map([...items.map((item) => [item.id, item]), ...live.items]);
    live.more = more;
    // Keep what is being read where it is.
    const from = scroll.scrollHeight - scroll.scrollTop;
    render();
    scroll.scrollTop = scroll.scrollHeight - from;
  } catch {
    problem('The laptop did not answer. Try again.');
  } finally {
    $('older').disabled = false;
  }
});

new ResizeObserver(([entry]) => {
  app.style.setProperty('--composer', `${entry.contentRect.height + 17}px`);
}).observe($('composer'));

// ---- The keyboard ----

// iOS lays the keyboard over the page and scrolls the page under it. The page
// takes the height that is left instead, only while the keyboard is up: iOS
// reports a stale height after it closes.
function fit() {
  const view = window.visualViewport;
  const covered = view && document.activeElement === text && window.innerHeight - view.height > 80;
  app.classList.toggle('keyboard', Boolean(covered));
  app.style.height = covered ? `${view.height}px` : '';
  app.style.transform = covered && view.offsetTop ? `translateY(${view.offsetTop}px)` : '';
}
window.visualViewport?.addEventListener('resize', fit);
window.visualViewport?.addEventListener('scroll', fit);
text.addEventListener('focus', fit);
text.addEventListener('blur', () => {
  fit();
  window.scrollTo(0, 0);
});

text.addEventListener('input', draftChanged);
text.addEventListener('keydown', (event) => {
  if (event.key !== 'Enter' || event.isComposing) return;
  // Return is a new line on a phone, and sends where there is a real keyboard.
  const keyboard = matchMedia('(hover: hover) and (pointer: fine)').matches;
  if (event.metaKey || event.ctrlKey || (keyboard && !event.shiftKey)) {
    event.preventDefault();
    submit();
  }
});
$('composer').addEventListener('submit', (event) => {
  event.preventDefault();
  submit();
});
// Keeps the keyboard up: a tap would take the focus from the text first.
$('send').addEventListener('pointerdown', (event) => event.preventDefault());
for (const choice of $('mode').children) {
  choice.addEventListener('pointerdown', (event) => event.preventDefault());
  choice.addEventListener('click', () => setSteering(choice.dataset.steer === '1'));
}

// ---- The menu ----

const menu = $('menu');
$('menu-open').addEventListener('click', () => {
  renderState();
  menu.showModal();
});
$('menu-close').addEventListener('click', () => menu.close());
menu.addEventListener('click', (event) => {
  if (event.target === menu) menu.close();
});

/** Acts on the second tap, so neither happens by accident. */
function twice(node, sure, act) {
  const label = node.textContent;
  let timer = 0;
  const reset = () => {
    clearTimeout(timer);
    timer = 0;
    node.textContent = label;
  };
  node.addEventListener('click', () => {
    if (!timer) {
      node.textContent = sure;
      timer = setTimeout(reset, 4000);
      return;
    }
    reset();
    act();
  });
  menu.addEventListener('close', reset);
}

twice($('compact'), 'Tap again to compact', () => {
  menu.close();
  send('/compact', false);
});
twice($('sign-out'), 'Tap again. Messages not handed over yet are not sent.', async () => {
  const { status } = await post('/api/sign-out');
  if (status !== 204 && status !== 401) {
    menu.close();
    return problem('Not signed out: the laptop did not answer.');
  }
  store.write('wt.outbox', []);
  menu.close();
  signOutHere();
});

// ---- Signing in ----

const code = $('code');

function signOutHere() {
  if (!signedIn) return;
  signedIn = false;
  line?.abort();
  live.items.clear();
  live.messages = [];
  live.answered.clear();
  live.marks = {};
  live.epoch = '';
  store.write('wt.seen', null);
  live.connected = null;
  ready = false;
  render();
  app.hidden = true;
  $('sign-in').hidden = false;
  const waiting = outbox().length;
  $('kept').hidden = !waiting;
  $('kept').textContent = waiting === 1 ? 'One message is kept here and sent once you sign in.' : `${waiting} messages are kept here and sent once you sign in.`;
  const installed = matchMedia('(display-mode: standalone)').matches || navigator.standalone;
  $('install').hidden = installed || !/iPhone|iPad/.test(navigator.userAgent);
}

code.addEventListener('input', () => {
  const letters = code.value.toUpperCase().replace(/[^A-Z0-9]/g, '').slice(0, 8);
  code.value = letters.length > 4 ? `${letters.slice(0, 4)}-${letters.slice(4)}` : letters;
  $('code-problem').textContent = '';
});

$('sign-in').addEventListener('submit', async (event) => {
  event.preventDefault();
  if (code.value.length < 9) {
    $('code-problem').textContent = 'The code has eight letters and digits.';
    return;
  }
  $('code-send').disabled = true;
  const name = /iPhone|iPad|Android|Macintosh|Windows/.exec(navigator.userAgent)?.[0].replace('Macintosh', 'Mac');
  const { status } = await post('/api/pair', { code: code.value, name: name ?? 'Phone' });
  $('code-send').disabled = false;
  if (status !== 204) {
    $('code-problem').textContent =
      status === 403
        ? 'That code did not work. Each one works once, for ten minutes. Run wt web pair again for a new one.'
        : 'The laptop did not answer. Try again.';
    return;
  }
  code.value = '';
  code.blur();
  signedIn = true;
  $('sign-in').hidden = true;
  app.hidden = false;
  connect();
});

// ---- Waking up ----

let hiddenAt = 0;
document.addEventListener('visibilitychange', () => {
  if (document.hidden) {
    hiddenAt = Date.now();
    keepSeen();
    return;
  }
  // A line that slept with the phone looks open and may be dead. Asking again
  // costs one small answer: it resumes from what this page holds.
  if (Date.now() - hiddenAt > 3000 || !live.connected) {
    failures = 0;
    connect();
  }
  drain();
});
window.addEventListener('online', connect);
window.addEventListener('pageshow', (event) => event.persisted && connect());
window.addEventListener('storage', render);

if ('serviceWorker' in navigator) {
  keepFiles(BUILD);
  // New files took over: start on them once nobody is looking.
  let replaced = false;
  let had = navigator.serviceWorker.controller;
  navigator.serviceWorker.addEventListener('controllerchange', () => {
    // The first one brings the files this page already has.
    replaced ||= Boolean(had);
    had = navigator.serviceWorker.controller;
  });
  document.addEventListener('visibilitychange', () => {
    if (replaced && document.hidden) location.reload();
  });
}
navigator.storage?.persist?.().catch(() => {});

text.value = store.read('wt.draft', '');
draftChanged();
showSeen();
render();
toEnd();
connect();
