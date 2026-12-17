// Server icons: a small square PNG a host chose, shown instead of the
// initials tile. The signed heartbeat names it by its SHA-256 (`icon`); the
// list asks for the bytes when it hasn't them (`"icon": "send"`) and takes
// only bytes whose hash a listed server named. The same checks as
// larp-net's `list::icon::check`: keep the two in step.

import { createHash } from "node:crypto";

import { current } from "./moderation.js";

/** The most an icon may be, in bytes (a game hands it to its page in a 32 KiB message). */
export const ICON_MOST = 16 * 1024;
/** The widest (and tallest) an icon may be, in pixels. */
export const ICON_SIDE_MOST = 256;
/** How long the database keeps an icon after it was last given (s). */
export const ICON_KEEP_FOR = 7 * 24 * 3600;

const SIGNATURE = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
export const HASH = /^[0-9a-f]{64}$/;

/** The icon's SHA-256 in lower-case hex, as listings name it. */
export const iconHash = (png) => createHash("sha256").update(png).digest("hex");

/**
 * Checks `png` (a Buffer) is an icon the list takes: a still PNG, whole,
 * square, at most 256 a side and 16 KiB. Its side, or why not.
 */
export function checkIcon(png) {
  if (!Buffer.isBuffer(png)) return { error: "not a PNG" };
  if (png.length > ICON_MOST) return { error: `${png.length} bytes, and an icon is at most ${ICON_MOST} (16 KiB)` };
  if (png.length < 8 || !png.subarray(0, 8).equals(SIGNATURE)) return { error: "not a PNG" };
  const broken = { error: "a broken PNG (its parts don't add up)" };
  let at = 8;
  let side = 0;
  let pictures = 0;
  for (;;) {
    if (at + 8 > png.length) return broken;
    const len = png.readUInt32BE(at);
    const kind = png.toString("latin1", at + 4, at + 8);
    const end = at + 8 + len + 4;
    if (end > png.length) return broken;
    if (!side) {
      // The header comes first and says the size.
      if (kind !== "IHDR" || len !== 13) return broken;
      const w = png.readUInt32BE(at + 8);
      const h = png.readUInt32BE(at + 12);
      if (!w || !h) return broken;
      if (w !== h) return { error: `${w}×${h}, and an icon is square` };
      if (w > ICON_SIDE_MOST) return { error: `${w}×${h}, and an icon is at most ${ICON_SIDE_MOST}×${ICON_SIDE_MOST}` };
      side = w;
    }
    if (kind === "acTL") return { error: "an animated PNG; use a still one" };
    if (kind === "IDAT") pictures++;
    // Nothing may follow the end: no file hidden behind the picture.
    if (kind === "IEND") return len === 0 && end === png.length && pictures > 0 ? { side } : broken;
    at = end;
  }
}

/**
 * Whether maintainers blocked the icon `hash` (moderation.json,
 * `blocked_icons`): its servers get the initials.
 */
export const iconBlocked = (hash) => current().icons.has(hash);

/**
 * A listing as shown: without its icon when that is blocked, or a rule's
 * `set` hid it (`"icon": ""`, after `moderate`).
 */
export function shownIcon(row) {
  if (row.icon === undefined) return row;
  if (typeof row.icon === "string" && HASH.test(row.icon) && !iconBlocked(row.icon)) return row;
  const { icon, ...rest } = row;
  return rest;
}
