// Server icons: the checks, /api/icon, the heartbeat's ask, moderation, and
// where the bytes are kept (lib/icons.js, routes/icon.js, lib/store.js).

import assert from "node:assert/strict";
import { test } from "node:test";
import { generateKeyPairSync, randomBytes, sign } from "node:crypto";
import { deflateSync } from "node:zlib";

import { GET, POST } from "../app/api/[name]/route.js";
import { ICON_MOST, checkIcon, iconHash } from "../lib/icons.js";
import { compile, setModeration } from "../lib/moderation.js";
import { ICON_PAUSE_MS, SYNC_PAUSE_MS, createMemoryStore, createSyncedStore, createUpstashStore, setStore } from "../lib/store.js";

function crc(bytes) {
  let c = ~0;
  for (const b of bytes) {
    c ^= b;
    for (let i = 0; i < 8; i++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
  }
  return ~c >>> 0;
}

function chunk(kind, data = Buffer.alloc(0)) {
  const head = Buffer.alloc(8);
  head.writeUInt32BE(data.length, 0);
  head.write(kind, 4, "latin1");
  const tail = Buffer.alloc(4);
  tail.writeUInt32BE(crc(Buffer.concat([head.subarray(4), data])), 0);
  return Buffer.concat([head, data, tail]);
}

/** A real grey PNG, `w`×`h`, `noise` making it squeeze badly. */
function png(w, h, { extra = [], noise = false } = {}) {
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(w, 0);
  ihdr.writeUInt32BE(h, 4);
  ihdr[8] = 8;
  const rows = [];
  const random = noise ? randomBytes(w * h) : null;
  for (let y = 0; y < h; y++) {
    rows.push(0);
    for (let x = 0; x < w; x++) rows.push(random ? random[y * w + x] : (x ^ y) & 255);
  }
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    chunk("IHDR", ihdr),
    ...extra.map(([k, d]) => chunk(k, d)),
    chunk("IDAT", deflateSync(Buffer.from(rows))),
    chunk("IEND"),
  ]);
}

test("a small square PNG is an icon", () => {
  for (const side of [1, 64, 128, 256]) assert.deepEqual(checkIcon(png(side, side)), { side });
});

test("too big is refused", () => {
  const noisy = png(128, 128, { noise: true });
  assert.ok(noisy.length > ICON_MOST);
  assert.match(checkIcon(noisy).error, /at most 16384/);
  assert.match(checkIcon(png(257, 257)).error, /at most 256×256/);
});

test("not a PNG is refused", () => {
  assert.equal(checkIcon(Buffer.from("GIF89a")).error, "not a PNG");
  assert.equal(checkIcon(Buffer.alloc(0)).error, "not a PNG");
  assert.equal(checkIcon("a string").error, "not a PNG");
  const good = png(8, 8);
  assert.match(checkIcon(good.subarray(0, good.length - 3)).error, /broken/);
  assert.match(checkIcon(Buffer.concat([good, Buffer.from("<script>")])).error, /broken/);
  assert.match(checkIcon(Buffer.concat([good.subarray(0, 33), chunk("IEND")])).error, /broken/, "no picture");
  const long = Buffer.from(good);
  long.writeUInt32BE(0xffffffff, 33);
  assert.match(checkIcon(long).error, /broken/);
  assert.match(checkIcon(png(8, 8, { extra: [["acTL", Buffer.alloc(8)]] })).error, /animated/);
});

test("a wrong shape is refused", () => {
  assert.equal(checkIcon(png(64, 32)).error, "64×32, and an icon is square");
  assert.match(checkIcon(png(1, 2)).error, /square/);
  const zero = png(8, 8);
  zero.fill(0, 16, 24);
  assert.match(checkIcon(zero).error, /broken/);
});

function server() {
  const { publicKey, privateKey } = generateKeyPairSync("ed25519");
  const key = publicKey.export({ format: "der", type: "spki" }).subarray(12).toString("hex");
  return { key, privateKey };
}

