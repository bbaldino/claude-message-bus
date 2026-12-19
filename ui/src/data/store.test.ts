import { beforeEach, expect, test, vi } from 'vitest'
import { RAIL_EVENT_THROTTLE_MS, createStore } from './store'
import { createParticipant } from './participant'
import type { SendOutcome } from './participant'
import { writeSendAs } from '../composer/identity'
import type { RailSummary } from '../types/RailSummary'

const emptyRail: RailSummary = { rooms: [], agents: [], relayers: [] }
const noMessages = async () => []
const noEvents = async () => []
// None of the tests in this file exercise the hide control — it lives in its
// own suite (Transcript.test.tsx). This is just the required dep, satisfied
// with a no-op so every `createStore` call here keeps compiling.
const noSetHidden = async () => {}

function fakeLive() {
  const handlers: Record<string, (p: unknown) => void> = {}
  return {
    on(kind: string, fn: (p: unknown) => void) {
      handlers[kind] = fn
    },
    emit(kind: string, payload: unknown) {
      handlers[kind]?.(payload)
    },
    watchRoom: vi.fn(),
    unwatchRoom: vi.fn(),
    start: vi.fn(),
    stop: vi.fn(),
  }
}

// Mirrors `fakeLive` above: `register` defaults to resolving with whatever
// name it was asked for (as the real bus does absent a collision), and
// `send` resolves with `sendResult`, which individual tests mutate before
// calling `store.send`/`store.retry` — the same "shared fake, per-test
// override" shape `live.emit` gives the tests for push frames.
function fakeParticipant() {
  const p = {
    sendResult: { ok: true, msgId: 1, deliveredTo: [], queuedFor: [] } as SendOutcome,
    register: vi.fn(async (name: string) => name),
    send: vi.fn(async () => p.sendResult),
    close: vi.fn(),
    // Defaults to connected, same as a fresh registration in the real module —
    // individual tests (see the Critical-1 regression test below) override this
    // to simulate the socket having closed underneath an already-assigned name.
    isConnected: vi.fn(() => true),
  }
  return p
}

let live: ReturnType<typeof fakeLive>
let participant: ReturnType<typeof fakeParticipant>

beforeEach(() => {
  live = fakeLive()
  participant = fakeParticipant()
  // `ensureRegistered` reads the operator's chosen name from localStorage
  // (see `composer/identity.ts`); a send with no name set fails with 'no
  // name set' rather than reaching `participant.register` at all, so the
  // send/retry tests need a name on record the same way a real tab would
  // after the operator set one.
  localStorage.clear()
  writeSendAs('bbaldino')
})

// Shared deps for the send/retry/dedup tests below: the same `live` and
// `participant` fakes `beforeEach` resets per test, plus the same no-op
// rail/messages/events fetches every other test in this file already uses.
// Individual tests override what they need to (a local `live`, a custom
// `fetchMessages`, ...) the same way the pre-existing tests below do by
// passing their own object to `createStore` directly.
function makeStore(overrides: Partial<Parameters<typeof createStore>[0]> = {}) {
  return createStore({
    setRoomHidden: noSetHidden,
    live,
    fetchRail: async () => emptyRail,
    fetchMessages: noMessages,
    fetchEvents: noEvents,
    participant,
    ...overrides,
  })
}

// Flushes a macrotask, not just a microtask — the repair path chains a
// `Promise.all` through a `.then`-equivalent `await`, which outlasts one or
// two bare `Promise.resolve()` ticks. A `setTimeout(0)` reliably drains every
// pending microtask ahead of it.
const flush = () => new Promise((resolve) => setTimeout(resolve, 0))

test('a pushed event lands in the log', () => {
  const store = createStore({
    setRoomHidden: noSetHidden,
    live,
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: noMessages,
    fetchEvents: noEvents,
  })
  live.emit('event', {
    type: 'event',
    id: 1,
    kind: 'room_joined',
    agent: 'caas',
    room: 'protocol',
    detail: {},
    created_at: 1,
  })
  expect(store.getState().events[0].kind).toBe('room_joined')
  expect(store.getState().events[0].createdAt).toBe(1)
})

test('a presence push flips an agent online', () => {
  const store = createStore({
    setRoomHidden: noSetHidden,
    live,
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: noMessages,
    fetchEvents: noEvents,
  })
  store.setState({
    rail: {
      rooms: [],
      agents: [
        {
          name: 'caas',
          host: 'h',
          version: null,
          online: false,
          isHuman: false,
          isRelayer: false,
          lastSeen: 1,
          buckets: [],
          status: null,
        },
      ],
      relayers: [],
    },
  })
  // `last_seen`, not `lastSeen`: FromBus is snake_case on the wire because
  // `rename_all` on an enum does not reach variant fields. This fixture is the
  // only place the presence wire shape is pinned, so it has to be the real one.
  live.emit('presence', { type: 'presence', name: 'caas', host: 'h', online: true, last_seen: 2 })
  expect(store.getState().rail?.agents[0].online).toBe(true)
})

