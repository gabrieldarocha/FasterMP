// /api/servers, /api/heartbeat and /api/icon in ONE function, on purpose: the
// listings live in its memory (lib/store.js), and two functions would each have
// their own. An icon is taken only when a listing in that memory names it.
// /api/news (the F8 browser's news) rides along.

import * as heartbeat from "../../../routes/heartbeat.js";
import * as icon from "../../../routes/icon.js";
import * as news from "../../../routes/news.js";
import * as servers from "../../../routes/servers.js";

export const dynamic = "force-dynamic";

const nothing = () => new Response("not found", { status: 404 });

const named = (request) => new URL(request.url, "http://list").pathname.replace(/\/+$/, "");

export async function GET(request) {
  const at = named(request);
  if (at === "/api/servers") return servers.GET(request);
  if (at === "/api/icon") return icon.GET(request);
  if (at === "/api/news") return news.GET();
  return nothing();
}

export async function POST(request) {
  const at = named(request);
  if (at === "/api/heartbeat") return heartbeat.POST(request);
  if (at === "/api/icon") return icon.POST(request);
  return nothing();
}