const at = { ms: 1_000_000_000 };
function beat(s, fields) {
  const payload = JSON.stringify({ key: s.key, time: Math.floor(at.ms / 1000), ...fields });
  const sig = sign(null, Buffer.from(payload), s.privateKey).toString("hex");
  return new Request("https://list.test/api/heartbeat", {
    method: "POST",
    headers: { "x-forwarded-for": "203.0.113.9" },
    body: JSON.stringify({ payload, sig }),
  });
}
const listing = { name: "Icons", port: 30120, players: [], max_players: 8, fingerprint: "cd".repeat(32), version: 6 };
const upload = (body) => POST(new Request("https://list.test/api/icon", { method: "POST", headers: { "x-forwarded-for": "203.0.113.9" }, body }));
const fetchIcon = (h) => GET(new Request(`https://list.test/api/icon?h=${h}`, { headers: { "x-forwarded-for": "203.0.113.9" } }));
const rows = async () => (await (await GET(new Request("https://list.test/api/servers"))).json()).servers;

function fresh() {
  at.ms += 60_000;
  setStore(createMemoryStore({ now: () => at.ms }));
  setModeration(null);
}

test("a listed server is asked for its icon once, and the list serves it by its hash", async (t) => {
  t.after(() => setStore(null));
  fresh();
  const s = server();
  const icon = png(64, 64);
  const h = iconHash(icon);

  // Nobody names it yet: not taken.
  assert.equal((await upload(icon)).status, 409);

  const first = await POST(beat(s, { ...listing, icon: h }));
  assert.equal(first.status, 200);
  assert.equal((await first.json()).icon, "send");
  assert.equal((await fetchIcon(h)).status, 404, "named, not given yet");
  assert.equal((await rows()).find((r) => r.key === s.key).icon, h);

  const up = await upload(icon);
  assert.equal(up.status, 200, await up.clone().text());
  assert.deepEqual(await up.json(), { ok: true, icon: h });

  const got = await fetchIcon(h);
  assert.equal(got.status, 200);
  assert.deepEqual(Buffer.from(await got.arrayBuffer()), icon);
  assert.equal(got.headers.get("content-type"), "image/png");
  assert.match(got.headers.get("cache-control"), /max-age=31536000.*immutable/);
  assert.equal(got.headers.get("x-content-type-options"), "nosniff");

  // The next heartbeat isn't asked again.
  at.ms += 15_000;
  const next = await POST(beat(s, { ...listing, icon: h }));
  assert.equal(next.status, 200);
  assert.equal((await next.json()).icon, undefined);
});

test("only the icon a listing names is taken, checked again here", async (t) => {
  t.after(() => setStore(null));
  fresh();
  const s = server();
  const icon = png(32, 32);
  assert.equal((await POST(beat(s, { ...listing, icon: iconHash(icon) }))).status, 200);
  assert.equal((await upload(png(16, 16))).status, 409, "another picture");
  assert.equal((await upload(Buffer.from("not a png"))).status, 400);
  assert.equal((await upload(png(64, 32))).status, 400);
  assert.equal((await upload(png(128, 128, { noise: true }))).status, 413);
  assert.equal((await fetchIcon("nope")).status, 400);
  assert.equal((await fetchIcon("AB".repeat(32))).status, 400, "lower case only");
  assert.equal((await fetchIcon("ab".repeat(32))).status, 404);
});

test("no icon, or one that isn't a hash: listed as before, with nothing to send", async (t) => {
  t.after(() => setStore(null));
  fresh();
  for (const icon of [undefined, null, "", "x".repeat(64), "AB".repeat(32), 7, ["ab".repeat(32)]]) {
    const s = server();
    const r = await POST(beat(s, { ...listing, icon }));
    assert.equal(r.status, 200);
    assert.equal((await r.json()).icon, undefined);
    assert.equal("icon" in (await rows()).find((x) => x.key === s.key), false);
  }
});

test("a blocked icon falls back to the initials, and comes back when unblocked", async (t) => {
  t.after(() => {
    setStore(null);
    setModeration(null);
  });
  fresh();
  const s = server();
  const icon = png(48, 48);
  const h = iconHash(icon);
  assert.equal((await POST(beat(s, { ...listing, icon: h }))).status, 200);
  assert.equal((await upload(icon)).status, 200);

  t.mock.method(console, "error", () => {});
  setModeration({ blocked_icons: [h.toUpperCase(), "not a hash"] });
  const row = (await rows()).find((r) => r.key === s.key);
  assert.equal(row.name, "Icons", "the server is still listed");
  assert.equal("icon" in row, false);
  assert.equal((await fetchIcon(h)).status, 404);
  assert.equal((await upload(icon)).status, 403);
  at.ms += 15_000;
  assert.equal((await (await POST(beat(s, { ...listing, icon: h }))).json()).icon, undefined, "not asked for");

  setModeration(null);
  assert.equal((await rows()).find((r) => r.key === s.key).icon, h);
  assert.equal((await fetchIcon(h)).status, 200);
});