test('a status push patches the matching rail agent, leaving the other untouched', () => {
  const store = createStore({
    setRoomHidden: noSetHidden,
    live,
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: noMessages,
    fetchEvents: noEvents,
  })
  const otherStatus = {
    state: 'idle' as const,
    since: 1,
    last_heartbeat: null,
    reason: null,
    message: null,
    text: null,
    text_at: null,
    quiet: false,
  }
  store.setState({
    rail: {
      rooms: [],
      agents: [
        {
          name: 'caas',
          host: 'h',
          version: null,
          online: true,
          isHuman: false,
          isRelayer: false,
          lastSeen: 1,
          buckets: [],
          status: null,
        },
        {
          name: 'other',
          host: 'h',
          version: null,
          online: true,
          isHuman: false,
          isRelayer: false,
          lastSeen: 1,
          buckets: [],
          status: otherStatus,
        },
      ],
      relayers: [],
    },
  })
  const newStatus = {
    state: 'blocked_on_human' as const,
    since: 2,
    last_heartbeat: null,
    reason: 'permission_prompt',
    message: null,
    text: null,
    text_at: null,
    quiet: false,
  }
  live.emit('status', { type: 'status', name: 'caas', status: newStatus })
  const agents = store.getState().rail?.agents
  expect(agents?.find((a) => a.name === 'caas')?.status).toEqual(newStatus)
  expect(agents?.find((a) => a.name === 'other')?.status).toEqual(otherStatus)
})

test('a dropped socket surfaces as disconnected', () => {
  const store = createStore({
    setRoomHidden: noSetHidden,
    live,
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: noMessages,
    fetchEvents: noEvents,
  })
  live.emit('connection', 'disconnected')
  expect(store.getState().connection).toBe('disconnected')
})

test('a pushed message is normalised into the stored message shape', () => {
  const store = createStore({
    setRoomHidden: noSetHidden,
    live,
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: noMessages,
    fetchEvents: noEvents,
  })
  store.selectRoom('protocol')
  live.emit('message', {
    type: 'message',
    id: 7,
    room: 'protocol',
    from: 'caas',
    text: 'hello',
    done: false,
    human: false,
    relayed: false,
  })
  const m = store.getState().messages[0]
  expect(m.body).toBe('hello')
  expect(typeof m.createdAt).toBe('number')
})

test('a pushed message keeps its attachments in the stored shape', () => {
  const store = createStore({
    setRoomHidden: noSetHidden,
    live,
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: noMessages,
    fetchEvents: noEvents,
  })
  store.selectRoom('protocol')
  live.emit('message', {
    type: 'message',
    id: 8,
    room: 'protocol',
    from: 'caas',
    text: 'see',
    done: false,
    human: false,
    relayed: false,
    files: [{ key: 'shot.png', content_type: 'image/png', size: 4, sha256: 'ab' }],
  })
  // A bus that predates attachments sends no `files` at all.
  live.emit('message', {
    type: 'message',
    id: 9,
    room: 'protocol',
    from: 'caas',
    text: 'plain',
    done: false,
    human: false,
    relayed: false,
  })
  const [withFile, plain] = store.getState().messages
  expect(withFile.files).toEqual([
    { key: 'shot.png', contentType: 'image/png', size: 4, sha256: 'ab' },
  ])
  expect(plain.files).toEqual([])
})

test('a pushed message for another room never enters the transcript', () => {
  // The socket keeps a `Watch` for every room the operator has visited and the
  // protocol has no `Unwatch`, so pushes for rooms other than the open one keep
  // arriving. They must not land in a transcript that has just been cleared for
  // a different room — they would read as current traffic in the wrong place.
  const store = createStore({
    setRoomHidden: noSetHidden,
    live,
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: noMessages,
    fetchEvents: noEvents,
  })
  store.selectRoom('protocol')
  live.emit('message', {
    type: 'message',
    id: 9,
    room: 'other-room',
    from: 'caas',
    text: 'not here',
    done: false,
    human: false,
    relayed: false,
  })
  expect(store.getState().messages).toEqual([])
})

test('selecting null clears the room and unwatches, without watching anything new', () => {
  const store = createStore({
    setRoomHidden: noSetHidden,
    live,
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: noMessages,
    fetchEvents: noEvents,
  })
  store.selectRoom('protocol')
  store.selectRoom(null)
  expect(store.getState().room).toBeNull()
  expect(live.unwatchRoom).toHaveBeenCalledOnce()
  // Only the two selectRoom calls above should have touched watchRoom, and
  // only with the real room — clearing must not also call watchRoom.
  expect(live.watchRoom).toHaveBeenCalledExactlyOnceWith('protocol')
})

