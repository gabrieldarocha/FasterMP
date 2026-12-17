// Maintainers' moderation of the list (moderation.json): servers that may not
// list themselves, listings shown with another name, description or tags, and
// server icons not shown (their servers get the initials).
// Heartbeats a rule blocks are refused; the same rules filter /api/servers, so
// a change takes effect on the next read, not the next heartbeat.

import file from "../moderation.json" with { type: "json" };
import { parseIp, parseIpNet } from "./limits.js";

const HEX64 = /^[0-9a-f]{64}$/;
const FIELDS = ["ip", "key", "host", "name", "description", "tag"];

const many = (v) => (Array.isArray(v) ? v : [v]);

/** Text as rules see it: one form per look-alike letter, no hidden characters, lower case. */
export function plain(s) {
  return String(s ?? "").normalize("NFKC").replace(/\p{Cf}/gu, "").replace(/\s+/g, " ").trim().toLowerCase();
}

function textPattern(raw) {
  if (typeof raw !== "string" || !raw.trim()) return null;
  // "/.../" plus any letters is a regex, so a wrong flag is reported, not read as text.
  const re = /^\/(.+)\/([a-z]*)$/is.exec(raw);
  if (re && !/^[imsu]*$/.test(re[2])) return null;
  if (!re) {
    const want = plain(raw);
    return want ? (s) => plain(s).includes(want) : null;
  }
  try {
    const rx = new RegExp(re[1], re[2]);
    return (s) => rx.test(plain(s));
  } catch {
    return null;
  }
}

// Trailing dots name the same host; the list allows several.
const bareHost = (h) => h.trim().toLowerCase().replace(/\.+$/, "");

function hostPattern(raw) {
  if (typeof raw !== "string") return null;
  const h = bareHost(raw);
  if (!/^(\*\.)?[a-z0-9.\-:]+$/.test(h)) return null;
  if (h.startsWith("*.")) {
    const base = h.slice(2);
    return (host) => host === base || host.endsWith("." + base);
  }
  return (host) => host === h;
}

function ipPattern(raw) {
  const net = parseIpNet(raw);
  if (!net) return null;
  return (ip) => ip.family === net.family && (net.family === 4 ? ((ip.value & net.mask) >>> 0) === net.network : (ip.value & net.mask) === net.network);
}

const KINDS = {
  ip: ipPattern,
  key: (raw) => (typeof raw === "string" && HEX64.test(raw.toLowerCase()) ? ((k) => k === raw.toLowerCase()) : null),
  host: hostPattern,
  name: textPattern,
  description: textPattern,
  tag: textPattern,
};

function checkSet(set, where, problems) {
  if (set === undefined) return null;
  if (!set || typeof set !== "object" || Array.isArray(set)) {
    problems.push(`${where}: "set" is not an object`);
    return null;
  }
  const out = {};
  for (const [k, v] of Object.entries(set)) {
    if (k === "name" && typeof v === "string" && v.trim() && v.length <= 48) out.name = v.trim();
    else if (k === "description" && typeof v === "string" && v.length <= 300) out.description = v.trim();
    else if (k === "tags" && Array.isArray(v) && v.length <= 8 && v.every((t) => typeof t === "string" && t.trim() && t.length <= 20)) {
      out.tags = v.map((t) => t.trim().toLowerCase());
    // Only hiding: a rule never gives a server another server's picture.
    } else if (k === "icon" && v === "") out.icon = "";
    else problems.push(`${where}: set.${k} is not a name (1-48), description (0-300), tags (up to 8, 1-20 each) or icon ("" hides it)`);
  }
  return Object.keys(out).length ? out : null;
}

/**
 * The rules in a moderation file, and what is wrong with it. A wrong entry is
 * skipped and named in `problems`; the rest still apply, so a typo never takes
 * the list down or unblocks everyone.
 */