// The database as Upstash's REST API sees single commands.
function database() {
  const kv = new Map();
  const db = { kv, calls: [], broken: false };
  db.fetchImpl = async (_url, { body }) => {
    const cmd = JSON.parse(body);
    db.calls.push(cmd[0]);
    if (db.broken) return Response.json({ error: "quota" });
    if (cmd[0] === "SET") {
      assert.deepEqual(cmd.slice(3), ["EX", String(7 * 24 * 3600)]);
      kv.set(cmd[1], cmd[2]);
      return Response.json({ result: "OK" });
    }
    if (cmd[0] === "GET") return Response.json({ result: kv.get(cmd[1]) ?? null });
    return Response.json({ result: [] });
  };
  return db;
}

test("an instance gives an icon to the database once, and another reads it from there", async (t) => {
  const db = database();
  const now = () => at.ms;
  const a = createSyncedStore({ url: "https://db.test", token: "t", fetchImpl: db.fetchImpl, now });
  const b = createSyncedStore({ url: "https://db.test", token: "t", fetchImpl: db.fetchImpl, now });
  const icon = png(24, 24);
  const h = iconHash(icon);
  assert.equal(await a.hasIcon(h), false);
  await a.putIcon(h, icon);
  assert.deepEqual(db.calls, ["SET"]);
  assert.equal(db.kv.get(`sixm:icon:${h}`), icon.toString("base64"));
  assert.equal(await a.hasIcon(h), true);
  assert.deepEqual(await a.getIcon(h), icon);
  assert.deepEqual(db.calls, ["SET"], "served from memory");

  assert.deepEqual(await b.getIcon(h), icon);
  assert.deepEqual(await b.getIcon(h), icon);
  assert.deepEqual(db.calls, ["SET", "GET"], "read once");
  // Read is not given: b still asks the server, which renews the database's copy.
  assert.equal(await b.hasIcon(h), false);
  assert.equal(await b.getIcon("ef".repeat(32)), null);

  // A day on, a asks again too.
  at.ms += 24 * 3600_000 + 1;
  assert.equal(await a.hasIcon(h), false);

  // The database refusing: shown from memory, and left alone a while.
  const said = t.mock.method(console, "error", () => {});
  db.broken = true;
  const c = createSyncedStore({ url: "https://db.test", token: "t", fetchImpl: db.fetchImpl, now });
  await c.putIcon(h, icon);
  assert.deepEqual(await c.getIcon(h), icon);
  assert.equal(said.mock.callCount(), 1);
  const calls = db.calls.length;
  assert.equal(await c.getIcon("ef".repeat(32)), null);
  assert.equal(db.calls.length, calls, "not asked while paused");
  at.ms += ICON_PAUSE_MS + 1;
  assert.equal(await c.hasIcon(h), false, "asked for again once it may be back");
});

test("the plain Upstash store keeps icons under their hash", async () => {
  const kv = new Map();
  const fetchImpl = async (_url, { body }) => {
    const out = JSON.parse(body).map(([name, key, value]) => {
      if (name === "SET") return kv.set(key, value) && { result: "OK" };
      if (name === "GET") return { result: kv.get(key) ?? null };
      if (name === "EXISTS") return { result: kv.has(key) ? 1 : 0 };
      return { error: "unexpected" };
    });
    return Response.json(out);
  };
  const store = createUpstashStore({ url: "https://db.test", token: "t", fetchImpl });
  const icon = png(4, 4);
  const h = iconHash(icon);
  assert.equal(await store.hasIcon(h), false);
  assert.equal(await store.getIcon(h), null);
  await store.putIcon(h, icon);
  assert.equal(await store.hasIcon(h), true);
  assert.deepEqual(await store.getIcon(h), icon);
});

