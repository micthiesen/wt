// wt's Claude Code mod. wt starts each Claude session with this directory
// as a --plugin-dir and WT_CLAUDE_INBOX naming the session's inbox. The mod
// submits each message wt leaves there as the person's own words, so it
// arrives as an ordinary prompt: no paste tag, no framing, the draft in the
// input box untouched, queued behind a running turn (or, for a message wt
// marks steer, taken into the running turn after its tool calls, which
// interrupts nothing). Protocol, all under the inbox: wt writes
// new/<id>.json; the mod claims it by renaming it to cur/<id>.json, then
// writes cur/<id>.result. A rename is atomic, so wt can withdraw an
// unclaimed message by renaming it away, and exactly one side gets it.
// ready is rewritten every few seconds so wt can tell the mod is running in
// the live process. plugin.rs is wt's side of it.

const PROTOCOL = 1
// Tells wt this mod honours a message's steer flag; an older mod's ready
// lacks it, and wt queues instead of asking it to steer.
const STEERS = true
// Tells wt this mod answers a settings query (see readSettings); wt asks
// nothing of a mod whose ready lacks it.
const SETTINGS = true
const POLL_MS = 250
const HEARTBEAT_MS = 5000
// Refusals that mean nothing was queued: after a Stop (Esc) Claude Code
// refuses work a mod starts until the person types, and drops what a mod
// had queued.
const REMOVED = 'was removed from the queue before it ran'
const STOPPED = ['the session was stopped and nobody has sent input since', REMOVED]
// A prompt removed from the queue had been recorded as queued, so wt has
// already reported it delivered and nothing else will send it: it is held
// here and submitted again at this interval until Claude Code takes it.
const RETRY_MS = 5000

let inbox = null
let draining = false
let lastBeat = 0
let held = []
let lastRetry = 0

export function register(on) {
  on('session.start', async ($, e, next) => {
    if (inbox === null) {
      const dir = await $.env.get('WT_CLAUDE_INBOX')
      if (dir) {
        inbox = dir
        $.clock.every(POLL_MS, () => tick($))
      }
    }
    // A failed write must not keep the session's other handlers from
    // running; the next tick writes it.
    if (inbox) await beat($).catch(() => {})
    return next(e)
  })
}

async function beat($) {
  lastBeat = await $.clock.now()
  await $.fs.write(inbox + '/ready', JSON.stringify({ protocol: PROTOCOL, at: lastBeat, steer: STEERS, settings: SETTINGS }))
}

async function tick($) {
  if (draining) return
  draining = true
  try {
    const now = await $.clock.now()
    if (now - lastBeat >= HEARTBEAT_MS) await beat($)
    if (held.length > 0 && now - lastRetry >= RETRY_MS) {
      lastRetry = now
      const again = held
      held = []
      // Not awaited, as in claim.
      for (const one of again) void deliver($, one.id, one.message, true)
    }
    const entries = await $.fs.list(inbox + '/new')
    const names = entries
      .filter((entry) => entry.kind === 'file' && entry.name.endsWith('.json'))
      .map((entry) => entry.name)
      .sort()
    for (const name of names) await claim($, name)
  } catch {
    // The next tick tries again; wt withdraws what stays unclaimed.
  } finally {
    draining = false
  }
}

async function claim($, name) {
  const id = name.slice(0, -'.json'.length)
  const taken = inbox + '/cur/' + name
  try {
    await $.fs.rename(inbox + '/new/' + name, taken)
  } catch {
    return // wt withdrew it first
  }
  let message
  try {
    message = JSON.parse(await $.fs.read(taken))
  } catch (err) {
    await answer($, id, { refused: 'unreadable message: ' + reason(err) })
    return
  }
  if (message.settings === true) {
    await answer($, id, await readSettings($))
    return
  }
  // Not awaited: a prompt's submit resolves only when its turn starts.
  void deliver($, id, message)
}

async function deliver($, id, message, again) {
  let result
  try {
    if (typeof message.command === 'string') {
      const commands = await $.command.list()
      if (!commands.some((command) => command.name === message.command)) {
        result = { refused: 'this session has no /' + message.command + ' command' }
      } else {
        await $.command.run({ command: message.command, args: message.args ?? '' })
        result = { submitted: true }
      }
    } else {
      // wait: false enters the running turn once its tool calls finish;
      // with no turn running it starts one, as a queued prompt would.
      const args = { text: message.text, asUser: true }
      if (message.steer === true) args.wait = false
      const sent = await $.prompt.submit(args)
      result = sent && typeof sent.drop === 'string' ? { dropped: sent.drop } : { submitted: true }
    }
  } catch (err) {
    const why = reason(err)
    result = STOPPED.some((text) => why.includes(text)) ? { dropped: why } : { error: why }
  }
  // A first refusal after a Stop queued nothing and is wt's to send another
  // way; once held, either refusal only means the person has not typed yet.
  // A message with hold: false has a sender who sees that it was removed and
  // sends it again, so holding it would submit it twice.
  const refusal = message.hold !== false && typeof message.text === 'string' && typeof result.dropped === 'string' ? result.dropped : ''
  if (again ? STOPPED.some((text) => refusal.includes(text)) : refusal.includes(REMOVED)) {
    if (held.length === 0) lastRetry = await $.clock.now()
    held.push({ id, message })
    return
  }
  await answer($, id, result)
}

// What a restart would lose or change: the unsent draft (its length only),
// the permission mode, the model, and the permission rules and directories
// granted for this session alone. `sessionGrants` is null when the engine
// does not say.
async function readSettings($) {
  try {
    const box = await $.prompt.read()
    const mode = await $.state.get({ plugin: 'engine', key: 'mode' })
    const rules = await $.state.get({ plugin: 'engine', key: 'rules' })
    const model = await $.session.model()
    const granted = rules.value === undefined
      ? null
      : rules.value.rules.filter((rule) => rule.source === 'session').length +
        rules.value.directories.filter((dir) => dir.source === 'session').length
    return {
      settings: {
        draftChars: box.text.length,
        mode: typeof mode.value === 'string' ? mode.value : null,
        model: typeof model === 'string' ? model : null,
        sessionGrants: granted,
      },
    }
  } catch (err) {
    return { error: reason(err) }
  }
}

async function answer($, id, result) {
  const done = inbox + '/cur/' + id + '.result'
  try {
    await $.fs.write(done + '.tmp', JSON.stringify(result))
    await $.fs.rename(done + '.tmp', done)
  } catch {
    // wt confirms against the transcript when no result arrives.
  }
}

function reason(err) {
  return String((err && err.message) || err)
}
