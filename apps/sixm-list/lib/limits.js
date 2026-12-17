// Portions ported from GotTwoApples (https://github.com/TideOPL/GotTwoApples), master/src, by TideOPL, GPL-3.0-or-later.
// Abuse limits, env configuration, bounded body reading, and trusted-proxy IP extraction.

import { isIP } from "node:net";

/** Default global cap on active listed servers. */
export const DEFAULT_MAX_SERVERS = 2_000;
/** Default cap on active listed servers per client IP. */
export const DEFAULT_MAX_SERVERS_PER_IP = 20;
/** Default max POST /api/heartbeat request body size in bytes (32 KiB: a listing can name 256 players). */
export const DEFAULT_MAX_BODY_BYTES = 32 * 1024;
/** Default minimum interval between heartbeats for the same server key (s). */
export const DEFAULT_BEAT_MIN_INTERVAL = 10;
/** Default sustained GET /api/servers requests per minute per IP. */
export const DEFAULT_LIST_RATE_PER_MIN = 60;
/** Default burst allowance for GET /api/servers per IP. */
export const DEFAULT_LIST_BURST = 20;
/**
 * Default sustained GET /api/icon requests per minute per IP. The game asks
 * for one icon per listed server (each once, then from its cache), so a cold
 * edge (after a deploy, a new region, a self-hosted list) sees a burst of up
 * to a page of them at once. A miss reads the database only for an icon a
 * listed server names, so this budget costs no database commands.
 */
export const DEFAULT_ICON_RATE_PER_MIN = 600;
/** Default burst allowance for GET /api/icon per IP: the game's whole page (240 servers). */
export const DEFAULT_ICON_BURST = 300;

const POSITIVE_INT = /^\d+$/;

function envPositiveInt(env, name, fallback) {
  const raw = env?.[name];
  if (typeof raw !== "string") return fallback;
  const s = raw.trim();
  if (!POSITIVE_INT.test(s)) return fallback;
  const n = Number(s);
  return Number.isSafeInteger(n) && n > 0 ? n : fallback;
}

function envNonNegInt(env, name, fallback) {
  const raw = env?.[name];
  if (typeof raw !== "string") return fallback;
  const s = raw.trim();
  if (!POSITIVE_INT.test(s)) return fallback;
  const n = Number(s);
  return Number.isSafeInteger(n) && n >= 0 ? n : fallback;
}

/**
 * Bucket units in one token. A minute is 60,000 ms, so with a token worth
 * 60,000 units a rate of N tokens a minute refills exactly N units a
 * millisecond: no rounding, so 1/min is one token every 60 s, not 62.5 s.
 */
export const TOKEN_UNITS = 60_000;

/** Bucket units added per millisecond for a rate in tokens per minute. */
export function refillUnitsPerMs(ratePerMin) {
  return Math.max(1, Math.floor(ratePerMin));
}

/** Read current abuse-limit configuration from environment variables. */
export function readLimits(env = process.env) {
  const maxServers = envPositiveInt(env, "MAX_SERVERS", DEFAULT_MAX_SERVERS);
  const maxServersPerIp = envPositiveInt(env, "MAX_SERVERS_PER_IP", DEFAULT_MAX_SERVERS_PER_IP);
  const maxBodyBytes = envPositiveInt(env, "MAX_BODY_BYTES", DEFAULT_MAX_BODY_BYTES);
  const beatMinInterval = envNonNegInt(env, "HEARTBEAT_MIN_INTERVAL_SECS", DEFAULT_BEAT_MIN_INTERVAL);
  const defaultHbBurst = Math.max(25, maxServersPerIp + 5);
  const heartbeatBurst = envPositiveInt(env, "HEARTBEAT_BURST", defaultHbBurst);
  const defaultHbRate = Math.max(120, heartbeatBurst * 4);
  const heartbeatRatePerMin = envPositiveInt(env, "HEARTBEAT_RATE_PER_MIN", defaultHbRate);
  const listRatePerMin = envPositiveInt(env, "LIST_RATE_PER_MIN", DEFAULT_LIST_RATE_PER_MIN);
  const listBurst = envPositiveInt(env, "LIST_BURST", DEFAULT_LIST_BURST);
  const iconRatePerMin = envPositiveInt(env, "ICON_RATE_PER_MIN", DEFAULT_ICON_RATE_PER_MIN);
  const iconBurst = envPositiveInt(env, "ICON_BURST", DEFAULT_ICON_BURST);
  const trustedProxy = parseTrustedProxy(env?.TRUSTED_PROXY || "");
  return {
    maxServers,
    maxServersPerIp,
    maxBodyBytes,
    beatMinInterval,
    heartbeatRatePerMin,
    heartbeatBurst,
    listRatePerMin,
    listBurst,
    iconRatePerMin,
    iconBurst,
    trustedProxy,
  };
}

