// A local stand-in for Vercel: `node dev.js [port]` serves the API routes
// (Web Request/Response, as Vercel runs them) with real client addresses and
// bounded uploads, and hands every page to Next.js. Listings are kept in
// memory unless the Upstash variables are set.

import { realpathSync } from "node:fs";
import { createServer } from "node:http";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

import * as fluxer from "./routes/fluxer.js";
import * as heartbeat from "./routes/heartbeat.js";
import * as icon from "./routes/icon.js";
import * as news from "./routes/news.js";
import * as servers from "./routes/servers.js";
import { readLimits } from "./lib/limits.js";
import { kind } from "./lib/store.js";

const routes = { "/api/fluxer": fluxer, "/api/heartbeat": heartbeat, "/api/icon": icon, "/api/news": news, "/api/servers": servers };
const POSITIVE_INT = /^\d+$/;

function readStreamBounded(req, maxBytes) {
  return new Promise((ok, fail) => {
    const cl = req.headers["content-length"];
    if (typeof cl === "string" && POSITIVE_INT.test(cl.trim()) && Number(cl.trim()) > maxBytes) {
      req.pause();
      ok(null);
      return;
    }
    const parts = [];
    let total = 0;
    let settled = false;
    const done = (fn, value) => {
      if (settled) return;
      settled = true;
      req.off("data", onData);
      req.off("end", onEnd);
      req.off("error", onError);
      req.off("aborted", onAborted);
      fn(value);
    };
    const onData = (chunk) => {
      total += chunk.length;
      if (total > maxBytes) {
        parts.length = 0;
        req.pause();
        done(ok, null);
        return;
      }
      parts.push(chunk);
    };
    const onEnd = () => done(ok, Buffer.concat(parts, total));
    const onError = (err) => done(fail, err);
    const onAborted = () => done(fail, new Error("request aborted"));
    req.on("data", onData);
    req.on("end", onEnd);
    req.on("error", onError);
    req.on("aborted", onAborted);
  });
}

export function createDevServer(handlePage) {
  return createServer(async (req, res) => {
    try {
      const url = new URL(req.url, `http://${req.headers.host || "127.0.0.1"}`);
      const route = routes[url.pathname];
      if (route) {
        const handler = route[req.method];
        if (!handler) {
          res.writeHead(405).end();
          return;
        }
        let body;
        if (req.method !== "GET" && req.method !== "HEAD") {
          const { maxBodyBytes } = readLimits();
          body = await readStreamBounded(req, maxBodyBytes);
          if (body === null) {
            // Suppress any socket reset error emitted while tearing down an oversized upload.
            req.on("error", () => {});
            res.writeHead(413, {
              "Content-Type": "application/json",
              "Cache-Control": "no-store",
              Connection: "close",
            });
            res.end(JSON.stringify({ error: "too big" }), () => {
              req.destroy();
            });
            return;
          }
        }
        const headers = new Headers(req.headers);
        const remote = req.socket.remoteAddress || "";
        headers.delete("x-vercel-forwarded-for");
        headers.set("x-real-ip", remote);
        headers.set("x-forwarded-for", remote);
        const out = await handler(new Request(url, { method: req.method, headers, body }));
        res.writeHead(out.status, Object.fromEntries(out.headers));
        res.end(Buffer.from(await out.arrayBuffer()));
        return;
      }
      if (handlePage) return await handlePage(req, res);
      res.writeHead(404).end("not found");
    } catch (e) {
      if (!res.headersSent) {
        res.writeHead(e.code === "ENOENT" ? 404 : 500).end(String(e.code === "ENOENT" ? "not found" : e));
      } else if (!res.writableEnded) {
        res.destroy();
      }
    }
  });
}

function samePath(a, b) {
  let pa = resolve(a);
  let pb = resolve(b);
  try {
    pa = realpathSync(pa);
    pb = realpathSync(pb);
  } catch {}
  return process.platform === "win32" ? pa.toLowerCase() === pb.toLowerCase() : pa === pb;
}

if (process.argv[1] && samePath(process.argv[1], fileURLToPath(import.meta.url))) {
  const port = Number(process.argv[2] || 3000);
  const { default: next } = await import("next");
  const app = next({ dev: true, port, webpack: true });
  await app.prepare();
  createDevServer(app.getRequestHandler()).listen(port, () => console.log(`FasterMP on http://127.0.0.1:${port} (listings in ${kind})`));
}
