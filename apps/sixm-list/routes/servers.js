// Portions ported from GotTwoApples (https://github.com/TideOPL/GotTwoApples), master/src, by TideOPL, GPL-3.0-or-later.
// GET /api/servers: every listed server, most players first.

import * as store from "../lib/store.js";
import { fromAddress } from "../lib/listing.js";
import { readLimits } from "../lib/limits.js";
import { shownIcon } from "../lib/icons.js";
import { current, moderate } from "../lib/moderation.js";

const occupancy = (s) => s.player_count ?? s.players.length;

export async function GET(request) {
  if (request) {
    const limits = readLimits();
    const ip = fromAddress(request, limits.trustedProxy);
    if (ip) {
      const rl = await store.takeToken("list", ip, limits.listRatePerMin, limits.listBurst);
      if (!rl.ok) {
        return new Response(JSON.stringify({ error: "too many requests" }), {
          status: 429,
          headers: {
            "Content-Type": "application/json",
            "Access-Control-Allow-Origin": "*",
            "Cache-Control": "no-store",
            "Retry-After": String(rl.retryAfter),
          },
        });
      }
    }
  }
  const probe = request && (request.headers.has("x-sixm-seed") ||
    new URL(request.url, "http://list").searchParams.has("seed"));
  const { servers: rows, cacheable } = await store.display(probe);
  // IP rules match the address a listing's heartbeats come from, which the
  // store keeps apart from the listing so no deployment can publish it.
  // A blocked or hidden icon is then left out: games and the site show the
  // initials.
  const servers = moderate(current(), rows, await store.owners())
    .map(({ time, owner, from, ...s }) => shownIcon(s))
    .sort((a, b) => occupancy(b) - occupancy(a) || a.name.localeCompare(b.name));
  return new Response(JSON.stringify({ servers, store: store.kind }), {
    headers: {
      "Content-Type": "application/json",
      "Access-Control-Allow-Origin": "*",
      // Browsers and Vercel's edge keep it 5 s: the list is not hammered.
      "Cache-Control": cacheable ? "public, max-age=5, s-maxage=5" : "no-store",
    },
  });
}
