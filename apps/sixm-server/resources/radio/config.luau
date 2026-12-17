-- The station this server plays.
--
-- `url` is the address of an MP3 internet radio stream: the stream itself
-- (what a playlist file, .m3u or .pls, lists), http:// or https://, on the
-- public internet. AAC streams don't play yet; most stations offer MP3 too.
-- Your server fetches it and sends it on to the players near a car tuned to
-- it; their games never connect to the station. You need the rights to
-- stream what it plays, as for any internet radio you run.
RADIO = {
	name = "FasterMP Radio",                      -- shown in F3, up to 48 characters
	url = "https://radio.example.com/stream.mp3", -- a placeholder: put your station's here
	volume = 0.6,                                 -- 0 to 1
}
