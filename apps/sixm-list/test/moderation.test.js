// moderation.json: blocked servers and edited listings. Documentation
// addresses only (192.0.2.x, 198.51.100.x, 203.0.113.x).

import { test } from "node:test";
import assert from "node:assert/strict";
import { generateKeyPairSync, sign } from "node:crypto";
import { readFileSync } from "node:fs";

import { POST } from "../routes/heartbeat.js";
import { GET } from "../routes/servers.js";
import { REFUSED, compile, moderate, setModeration, verdict } from "../lib/moderation.js";
import { createMemoryStore, setStore } from "../lib/store.js";

function server() {
  const { publicKey, privateKey } = generateKeyPairSync("ed25519");
  const key = publicKey.export({ format: "der", type: "spki" }).subarray(12).toString("hex");
  return { key, privateKey };
}

function beat(s, fields, from = "203.0.113.7", time = Math.floor(Date.now() / 1000)) {
  const payload = JSON.stringify({ key: s.key, time, ...fields });
  const sig = sign(null, Buffer.from(payload), s.privateKey).toString("hex");
  return new Request("http://list/api/heartbeat", {
    method: "POST",
    headers: { "x-forwarded-for": from },
    body: JSON.stringify({ payload, sig }),
  });
}

const listing = { name: "Beach brawl", description: "fists only", tags: ["fight", "eu"], port: 30120, players: [], max_players: 16, fingerprint: "ab".repeat(32), version: 6 };
const list = async () => (await (await GET()).json()).servers;

// Each test starts with an empty list and its own rules.
function fresh(rules) {
  setStore(createMemoryStore());
  const mod = setModeration(rules);
  assert.deepEqual(mod.problems, []);
  return mod;
}

function done() {
  setStore(null);
  setModeration(null);
}

test("the moderation.json in the repo is valid", () => {
  const raw = JSON.parse(readFileSync(new URL("../moderation.json", import.meta.url), "utf8"));
  assert.deepEqual(compile(raw).problems, []);
});

test("a heartbeat from a blocked IP or range is refused, saying no more than that", async (t) => {
  t.after(done);
  fresh({ blocked_ips: ["192.0.2.10", "198.51.100.0/24", "2001:db8::/32"] });
  for (const from of ["192.0.2.10", "198.51.100.77", "::ffff:198.51.100.5", "2001:db8::1"]) {
    const r = await POST(beat(server(), listing, from));
    assert.equal(r.status, 403, from);
    assert.deepEqual(await r.json(), { error: REFUSED });
  }
  const ok = server();
  assert.equal((await POST(beat(ok, listing, "192.0.2.11"))).status, 200);
  const rows = await list();
  assert.deepEqual(rows.map((s) => s.key), [ok.key]);
  assert.equal(rows[0].from, undefined, "the sender's address is never shown");
});

test("the sender's address is never in a stored listing, yet IP rules still see it", async (t) => {
  t.after(done);
  // What any deployment, old or new, reads and shares is the listing value:
  // a rollback or an old instance mid-rollout must find no address in it.
  // A host listed under --public sends from an address it never published.
  const st = createMemoryStore();
  setStore(st);
  setModeration({});
  const s = server();
  assert.equal((await POST(beat(s, { ...listing, address: "play.example.net" }, "192.0.2.10"))).status, 200);
  const [stored] = await st.all();
  assert.equal(stored.key, s.key);
  assert.ok(!JSON.stringify(stored).includes("192.0.2.10"), "not in the listing");
  assert.ok(!JSON.stringify(st.record(s.key).value).includes("192.0.2.10"), "not in what is copied to the database");
  assert.equal((await st.owners()).get(s.key), "192.0.2.10", "kept apart, as the owner");
  setModeration({ blocked_ips: ["192.0.2.10"] });
  assert.deepEqual(await list(), []);
});

test("a blocked host can't list itself through another address with --public", async (t) => {
  t.after(done);
  fresh({ blocked_ips: ["192.0.2.10"], rules: [{ match: { host: "*.example.net" }, block: true }] });
  assert.equal((await POST(beat(server(), { ...listing, address: "192.0.2.10" }, "203.0.113.9"))).status, 403);
  assert.equal((await POST(beat(server(), { ...listing, address: "play.example.net" }))).status, 403);
  assert.equal((await POST(beat(server(), { ...listing, address: "example.net" }))).status, 403);
  assert.equal((await POST(beat(server(), { ...listing, address: "example.org" }))).status, 200);
  assert.deepEqual((await list()).map((s) => s.join), ["example.org:30120"]);
});

test("rules added after a server is listed hide it at once; players can still join it directly", async (t) => {
  t.after(done);
  fresh({});
  const s = server();
  assert.equal((await POST(beat(s, listing, "192.0.2.10"))).status, 200);
  assert.equal((await list()).length, 1);
  setModeration({ blocked_ips: ["192.0.2.0/24"] });
  assert.deepEqual(await list(), [], "hidden before its next heartbeat");
  setModeration({ rules: [{ match: { key: s.key.toUpperCase() }, block: true }] });
  assert.deepEqual(await list(), [], "a key works too, in either case");
});

test("a server key, a name or a tag can be blocked", async (t) => {
  t.after(done);
  const bad = server();
  fresh({
    rules: [
      { match: { key: bad.key }, block: true, note: "spam, every address it tried" },
      { match: { name: "free money" }, block: true },
      { match: { tag: "/^casino$/" }, block: true },
    ],
  });
  assert.equal((await POST(beat(bad, listing))).status, 403);
  assert.equal((await POST(beat(server(), { ...listing, name: "FREE  Money here" }))).status, 403);
  // Look-alike letters and hidden characters don't get around a text rule.
  assert.equal((await POST(beat(server(), { ...listing, name: "ｆｒｅｅ mon​ey" }))).status, 403);
  assert.equal((await POST(beat(server(), { ...listing, tags: ["eu", "Casino"] }))).status, 403);
  assert.equal((await POST(beat(server(), { ...listing, tags: ["casinos"] }))).status, 200);
  assert.equal((await list()).length, 1);
});

