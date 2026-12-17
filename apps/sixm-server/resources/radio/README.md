# Radio

The server's own 24/7 radio station, heard in players' cars. Off until you
start it: put your station in [config.luau](config.luau), then type
`start radio` in the server window (or set `autostart = true` in
[resource.toml](resource.toml)).

- The station is an MP3 stream (`http://` or `https://`, the stream itself,
  not a playlist file). AAC streams don't play yet.
- Players tune the car they drive from F3 (Radio) or with `/radio`;
  passengers and everyone near the car hear it, fading out over about 25 m.
- The server fetches the stream only while someone is near a tuned car,
  encodes it once as Opus and sends it to those players (about 60 kbit/s
  each). Their games never connect to the station.
- `station` in the server window (`/station` for admins) shows how it is
  doing.

**You need the rights to stream what the station plays.** The server sends it
on to your players, as any internet radio does.

Scripts can do the same with `station.set`, `station.clear` and
`station.get` ([reference](https://github.com/traidy2222/FasterMP/blob/main/docs/modding/reference.md)).