test('subscribers are notified when state changes', () => {
  const store = createStore({
    setRoomHidden: noSetHidden,
    live,
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: noMessages,
    fetchEvents: noEvents,
  })
  const seen = vi.fn()
  store.subscribe(seen)
  live.emit('connection', 'reconnecting')
  expect(seen).toHaveBeenCalled()
})

test('selecting a room loads its history and its events', async () => {
  const messages = [
    {
      id: 1,
      room: 'protocol',
      from: 'caas',
      body: 'hi',
      done: false,
      human: false,
      relayed: false,
      createdAt: 1,
      files: [],
    },
  ]
  const events = [
    { id: 9, kind: 'message_sent', agent: 'caas', room: 'protocol', detail: {}, createdAt: 1 },
  ]
  const store = createStore({
    setRoomHidden: noSetHidden,
    live: fakeLive(),
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: async () => messages,
    fetchEvents: async () => events,
  })
  await store.selectRoom('protocol')
  expect(store.getState().messages).toEqual(messages)
  expect(store.getState().roomEvents).toEqual(events)
})

test('a live event for the open room lands in roomEvents, one for another room does not', () => {
  const live = fakeLive()
  const store = createStore({
    setRoomHidden: noSetHidden,
    live,
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: async () => [],
    fetchEvents: async () => [],
  })
  store.setState({ room: 'protocol' })
  live.emit('event', {
    type: 'event',
    id: 1,
    kind: 'joined',
    agent: 'caas',
    room: 'protocol',
    detail: {},
    created_at: 1,
  })
  live.emit('event', {
    type: 'event',
    id: 2,
    kind: 'joined',
    agent: 'hub',
    room: 'other',
    detail: {},
    created_at: 2,
  })
  // The global feed takes both — it is the `whole bus` dock scope.
  expect(store.getState().events).toHaveLength(2)
  // The room-scoped list takes only the open room's.
  expect(store.getState().roomEvents.map((e) => e.id)).toEqual([1])
})

test('loadOlder prepends a page and stops when a short page comes back', async () => {
  let call = 0
  const store = createStore({
    setRoomHidden: noSetHidden,
    live: fakeLive(),
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: async (_room, _limit, before) => {
      call++
      if (before === undefined) {
        return Array.from({ length: 100 }, (_, i) => msg(i + 100))
      }
      return [msg(1), msg(2)] // short page — the beginning
    },
    fetchEvents: async () => [],
  })
  await store.selectRoom('protocol')
  expect(store.getState().hasMoreHistory).toBe(true)
  await store.loadOlder()
  expect(store.getState().messages[0].id).toBe(1)
  expect(store.getState().hasMoreHistory).toBe(false)
  expect(call).toBe(2)
})

function msg(id: number) {
  return {
    id,
    room: 'protocol',
    from: 'caas',
    body: `m${id}`,
    done: false,
    human: false,
    relayed: false,
    createdAt: id,
    files: [],
  }
}

test('selecting null while a room load is in flight leaves state cleared, not repopulated', async () => {
  // A promise resolved manually from the test, rather than fake timers, makes
  // the race explicit: the `protocol` fetch is still pending when `null` is
  // selected, and only resolves afterwards.
  let resolveMessages: (messages: ReturnType<typeof msg>[]) => void = () => {}
  const store = createStore({
    setRoomHidden: noSetHidden,
    live: fakeLive(),
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: () =>
      new Promise<ReturnType<typeof msg>[]>((resolve) => {
        resolveMessages = resolve
      }),
    fetchEvents: async () => [],
  })
  const loading = store.selectRoom('protocol')
  await store.selectRoom(null)
  resolveMessages([msg(1)])
  await loading
  expect(store.getState().room).toBeNull()
  expect(store.getState().messages).toEqual([])
  expect(store.getState().roomEvents).toEqual([])
  // The stale 'protocol' load resolving after the `null` deselection must not
  // stamp 'ready' over it — `null` has no room to have loaded, so this stays
  // at the 'loading' the synchronous part of the `null` selection set.
  expect(store.getState().roomLoad).toBe('loading')
})

test('a room load that rejects after a newer selection has landed does not stamp failed over it', async () => {
  // Mirrors the race above, but for the failure path: `protocol`'s fetch is
  // still pending — and will reject — when `other` is selected and finishes
  // first. The stale rejection landing afterwards must not overwrite `other`'s
  // now-settled 'ready' state with 'failed'.
  let rejectProtocol: (err: unknown) => void = () => {}
  const store = createStore({
    setRoomHidden: noSetHidden,
    live: fakeLive(),
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: async (room) => {
      if (room === 'protocol') {
        return new Promise<ReturnType<typeof msg>[]>((_resolve, reject) => {
          rejectProtocol = reject
        })
      }
      return [msg(1)]
    },
    fetchEvents: async () => [],
  })
  const failing = store.selectRoom('protocol')
  await store.selectRoom('other')
  rejectProtocol(new Error('boom'))
  await failing
  expect(store.getState().room).toBe('other')
  expect(store.getState().roomLoad).toBe('ready')
  expect(store.getState().messages).toEqual([msg(1)])
})

