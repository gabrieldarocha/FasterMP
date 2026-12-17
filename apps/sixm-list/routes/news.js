// GET /api/news: the posts in news.js, newest first, for the game's F8 browser.

import posts from "../news.js";

const DATE = /^\d{4}-\d{2}-\d{2}$/;
const MOST = 10;

const fits = (p) =>
  typeof p?.title === "string" && p.title.trim() !== "" && p.title.length <= 90 &&
  (p.body === undefined || (typeof p.body === "string" && p.body.length <= 320)) &&
  typeof p.date === "string" && DATE.test(p.date);

export function shown(list = posts) {
  return list
    .filter(fits)
    .map(({ title, body, date }) => ({ title: title.trim(), body: body ?? "", date }))
    .sort((a, b) => b.date.localeCompare(a.date))
    .slice(0, MOST);
}

export function GET() {
  return new Response(JSON.stringify({ news: shown() }), {
    headers: {
      "Content-Type": "application/json",
      "Access-Control-Allow-Origin": "*",
      // It changes with a deploy: browsers and the edge keep it 5 minutes.
      "Cache-Control": "public, max-age=300, s-maxage=300",
    },
  });
}
