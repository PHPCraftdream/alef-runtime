// SPDX-License-Identifier: MIT OR Apache-2.0
import { call } from '../core/transport.ts';
import type { Cancelable } from '../core/events.ts';

const encoder = new TextEncoder();
// A byte order mark at the start is part of the text on the clipboard: keep it.
const decoder = new TextDecoder('utf-8', { ignoreBOM: true });

/** What a paste is meant to do with files. */
export type ClipboardOperation = 'copy' | 'cut';

export interface ClipboardFiles {
  paths: string[];
  operation: ClipboardOperation;
  /** `true` when some paths could not be granted within this read's session limit. */
  truncated: boolean;
}

/**
 * The clipboard. Reading needs `permissions.clipboard.read`, writing needs nothing. The clipboard
 * holds one thing at a time: writing text replaces an image and the other way round. Contents
 * travel as bytes, so their size is not limited by the size of a JSON call.
 */
export const clipboard = {
  /** The text on the clipboard; `''` when there is none. */
  readText: async (options: Cancelable = {}): Promise<string> =>
    decoder.decode(await call<Uint8Array>('clipboard.readText', null, options)),

  writeText: (text: string, options: Cancelable = {}): Promise<void> =>
    call<void>('clipboard.writeText', null, { ...options, body: encoder.encode(text) }),

  /** The HTML on the clipboard; `''` when there is none. */
  readHtml: async (options: Cancelable = {}): Promise<string> =>
    decoder.decode(await call<Uint8Array>('clipboard.readHtml', null, options)),

  writeHtml: (html: string, options: Cancelable = {}): Promise<void> =>
    call<void>('clipboard.writeHtml', null, { ...options, body: encoder.encode(html) }),

  /** The image on the clipboard as PNG, `null` when there is none. */
  readImage: (options: Cancelable = {}): Promise<Uint8Array | null> =>
    call<Uint8Array | null>('clipboard.readImage', null, options),

  /** `png` is a PNG of up to 8192 by 8192 pixels. */
  writeImage: (png: Uint8Array<ArrayBuffer>, options: Cancelable = {}): Promise<void> =>
    call<void>('clipboard.writeImage', null, { ...options, body: png }),

  /**
   * The files another program or this one copied or cut; no `paths` when there are none. The
   * document may read them (not write) until it ends. At most 500 paths are granted per read:
   * `truncated` is `true` when some paths could not be granted within that limit, while paths the
   * document may already read do not count against it.
   */
  readFiles: (options: Cancelable = {}): Promise<ClipboardFiles> =>
    call<ClipboardFiles>('clipboard.readFiles', null, options),

  /**
   * Puts existing files on the clipboard for a file manager to paste. `paths` are absolute and
   * readable by the document, for `'cut'` also writable. macOS has no mark for a cut: only this
   * runtime reads it as one, Finder pastes a copy.
   */
  writeFiles: (
    paths: string[],
    { operation = 'copy', ...options }: { operation?: ClipboardOperation } & Cancelable = {},
  ): Promise<void> =>
    call<void>('clipboard.writeFiles', { operation }, {
      ...options,
      body: encoder.encode(JSON.stringify(paths)),
    }),
};
