// /api/servers and /api/heartbeat in ONE function, on purpose: the listings
// live in its memory (lib/store.js), and two functions would each have their own.
// /api/news (the F8 browser's news) rides along.

import * as heartbeat from "../../../routes/heartbeat.js";
import * as news from "../../../routes/news.js";
import * as servers from "../../../routes/servers.js";

export const dynamic = "force-dynamic";

const nothing = () => new Response("not found", { status: 404 });

const named = (request) => new URL(request.url, "http://list").pathname.replace(/\/+$/, "");

export async function GET(request) {
  const path = named(request);
  if (path === "/api/news") return news.GET();
  return path === "/api/servers" ? servers.GET(request) : nothing();
}

export async function POST(request) {
  return named(request) === "/api/heartbeat" ? heartbeat.POST(request) : nothing();
}
