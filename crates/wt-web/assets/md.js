// Markdown as DOM nodes. The text comes from an agent that reads the web, so
// it only ever becomes text: no HTML is parsed, and a link is http(s) only.

export function el(name, attributes = {}, ...children) {
  const node = document.createElement(name);
  for (const [key, value] of Object.entries(attributes)) {
    if (value === true) node.setAttribute(key, '');
    else if (value !== false && value != null) node.setAttribute(key, value);
  }
  node.append(...children);
  return node;
}

function link(url, children) {
  let parsed;
  try {
    parsed = new URL(url);
  } catch {
    return null;
  }
  if (parsed.protocol !== 'https:' && parsed.protocol !== 'http:') return null;
  return el('a', { href: parsed.href, target: '_blank', rel: 'noopener noreferrer' }, ...children);
}

const INLINE = new RegExp(
  [
    '(?<!`)(`{1,3})(?!`)([\\s\\S]*?[^`])\\1(?!`)', // 1, 2: code
    '\\[([^\\]\\n]{1,500})\\]\\(<?([^\\s)>]+)>?(?:\\s+"[^"\\n]*")?\\)', // 3, 4: link
    '(https?:\\/\\/[^\\s<>`]+)', // 5: bare link
    '\\*\\*(?=\\S)([\\s\\S]*?\\S)\\*\\*', // 6: bold
    '(?<![\\w*])\\*(?=[^\\s*])([^*\\n]*[^\\s*])\\*(?![\\w*])', // 7: italic
    '(?<!\\w)_(?=[^\\s_])([^_\\n]*[^\\s_])_(?!\\w)', // 8: italic
    '~~(?=\\S)([\\s\\S]*?\\S)~~', // 9: struck out
    '\\\\([\\\\`*_{}\\[\\]()#+.!|~-])', // 10: escaped
  ].join('|'),
  'g',
);

export function inline(text) {
  const nodes = [];
  let end = 0;
  for (const match of text.matchAll(INLINE)) {
    const [whole, , code, label, target, bare, bold, star, under, struck, escaped] = match;
    let node = null;
    let taken = whole.length;
    if (code !== undefined) node = el('code', {}, code.replace(/^ (.*\S.*) $/, '$1'));
    else if (label !== undefined) node = link(target, inline(label));
    else if (bare !== undefined) {
      let url = bare.replace(/[.,;:!?'"*_~]+$/, '');
      // A closing bracket is the sentence's unless the link opened it.
      let extra = url.split(/[)\]]/).length - url.split(/[([]/).length;
      for (; extra > 0 && /[)\]]$/.test(url); extra -= 1) url = url.slice(0, -1);
      taken = url.length;
      node = link(url, [url]);
    } else if (bold !== undefined) node = el('strong', {}, ...inline(bold));
    else if (star !== undefined || under !== undefined) node = el('em', {}, ...inline(star ?? under));
    else if (struck !== undefined) node = el('del', {}, ...inline(struck));
    else if (escaped !== undefined) node = escaped;
    if (node === null) continue;
    if (match.index > end) nodes.push(text.slice(end, match.index));
    nodes.push(node);
    end = match.index + taken;
  }
  if (end < text.length) nodes.push(text.slice(end));
  return nodes;
}

const FENCE = /^( {0,3})(`{3,}|~{3,})([^`]*)$/;
const HEADING = /^ {0,3}(#{1,6})\s+(.*)$/;
const RULE = /^ {0,3}([-*_])(\s*\1){2,}\s*$/;
const ITEM = /^(\s*)([-*+]|\d{1,9}[.)])(\s+|$)(.*)$/;
const QUOTE = /^ {0,3}>\s?(.*)$/;
const TABLE_RULE = /^\s*\|?\s*:?-+:?\s*(\|\s*:?-+:?\s*)*\|?\s*$/;

const width = (space) => space.replace(/\t/g, '    ').length;

function cells(line) {
  const text = line.trim().replace(/^\|/, '').replace(/(?<!\\)\|$/, '');
  const found = [''];
  let code = false;
  for (let at = 0; at < text.length; at += 1) {
    const letter = text[at];
    if (letter === '`') code = !code;
    if (letter === '\\' && text[at + 1] === '|') {
      found[found.length - 1] += '|';
      at += 1;
    } else if (letter === '|' && !code) found.push('');
    else found[found.length - 1] += letter;
  }
  return found.map((cell) => cell.trim());
}