test('loadOlder in flight when the room changes clears loadingOlder and a later loadOlder for the new room still fetches', async () => {
  let resolveProtocolOlder: (messages: ReturnType<typeof msg>[]) => void = () => {}
  let otherOlderCalls = 0
  const otherMsg = (id: number) => ({
    id,
    room: 'other',
    from: 'caas',
    body: `o${id}`,
    done: false,
    human: false,
    relayed: false,
    createdAt: id,
    files: [],
  })
  const store = createStore({
    setRoomHidden: noSetHidden,
    live: fakeLive(),
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: async (room, _limit, before) => {
      if (room === 'protocol') {
        if (before === undefined) {
          return Array.from({ length: 100 }, (_, i) => msg(i + 100))
        }
        return new Promise<ReturnType<typeof msg>[]>((resolve) => {
          resolveProtocolOlder = resolve
        })
      }
      // room === 'other'
      if (before === undefined) {
        return Array.from({ length: 100 }, (_, i) => otherMsg(i + 1000))
      }
      otherOlderCalls++
      return [otherMsg(1), otherMsg(2)]
    },
    fetchEvents: async () => [],
  })

  await store.selectRoom('protocol')
  const olderLoad = store.loadOlder() // starts the slow protocol fetch; sets loadingOlder true
  await store.selectRoom('other') // switches rooms while the protocol fetch is still pending
  resolveProtocolOlder([msg(1), msg(2)]) // let the stale fetch resolve after the switch
  await olderLoad

  expect(store.getState().loadingOlder).toBe(false)
  expect(store.getState().room).toBe('other')

  await store.loadOlder()
  expect(otherOlderCalls).toBe(1)
})

test('an interleaved start()/stop()/start() during the initial fetch leaves no leaked interval', async () => {
  // React StrictMode double-invokes the mount effect in dev: start(); stop();
  // start() — all three synchronous, before the first fetchRail() promise
  // settles. `start()` is async and only assigns `timer` after awaiting
  // fetchRail, so the `stop()` in the middle used to find `timer` still null
  // and its `clearInterval` was a no-op — leaving the first start()'s interval
  // running forever once the second start() overwrote the `timer` variable.
  vi.useFakeTimers()
  try {
    let calls = 0
    const fetchRail = () =>
      new Promise<RailSummary>((resolve) => {
        calls++
        queueMicrotask(() => resolve(emptyRail))
      })
    const store = createStore({
      setRoomHidden: noSetHidden,
      live,
      fetchRail,
      fetchMessages: noMessages,
      fetchEvents: noEvents,
      participant,
    })

    const first = store.start()
    store.stop()
    const second = store.start()
    await Promise.all([first, second])

    // Only the surviving (second) start() should have installed an interval.
    expect(vi.getTimerCount()).toBe(1)

    calls = 0
    vi.advanceTimersByTime(25_000)
    expect(calls).toBe(1)

    store.stop()
    expect(vi.getTimerCount()).toBe(0)
  } finally {
    vi.useRealTimers()
  }
})

test('a reconnect after a failed room load repairs the transcript', async () => {
  // First call fails (the bus is down), second call (the repair) succeeds.
  let call = 0
  const messages = [msg(1)]
  const events = [
    { id: 9, kind: 'message_sent', agent: 'caas', room: 'protocol', detail: {}, createdAt: 1 },
  ]
  const store = createStore({
    setRoomHidden: noSetHidden,
    live,
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: async () => {
      call++
      if (call === 1) throw new Error('boom')
      return messages
    },
    fetchEvents: async () => events,
  })
  await store.selectRoom('protocol')
  expect(store.getState().roomLoad).toBe('failed')

  // A reconnect: the connection transitions into 'live'.
  live.emit('connection', 'reconnecting')
  live.emit('connection', 'live')
  // The repair fetch is async; let it settle.
  await flush()

  expect(store.getState().roomLoad).toBe('ready')
  expect(store.getState().messages).toEqual(messages)
  expect(store.getState().roomEvents).toEqual(events)
})

test('a healthy reconnect does not refetch a transcript that already loaded', async () => {
  let call = 0
  const store = createStore({
    setRoomHidden: noSetHidden,
    live,
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: async () => {
      call++
      return [msg(1)]
    },
    fetchEvents: async () => [],
  })
  await store.selectRoom('protocol')
  expect(call).toBe(1)
  expect(store.getState().roomLoad).toBe('ready')

  live.emit('connection', 'reconnecting')
  live.emit('connection', 'live')
  await flush()

  // The transcript already loaded successfully — a reconnect must not throw
  // it away and refetch.
  expect(call).toBe(1)
})