test("memory keeps a bounded number of icons", async () => {
  const store = createMemoryStore();
  const first = iconHash(Buffer.from("0"));
  for (let i = 0; i < 600; i++) await store.putIcon(iconHash(Buffer.from(String(i))), Buffer.from([i & 255]));
  assert.equal(await store.getIcon(first), null, "the oldest went");
  assert.ok(await store.getIcon(iconHash(Buffer.from("599"))));
});

// A memory store that counts what would reach the database: a getIcon that
// may read it (not `stored: false`) and every putIcon.
function counted() {
  const mem = createMemoryStore({ now: () => at.ms });
  const db = { reads: 0, writes: 0 };
  setStore({
    ...mem,
    kind: mem.kind,
    getIcon: (h, o) => { if (o?.stored !== false) db.reads++; return mem.getIcon(h, o); },
    putIcon: (h, p) => { db.writes++; return mem.putIcon(h, p); },
  });
  return db;
}

test("a made-up icon address costs no database read", async (t) => {
  t.after(() => setStore(null));
  at.ms += 60_000;
  setModeration(null);
  const db = counted();
  for (let i = 0; i < 50; i++) {
    const r = await fetchIcon(randomBytes(32).toString("hex"));
    assert.equal(r.status, 404);
  }
  assert.equal(db.reads, 0, "no listed server names them");

  // One a listed server names: read (it may be in the database).
  const s = server();
  const icon = png(20, 20);
  const h = iconHash(icon);
  assert.equal((await POST(beat(s, { ...listing, icon: h }))).status, 200);
  assert.equal((await fetchIcon(h)).status, 404);
  assert.equal(db.reads, 1);
});

test("an icon given again is written once", async (t) => {
  t.after(() => setStore(null));
  at.ms += 60_000;
  setModeration(null);
  const db = counted();
  const s = server();
  const icon = png(28, 28);
  assert.equal((await POST(beat(s, { ...listing, icon: iconHash(icon) }))).status, 200);
  for (let i = 0; i < 10; i++) assert.equal((await upload(icon)).status, 200);
  assert.equal(db.writes, 1, "the copies replayed are not written");
  // And it is served from this instance's copy: no read either.
  assert.equal((await fetchIcon(iconHash(icon))).status, 200);
  assert.equal(db.reads, 0);
});

test("a page of icons at once is not refused, and refusals carry CORS", async (t) => {
  t.after(() => setStore(null));
  fresh();
  for (let i = 0; i < 250; i++) {
    const r = await fetchIcon(randomBytes(32).toString("hex"));
    assert.equal(r.status, 404, `icon ${i}`);
  }
  const bad = await fetchIcon("nope");
  assert.equal(bad.status, 400);
  assert.equal(bad.headers.get("access-control-allow-origin"), "*");
});

test("the synced store reads the database only when asked to", async () => {
  const db = database();
  const s = createSyncedStore({ url: "https://db.test", token: "t", fetchImpl: db.fetchImpl, now: () => at.ms });
  assert.equal(await s.getIcon("ab".repeat(32), { stored: false }), null);
  assert.deepEqual(db.calls, []);
  assert.equal(await s.getIcon("ab".repeat(32)), null);
  assert.deepEqual(db.calls, ["GET"]);
});

test("a read that ends after a write keeps what the write knows", async () => {
  const icon = png(12, 12);
  const h = iconHash(icon);
  const kv = new Map([[`sixm:icon:${h}`, icon.toString("base64")]]);
  let release;
  const held = new Promise((r) => { release = r; });
  const fetchImpl = async (_url, { body }) => {
    const cmd = JSON.parse(body);
    if (cmd[0] === "GET") { await held; return Response.json({ result: kv.get(cmd[1]) ?? null }); }
    return Response.json({ result: "OK" });
  };
  const s = createSyncedStore({ url: "https://db.test", token: "t", fetchImpl, now: () => at.ms });
  const reading = s.getIcon(h);
  await s.putIcon(h, icon);
  release();
  assert.deepEqual(await reading, icon);
  assert.equal(await s.hasIcon(h), true, "the write's `known` stays");
});

