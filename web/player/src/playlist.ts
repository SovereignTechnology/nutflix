/**
 * Reading a playlist that verified against its hash list, so that it is written as NFX-05 §3.1
 * asks and names no file but listed ones.
 *
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

/**
 * An attribute of a tag, looked for only where the one before it ended (`y`): so a list is read in
 * one pass. Looked for at every place, a long value without a `=` would hold up the page for
 * minutes, and a playlist's author chooses its text.
 */
const ATTRIBUTE = /([^=,]+)=(?:"([^"]*)"|([^,]*))(?:,|$)/gy;

/** The `URI` of the tag in `line`, which stands in quotes or without them; null when it has none. */
export function tagUri(line: string): string | null {
  const list = line.slice(line.indexOf(':') + 1);
  for (const [, name, quoted, plain] of list.matchAll(ATTRIBUTE)) {
    if (name === 'URI') return quoted ?? plain ?? null;
  }
  return null;
}