test('a reconnect repair is a no-op when no room is selected', async () => {
  let call = 0
  const store = createStore({
    setRoomHidden: noSetHidden,
    live,
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: async () => {
      call++
      return []
    },
    fetchEvents: async () => [],
  })
  live.emit('connection', 'reconnecting')
  live.emit('connection', 'live')
  await flush()
  expect(call).toBe(0)
  expect(store.getState().room).toBeNull()
})

test('re-rendering at live (no transition) does not repair anything', async () => {
  let call = 0
  const store = createStore({
    setRoomHidden: noSetHidden,
    live,
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: async () => {
      call++
      if (call === 1) throw new Error('boom')
      return [msg(1)]
    },
    fetchEvents: async () => [],
  })
  await store.selectRoom('protocol')
  expect(store.getState().roomLoad).toBe('failed')
  expect(call).toBe(1)

  // Already 'live' from store creation's default state ('reconnecting')...
  // emit 'live' once to actually transition, then emit 'live' again with no
  // change in between — the second emit is a re-render at the same value,
  // not a transition, and must not trigger a second repair on top of the
  // first (which is still in flight when the second 'live' lands, since no
  // await has happened yet).
  live.emit('connection', 'live')
  live.emit('connection', 'live')
  await flush()

  expect(call).toBe(2)
  expect(store.getState().roomLoad).toBe('ready')
})

test('a reconnect repair racing a newer room switch does not overwrite it', async () => {
  // 'protocol' failed to load. A reconnect fires the repair fetch for
  // 'protocol', but before it resolves the operator switches to 'other'.
  // The stale repair landing afterwards must not stamp over 'other'.
  let resolveRepair: (messages: ReturnType<typeof msg>[]) => void = () => {}
  let protocolCalls = 0
  const store = createStore({
    setRoomHidden: noSetHidden,
    live,
    participant,
    fetchRail: async () => emptyRail,
    fetchMessages: async (room) => {
      if (room === 'protocol') {
        protocolCalls++
        if (protocolCalls === 1) throw new Error('boom')
        return new Promise<ReturnType<typeof msg>[]>((resolve) => {
          resolveRepair = resolve
        })
      }
      return [msg(2)]
    },
    fetchEvents: async () => [],
  })
  await store.selectRoom('protocol')
  expect(store.getState().roomLoad).toBe('failed')

  live.emit('connection', 'reconnecting')
  live.emit('connection', 'live')
  await flush() // let the repair's fetch call happen (still pending)

  await store.selectRoom('other')
  resolveRepair([msg(1)])
  await flush()

  expect(store.getState().room).toBe('other')
  expect(store.getState().messages).toEqual([msg(2)])
  expect(store.getState().roomLoad).toBe('ready')
})

test('a message already in the transcript is not appended twice', () => {
  // Two sockets now receive the same message: the observer because it watches the
  // room, and the participant because sending joined it. Without this the
  // operator's own message renders twice.
  const store = makeStore()
  store.selectRoom('protocol')
  const frame = {
    type: 'message',
    id: 7,
    room: 'protocol',
    from: 'caas',
    text: 'hi',
    done: false,
    human: false,
    relayed: false,
  }
  live.emit('message', frame)
  live.emit('message', frame)
  expect(store.getState().messages.filter((m) => m.id === 7)).toHaveLength(1)
})

test('a draft survives leaving the room and coming back', () => {
  const store = makeStore()
  store.setDraft('protocol', 'half a thought')
  store.selectRoom('other')
  store.selectRoom('protocol')
  expect(store.getState().drafts.protocol).toBe('half a thought')
})

test('a successful send promotes its pending row into the transcript', async () => {
  const store = makeStore()
  store.selectRoom('protocol')
  participant.sendResult = { ok: true, msgId: 42, deliveredTo: [], queuedFor: [] }
  await store.send('protocol', 'hello', false)
  expect(store.getState().pending).toHaveLength(0)
  expect(store.getState().messages.at(-1)).toMatchObject({ id: 42, body: 'hello' })
})

test('the observer copy of a just-sent message does not duplicate it', async () => {
  const store = makeStore()
  store.selectRoom('protocol')
  participant.sendResult = { ok: true, msgId: 42, deliveredTo: [], queuedFor: [] }
  await store.send('protocol', 'hello', false)
  live.emit('message', {
    type: 'message',
    id: 42,
    room: 'protocol',
    from: 'bbaldino',
    text: 'hello',
    done: false,
    human: true,
    relayed: false,
  })
  expect(store.getState().messages.filter((m) => m.id === 42)).toHaveLength(1)
})

test('a failed send keeps the text and leaves a failed row, not a phantom message', async () => {
  const store = makeStore()
  store.selectRoom('protocol')
  participant.sendResult = { ok: false, error: 'storage failed' }
  await store.send('protocol', 'hello', false)
  // The message must NOT be in the transcript — it does not exist on the bus.
  expect(store.getState().messages.some((m) => m.body === 'hello')).toBe(false)
  const failed = store.getState().pending.at(-1)
  expect(failed).toMatchObject({ status: 'failed', text: 'hello', error: 'storage failed' })
})

