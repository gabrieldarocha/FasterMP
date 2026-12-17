// /api/icon: servers' icons, by the SHA-256 their listing names.
// GET ?h=<hash>: the PNG, kept a year (the bytes never change for a hash).
// POST (body: the PNG): a server gives its icon after a heartbeat answered
// "icon": "send". Taken only when a listed server names that hash, so
// nobody can keep other pictures here.
//
// The database (Upstash, 500k commands a month on the free plan) is never
// reached for a request anyone can make up: GET reads it only for an icon a
// listed server names, and POST writes only an icon this instance doesn't
// already know the database has.

import * as store from "../lib/store.js";
import { fromAddress } from "../lib/listing.js";
import { readBoundedBody, readLimits } from "../lib/limits.js";
import { HASH, ICON_MOST, checkIcon, iconBlocked, iconHash, shownIcon } from "../lib/icons.js";
import { current, moderate } from "../lib/moderation.js";

const json = (status, body, extraHeaders = {}) =>
  new Response(JSON.stringify(body), {
    status,
    headers: {
      "Content-Type": "application/json",
      "Cache-Control": "no-store",
      "Access-Control-Allow-Origin": "*",
      ...extraHeaders,
    },
  });

// Not there (yet: a server gives it a few seconds after it lists itself).
// The edge keeps this a minute, so a missing icon isn't asked for each time.
const missing = () =>
  new Response("no such icon", {
    status: 404,
    headers: {
      "Content-Type": "text/plain",
      "Access-Control-Allow-Origin": "*",
      "Cache-Control": "public, max-age=60, s-maxage=60",
    },
  });

// GET has its own, larger budget (a page of icons at once); POST, one a
// server, the list's.
// Whether a server the list shows names the icon `hash`, as moderation.json
// lets it: a blocked server, or one a rule hides the icon of, doesn't count.
// The senders' addresses (for IP rules) are looked up only when a row names
// it, so a made-up hash costs nothing more.
async function shownBySome(hash) {
  const rows = (await store.all()).filter((s) => s.icon === hash);
  if (!rows.length) return false;
  return moderate(current(), rows, await store.owners()).some((s) => shownIcon(s).icon === hash);
}

async function limited(request, bucket) {
  const limits = readLimits();
  const ip = fromAddress(request, limits.trustedProxy);
  if (!ip) return null;
  const [rate, burst] = bucket === "icon"
    ? [limits.iconRatePerMin, limits.iconBurst]
    : [limits.listRatePerMin, limits.listBurst];
  const rl = await store.takeToken(bucket, ip, rate, burst);
  return rl.ok ? null : json(429, { error: "too many requests" }, { "Retry-After": String(rl.retryAfter) });
}

export async function GET(request) {
  const hash = new URL(request.url, "http://list").searchParams.get("h") ?? "";
  if (!HASH.test(hash)) return json(400, { error: "?h= an icon's SHA-256 (64 lower-case hex digits)" });
  const refused = await limited(request, "icon");
  if (refused) return refused;
  if (iconBlocked(hash)) return missing();
  // This instance's own copy first; the database only for an icon a listed
  // server names, so made-up hashes cost no database command.
  let png = await store.getIcon(hash, { stored: false });
  if (!png && (await shownBySome(hash))) png = await store.getIcon(hash);
  if (!png) return missing();
  return new Response(png, {
    headers: {
      "Content-Type": "image/png",
      "Content-Length": String(png.length),
      "Access-Control-Allow-Origin": "*",
      // Named by its hash: these bytes are this URL's for good. A deploy
      // empties Vercel's edge, so a newly blocked icon goes with the next one.
      "Cache-Control": "public, max-age=31536000, s-maxage=31536000, immutable",
      // A picture, never a page.
      "X-Content-Type-Options": "nosniff",
      "Content-Security-Policy": "default-src 'none'; sandbox",
    },
  });
}

export async function POST(request) {
  const refused = await limited(request, "icon-up");
  if (refused) return refused;
  const png = await readBoundedBody(request, ICON_MOST, { raw: true });
  if (png === null) return json(413, { error: `an icon is at most ${ICON_MOST} bytes (16 KiB)` });
  const checked = checkIcon(png);
  if (checked.error) return json(400, { error: checked.error });
  const hash = iconHash(png);
  if (iconBlocked(hash)) return json(403, { error: "this icon is not shown on this list" });
  // Only an icon a listed server names: its heartbeat, signed, said so. A
  // heartbeat answered by another instance reaches this one within a minute.
  const named = await shownBySome(hash);
  if (!named) return json(409, { error: "no listed server names this icon (yet)" });
  // Given again (a copy of a listed server's icon, sent over and over): no
  // second write while this instance knows the database has it. It asks the
  // server again a day on, which renews the database's copy.
  if (!(await store.hasIcon(hash))) await store.putIcon(hash, png);
  return json(200, { ok: true, icon: hash });
}