test("a rule can show another name, description or tags; the host's own text is kept", async (t) => {
  t.after(done);
  const s = server();
  fresh({
    rules: [
      { match: { key: s.key }, set: { name: "Renamed by the list", tags: ["moderated"] } },
      { match: { description: "/https?:\\/\\//i" }, set: { description: "" } },
    ],
  });
  assert.equal((await POST(beat(s, { ...listing, description: "join http://example.com" }))).status, 200);
  const other = server();
  assert.equal((await POST(beat(other, listing))).status, 200);
  const rows = await list();
  const got = rows.find((r) => r.key === s.key);
  assert.equal(got.name, "Renamed by the list");
  assert.equal(got.description, "");
  assert.deepEqual(got.tags, ["moderated"]);
  assert.equal(rows.find((r) => r.key === other.key).name, "Beach brawl", "others untouched");
  setModeration(null);
  assert.equal((await list()).find((r) => r.key === s.key).name, "Beach brawl", "nothing stored was changed");
});

test("every part of a match must hold, and block wins over set", () => {
  const mod = compile({
    rules: [
      { match: { ip: "198.51.100.0/24", name: "brawl" }, set: { name: "A" } },
      { match: { name: "brawl" }, set: { description: "B" } },
      { match: { ip: "192.0.2.1" }, block: true },
    ],
  });
  assert.deepEqual(mod.problems, []);
  const row = { ...listing, key: "cd".repeat(32) };
  assert.deepEqual(verdict(mod, row, "198.51.100.3"), { block: false, set: { name: "A", description: "B" } });
  assert.deepEqual(verdict(mod, row, "203.0.113.1"), { block: false, set: { description: "B" } });
  assert.deepEqual(verdict(mod, row, "192.0.2.1"), { block: true, set: null });
  assert.deepEqual(moderate(mod, [row], new Map([[row.key, "192.0.2.1"]])), []);
});

test("a wrong entry is skipped whole and named; the rest still apply", () => {
  const mod = compile({
    blocked_ips: ["192.0.2.1", "not an ip", "198.51.100.0/40"],
    rules: [
      { match: { name: "/[/" }, block: true },
      { match: {}, block: true },
      { match: { colour: "red" }, block: true },
      { match: { key: "nope" }, block: true },
      { match: { name: "x" } },
      { match: { name: "x" }, set: { name: "y".repeat(49) } },
      { match: { name: "x" }, block: "yes" },
      { match: { tag: "typo" }, block: true, why: "a typo" },
      { match: { tag: "spam" }, block: true },
    ],
    extra: 1,
  });
  assert.equal(mod.problems.length, 11, mod.problems.join("\n"));
  assert.equal(mod.rules.length, 2, "192.0.2.1 and the good rule");
  assert.ok(verdict(mod, listing, "192.0.2.1").block);
  assert.ok(verdict(mod, { ...listing, tags: ["spam"] }).block);
  assert.ok(!verdict(mod, { ...listing, tags: ["typo"] }).block, "a rule with a typo'd field is not half applied");
  assert.deepEqual(compile(null).problems, ["the file is not a JSON object"]);
  assert.deepEqual(compile([]).rules, []);
});

test("an IP rule also hides listings that only have their address in join", async (t) => {
  t.after(done);
  const mod = fresh({ blocked_ips: ["192.0.2.10", "2001:db8::/32"] });
  // Stored before `from` existed, or copied from the public list while the database is paused.
  assert.ok(verdict(mod, { ...listing, address: null, join: "192.0.2.10:30120" }).block);
  assert.ok(verdict(mod, { ...listing, address: null, join: "[2001:db8::1]:30120" }).block);
  assert.ok(!verdict(mod, { ...listing, address: null, join: "192.0.2.11:30120" }).block);
  const { put } = await import("../lib/store.js");
  const key = "ef".repeat(32);
  const now = Math.floor(Date.now() / 1000);
  await put(key, { ...listing, address: null, join: "192.0.2.10:30120", key, time: now, seen: now, since: now }, 180, {});
  assert.deepEqual(await list(), []);
});

test("a regex with a flag the list doesn't take is reported, not read as text", () => {
  for (const name of ["/free/g", "/free/y", "/a/b", "/free/ii"]) {
    const mod = compile({ rules: [{ match: { name }, block: true }] });
    assert.equal(mod.rules.length, 0, name);
    assert.equal(mod.problems.length, 1, name);
  }
  const ok = compile({ rules: [{ match: { name: "/FREE/i" }, block: true }, { match: { name: "/usr" }, block: true }] });
  assert.deepEqual(ok.problems, []);
  assert.ok(verdict(ok, { ...listing, name: "free stuff" }).block);
  assert.ok(verdict(ok, { ...listing, name: "see /usr here" }).block, "no closing slash: plain text");
});

test("trailing dots don't get a host around a host rule", () => {
  const mod = compile({ rules: [{ match: { host: "play.example.net." }, block: true }, { match: { host: "*.example.org" }, block: true }] });
  assert.deepEqual(mod.problems, []);
  for (const address of ["play.example.net", "PLAY.example.net..", "a.example.org...", "example.org."]) {
    assert.ok(verdict(mod, { ...listing, address, join: `${address}:30120` }).block, address);
  }
  assert.ok(!verdict(mod, { ...listing, address: "example.net", join: "example.net:30120" }).block);
});