test('discarding a failed send removes it', async () => {
  const store = makeStore()
  store.selectRoom('protocol')
  participant.sendResult = { ok: false, error: 'nope' }
  await store.send('protocol', 'hello', false)
  const id = store.getState().pending[0].clientId
  store.discard(id)
  expect(store.getState().pending).toHaveLength(0)
})

// Review finding (Important): `discard` had no status guard, and
// `participant.send` has no cancellation on the wire — so discarding a row
// that is still `sending` used to remove it regardless, and if the ack for
// that send arrived afterwards, `settle`'s success path would still append
// it to `messages`, resurrecting a message the operator believed they had
// thrown away. `PendingRow` only wires the discard button to the `failed`
// branch, which is why this was never reachable through the UI — but nothing
// in `store.ts` itself stopped it, so the invariant must live here, not be
// delegated to a component's render structure.
test('discarding a still-sending row is a no-op; a late ack can still land it', async () => {
  let resolveSend: (o: SendOutcome) => void = () => {}
  participant.send = vi.fn(() => new Promise<SendOutcome>((resolve) => (resolveSend = resolve)))
  const store = makeStore()
  store.selectRoom('protocol')
  const sending = store.send('protocol', 'hello', false)
  await flush()
  const id = store.getState().pending[0].clientId
  expect(store.getState().pending[0].status).toBe('sending')

  store.discard(id)
  // Still there — discard must ignore a row that hasn't failed yet.
  expect(store.getState().pending).toHaveLength(1)

  resolveSend({ ok: true, msgId: 5, deliveredTo: [], queuedFor: [] })
  await sending
  expect(store.getState().pending).toHaveLength(0)
  expect(store.getState().messages.at(-1)).toMatchObject({ id: 5, body: 'hello' })
})

// Correction to the brief: `register()` (see `data/participant.ts`) rejects
// rather than hanging when the socket closes before the bus answers
// `registered`. Without a guard in `settle` around that await, this
// rejection propagates out of `send()` entirely, and the pending row it
// left behind is never updated — stuck 'sending' forever, with the
// operator's text trapped in a row that offers no retry and no discard.
// That is the exact failure `register()`'s rejection was introduced to
// prevent, reintroduced one layer up. This test fails without the guard:
// confirmed by temporarily removing the `try`/`catch` around
// `ensureRegistered()` in `settle` and re-running — the unhandled rejection
// surfaces as a failed `await store.send(...)`, and the row is left behind
// with `status: 'sending'` instead of `'failed'`.
test('a failed registration marks the pending row failed, keeping the text, not stuck sending', async () => {
  const store = makeStore()
  store.selectRoom('protocol')
  participant.register = vi.fn(async () => {
    throw new Error('connection lost')
  })
  await store.send('protocol', 'hello', false)
  expect(store.getState().messages.some((m) => m.body === 'hello')).toBe(false)
  const row = store.getState().pending.at(-1)
  expect(row).toMatchObject({ status: 'failed', text: 'hello', error: 'connection lost' })
})

// Review finding (Important 1): `ensureRegistered` used to cache only the
// *settled* name, never the in-flight attempt, so two sends firing before
// registration resolved each called `participant.register()` independently.
// The real `register()` (participant.ts) abandons — and rejects — whichever
// attempt was already in flight the moment a second one starts, so the
// second send would spuriously fail the first send's row with a message
// about registration that has nothing to do with what the operator did.
// Confirmed this fails against the pre-fix code: with `ensureRegistered`
// reverted to call `deps.participant.register` unconditionally (no shared
// `registerAttempt`), `participant.register` — the same default fixture
// used here — was called twice instead of once.
test('two sends fired before registration resolves share one registration attempt', async () => {
  const store = makeStore()
  store.selectRoom('protocol')
  const first = store.send('protocol', 'a', false)
  const second = store.send('protocol', 'b', false)
  await Promise.all([first, second])
  expect(participant.register).toHaveBeenCalledTimes(1)
  expect(store.getState().pending.filter((p) => p.status === 'failed')).toHaveLength(0)
})

// Review finding (Important 2): retry() had no test coverage at all.
test('retry resends a failed row, and a success promotes it into the transcript', async () => {
  const store = makeStore()
  store.selectRoom('protocol')
  participant.sendResult = { ok: false, error: 'storage failed' }
  await store.send('protocol', 'hello', false)
  const id = store.getState().pending[0].clientId
  participant.sendResult = { ok: true, msgId: 99, deliveredTo: [], queuedFor: [] }
  await store.retry(id)
  expect(store.getState().pending).toHaveLength(0)
  expect(store.getState().messages.at(-1)).toMatchObject({ id: 99, body: 'hello' })
})

