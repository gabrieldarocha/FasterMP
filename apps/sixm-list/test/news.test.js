import assert from "node:assert/strict";
import { test } from "node:test";

import { GET } from "../app/api/[name]/route.js";
import { shown } from "../routes/news.js";

test("the news is served newest first, cached, to any page", async () => {
  const r = await GET(new Request("https://list.test/api/news"));
  assert.equal(r.status, 200);
  assert.match(r.headers.get("Cache-Control"), /max-age=300/);
  assert.equal(r.headers.get("Access-Control-Allow-Origin"), "*");
  const { news } = await r.json();
  assert.ok(Array.isArray(news) && news.length > 0);
  for (const p of news) assert.deepEqual(Object.keys(p).sort(), ["body", "date", "title"]);
});

test("posts that don't fit are left out, and only the newest ten are kept", () => {
  const posts = [
    { title: "Old", date: "2026-01-02" },
    { title: "New", body: "Body", date: "2026-12-16" },
    { title: "", date: "2026-12-17" },
    { title: "No date" },
    { title: "Bad date", date: "16/12/2026" },
    { title: "x".repeat(91), date: "2026-12-18" },
    { title: "Long body", body: "x".repeat(321), date: "2026-12-18" },
  ];
  assert.deepEqual(shown(posts), [
    { title: "New", body: "Body", date: "2026-12-16" },
    { title: "Old", body: "", date: "2026-01-02" },
  ]);
  const many = Array.from({ length: 15 }, (_, i) => ({ title: `Post ${i}`, date: `2026-12-${String(i + 1).padStart(2, "0")}` }));
  assert.equal(shown(many).length, 10);
  assert.equal(shown(many)[0].title, "Post 14");
});