/** The blocks of `lines`, as nodes. */
function blocks(lines, depth) {
  const nodes = [];
  let at = 0;
  while (at < lines.length) {
    const line = lines[at];
    if (!line.trim()) {
      at += 1;
      continue;
    }
    const fence = FENCE.exec(line);
    if (fence) {
      const body = [];
      const close = new RegExp(`^ {0,3}${fence[2][0]}{${fence[2].length},}\\s*$`);
      for (at += 1; at < lines.length && !close.test(lines[at]); at += 1) {
        body.push(lines[at].slice(Math.min(fence[1].length, lines[at].search(/\S|$/))));
      }
      at += 1;
      nodes.push(codeBlock(body.join('\n'), fence[3].trim().split(/\s/, 1)[0]));
      continue;
    }
    const heading = HEADING.exec(line);
    if (heading) {
      nodes.push(el(`h${Math.min(6, heading[1].length + 1)}`, {}, ...inline(heading[2].trimEnd().replace(/(^|\s)#+$/, '').trimEnd())));
      at += 1;
      continue;
    }
    if (RULE.test(line)) {
      nodes.push(el('hr'));
      at += 1;
      continue;
    }
    if (QUOTE.test(line) && depth < 8) {
      const body = [];
      for (; at < lines.length && QUOTE.test(lines[at]); at += 1) body.push(QUOTE.exec(lines[at])[1]);
      nodes.push(el('blockquote', {}, ...blocks(body, depth + 1)));
      continue;
    }
    if (line.includes('|') && at + 1 < lines.length && lines[at + 1].includes('-') && TABLE_RULE.test(lines[at + 1])) {
      const head = cells(line);
      if (head.length === cells(lines[at + 1]).length) {
        const rows = [];
        for (at += 2; at < lines.length && lines[at].includes('|') && lines[at].trim(); at += 1) rows.push(cells(lines[at]));
        const row = (kind, values) => el('tr', {}, ...head.map((_, index) => el(kind, {}, ...inline(values[index] ?? ''))));
        nodes.push(
          el('div', { class: 'table' }, el('table', {}, el('thead', {}, row('th', head)), el('tbody', {}, ...rows.map((values) => row('td', values))))),
        );
        continue;
      }
    }
    if (ITEM.test(line) && depth < 8) {
      const read = list(lines, at, depth);
      nodes.push(read.node);
      at = read.at;
      continue;
    }
    const text = [];
    for (; at < lines.length && lines[at].trim(); at += 1) {
      const here = lines[at];
      if (text.length && (FENCE.test(here) || HEADING.test(here) || QUOTE.test(here) || ITEM.test(here) || RULE.test(here))) break;
      text.push(here.trim());
    }
    nodes.push(el('p', {}, ...inline(text.join('\n'))));
  }
  return nodes;
}

function list(lines, start, depth) {
  const first = ITEM.exec(lines[start]);
  const indent = width(first[1]);
  const ordered = /\d/.test(first[2]);
  const node = el(ordered ? 'ol' : 'ul', { start: ordered && parseInt(first[2], 10) !== 1 ? parseInt(first[2], 10) : null });
  let at = start;
  while (at < lines.length) {
    const item = ITEM.exec(lines[at]);
    if (!item || width(item[1]) > indent + 1 || width(item[1]) < indent || /\d/.test(item[2]) !== ordered) break;
    const inner = width(item[1]) + item[2].length + 1;
    const body = [item[4]];
    for (at += 1; at < lines.length; at += 1) {
      const next = lines[at];
      if (!next.trim()) {
        // A blank line ends the item unless what follows is still inside it.
        const after = lines.slice(at + 1).find((line) => line.trim());
        if (after === undefined || width(/^\s*/.exec(after)[0]) < inner) break;
        body.push('');
        continue;
      }
      const lead = width(/^\s*/.exec(next)[0]);
      if (lead <= indent + 1 && ITEM.test(next)) break;
      if (lead < indent + 2 && (body.at(-1) === '' || HEADING.test(next) || FENCE.test(next) || QUOTE.test(next))) break;
      body.push(next.slice(Math.min(inner, next.search(/\S|$/))));
    }
    const task = /^\[([ xX])\]\s+(.*)$/.exec(body[0]);
    if (task) body[0] = `${task[1] === ' ' ? '☐' : '☑'} ${task[2]}`;
    const children = blocks(body, depth + 1);
    // One paragraph is the item's own text.
    if (children[0]?.tagName === 'P') children.splice(0, 1, ...children[0].childNodes);
    node.append(el('li', {}, ...children));
    let next = at;
    while (next < lines.length && !lines[next].trim()) next += 1;
    if (next === at) continue;
    const following = next < lines.length ? ITEM.exec(lines[next]) : null;
    if (!following || width(following[1]) < indent || width(following[1]) > indent + 1) break;
    at = next;
  }
  return { node, at };
}

function codeBlock(text, language) {
  const copy = el('button', { class: 'copy', type: 'button', 'aria-label': 'Copy this code' }, 'Copy');
  copy.addEventListener('click', async () => {
    try {
      await navigator.clipboard.writeText(text);
      copy.textContent = 'Copied';
    } catch {
      copy.textContent = 'Not copied';
    }
    setTimeout(() => (copy.textContent = 'Copy'), 1500);
  });
  return el('figure', { class: 'code' }, el('figcaption', {}, el('span', {}, language || ''), copy), el('pre', {}, el('code', {}, text)));
}

export function markdown(text) {
  return blocks(text.replace(/\r\n?/g, '\n').split('\n'), 0);
}