export function compile(raw) {
  const problems = [];
  const rules = [];
  const icons = new Set();
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) {
    return { rules, icons, problems: ["the file is not a JSON object"] };
  }
  for (const k of Object.keys(raw)) {
    if (!["about", "blocked_ips", "blocked_icons", "rules"].includes(k)) problems.push(`unknown field "${k}"`);
  }
  // Icons by SHA-256 (the hash in /api/icon?h=...). Kept apart from the
  // listings, so taking a hash out shows the icon again with nothing for
  // the host to do.
  const hashes = raw.blocked_icons ?? [];
  if (!Array.isArray(hashes)) problems.push(`"blocked_icons" is not a list`);
  else {
    hashes.forEach((h, i) => {
      const v = typeof h === "string" ? h.trim().toLowerCase() : "";
      if (HEX64.test(v)) icons.add(v);
      else problems.push(`blocked_icons[${i}]: not a SHA-256 (64 hex digits)`);
    });
  }
  const ips = raw.blocked_ips ?? [];
  if (!Array.isArray(ips)) problems.push(`"blocked_ips" is not a list`);
  else {
    ips.forEach((ip, i) => {
      const test = ipPattern(ip);
      if (test) rules.push({ match: { ip: [test] }, block: true, set: null });
      else problems.push(`blocked_ips[${i}]: not an IP or CIDR range`);
    });
  }
  const list = raw.rules ?? [];
  if (!Array.isArray(list)) problems.push(`"rules" is not a list`);
  else {
    list.forEach((r, i) => {
      const where = `rules[${i}]`;
      if (!r || typeof r !== "object" || Array.isArray(r)) return problems.push(`${where}: not an object`);
      // Any problem found from here on skips the whole rule, never half of it.
      const before = problems.length;
      for (const k of Object.keys(r)) {
        if (!["match", "block", "set", "note"].includes(k)) problems.push(`${where}: unknown field "${k}"`);
      }
      const m = r.match;
      if (!m || typeof m !== "object" || Array.isArray(m) || !Object.keys(m).length) {
        return problems.push(`${where}: "match" needs at least one of ${FIELDS.join(", ")}`);
      }
      const match = {};
      for (const [k, v] of Object.entries(m)) {
        if (!KINDS[k]) {
          problems.push(`${where}: match.${k} is not one of ${FIELDS.join(", ")}`);
          continue;
        }
        const tests = many(v).map(KINDS[k]);
        if (!tests.length || tests.some((t) => !t)) {
          problems.push(`${where}: match.${k} has a value that is not a valid ${k}`);
          continue;
        }
        match[k] = tests;
      }
      if (r.block !== undefined && typeof r.block !== "boolean") {
        problems.push(`${where}: "block" is not true or false`);
      }
      const set = checkSet(r.set, where, problems);
      if (problems.length > before) return;
      if (r.block !== true && !set) return problems.push(`${where}: neither "block": true nor a "set"`);
      rules.push({ match, block: r.block === true, set: r.block === true ? null : set });
    });
  }
  return { rules, icons, problems };
}

/** The host in a `join` ("host:port" or "[v6]:port"), or "". */
function joinHost(join) {
  if (typeof join !== "string") return "";
  const m = /^\[([^\]]+)\]:\d+$/.exec(join) || /^([^:]+):\d+$/.exec(join);
  return m ? m[1] : "";
}

/**
 * The IPs and host name a listing can be known by: `from`, the address its
 * heartbeats come from, and the hosts in `address` and `join`. `join` covers
 * rows with no known sender, such as rows copied from the public list while
 * the database is paused.
 */
function addresses(row, from) {
  const ips = [];
  let host = "";
  const sender = parseIp(from);
  if (sender) ips.push(sender);
  for (const h of [row.address, joinHost(row.join)]) {
    if (typeof h !== "string" || !h) continue;
    const a = parseIp(h);
    if (a) ips.push(a);
    else host = bareHost(h);
  }
  return { ips, host };
}

function matches(match, row, at) {
  const any = (tests, values) => tests.some((t) => values.some((v) => t(v)));
  for (const [k, tests] of Object.entries(match)) {
    const ok =
      k === "ip" ? any(tests, at.ips) :
      k === "key" ? typeof row.key === "string" && any(tests, [row.key.toLowerCase()]) :
      k === "host" ? !!at.host && any(tests, [at.host]) :
      k === "tag" ? any(tests, Array.isArray(row.tags) ? row.tags : []) :
      any(tests, [row[k] ?? ""]);
    if (!ok) return false;
  }
  return true;
}

/**
 * What the rules say about one listing: `block`, and the fields to show in
 * place of its own (later rules win). `row` is a listing with `key`; `from`,
 * where known, is the address its heartbeats come from. That address is never
 * part of the listing: the store keeps it apart (its `owner`), so no version
 * of /api/servers can show it.
 */
export function verdict(mod, row, from = "") {
  const at = addresses(row, from);
  let set = null;
  for (const r of mod.rules) {
    if (!matches(r.match, row, at)) continue;
    if (r.block) return { block: true, set: null };
    set = { ...set, ...r.set };
  }
  return { block: false, set };
}

/** The listings the list may show, as it shows them. `owners` maps a key to its sender's address. */
export function moderate(mod, rows, owners = new Map()) {
  const out = [];
  for (const row of rows) {
    const v = verdict(mod, row, owners.get(row.key));
    if (v.block) continue;
    out.push(v.set ? { ...row, ...v.set } : row);
  }
  return out;
}

/** What a blocked server is told: no rule, no reason, nothing to probe with. */
export const REFUSED = "this server is not accepted on this list";

let active = compile(file);
for (const p of active.problems) console.error(`moderation.json: ${p} (skipped)`);

/** The rules in use: moderation.json, or what a test set. */
export const current = () => active;

/** Use other rules (tests); `null` goes back to moderation.json. */
export function setModeration(raw) {
  active = raw === null ? compile(file) : compile(raw);
  return active;
}