// The registration-specific half of the same coverage gap: proves
// `ensureRegistered` isn't left wedged after a registration failure —
// `registerAttempt` clears in `finally` regardless of outcome, so a retry
// after a failed registration gets a fresh attempt rather than replaying
// the same failure forever.
test('retry after a failed registration succeeds once registration works again', async () => {
  const store = makeStore()
  store.selectRoom('protocol')
  participant.register = vi.fn(async () => {
    throw new Error('connection lost')
  })
  await store.send('protocol', 'hello', false)
  const failed = store.getState().pending.at(-1)
  expect(failed).toMatchObject({ status: 'failed', text: 'hello', error: 'connection lost' })
  const id = failed!.clientId

  participant.register = vi.fn(async (name: string) => name)
  participant.sendResult = { ok: true, msgId: 7, deliveredTo: [], queuedFor: [] }
  await store.retry(id)
  expect(store.getState().pending).toHaveLength(0)
  expect(store.getState().messages.at(-1)).toMatchObject({ id: 7, body: 'hello' })
})

// Review finding (Critical): the participant socket never re-registers, so a
// bus restart after a successful send kills the composer permanently.
// `ensureRegistered` used to short-circuit on `if (state.sendAs) return
// state.sendAs` alone — nothing ever cleared `sendAs`, so once it was set, a
// closed socket underneath it was invisible to the store. Every later send
// (and every retry) reached `sendFrame`'s `readyState !== OPEN` check and
// resolved `{ ok: false, error: 'not connected' }` forever; only a page
// reload could recover, because the name field (the only in-app path back to
// `register()`) never returns once `name` is set.
//
// Deliberately drives the REAL `createParticipant` against a fake
// `WebSocket`, not the `fakeParticipant` mock used elsewhere in this file:
// the bug spans both modules — `participant.ts` closing its socket and
// `store.ts` trusting a name that no longer has a live connection behind it
// — and a mock that always resolves `send()` would paper over exactly that
// seam. This is also the sequence the manual review pass missed: it killed
// the bus mid-compose, while `sendAs` was still null, so retry took the
// fresh-registration path. This test registers successfully, sends
// successfully, closes the socket, and only then sends again.
class FakeSocket {
  static last: FakeSocket
  onopen: (() => void) | null = null
  onmessage: ((e: { data: string }) => void) | null = null
  onclose: (() => void) | null = null
  readyState = 0
  sent: string[] = []
  constructor(public url: string) {
    FakeSocket.last = this
  }
  send(s: string) {
    this.sent.push(s)
  }
  close() {
    this.readyState = 3
    this.onclose?.()
  }
  openIt() {
    this.readyState = 1
    this.onopen?.()
  }
  push(frame: unknown) {
    this.onmessage?.({ data: JSON.stringify(frame) })
  }
  frames() {
    return this.sent.map((s) => JSON.parse(s))
  }
}

test('a send after the participant socket closes re-registers on a new socket instead of failing forever', async () => {
  vi.stubGlobal('WebSocket', FakeSocket as unknown as typeof WebSocket)
  Object.assign(FakeSocket as unknown as Record<string, number>, { OPEN: 1 })

  const realParticipant = createParticipant('ws://x/ws')
  const store = createStore({
    setRoomHidden: noSetHidden,
    live,
    fetchRail: async () => emptyRail,
    fetchMessages: noMessages,
    fetchEvents: noEvents,
    participant: realParticipant,
  })

  const firstSend = store.send('protocol', 'hello', false)
  const socket1 = FakeSocket.last
  socket1.openIt()
  socket1.push({ type: 'registered', name: 'bbaldino' })
  await flush()
  const sendFrame1 = socket1.frames().find((f) => f.type === 'send')
  socket1.push({
    type: 'reply',
    req_id: sendFrame1.req_id,
    result: { kind: 'sent', room: 'protocol', msg_id: 1, delivered_to: [], queued_for: [] },
  })
  await firstSend
  expect(store.getState().pending).toHaveLength(0)

  // The bus restarts. Nothing here reconnects eagerly in the background —
  // the composer stays invisible until the operator sends again — but the
  // store must stop trusting the now-stale `sendAs`.
  socket1.close()

  const secondSend = store.send('protocol', 'again', false)
  await flush()
  const socket2 = FakeSocket.last
  expect(socket2).not.toBe(socket1)
  socket2.openIt()
  socket2.push({ type: 'registered', name: 'bbaldino' })
  await flush()
  const sendFrame2 = socket2.frames().find((f) => f.type === 'send')
  expect(sendFrame2).toBeDefined()
  socket2.push({
    type: 'reply',
    req_id: sendFrame2.req_id,
    result: { kind: 'sent', room: 'protocol', msg_id: 2, delivered_to: [], queued_for: [] },
  })
  await secondSend
  expect(store.getState().pending).toHaveLength(0)
})

