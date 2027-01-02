// SPDX-License-Identifier: MIT OR Apache-2.0
// One `runtime.events.subscribe` stream per document carries every runtime event as a json frame
// `{ name, payload }`; handlers are matched by name here.
import { AlefError } from './errors.ts';
import { openReadable, type Readable } from './stream.ts';
import { call } from './transport.ts';

export type Unlisten = () => void;

/** Options shared by the calls that may be aborted through an `AbortSignal`. */
export interface Cancelable {
  signal?: AbortSignal;
}

type Handler = (payload: unknown) => void;
// One entry per subscription: two on() calls of the same callback are independent leases.
type Entry = { handler: Handler };

const RESUBSCRIBE_BASE_DELAY_MS = 250;
const RESUBSCRIBE_MAX_DELAY_MS = 5000;

const handlers = new Map<string, Set<Entry>>();
const restoredListeners = new Set<() => void>();
let subscription: Promise<void> | undefined;
let retryDelay = RESUBSCRIBE_BASE_DELAY_MS;
let retryTimer: ReturnType<typeof setTimeout> | undefined;

function dispatch(event: unknown): void {
  if (typeof event !== 'object' || event === null) return;
  const { name, payload } = event as { name?: unknown; payload?: unknown };
  if (typeof name !== 'string') return;
  for (const entry of [...(handlers.get(name) ?? [])]) {
    try {
      entry.handler(payload);
    } catch (error) {
      console.error(`Alef event handler for "${name}" failed:`, error);
    }
  }
}

function notifyRestored(): void {
  for (const listener of [...restoredListeners]) {
    try {
      listener();
    } catch (error) {
      console.error('Alef event stream restored listener failed:', error);
    }
  }
}

// Handlers stay registered across a broken stream, so reconnect with a growing delay until none remain.
function scheduleResubscribe(): void {
  if (retryTimer !== undefined || subscription !== undefined || handlers.size === 0) return;
  retryTimer = setTimeout(() => {
    retryTimer = undefined;
    if (handlers.size === 0) return;
    void open().then(
      () => undefined,
      (error: unknown) => {
        retryDelay = Math.min(retryDelay * 2, RESUBSCRIBE_MAX_DELAY_MS);
        console.error('Alef event resubscribe failed:', error);
        scheduleResubscribe();
      },
    );
  }, retryDelay);
}

async function drain(readable: Readable): Promise<void> {
  try {
    for await (const frame of readable) {
      if (frame.kind === 'json') dispatch(frame.value);
    }
  } catch (error) {
    console.error('Alef event stream failed:', error);
  }
  subscription = undefined;
  scheduleResubscribe();
}

function open(): Promise<void> {
  subscription ??= (async () => {
    const { stream } = await call<{ stream: number }>('runtime.events.subscribe', {});
    const readable = await openReadable(stream);
    retryDelay = RESUBSCRIBE_BASE_DELAY_MS;
    void drain(readable);
    notifyRestored();
  })().catch((error: unknown) => {
    subscription = undefined;
    throw error;
  });
  return subscription;
}

/**
 * Registers `listener` to run synchronously after each event subscription is open, so state
 * read before a stream gap can be read again.
 * @internal
 */
export function onEventStreamRestored(listener: () => void): () => void {
  restoredListeners.add(listener);
  return () => {
    restoredListeners.delete(listener);
  };
}

/**
 * Subscribes `callback` to the runtime event `name`. Resolves, with the function that unsubscribes,
 * once the subscription is in place: events raised after that are not missed. Aborting `signal`
 * unsubscribes as well.
 */
export async function on<T = unknown>(
  name: string,
  callback: (payload: T) => void,
  options: { signal?: AbortSignal } = {},
): Promise<() => void> {
  if (!name) throw new AlefError('INVALID_ARGUMENT', 'Event name is empty.');
  options.signal?.throwIfAborted();
  const entry: Entry = { handler: callback as Handler };
  const set = handlers.get(name) ?? new Set<Entry>();
  set.add(entry);
  handlers.set(name, set);
  const off = (): void => {
    set.delete(entry);
    if (set.size === 0 && handlers.get(name) === set) handlers.delete(name);
    if (handlers.size === 0 && retryTimer !== undefined) {
      clearTimeout(retryTimer);
      retryTimer = undefined;
    }
    options.signal?.removeEventListener('abort', off);
  };
  try {
    await open();
  } catch (error) {
    off();
    scheduleResubscribe();
    throw error;
  }
  options.signal?.addEventListener('abort', off, { once: true });
  if (options.signal?.aborted) off();
  return off;
}