function formatV4(u32) {
  return `${(u32 >>> 24) & 255}.${(u32 >>> 16) & 255}.${(u32 >>> 8) & 255}.${u32 & 255}`;
}

function formatV6(groups) {
  let bestStart = -1;
  let bestLen = 0;
  let curStart = -1;
  for (let i = 0; i < 8; i++) {
    if (groups[i] === 0) {
      if (curStart === -1) curStart = i;
      const len = i - curStart + 1;
      if (len > bestLen) {
        bestStart = curStart;
        bestLen = len;
      }
    } else {
      curStart = -1;
    }
  }
  if (bestLen < 2) return groups.map((g) => g.toString(16)).join(":");
  const left = groups.slice(0, bestStart).map((g) => g.toString(16)).join(":");
  const right = groups.slice(bestStart + bestLen).map((g) => g.toString(16)).join(":");
  return `${left}::${right}`;
}

function parseV4Int(s) {
  const p = s.split(".");
  return (((Number(p[0]) << 24) | (Number(p[1]) << 16) | (Number(p[2]) << 8) | Number(p[3])) >>> 0);
}

/**
 * Parse an IPv4 or IPv6 address into a canonical representation.
 * IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) are canonicalized to IPv4.
 * Returns null if `raw` is not a valid IP address.
 */
export function parseIp(raw) {
  if (typeof raw !== "string") return null;
  const s = raw.trim();
  const fam = isIP(s);
  if (fam === 4) {
    const value = parseV4Int(s);
    return { family: 4, value, text: formatV4(value) };
  }
  if (fam !== 6) return null;

  let work = s;
  const lastColon = work.lastIndexOf(":");
  if (lastColon !== -1 && work.indexOf(".", lastColon) !== -1) {
    const v4 = parseV4Int(work.slice(lastColon + 1));
    work = `${work.slice(0, lastColon + 1)}${(v4 >>> 16).toString(16)}:${(v4 & 0xffff).toString(16)}`;
  }

  const halves = work.split("::");
  const left = halves[0] ? halves[0].split(":").map((x) => parseInt(x, 16)) : [];
  const right = halves.length === 2 && halves[1] ? halves[1].split(":").map((x) => parseInt(x, 16)) : [];
  const fill = 8 - left.length - right.length;
  const groups = halves.length === 2 ? [...left, ...new Array(fill).fill(0), ...right] : left;

  let value = 0n;
  for (const g of groups) value = (value << 16n) | BigInt(g);

  // ::ffff:0:0/96 -> plain IPv4
  if ((value >> 32n) === 0xffffn) {
    const v4 = Number(value & 0xffffffffn);
    return { family: 4, value: v4, text: formatV4(v4) };
  }
  return { family: 6, value, text: formatV6(groups) };
}

/** Canonical IP string, or "" if invalid. */
export function canonicalizeIp(raw) {
  return parseIp(raw)?.text || "";
}

function isLoopback(ip) {
  if (ip.family === 4) return (ip.value >>> 24) === 127;
  return ip.value === 1n;
}

const V6_ALL = (1n << 128n) - 1n;

/** Parse an IP or CIDR string (e.g. "127.0.0.1" or "172.16.0.0/12"), or null if invalid. */
export function parseIpNet(raw) {
  if (typeof raw !== "string") return null;
  const s = raw.trim();
  if (!s) return null;
  const slash = s.indexOf("/");
  if (slash === -1) {
    const ip = parseIp(s);
    if (!ip) return null;
    if (ip.family === 4) return { family: 4, network: ip.value, mask: 0xffffffff };
    return { family: 6, network: ip.value, mask: V6_ALL };
  }
  const ip = parseIp(s.slice(0, slash));
  const prefixStr = s.slice(slash + 1);
  if (!ip || !POSITIVE_INT.test(prefixStr)) return null;
  const prefix = Number(prefixStr);
  if (ip.family === 4) {
    if (prefix > 32) return null;
    const mask = prefix === 0 ? 0 : (0xffffffff << (32 - prefix)) >>> 0;
    return { family: 4, network: (ip.value & mask) >>> 0, mask };
  }
  if (prefix > 128) return null;
  const mask = prefix === 0 ? 0n : (V6_ALL << BigInt(128 - prefix)) & V6_ALL;
  return { family: 6, network: ip.value & mask, mask };
}