test("a failing icon leaves the list's sync alone; a failing sync holds icons too", async (t) => {
  t.mock.method(console, "error", () => {});
  const calls = [];
  let failing = new Set(["SET", "GET"]);
  const fetchImpl = async (_url, { body }) => {
    const name = JSON.parse(body)[0];
    calls.push(name);
    return failing.has(name) ? Response.json({ error: "quota" }) : Response.json({ result: name === "EVAL" ? [] : null });
  };
  const now = () => at.ms;
  const icon = png(16, 16);
  const h = iconHash(icon);

  // Icon commands fail: icons pause, the listings still sync.
  const a = createSyncedStore({ url: "https://db.test", token: "t", fetchImpl, now });
  await a.putIcon(h, icon);
  assert.equal(await a.getIcon("ab".repeat(32)), null, "paused: not read");
  assert.deepEqual(calls, ["SET"]);
  await a.all();
  assert.deepEqual(calls, ["SET", "EVAL"], "the sync still ran");
  at.ms += SYNC_PAUSE_MS + 1;
  await a.all();
  assert.deepEqual(calls, ["SET", "EVAL", "EVAL"], "and runs on schedule");

  // The sync fails: icons leave the database alone too.
  calls.length = 0;
  failing = new Set(["EVAL"]);
  const b = createSyncedStore({ url: "https://db.test", token: "t", fetchImpl, now });
  await b.all();
  assert.equal(await b.getIcon("cd".repeat(32)), null);
  await b.putIcon(h, icon);
  assert.deepEqual(calls, ["EVAL"], "no icon command while the database is paused");
  assert.deepEqual(await b.getIcon(h), icon, "shown from memory meanwhile");
  assert.equal(await b.hasIcon(h), true, "not asked for while it can't be kept");
  at.ms += SYNC_PAUSE_MS + 1;
  assert.equal(await b.hasIcon(h), false, "asked for again once the database is back");
});

test("moderation.json: blocked_icons and a rule's set.icon are checked", () => {
  const h = "ab".repeat(32);
  const ok = compile({ blocked_icons: [h.toUpperCase()], rules: [{ match: { name: "x" }, set: { icon: "" } }] });
  assert.deepEqual(ok.problems, []);
  assert.deepEqual([...ok.icons], [h]);
  assert.deepEqual(ok.rules[0].set, { icon: "" });
  const bad = compile({ blocked_icons: ["nope"], rules: [{ match: { name: "x" }, set: { icon: h } }] });
  assert.equal(bad.problems.length, 2, "no other server's picture, and a hash that isn't one");
  assert.equal(bad.icons.size + bad.rules.length, 0);
  assert.ok(compile({ blocked_icons: "x" }).problems.length);
});

test("a rule that hides a server's icon: initials, not asked for, not taken, not read", async (t) => {
  t.after(() => { setStore(null); setModeration(null); });
  at.ms += 60_000;
  setModeration(null);
  const db = counted();
  const s = server();
  const icon = png(36, 36);
  const h = iconHash(icon);
  setModeration({ rules: [{ match: { key: s.key }, set: { icon: "" } }] });
  const r = await POST(beat(s, { ...listing, icon: h }));
  assert.equal(r.status, 200, "still listed");
  assert.equal((await r.json()).icon, undefined, "not asked for");
  const row = (await rows()).find((x) => x.key === s.key);
  assert.equal(row.name, "Icons");
  assert.equal("icon" in row, false, "the initials");
  assert.equal((await upload(icon)).status, 409, "not taken");
  assert.equal((await fetchIcon(h)).status, 404);
  assert.deepEqual([db.reads, db.writes], [0, 0]);

  // Taking the rule out shows it again: asked for, taken, served.
  setModeration(null);
  at.ms += 15_000;
  assert.equal((await (await POST(beat(s, { ...listing, icon: h }))).json()).icon, "send");
  assert.equal((await upload(icon)).status, 200);
  assert.equal((await rows()).find((x) => x.key === s.key).icon, h);
});

test("a server a rule blocks can't give its icon while its listing is still kept", async (t) => {
  t.after(() => { setStore(null); setModeration(null); });
  fresh();
  setModeration(null);
  const s = server();
  const icon = png(40, 40);
  const h = iconHash(icon);
  assert.equal((await POST(beat(s, { ...listing, icon: h }))).status, 200);
  setModeration({ rules: [{ match: { key: s.key }, block: true }] });
  assert.equal((await rows()).some((x) => x.key === s.key), false, "hidden at once");
  assert.equal((await upload(icon)).status, 409);
  assert.equal((await fetchIcon(h)).status, 404);
});
