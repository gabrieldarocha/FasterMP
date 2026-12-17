// The news the game's F8 browser shows, beside the server list (GET /api/news).
// Newest first is not needed: the route sorts by date. Keep each post short:
// a title (up to 90 characters), a sentence or two of body (up to 320) and the
// date as YYYY-MM-DD. The browser shows the newest five.

export default [
  {
    date: "2026-12-16",
    title: "A new server browser",
    body: "F8 now opens with the server you played last, your recent servers, ping and this news. The browser from before is one click away under Classic view.",
  },
];
