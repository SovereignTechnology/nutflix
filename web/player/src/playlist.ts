/**
 * Reading a playlist that verified against its hash list, so that it is written as NFX-05 §3.1
 * asks and names no file but listed ones.
 *
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

/** The `URI` of the tag in `line`, which stands in quotes or without them; null when it has none. */
export function tagUri(line: string): string | null {
  const list = line.slice(line.indexOf(':') + 1);
  for (const [, name, quoted, plain] of list.matchAll(/([^=,]+)=(?:"([^"]*)"|([^,]*))(?:,|$)/g)) {
    if (name === 'URI') return quoted ?? plain ?? null;
  }
  return null;
}