// `store.setHidden` itself had no test at all before this. The two below
// cover the happy path — POST, then a rail refresh so the flag it just set is
// what the console actually shows — and the rejection path, which is what
// `RoomScreen`'s own `.catch` (Transcript.test.tsx: "a failed hide is
// surfaced near the control") depends on: `setHidden` must let a rejection
// from `deps.setRoomHidden` reach the caller rather than swallowing it, and
// must not refresh the rail off a call that never happened.
test('setHidden posts the flag, then refreshes the rail', async () => {
  const setRoomHidden = vi.fn(async () => {})
  let fetchRailCalls = 0
  const store = makeStore({
    setRoomHidden,
    fetchRail: async () => {
      fetchRailCalls += 1
      return emptyRail
    },
  })

  await store.setHidden('protocol', true)

  expect(setRoomHidden).toHaveBeenCalledWith('protocol', true)
  expect(fetchRailCalls).toBe(1)
})

test('a rejected setHidden propagates to the caller and does not refresh the rail', async () => {
  const setRoomHidden = vi.fn(async () => {
    throw new Error('hide failed: 500')
  })
  let fetchRailCalls = 0
  const store = makeStore({
    setRoomHidden,
    fetchRail: async () => {
      fetchRailCalls += 1
      return emptyRail
    },
  })

  await expect(store.setHidden('protocol', true)).rejects.toThrow('hide failed: 500')
  // A rail refresh here would claim the rail reflects a change that never happened.
  expect(fetchRailCalls).toBe(0)
})

const sentEvent = (id: number) => ({
  type: 'event',
  id,
  kind: 'message_sent',
  agent: 'a',
  room: 'r',
  detail: {},
  created_at: 0,
})

test('a burst of message_sent events causes one immediate and one trailing rail refresh', async () => {
  vi.useFakeTimers()
  try {
    const fetchRail = vi.fn(async () => emptyRail)
    const store = makeStore({ fetchRail })
    await store.start() // the start fetch
    fetchRail.mockClear()
    for (let i = 1; i <= 10; i++) live.emit('event', sentEvent(i))
    expect(fetchRail).toHaveBeenCalledTimes(1) // immediate
    await vi.advanceTimersByTimeAsync(RAIL_EVENT_THROTTLE_MS)
    expect(fetchRail).toHaveBeenCalledTimes(2) // one trailing, not ten
    store.stop()
  } finally {
    vi.useRealTimers()
  }
})

test('other event kinds do not refresh the rail', async () => {
  const fetchRail = vi.fn(async () => emptyRail)
  const store = makeStore({ fetchRail })
  await store.start()
  fetchRail.mockClear()
  live.emit('event', { ...sentEvent(1), kind: 'ack' })
  expect(fetchRail).not.toHaveBeenCalled()
  store.stop()
})

test('a failing rail fetch during a burst keeps the previous rail and throws nothing', async () => {
  vi.useFakeTimers()
  try {
    let fail = false
    const fetchRail = vi.fn(async () => {
      if (fail) throw new Error('down')
      return emptyRail
    })
    const store = makeStore({ fetchRail })
    await store.start()
    const before = store.getState().rail
    fail = true
    for (let i = 1; i <= 5; i++) live.emit('event', sentEvent(i))
    await vi.advanceTimersByTimeAsync(RAIL_EVENT_THROTTLE_MS * 3)
    expect(store.getState().rail).toBe(before)
    expect(fetchRail.mock.calls.length).toBeLessThanOrEqual(3) // start + immediate + trailing
    store.stop()
  } finally {
    vi.useRealTimers()
  }
})

test('stopping the store cancels a pending trailing refresh', async () => {
  vi.useFakeTimers()
  try {
    const fetchRail = vi.fn(async () => emptyRail)
    const store = makeStore({ fetchRail })
    await store.start()
    fetchRail.mockClear()
    live.emit('event', sentEvent(1))
    live.emit('event', sentEvent(2)) // schedules the trailing refresh
    store.stop()
    await vi.advanceTimersByTimeAsync(RAIL_EVENT_THROTTLE_MS * 2)
    expect(fetchRail).toHaveBeenCalledTimes(1) // only the immediate one
  } finally {
    vi.useRealTimers()
  }
})

test('a slow, older rail response never overwrites a newer one', async () => {
  // The poll, the event-driven refresh and setHidden can all have a fetch in
  // flight at once; responses can land out of order.
  const resolvers: Array<(r: RailSummary) => void> = []
  const fetchRail = vi.fn(() => new Promise<RailSummary>((res) => resolvers.push(res)))
  const store = makeStore({ fetchRail })
  const first = store.refreshRail()
  const second = store.refreshRail()
  const older: RailSummary = { ...emptyRail, relayers: ['older'] }
  const newer: RailSummary = { ...emptyRail, relayers: ['newer'] }
  resolvers[1](newer)
  await second
  resolvers[0](older)
  await first
  expect(store.getState().rail).toBe(newer)
})