function netContains(net, ip) {
  if (net.family !== ip.family) return false;
  if (net.family === 4) return ((ip.value & net.mask) >>> 0) === net.network;
  return (ip.value & net.mask) === net.network;
}

/**
 * Parse a `TRUSTED_PROXY` policy:
 * - empty / `none` / `false` / `0` -> trust no proxy hops
 * - `loopback` -> trust 127.0.0.0/8 and ::1
 * - `any` / `true` / `1` / `*` -> trust any immediate proxy (uses rightmost XFF hop)
 * - comma-separated IPs or CIDRs -> walk XFF right-to-left skipping trusted hops
 */
export function parseTrustedProxy(raw) {
  const s = typeof raw === "string" ? raw.trim() : "";
  if (!s) return { kind: "none", trusts: () => false };
  const lower = s.toLowerCase();
  if (lower === "none" || lower === "false" || lower === "0") return { kind: "none", trusts: () => false };
  if (lower === "loopback") return { kind: "loopback", trusts: (ip) => isLoopback(ip) };
  if (lower === "any" || lower === "true" || lower === "1" || lower === "*") return { kind: "any", trusts: () => true };

  const nets = [];
  for (const part of s.split(",")) {
    const token = part.trim();
    if (!token) continue;
    const net = parseIpNet(token);
    if (net) nets.push(net);
  }
  if (nets.length === 0) return { kind: "none", trusts: () => false };
  return { kind: "allowlist", nets, trusts: (ip) => nets.some((n) => netContains(n, ip)) };
}

function splitHops(headerValue) {
  if (!headerValue) return [];
  return headerValue.split(",").map((s) => s.trim()).filter(Boolean);
}

function rightmostIp(headerValue) {
  const hops = splitHops(headerValue);
  if (hops.length === 0) return null;
  return parseIp(hops[hops.length - 1]);
}

/**
 * Determine the client IP from Vercel headers or right-to-left `X-Forwarded-For`
 * walking. Never trusts the leftmost `X-Forwarded-For` hop.
 */
export function clientAddress(request, trustedProxy = parseTrustedProxy("")) {
  const vercelIp = rightmostIp(request.headers.get("x-vercel-forwarded-for"));
  const realIp = parseIp(request.headers.get("x-real-ip"));
  const edgeIp = vercelIp || realIp;
  const xffHops = splitHops(request.headers.get("x-forwarded-for"));

  if (trustedProxy.kind === "none") {
    if (edgeIp) return edgeIp.text;
    const right = xffHops.length ? parseIp(xffHops[xffHops.length - 1]) : null;
    return right ? right.text : "";
  }

  if (trustedProxy.kind === "any") {
    if (xffHops.length) {
      const right = parseIp(xffHops[xffHops.length - 1]);
      if (right) return right.text;
    }
    return edgeIp ? edgeIp.text : "";
  }

  // `loopback` or `allowlist`: if the edge IP is present and not a trusted
  // proxy, ignore client-supplied X-Forwarded-For completely.
  if (edgeIp && !trustedProxy.trusts(edgeIp)) {
    return edgeIp.text;
  }

  if (xffHops.length === 0) {
    return edgeIp ? edgeIp.text : "";
  }

  let rightmostValid = null;
  for (let i = xffHops.length - 1; i >= 0; i--) {
    const ip = parseIp(xffHops[i]);
    if (!ip) return edgeIp ? edgeIp.text : "";
    if (!rightmostValid) rightmostValid = ip;
    if (!trustedProxy.trusts(ip)) return ip.text;
  }

  return (edgeIp || rightmostValid)?.text || "";
}

/**
 * Read a request body as UTF-8 (or, with `raw`, as a Buffer) up to `maxBytes` bytes.
 * Returns null if the body exceeds `maxBytes`.
 */
export async function readBoundedBody(request, maxBytes, { raw = false } = {}) {
  const cl = request.headers.get("content-length");
  if (cl !== null && POSITIVE_INT.test(cl.trim()) && Number(cl.trim()) > maxBytes) {
    return null;
  }
  if (!request.body) return raw ? Buffer.alloc(0) : "";
  const reader = request.body.getReader();
  const chunks = [];
  let total = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      total += value.byteLength;
      if (total > maxBytes) {
        await reader.cancel().catch(() => {});
        return null;
      }
      chunks.push(value);
    }
  } finally {
    reader.releaseLock();
  }
  const bytes = Buffer.concat(chunks, total);
  return raw ? bytes : bytes.toString("utf8");
}
